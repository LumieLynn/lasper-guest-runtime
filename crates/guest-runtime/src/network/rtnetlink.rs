//! Reads link state and manages IPv4 addresses and routes through rtnetlink.

use core::net::Ipv4Addr;

use crate::linux::uapi::{
    errno::{EAGAIN, EINTR, EINVAL, EIO, ENOBUFS, ENODEV, ENOENT, ETIMEDOUT},
    nr,
    socket::MSG_TRUNC,
};
use crate::linux::{self, Descriptor, PollFd};
use crate::syscall::{syscall3, syscall6};

use super::dhcp::Route;

const AF_INET: u8 = 2;
const AF_NETLINK: usize = 16;
const NETLINK_ROUTE: usize = 0;
const SOCK_RAW: usize = 3;
const SOCK_FLAGS: usize = 0x80000 | 0x800; // SOCK_CLOEXEC | SOCK_NONBLOCK
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const NLMSG_ERROR: u16 = 2;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_LINK: u16 = 5;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_CARRIER: u16 = 33;
const IFLA_LINK_NETNSID: u16 = 37;
const IFF_UP: u32 = 1;
const IFF_LOWER_UP: u32 = 0x10000;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_BROADCAST: u16 = 4;
const IFA_CACHEINFO: u16 = 6;
const IFA_RT_PRIORITY: u16 = 9;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_PREFSRC: u16 = 7;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_DHCP: u8 = 16;
const RT_SCOPE_LINK: u8 = 253;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RTN_UNICAST: u8 = 1;
const ROUTE_METRIC: u32 = 1024;
const IPV4LL_ROUTE_METRIC: u32 = 2048;
const RTMGRP_LINK: u32 = 1;

#[repr(C)]
struct NetlinkAddress {
    family: u16,
    padding: u16,
    port: u32,
    groups: u32,
}

pub(super) struct RouteSocket {
    socket: Descriptor,
    sequence: u32,
}

pub(super) struct LinkEvents(Descriptor);

impl LinkEvents {
    pub(super) fn new() -> Result<Self, i32> {
        let socket = open()?;
        let address = NetlinkAddress {
            family: AF_NETLINK as u16,
            padding: 0,
            port: 0,
            groups: RTMGRP_LINK,
        };
        // SAFETY: bind borrows a live sockaddr_nl.
        linux::result_or_errno(unsafe {
            syscall3(
                nr::BIND,
                socket.raw() as usize,
                &address as *const _ as usize,
                core::mem::size_of_val(&address),
            )
        })?;
        Ok(Self(socket))
    }

    pub(super) fn raw(&self) -> i32 {
        self.0.raw()
    }

