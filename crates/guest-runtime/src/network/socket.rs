//! DHCPv4, ARP, and LLDP sockets bound to the managed link.

use core::net::Ipv4Addr;

use crate::linux::uapi::{
    errno::{EAGAIN, EINTR, EIO},
    nr,
    socket::{MSG_CTRUNC, MSG_TRUNC},
};
use crate::linux::{self, Descriptor};
use crate::socket::{self, ControlMessageHeader, Iovec, MessageHeader};
use crate::syscall::{syscall3, syscall5, syscall6};

use super::dhcp::{self, ClientId, Request};
use super::{NetworkError, NetworkResult};

const AF_INET: u16 = 2;
const AF_PACKET: u16 = 17;
const SOCK_DGRAM: usize = 2;
const SOCK_FLAGS: usize = 0x800 | 0x80000;
const SOL_SOCKET: usize = 1;
const SOL_PACKET: usize = 263;
const SO_BINDTOIFINDEX: usize = 62;
const SO_ATTACH_FILTER: usize = 26;
const PACKET_IGNORE_OUTGOING: usize = 23;
const PACKET_AUXDATA: usize = 8;
const TP_STATUS_CSUMNOTREADY: u32 = 1 << 3;
const IP_PKTINFO: i32 = 8;
const ETH_P_IP: u16 = 0x0800;
const ETH_P_ARP: u16 = 0x0806;
const ETH_P_LLDP: u16 = 0x88cc;
const DHCP_CLIENT: u16 = 68;
const DHCP_SERVER: u16 = 67;
const IPV4_HEADER: usize = 20;
const UDP_HEADER: usize = 8;
const ETHERNET_BROADCAST: [u8; 6] = [255; 6];

#[repr(C)]
struct LinkAddress {
    family: u16,
    protocol: u16,
    index: i32,
    hardware: u16,
    packet_type: u8,
    length: u8,
    address: [u8; 8],
}

impl LinkAddress {
    fn new(index: i32, protocol: u16) -> Self {
        Self {
            family: AF_PACKET,
            protocol: protocol.to_be(),
            index,
            hardware: 0,
            packet_type: 0,
            length: 6,
            address: [255, 255, 255, 255, 255, 255, 0, 0],
        }
    }
}

#[repr(C)]
struct InetAddress {
    family: u16,
    port: u16,
    address: [u8; 4],
    padding: [u8; 8],
}

#[repr(C)]
struct SourceAddress {
    header: ControlMessageHeader,
    interface: i32,
    source: [u8; 4],
    destination: [u8; 4],
    padding: [u8; 4],
}

#[repr(C)]
struct PacketAuxData {
    header: ControlMessageHeader,
    status: u32,
    // recvmsg needs room for the rest of the kernel's tpacket_auxdata.
    remaining: [u8; 16],
}

#[repr(C)]
struct FilterInstruction {
    code: u16,
    yes: u8,
    no: u8,
    operand: u32,
}

#[repr(C)]
struct SocketFilter {
    length: u16,
    instructions: *const FilterInstruction,
}

impl InetAddress {
    fn new(port: u16, address: Ipv4Addr) -> Self {
        Self {
            family: AF_INET,
            port: port.to_be(),
            address: address.octets(),
            padding: [0; 8],
        }
    }
}

const _: () = {
    assert!(core::mem::size_of::<LinkAddress>() == 20);
    assert!(core::mem::size_of::<InetAddress>() == 16);
    assert!(core::mem::size_of::<SourceAddress>() == socket::cmsg_space(12));
    assert!(core::mem::size_of::<PacketAuxData>() == socket::cmsg_space(20));
    assert!(core::mem::offset_of!(PacketAuxData, status) == socket::cmsg_len(0));
};

pub(super) struct DhcpSocket {
    packet: PacketSocket,
    udp: Descriptor,
}

impl DhcpSocket {
    pub(super) fn new(index: i32) -> Result<Self, NetworkError> {
        let udp = datagram(AF_INET, 0).at("open DHCPv4 UDP socket")?;
        option(&udp, SOL_SOCKET, SO_BINDTOIFINDEX, index).at("bind DHCPv4 UDP socket to host0")?;
        bind(&udp, &InetAddress::new(DHCP_CLIENT, Ipv4Addr::UNSPECIFIED))
            .at("bind DHCPv4 UDP port 68")?;
        let packet = PacketSocket::new(index, ETH_P_IP).at("open DHCPv4 packet socket on host0")?;
        packet.filter_dhcp().at("install DHCPv4 packet filter")?;
        option(&packet.fd, SOL_PACKET, PACKET_AUXDATA, 1).at("enable DHCPv4 packet metadata")?;
        Ok(Self { packet, udp })
    }

