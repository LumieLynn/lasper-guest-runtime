//! The bounded DHCPv4 wire format and lease timers for one Ethernet client.

use core::{net::Ipv4Addr, ops::Range};

const BOOTP_BYTES: usize = 236;
const COOKIE: [u8; 4] = [99, 130, 83, 99];
pub(super) const MAX_PACKET_BYTES: usize = 2_048;
pub(super) const MAX_ROUTES: usize = MAX_PACKET_BYTES / 5;
pub(super) const MAX_NTP_SERVERS: usize = MAX_PACKET_BYTES / 4;

const MIN_MESSAGE_BYTES: usize = 300;
pub(super) const MESSAGE_BYTES: usize = 548;
pub(super) const UNSPECIFIED: Ipv4Addr = Ipv4Addr::UNSPECIFIED;
pub(super) const BROADCAST: Ipv4Addr = Ipv4Addr::BROADCAST;
const REQUESTED_OPTIONS: &[u8] = &[1, 3, 12, 28, 33, 42, 101, 121];
const IDENTIFIER_KEY: [u8; 16] = [
    0x80, 0x11, 0x8c, 0xc2, 0xfe, 0x4a, 0x03, 0xee, 0x3e, 0xd6, 0x0c, 0x6f, 0x36, 0x39, 0x14, 0x09,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Message {
    Discover = 1,
    Offer = 2,
    Request = 3,
    Ack = 5,
    Nak = 6,
    Release = 7,
}

#[derive(Clone, Copy)]
pub(super) struct ClientId {
    pub mac: [u8; 6],
    identifier: [u8; 19],
    length: usize,
}

impl ClientId {
    pub(super) fn new(
        mac: [u8; 6],
        persistent_name: Option<&[u8]>,
        machine_id: Option<[u8; 16]>,
    ) -> Self {
        // Match networkd's IAID and DUID-EN on veth. When machine-id is
        // unavailable, use DUID-LL so the MAC address provides a stable ID.
        let hash = identifier_hash(persistent_name.unwrap_or(&mac));
        let iaid = (hash as u32) ^ ((hash >> 32) as u32);
        let mut identifier = [0; 19];
        identifier[0] = 255;
        identifier[1..5].copy_from_slice(&iaid.to_be_bytes());
        let length = if let Some(machine_id) = machine_id {
            identifier[5..11].copy_from_slice(&[0, 2, 0, 0, 0xab, 0x11]);
            identifier[11..].copy_from_slice(&identifier_hash(&machine_id).to_le_bytes());
            19
        } else {
            identifier[5..9].copy_from_slice(&[0, 3, 0, 1]);
            identifier[9..15].copy_from_slice(&mac);
            15
        };
        Self {
            mac,
            identifier,
            length,
        }
    }

    fn identifier(&self) -> &[u8] {
        &self.identifier[..self.length]
    }
}

fn identifier_hash(data: &[u8]) -> u64 {
    let (k0, k1) = IDENTIFIER_KEY.split_at(8);
    let k0 = u64::from_le_bytes(k0.try_into().unwrap());
    let k1 = u64::from_le_bytes(k1.try_into().unwrap());
    let mut state = [
        0x736f_6d65_7073_6575 ^ k0,
        0x646f_7261_6e64_6f6d ^ k1,
        0x6c79_6765_6e65_7261 ^ k0,
        0x7465_6462_7974_6573 ^ k1,
    ];
    let (chunks, remainder) = data.as_chunks::<8>();
    for chunk in chunks {
        sip_block(&mut state, u64::from_le_bytes(*chunk));
    }
    let mut last = [0; 8];
    last[..remainder.len()].copy_from_slice(remainder);
    last[7] = data.len() as u8;
    sip_block(&mut state, u64::from_le_bytes(last));
    state[2] ^= 0xff;
    for _ in 0..4 {
        sip_round(&mut state);
    }
    state[0] ^ state[1] ^ state[2] ^ state[3]
}

fn sip_block(state: &mut [u64; 4], block: u64) {
    state[3] ^= block;
    sip_round(state);
    sip_round(state);
    state[0] ^= block;
}

fn sip_round([a, b, c, d]: &mut [u64; 4]) {
    *a = a.wrapping_add(*b);
    *b = b.rotate_left(13) ^ *a;
    *a = a.rotate_left(32);
    *c = c.wrapping_add(*d);
    *d = d.rotate_left(16) ^ *c;
    *a = a.wrapping_add(*d);
    *d = d.rotate_left(21) ^ *a;
    *c = c.wrapping_add(*b);
    *b = b.rotate_left(17) ^ *c;
    *c = c.rotate_left(32);
}

pub(super) struct Request {
    pub message: Message,
    pub xid: u32,
    pub secs: u16,
    pub address: Ipv4Addr,
    pub requested: Option<Ipv4Addr>,
    pub server: Option<Ipv4Addr>,
    pub broadcast: bool,
}

impl Request {
    pub(super) fn encode(
        &self,
        client: ClientId,
        hostname: &[u8],
        output: &mut [u8; MESSAGE_BYTES],
    ) -> usize {
        output.fill(0);
        output[..3].copy_from_slice(&[1, 1, 6]);
        output[4..8].copy_from_slice(&self.xid.to_be_bytes());
        output[8..10].copy_from_slice(&self.secs.to_be_bytes());
        output[10] = if self.broadcast { 0x80 } else { 0 };
        output[12..16].copy_from_slice(&self.address.octets());
        output[28..34].copy_from_slice(&client.mac);
        output[BOOTP_BYTES..BOOTP_BYTES + 4].copy_from_slice(&COOKIE);
        let mut options = &mut output[BOOTP_BYTES + 4..];
        put(&mut options, 53, &[self.message as u8]);
        put(&mut options, 61, client.identifier());
        if self.message != Message::Release {
            put(&mut options, 55, REQUESTED_OPTIONS);
            put(&mut options, 57, &1500u16.to_be_bytes());
            if !hostname.is_empty() {
                put(&mut options, 12, hostname);
            }
        }
        if self.message == Message::Discover {
            put(&mut options, 80, &[]);
        }
        if let Some(address) = self.requested {
            put(&mut options, 50, &address.octets());
        }
        if let Some(server) = self.server {
            put(&mut options, 54, &server.octets());
        }
        options[0] = 255;
        (MESSAGE_BYTES + 1 - options.len()).max(MIN_MESSAGE_BYTES)
    }
}

fn put(output: &mut &mut [u8], kind: u8, value: &[u8]) {
    let (option, rest) = core::mem::take(output).split_at_mut(value.len() + 2);
    option[0] = kind;
    option[1] = value.len() as u8;
    option[2..].copy_from_slice(value);
    *output = rest;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Route {
    pub destination: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
}

const EMPTY_ROUTE: Route = Route {
    destination: UNSPECIFIED,
    prefix: 0,
    gateway: UNSPECIFIED,
};

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Lease {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub broadcast: Ipv4Addr,
    pub server: Ipv4Addr,
    pub renew_at: u64,
    pub rebind_at: u64,
    pub expires_at: u64,
    pub hostname: Text<64>,
    pub timezone: Text<128>,
    pub ntp: [Ipv4Addr; MAX_NTP_SERVERS],
    routes: [Route; MAX_ROUTES],
    route_count: usize,
}

impl Lease {
    pub(super) fn routes(&self) -> &[Route] {
        &self.routes[..self.route_count]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Text<const N: usize> {
    bytes: [u8; N],
    length: usize,
}

impl<const N: usize> Text<N> {
    pub(super) fn new(bytes: &[u8], valid: impl Fn(u8) -> bool) -> Self {
        let mut text = Self {
            bytes: [0; N],
            length: 0,
        };
        if bytes.len() < N && bytes.iter().copied().all(valid) {
            text.bytes[..bytes.len()].copy_from_slice(bytes);
            text.length = bytes.len();
        }
        text
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Reply {
    pub message: Message,
    pub address: Ipv4Addr,
    pub server: Ipv4Addr,
    pub rapid_commit: bool,
    options: Options,
}

impl Reply {
    pub(super) fn parse(packet: &[u8], client: ClientId, xid: u32) -> Option<Self> {
        if packet.get(..3)? != [2, 1, 6]
            || packet.get(4..8)? != xid.to_be_bytes()
            || packet.get(28..34)? != client.mac
            || packet.get(BOOTP_BYTES..BOOTP_BYTES + 4)? != COOKIE
        {
            return None;
        }
        let options = Options::parse(packet)?;
        if options
            .get(OptionKind::Client)
            .is_some_and(|value| value != client.identifier())
        {
            return None;
        }
        let message = match options.get(OptionKind::Message)? {
            [2] => Message::Offer,
            [5] => Message::Ack,
            [6] => Message::Nak,
            _ => return None,
        };
        let address = ipv4(packet.get(16..20)?)?;
        let server = options
            .ipv4(OptionKind::Server)
            .filter(|address| is_unicast(*address))?;
        if message != Message::Nak && !is_unicast(address) {
            return None;
        }
        Some(Self {
            message,
            address,
            server,
            rapid_commit: options.rapid_commit,
            options,
        })
    }

    pub(super) fn lease(&self, now: u64) -> Option<Lease> {
        if self.message != Message::Ack {
            return None;
        }
        let options = &self.options;
        let mask = options
            .u32(OptionKind::Mask)
            .or_else(|| default_subnet_mask(self.address))?;
        let prefix = mask.leading_ones() as u8;
        if prefix == 0 || mask != u32::MAX << (32 - prefix) {
            return None;
        }
        let lifetime = options.u32(OptionKind::Lifetime)?;
        let infinite = lifetime == u32::MAX;
        let lifetime = u64::from(lifetime) * 1_000;
        if lifetime == 0 {
            return None;
        }
        let mut renew = options
            .u32(OptionKind::Renew)
            .map_or(lifetime / 2, |value| u64::from(value) * 1_000);
        let mut rebind = options
            .u32(OptionKind::Rebind)
            .map_or(lifetime * 7 / 8, |value| u64::from(value) * 1_000);
        if rebind == 0 || rebind >= lifetime {
            rebind = lifetime * 7 / 8;
        }
        if renew == 0 || renew >= rebind {
            renew = lifetime / 2;
        }
        if renew >= rebind {
            rebind = lifetime * 7 / 8;
        }
        let mut ntp = [UNSPECIFIED; MAX_NTP_SERVERS];
        for (address, bytes) in ntp.iter_mut().zip(
            options
                .get(OptionKind::Ntp)
                .filter(|bytes| bytes.len().is_multiple_of(4))
                .unwrap_or_default()
                .as_chunks::<4>()
                .0,
        ) {
            *address = ipv4(bytes)?;
        }
        let mut lease = Lease {
            address: self.address,
            prefix,
            broadcast: options
                .ipv4(OptionKind::Broadcast)
                .unwrap_or_else(|| Ipv4Addr::from_bits(self.address.to_bits() | !mask)),
            server: self.server,
            renew_at: if infinite {
                u64::MAX
            } else {
                now.saturating_add(renew)
            },
            rebind_at: if infinite {
                u64::MAX
            } else {
                now.saturating_add(rebind)
            },
            expires_at: if infinite {
                u64::MAX
            } else {
                now.saturating_add(lifetime)
            },
            hostname: Text::new(options.get(OptionKind::Hostname).unwrap_or_default(), |b| {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.')
            }),
            timezone: Text::new(options.get(OptionKind::Timezone).unwrap_or_default(), |b| {
                b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+')
            }),
            ntp,
            routes: [EMPTY_ROUTE; MAX_ROUTES],
            route_count: 0,
        };
        if let Some(classless) = options
            .get(OptionKind::Classless)
            .filter(|bytes| classless_routes_valid(bytes))
            .or_else(|| {
                options
                    .get(OptionKind::PrivateClassless)
                    .filter(|bytes| classless_routes_valid(bytes))
            })
        {
            let mut bytes = classless;
            while let Some((&prefix, rest)) = bytes.split_first() {
                if prefix > 32 {
                    return None;
                }
                let length = usize::from(prefix).div_ceil(8);
                let mut destination = [0; 4];
                destination[..length].copy_from_slice(rest.get(..length)?);
                let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
                lease.push_route(Route {
                    destination: Ipv4Addr::from_bits(u32::from_be_bytes(destination) & mask),
                    prefix,
                    gateway: ipv4(rest.get(length..length + 4)?)?,
                })?;
                bytes = &rest[length + 4..];
            }
        } else {
            let static_routes = options
                .get(OptionKind::StaticRoutes)
                .filter(|bytes| bytes.len().is_multiple_of(8))
                .unwrap_or_default();
            for route in static_routes.as_chunks::<8>().0 {
                let destination = ipv4(&route[..4])?;
                let prefix = match destination.octets()[0] {
                    1..=126 => 8,
                    128..=191 => 16,
                    192..=223 => 24,
                    _ => continue,
                };
                lease.push_route(Route {
                    destination: Ipv4Addr::from_bits(
                        destination.to_bits() & (u32::MAX << (32 - prefix)),
                    ),
                    prefix,
                    gateway: ipv4(&route[4..])?,
                })?;
            }
            if let Some(router) = options.router_address() {
                lease.push_route(Route {
                    gateway: router,
                    ..EMPTY_ROUTE
                })?;
            }
        }
        Some(lease)
    }
}

impl Lease {
    fn push_route(&mut self, route: Route) -> Option<()> {
        if route.gateway != UNSPECIFIED && !is_unicast(route.gateway) {
            return None;
        }
        if !self.routes().contains(&route) {
            *self.routes.get_mut(self.route_count)? = route;
            self.route_count += 1;
        }
        Some(())
    }
}

fn ipv4(bytes: &[u8]) -> Option<Ipv4Addr> {
    Some(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).ok()?))
}

fn classless_routes_valid(mut bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    while let Some((&prefix, rest)) = bytes.split_first() {
        if prefix > 32 {
            return false;
        }
        let length = usize::from(prefix).div_ceil(8);
        let Some(route_length) = length.checked_add(4) else {
            return false;
        };
        let Some((_, rest)) = rest.split_at_checked(route_length) else {
            return false;
        };
        bytes = rest;
    }
    true
}

fn is_unicast(address: Ipv4Addr) -> bool {
    matches!(address.octets()[0], 1..=126 | 128..=223)
}

fn default_subnet_mask(address: Ipv4Addr) -> Option<u32> {
    let prefix = match address.octets()[0] {
        0..=127 => 8,
        128..=191 => 16,
        192..=223 => 24,
        _ => return None,
    };
    Some(u32::MAX << (32 - prefix))
}

pub(super) fn elapsed_secs(started: u64, now: u64) -> u16 {
    (now.saturating_sub(started) / 1_000)
        .max(1)
        .min(u64::from(u16::MAX)) as u16
}

#[derive(Clone, Copy)]
enum OptionKind {
    Mask,
    Router,
    Hostname,
    Broadcast,
    StaticRoutes,
    Ntp,
    Lifetime,
    Message,
    Server,
    Renew,
    Rebind,
    Client,
    Timezone,
    Classless,
    PrivateClassless,
}

impl OptionKind {
    const COUNT: usize = Self::PrivateClassless as usize + 1;

    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Mask,
            3 => Self::Router,
            12 => Self::Hostname,
            28 => Self::Broadcast,
            33 => Self::StaticRoutes,
            42 => Self::Ntp,
            51 => Self::Lifetime,
            53 => Self::Message,
            54 => Self::Server,
            58 => Self::Renew,
            59 => Self::Rebind,
            61 => Self::Client,
            101 => Self::Timezone,
            121 => Self::Classless,
            249 => Self::PrivateClassless,
            _ => return None,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Options {
    bytes: [u8; MAX_PACKET_BYTES],
    ranges: [Option<Range<usize>>; OptionKind::COUNT],
    rapid_commit: bool,
}

impl Options {
    fn parse(packet: &[u8]) -> Option<Self> {
        if packet.len() > MAX_PACKET_BYTES {
            return None;
        }
        // All option areas lie in the same packet. Measure each option first so
        // even interleaved fragments can be copied once into contiguous ranges.
        let mut lengths = [None; OptionKind::COUNT];
        let mut rapid_commit = false;
        visit_options(packet, |code, value| {
            if let Some(kind) = OptionKind::from_code(code) {
                *lengths[kind as usize].get_or_insert(0) += value.len();
            }
            rapid_commit |= code == 80 && value.is_empty();
        })?;
        let mut offset = 0;
        let ranges = lengths.map(|length| {
            length.map(|length| {
                let start = offset;
                offset += length;
                start..offset
            })
        });
        let mut cursors = ranges
            .each_ref()
            .map(|range| range.as_ref().map_or(0, |range| range.start));
        let mut bytes = [0; MAX_PACKET_BYTES];
        visit_options(packet, |code, value| {
            if let Some(kind) = OptionKind::from_code(code) {
                let cursor = &mut cursors[kind as usize];
                let end = *cursor + value.len();
                bytes[*cursor..end].copy_from_slice(value);
                *cursor = end;
            }
        })?;
        Some(Self {
            bytes,
            ranges,
            rapid_commit,
        })
    }

    fn get(&self, kind: OptionKind) -> Option<&[u8]> {
        let range = self.ranges[kind as usize].as_ref()?;
        Some(&self.bytes[range.clone()])
    }

    fn u32(&self, kind: OptionKind) -> Option<u32> {
        Some(u32::from_be_bytes(self.get(kind)?.try_into().ok()?))
    }

    fn ipv4(&self, kind: OptionKind) -> Option<Ipv4Addr> {
        ipv4(self.get(kind)?)
    }

    fn router_address(&self) -> Option<Ipv4Addr> {
        let bytes = self
            .get(OptionKind::Router)
            .filter(|bytes| !bytes.is_empty() && bytes.len().is_multiple_of(4))?;
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(Ipv4Addr::from)
            .find(|address| is_unicast(*address))
    }
}

fn visit_options(packet: &[u8], mut visit: impl FnMut(u8, &[u8])) -> Option<()> {
    let mut overload = 0;
    let mut overload_len = 0;
    visit_area(packet.get(BOOTP_BYTES + 4..)?, |code, value| {
        if code == 52 {
            overload_len += value.len();
            if let [mode] = value {
                overload = *mode;
            }
        } else {
            visit(code, value);
        }
    })?;
    // Only the primary area declares overload. RFC 3396 concatenates fragments
    // in options, file, then sname order, regardless of their packet offsets.
    if overload_len == 1 && (1..=3).contains(&overload) {
        if overload & 1 != 0 {
            visit_area(&packet[108..236], &mut visit)?;
        }
        if overload & 2 != 0 {
            visit_area(&packet[44..108], visit)?;
        }
    }
    Some(())
}

fn visit_area(mut data: &[u8], mut visit: impl FnMut(u8, &[u8])) -> Option<()> {
    while let Some((&code, rest)) = data.split_first() {
        match code {
            0 => data = rest,
            255 => return Some(()),
            _ => {
                let (&len, rest) = rest.split_first()?;
                let (value, rest) = rest.split_at_checked(usize::from(len))?;
                visit(code, value);
                data = rest;
            }
        }
    }
    None
}

#[cfg(test)]
#[path = "../../tests/network/dhcp.rs"]
mod tests;