    pub(super) fn drain(&self) -> Result<(), i32> {
        // Drain notifications, then query current kernel state. This also
        // recovers the latest state after multicast queue overflow.
        for _ in 0..32 {
            match self.0.read(&mut [0; 128]) {
                Ok(_) | Err(ENOBUFS) => {}
                Err(EAGAIN) => break,
                Err(errno) => return Err(errno),
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Address {
    pub local: Ipv4Addr,
    pub prefix: u8,
    pub broadcast: Ipv4Addr,
    pub link_local: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Link {
    pub index: i32,
    pub mac: [u8; 6],
    pub peer: i32,
    /// The kernel reports the peer's NSID when one is assigned in this namespace.
    pub peer_namespace: Option<i32>,
    pub up: bool,
    pub carrier: bool,
    pub bridged: bool,
}

impl Link {
    fn parse(message: &[u8]) -> Option<Self> {
        let index = read_i32(message.get(4..)?)?;
        if index <= 0 {
            return None;
        }
        let flags = read_u32(message.get(8..)?)?;
        let mut peer = None;
        let mut peer_namespace = None;
        let mut master = None;
        let mut mac = None;
        let mut veth = false;
        let mut carrier = flags & IFF_LOWER_UP != 0;
        for (kind, bytes) in attributes(message.get(16..)?) {
            match kind {
                IFLA_ADDRESS => mac = bytes.try_into().ok(),
                IFLA_LINK => peer = read_i32(bytes),
                IFLA_MASTER => master = read_i32(bytes),
                IFLA_CARRIER => carrier = bytes.first() == Some(&1),
                IFLA_LINK_NETNSID => peer_namespace = Some(read_i32(bytes)?),
                IFLA_LINKINFO => {
                    veth = attributes(bytes)
                        .any(|(kind, bytes)| kind == IFLA_INFO_KIND && bytes == b"veth\0");
                }
                _ => {}
            }
        }
        if !veth {
            return None;
        }
        Some(Self {
            index,
            mac: mac?,
            peer: peer?,
            peer_namespace,
            up: flags & IFF_UP != 0,
            carrier,
            bridged: master.is_some_and(|value| value != 0),
        })
    }

    pub(super) fn same_device(self, other: Self) -> bool {
        // The peer NSID may be absent or reassigned while the local device keeps
        // the same ifindex, MAC address, and peer ifindex used to track its state.
        (self.index, self.mac, self.peer) == (other.index, other.mac, other.peer)
    }
}

pub(super) enum HostLink {
    Missing,
    Unmanaged,
    Present(Link),
}

impl RouteSocket {
    pub(super) fn new() -> Result<Self, i32> {
        Ok(Self {
            socket: open()?,
            sequence: 0,
        })
    }

    pub(super) fn host0(&mut self) -> Result<HostLink, i32> {
        let mut request = Request::new(RTM_GETLINK, NLM_F_REQUEST, &[0; 16]);
        request.attr(IFLA_IFNAME, b"host0\0");
        self.get_link(request)
    }

    pub(super) fn link(&mut self, index: i32) -> Result<HostLink, i32> {
        let mut info = [0; 16];
        info[4..8].copy_from_slice(&index.to_ne_bytes());
        self.get_link(Request::new(RTM_GETLINK, NLM_F_REQUEST, &info))
    }

    fn get_link(&mut self, mut request: Request) -> Result<HostLink, i32> {
        let mut response = [0; 8192];
        match self.exchange(&mut request, &mut response) {
            Ok(Some(message)) => {
                Ok(Link::parse(message).map_or(HostLink::Unmanaged, HostLink::Present))
            }
            Ok(None) => Err(EIO),
            Err(ENOENT | ENODEV) => Ok(HostLink::Missing),
            Err(errno) => Err(errno),
        }
    }

    pub(super) fn up(&mut self, link: Link) -> Result<(), i32> {
        let mut info = [0; 16];
        info[4..8].copy_from_slice(&link.index.to_ne_bytes());
        info[8..12].copy_from_slice(&IFF_UP.to_ne_bytes());
        info[12..16].copy_from_slice(&IFF_UP.to_ne_bytes());
        self.change(Request::new(RTM_NEWLINK, NLM_F_REQUEST | NLM_F_ACK, &info))
    }

    pub(super) fn address(
        &mut self,
        index: i32,
        address: Address,
        lifetime: Option<u32>,
        replace: bool,
    ) -> Result<(), i32> {
        let scope = if address.link_local {
            RT_SCOPE_LINK
        } else {
            RT_SCOPE_UNIVERSE
        };
        let mut info = [AF_INET, address.prefix, 0, scope, 0, 0, 0, 0];
        info[4..].copy_from_slice(&index.to_ne_bytes());
        let (message, flags) = change_kind(RTM_NEWADDR, RTM_DELADDR, lifetime.is_some(), replace);
        let mut request = Request::new(message, flags, &info);
        request.attr(IFA_LOCAL, &address.local.octets());
        request.attr(IFA_ADDRESS, &address.local.octets());
        if let Some(lifetime) = lifetime {
            if address.prefix < 31 {
                request.attr(IFA_BROADCAST, &address.broadcast.octets());
            }
            let metric = if address.link_local {
                IPV4LL_ROUTE_METRIC
            } else {
                ROUTE_METRIC
            };
            request.attr(IFA_RT_PRIORITY, &metric.to_ne_bytes());
            let mut cache = [0; 16];
            cache[..4].copy_from_slice(&lifetime.to_ne_bytes());
            cache[4..8].copy_from_slice(&lifetime.to_ne_bytes());
            request.attr(IFA_CACHEINFO, &cache);
        }
        self.change(request)
    }

    pub(super) fn route(
        &mut self,
        index: i32,
        route: Route,
        source: Ipv4Addr,
        add: bool,
    ) -> Result<(), i32> {
        let gateway = !route.gateway.is_unspecified();
        let scope = if gateway {
            RT_SCOPE_UNIVERSE
        } else {
            RT_SCOPE_LINK
        };
        let info = [
            AF_INET,
            route.prefix,
            0,
            0,
            RT_TABLE_MAIN,
            RTPROT_DHCP,
            scope,
            RTN_UNICAST,
            0,
            0,
            0,
            0,
        ];
        let (message, flags) = change_kind(RTM_NEWROUTE, RTM_DELROUTE, add, false);
        let mut request = Request::new(message, flags, &info);
        if route.prefix != 0 {
            request.attr(RTA_DST, &route.destination.octets());
        }
        request.attr(RTA_OIF, &index.to_ne_bytes());
        request.attr(RTA_PRIORITY, &ROUTE_METRIC.to_ne_bytes());
        request.attr(RTA_PREFSRC, &source.octets());
        if gateway {
            request.attr(RTA_GATEWAY, &route.gateway.octets());
        }
        self.change(request)
    }

    fn change(&mut self, mut request: Request) -> Result<(), i32> {
        let mut response = [0; 512];
        match self.exchange(&mut request, &mut response)? {
            None => Ok(()),
            Some(_) => Err(EIO),
        }
    }

    fn exchange<'a>(
        &mut self,
        request: &mut Request,
        response: &'a mut [u8],
    ) -> Result<Option<&'a [u8]>, i32> {
        self.sequence = self.sequence.wrapping_add(1);
        request.bytes[8..12].copy_from_slice(&self.sequence.to_ne_bytes());
        let address = NetlinkAddress {
            family: AF_NETLINK as u16,
            padding: 0,
            port: 0,
            groups: 0,
        };
        // SAFETY: sendto borrows the initialized request and kernel address.
        let count = linux::result_or_errno(unsafe {
            syscall6(
                nr::SENDTO,
                self.socket.raw() as usize,
                request.bytes.as_ptr() as usize,
                request.length,
                0,
                &address as *const _ as usize,
                core::mem::size_of_val(&address),
            )
        })?;
        if count != request.length {
            return Err(EIO);
        }
        let deadline = linux::monotonic_ms()?.saturating_add(1_000);
        loop {
            let remaining = deadline.saturating_sub(linux::monotonic_ms()?);
            if remaining == 0 {
                return Err(ETIMEDOUT);
            }
            match linux::poll(&mut [PollFd::new(self.socket.raw())], Some(remaining)) {
                Ok(()) => {}
                Err(EINTR) => continue,
                Err(errno) => return Err(errno),
            }
            // Verify the datagram sender through sockaddr_nl. A userspace
            // process can supply nlmsg_pid as message data.
            let mut sender = NetlinkAddress {
                family: 0,
                padding: 0,
                port: u32::MAX,
                groups: 0,
            };
            let mut length = core::mem::size_of_val(&sender) as u32;
            // SAFETY: The kernel writes to the live datagram, sockaddr and length.
            let count = match linux::result_or_errno(unsafe {
                syscall6(
                    nr::RECVFROM,
                    self.socket.raw() as usize,
                    response.as_mut_ptr() as usize,
                    response.len(),
                    MSG_TRUNC as usize,
                    &mut sender as *mut _ as usize,
                    &mut length as *mut _ as usize,
                )
            }) {
                Ok(count) => count,
                Err(EAGAIN | EINTR) => continue,
                Err(errno) => return Err(errno),
            };
            if sender.port != 0 || sender.family != AF_NETLINK as u16 {
                continue;
            }
            let Some(header) = response.get(..count).filter(|bytes| bytes.len() >= 16) else {
                return Err(EIO);
            };
            let size = read_u32(header).ok_or(EIO)? as usize;
            if read_u32(&header[8..]) != Some(self.sequence) {
                continue;
            }
            let payload = response
                .get(16..size)
                .filter(|_| size <= count)
                .ok_or(EIO)?;
            match u16::from_ne_bytes([header[4], header[5]]) {
                NLMSG_ERROR => {
                    let status = read_i32(payload).ok_or(EIO)?;
                    return match status {
                        0 => Ok(None),
                        i32::MIN..=-1 => status.checked_neg().map_or(Err(EIO), Err),
                        _ => Err(EINVAL),
                    };
                }
                RTM_NEWLINK if request.kind() == RTM_GETLINK => return Ok(Some(payload)),
                _ => return Err(EIO),
            }
        }
    }
}

fn open() -> Result<Descriptor, i32> {
    Descriptor::adopt(unsafe {
        syscall3(nr::SOCKET, AF_NETLINK, SOCK_RAW | SOCK_FLAGS, NETLINK_ROUTE)
    })
}

fn change_kind(new: u16, delete: u16, add: bool, replace: bool) -> (u16, u16) {
    let flags = NLM_F_REQUEST | NLM_F_ACK;
    if add {
        (
            new,
            flags | NLM_F_CREATE | if replace { NLM_F_REPLACE } else { NLM_F_EXCL },
        )
    } else {
        (delete, flags)
    }
}

struct Request {
    bytes: [u8; 256],
    length: usize,
}

impl Request {
    fn new(kind: u16, flags: u16, payload: &[u8]) -> Self {
        let mut bytes = [0; 256];
        let length = 16 + payload.len();
        bytes[..4].copy_from_slice(&(length as u32).to_ne_bytes());
        bytes[4..6].copy_from_slice(&kind.to_ne_bytes());
        bytes[6..8].copy_from_slice(&flags.to_ne_bytes());
        bytes[16..length].copy_from_slice(payload);
        Self { bytes, length }
    }

    fn kind(&self) -> u16 {
        u16::from_ne_bytes([self.bytes[4], self.bytes[5]])
    }

    fn attr(&mut self, kind: u16, value: &[u8]) {
        let start = self.length;
        let length = value.len() + 4;
        self.length += length.next_multiple_of(4);
        self.bytes[start..start + 2].copy_from_slice(&(length as u16).to_ne_bytes());
        self.bytes[start + 2..start + 4].copy_from_slice(&kind.to_ne_bytes());
        self.bytes[start + 4..start + length].copy_from_slice(value);
        self.bytes[..4].copy_from_slice(&(self.length as u32).to_ne_bytes());
    }
}

fn attributes(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    core::iter::from_fn(move || {
        let header = bytes.get(..4)?;
        let length = usize::from(u16::from_ne_bytes([header[0], header[1]]));
        let kind = u16::from_ne_bytes([header[2], header[3]]) & 0x3fff;
        let value = bytes.get(4..length)?;
        bytes = bytes.get(length.next_multiple_of(4)..).unwrap_or_default();
        Some((kind, value))
    })
}

fn read_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?))
}

fn read_i32(bytes: &[u8]) -> Option<i32> {
    Some(i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?))
}

#[cfg(test)]
#[path = "../../tests/network/rtnetlink.rs"]
mod tests;