    pub(super) fn raw(&self) -> i32 {
        self.packet.raw()
    }

    pub(super) fn send(
        &self,
        request: &Request,
        client: ClientId,
        hostname: &[u8],
        destination: Ipv4Addr,
    ) -> Result<(), i32> {
        let mut packet = [0; IPV4_HEADER + UDP_HEADER + dhcp::MESSAGE_BYTES];
        let (headers, payload) = packet.split_at_mut(IPV4_HEADER + UDP_HEADER);
        let length = request.encode(client, hostname, payload.try_into().unwrap());
        if destination != Ipv4Addr::BROADCAST {
            return send_unicast(&self.udp, &payload[..length], request.address, destination);
        }
        let total = headers.len() + length;
        headers[0] = 0x45;
        headers[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        headers[8] = 64;
        headers[9] = 17; // UDP
        headers[12..16].copy_from_slice(&request.address.octets());
        headers[16..20].copy_from_slice(&destination.octets());
        let checksum = ip_checksum(&headers[..IPV4_HEADER]);
        headers[10..12].copy_from_slice(&checksum.to_be_bytes());
        headers[20..22].copy_from_slice(&DHCP_CLIENT.to_be_bytes());
        headers[22..24].copy_from_slice(&DHCP_SERVER.to_be_bytes());
        headers[24..26].copy_from_slice(&((total - IPV4_HEADER) as u16).to_be_bytes());
        self.packet.send(&packet[..total])
    }

    pub(super) fn receive<'a>(&self, buffer: &'a mut [u8]) -> Result<Option<&'a [u8]>, i32> {
        // Keep the ordinary UDP receive queue drained as well. The packet
        // socket can see replies addressed to the offered IP before it exists.
        let mut discard = [0; 1];
        match self.udp.read(&mut discard) {
            Ok(_) | Err(EAGAIN) => {}
            Err(errno) => return Err(errno),
        }
        let mut vector = Iovec {
            base: buffer.as_mut_ptr().cast(),
            length: buffer.len(),
        };
        // SAFETY: Zero is valid for every integer in the header and payload.
        let mut control: PacketAuxData = unsafe { core::mem::zeroed() };
        let mut message = MessageHeader {
            name: core::ptr::null_mut(),
            name_length: 0,
            vectors: &mut vector,
            vector_count: 1,
            control: core::ptr::from_mut(&mut control).cast(),
            control_length: core::mem::size_of_val(&control),
            flags: 0,
        };
        let count =
            match linux::result_or_errno(socket::recvmsg(self.packet.raw(), &mut message, 0)) {
                Ok(count) if message.flags & (MSG_TRUNC | MSG_CTRUNC) == 0 => count,
                Ok(_) | Err(EAGAIN | EINTR) => return Ok(None),
                Err(errno) => return Err(errno),
            };
        // AF_PACKET can receive a veth datagram before UDP checksum offload.
        // PACKET_AUXDATA identifies these packets so validation can accept them.
        let status_length = socket::cmsg_len(core::mem::size_of::<u32>());
        let checksum_pending = control.header.length >= status_length
            && control.header.length <= message.control_length
            && control.header.level == SOL_PACKET as i32
            && control.header.kind == PACKET_AUXDATA as i32
            && control.status & TP_STATUS_CSUMNOTREADY != 0;
        Ok(buffer
            .get(..count)
            .and_then(|packet| dhcp_payload(packet, checksum_pending)))
    }
}

fn send_unicast(
    fd: &Descriptor,
    payload: &[u8],
    source: Ipv4Addr,
    destination: Ipv4Addr,
) -> Result<(), i32> {
    let address = InetAddress::new(DHCP_SERVER, destination);
    let mut vector = Iovec {
        base: payload.as_ptr().cast_mut().cast(),
        length: payload.len(),
    };
    let control = SourceAddress {
        header: ControlMessageHeader {
            length: socket::cmsg_len(12),
            level: 0, // IPPROTO_IP
            kind: IP_PKTINFO,
        },
        interface: 0, // The socket is already bound to host0.
        source: source.octets(),
        destination: [0; 4],
        padding: [0; 4],
    };
    let message = MessageHeader {
        name: core::ptr::from_ref(&address).cast_mut().cast(),
        name_length: core::mem::size_of::<InetAddress>() as u32,
        vectors: &mut vector,
        vector_count: 1,
        control: core::ptr::from_ref(&control).cast_mut().cast(),
        control_length: core::mem::size_of_val(&control),
        flags: 0,
    };
    let count = linux::result_or_errno(socket::sendmsg(fd.raw(), &message, 0))?;
    if count != payload.len() {
        return Err(EIO);
    }
    Ok(())
}

fn dhcp_payload(packet: &[u8], checksum_pending: bool) -> Option<&[u8]> {
    let first = *packet.first()?;
    let header = usize::from(first & 0x0f) * 4;
    let word = |offset| {
        Some(u16::from_be_bytes(
            packet.get(offset..offset + 2)?.try_into().ok()?,
        ))
    };
    if first >> 4 != 4
        || header < IPV4_HEADER
        || packet.get(9) != Some(&17)
        || word(6)? & 0x3fff != 0
        || ip_checksum(packet.get(..header)?) != 0
        || word(header)? != DHCP_SERVER
        || word(header + 2)? != DHCP_CLIENT
    {
        return None;
    }
    let total = usize::from(word(2)?);
    let udp_length = usize::from(word(header + 4)?);
    if header + udp_length != total {
        return None;
    }
    let udp = packet.get(header..total)?;
    if !checksum_pending && word(header + 6)? != 0 {
        let pseudo_header = checksum_sum(&packet[12..20]) + 17 + udp_length as u32;
        if fold_checksum(pseudo_header + checksum_sum(udp)) != 0 {
            return None;
        }
    }
    packet.get(header + UDP_HEADER..total)
}

fn ip_checksum(bytes: &[u8]) -> u16 {
    fold_checksum(checksum_sum(bytes))
}

fn checksum_sum(bytes: &[u8]) -> u32 {
    let (words, tail) = bytes.as_chunks::<2>();
    let sum: u32 = words
        .iter()
        .map(|word| u32::from(u16::from_be_bytes(*word)))
        .sum();
    sum + tail.first().map_or(0, |byte| u32::from(*byte) << 8)
}

fn fold_checksum(mut sum: u32) -> u16 {
    while sum > u32::from(u16::MAX) {
        sum = (sum & u32::from(u16::MAX)) + (sum >> 16);
    }
    !(sum as u16)
}

pub(super) struct ArpSocket(PacketSocket);

impl ArpSocket {
    pub(super) fn new(index: i32) -> Result<Self, i32> {
        PacketSocket::new(index, ETH_P_ARP).map(Self)
    }

    pub(super) fn raw(&self) -> i32 {
        self.0.raw()
    }

    pub(super) fn probe(&self, mac: [u8; 6], address: Ipv4Addr, announce: bool) -> Result<(), i32> {
        let mut packet = [0; 28];
        packet[..8].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
        packet[8..14].copy_from_slice(&mac);
        if announce {
            packet[14..18].copy_from_slice(&address.octets());
        }
        packet[24..28].copy_from_slice(&address.octets());
        self.0.send(&packet)
    }

    pub(super) fn conflicts(
        &self,
        mac: [u8; 6],
        address: Ipv4Addr,
        probing: bool,
    ) -> Result<bool, i32> {
        let mut buffer = [0; 64];
        for _ in 0..16 {
            let Some(packet) = self.0.receive(&mut buffer)? else {
                break;
            };
            if packet.len() < 28
                || packet[..6] != [0, 1, 8, 0, 6, 4]
                || !matches!(packet[6..8], [0, 1 | 2])
                || packet[8..14] == mac
                || packet[8..14] == ETHERNET_BROADCAST
            {
                continue;
            }
            if packet[14..18] == address.octets()
                || probing && packet[14..18] == [0; 4] && packet[24..28] == address.octets()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(super) struct LldpSocket(PacketSocket);

impl LldpSocket {
    pub(super) fn new(index: i32) -> Result<Self, i32> {
        let mut packet = PacketSocket::new(index, ETH_P_LLDP)?;
        packet.address.address[..6].copy_from_slice(&[1, 0x80, 0xc2, 0, 0, 0]);
        // veth forwards link-local multicast to its peer. Join the LLDP
        // multicast addresses so the socket also works on filtered links.
        for address in [
            [1, 0x80, 0xc2, 0, 0, 0],
            [1, 0x80, 0xc2, 0, 0, 3],
            [1, 0x80, 0xc2, 0, 0, 0x0e],
        ] {
            let mut membership = [0; 16];
            membership[..4].copy_from_slice(&index.to_ne_bytes());
            membership[6..8].copy_from_slice(&6u16.to_ne_bytes());
            membership[8..14].copy_from_slice(&address);
            set_option(&packet.fd, SOL_PACKET, 1, &membership)?; // PACKET_ADD_MEMBERSHIP
        }
        Ok(Self(packet))
    }

    pub(super) fn raw(&self) -> i32 {
        self.0.raw()
    }

    pub(super) fn send(&self, bytes: &[u8]) -> Result<(), i32> {
        self.0.send(bytes)
    }

    pub(super) fn receive<'a>(&self, buffer: &'a mut [u8]) -> Result<Option<&'a [u8]>, i32> {
        self.0.receive(buffer)
    }
}

struct PacketSocket {
    fd: Descriptor,
    address: LinkAddress,
}

impl PacketSocket {
    fn new(index: i32, protocol: u16) -> Result<Self, i32> {
        let fd = datagram(AF_PACKET, 0)?;
        let address = LinkAddress::new(index, protocol);
        option(&fd, SOL_SOCKET, SO_BINDTOIFINDEX, index)?;
        option(&fd, SOL_PACKET, PACKET_IGNORE_OUTGOING, 1)?;
        bind(&fd, &address)?;
        Ok(Self { fd, address })
    }

    fn raw(&self) -> i32 {
        self.fd.raw()
    }

    fn filter_dhcp(&self) -> Result<(), i32> {
        let instructions = [
            FilterInstruction {
                code: 0x30,
                yes: 0,
                no: 0,
                operand: 9,
            }, // Load IPv4 protocol.
            FilterInstruction {
                code: 0x15,
                yes: 0,
                no: 4,
                operand: 17,
            },
            FilterInstruction {
                code: 0xb1,
                yes: 0,
                no: 0,
                operand: 0,
            }, // X = IPv4 header length.
            FilterInstruction {
                code: 0x40,
                yes: 0,
                no: 0,
                operand: 0,
            }, // Load both UDP ports.
            FilterInstruction {
                code: 0x15,
                yes: 0,
                no: 1,
                operand: (67 << 16) | 68,
            },
            FilterInstruction {
                code: 0x06,
                yes: 0,
                no: 0,
                operand: u32::MAX,
            },
            FilterInstruction {
                code: 0x06,
                yes: 0,
                no: 0,
                operand: 0,
            },
        ];
        let filter = SocketFilter {
            length: instructions.len() as u16,
            instructions: instructions.as_ptr(),
        };
        set_option(&self.fd, SOL_SOCKET, SO_ATTACH_FILTER, &filter)
    }

    fn send(&self, bytes: &[u8]) -> Result<(), i32> {
        send(&self.fd, &self.address, bytes)
    }

    fn receive<'a>(&self, buffer: &'a mut [u8]) -> Result<Option<&'a [u8]>, i32> {
        // SAFETY: recvfrom only writes into the live, exclusive buffer.
        match linux::result_or_errno(unsafe {
            syscall6(
                nr::RECVFROM,
                self.fd.raw() as usize,
                buffer.as_mut_ptr() as usize,
                buffer.len(),
                MSG_TRUNC as usize,
                0,
                0,
            )
        }) {
            Ok(count) => Ok(buffer.get(..count)),
            Err(EAGAIN | EINTR) => Ok(None),
            Err(errno) => Err(errno),
        }
    }
}

fn datagram(family: u16, protocol: usize) -> Result<Descriptor, i32> {
    Descriptor::adopt(unsafe {
        syscall3(
            nr::SOCKET,
            usize::from(family),
            SOCK_DGRAM | SOCK_FLAGS,
            protocol,
        )
    })
}

fn bind(socket: &Descriptor, address: &impl Sized) -> Result<(), i32> {
    // SAFETY: The typed address is initialized and remains alive during bind.
    linux::result_or_errno(unsafe {
        syscall3(
            nr::BIND,
            socket.raw() as usize,
            address as *const _ as usize,
            core::mem::size_of_val(address),
        )
    })
    .map(|_| ())
}

fn option(socket: &Descriptor, level: usize, name: usize, value: i32) -> Result<(), i32> {
    set_option(socket, level, name, &value)
}

fn set_option(
    socket: &Descriptor,
    level: usize,
    name: usize,
    value: &impl Sized,
) -> Result<(), i32> {
    // SAFETY: setsockopt borrows the initialized option and copies its value.
    linux::result_or_errno(unsafe {
        syscall5(
            nr::SETSOCKOPT,
            socket.raw() as usize,
            level,
            name,
            value as *const _ as usize,
            core::mem::size_of_val(value),
        )
    })
    .map(|_| ())
}

fn send(socket: &Descriptor, address: &impl Sized, bytes: &[u8]) -> Result<(), i32> {
    // SAFETY: sendto borrows the initialized payload and address.
    let count = linux::result_or_errno(unsafe {
        syscall6(
            nr::SENDTO,
            socket.raw() as usize,
            bytes.as_ptr() as usize,
            bytes.len(),
            0,
            address as *const _ as usize,
            core::mem::size_of_val(address),
        )
    })?;
    if count == bytes.len() {
        Ok(())
    } else {
        Err(EIO)
    }
}
