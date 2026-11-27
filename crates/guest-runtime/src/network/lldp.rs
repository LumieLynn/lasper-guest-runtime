//! LLDP announcements and neighbor lifetime on the managed veth.

use core::fmt::Write;

use crate::diagnostic::Diagnostic;
use crate::linux::uapi::errno::{EAGAIN, ENETDOWN, ENODEV};

use super::rtnetlink::Link;
use super::socket::LldpSocket;
use super::{NetworkError, NetworkResult};

const ANNOUNCE_MS: u64 = 30_000;
const TTL: u16 = 120;
const MAX_NEIGHBORS: usize = 16;

pub(super) struct Lldp {
    socket: LldpSocket,
    mac: [u8; 6],
    next: u64,
    fast: u8,
    neighbors: [Option<Neighbor>; MAX_NEIGHBORS],
}

#[derive(Clone, Copy)]
struct Neighbor {
    key: u64,
    expires_at: u64,
}

impl Lldp {
    pub(super) fn new(link: Link, now: u64) -> Result<Self, NetworkError> {
        let socket = LldpSocket::new(link.index).at("open host0 LLDP socket")?;
        Ok(Self {
            socket,
            mac: link.mac,
            next: now,
            fast: 4,
            neighbors: [None; MAX_NEIGHBORS],
        })
    }

    pub(super) fn raw(&self) -> i32 {
        self.socket.raw()
    }

    pub(super) fn deadline(&self) -> u64 {
        self.neighbors
            .iter()
            .flatten()
            .fold(self.next, |deadline, neighbor| {
                deadline.min(neighbor.expires_at)
            })
    }

    pub(super) fn advance(
        &mut self,
        now: u64,
        hostname: &[u8],
        readable: bool,
    ) -> Result<(), NetworkError> {
        for slot in &mut self.neighbors {
            if slot.is_some_and(|neighbor| neighbor.expires_at <= now) {
                *slot = None;
                let _ = writeln!(
                    Diagnostic,
                    "lasper guest network: host0 LLDP neighbor expired"
                );
            }
        }
        if readable {
            self.receive(now)?;
        }
        if now >= self.next {
            self.announce(TTL, hostname)?;
            let delay = if self.fast > 0 {
                self.fast -= 1;
                1_000
            } else {
                ANNOUNCE_MS
            };
            self.next = now.saturating_add(delay);
        }
        Ok(())
    }

    fn receive(&mut self, now: u64) -> Result<(), NetworkError> {
        let mut buffer = [0; 1536];
        for _ in 0..16 {
            let Some(packet) = self
                .socket
                .receive(&mut buffer)
                .at("read host0 LLDP announcement")?
            else {
                break;
            };
            let Some((key, ttl)) = neighbor(packet) else {
                continue;
            };
            if let Some(slot) = self
                .neighbors
                .iter_mut()
                .find(|slot| slot.is_some_and(|entry| entry.key == key))
            {
                *slot = (ttl != 0).then_some(Neighbor {
                    key,
                    expires_at: now.saturating_add(u64::from(ttl) * 1_000),
                });
            } else if ttl != 0 {
                if let Some(slot) = self.neighbors.iter_mut().find(|slot| slot.is_none()) {
                    *slot = Some(Neighbor {
                        key,
                        expires_at: now.saturating_add(u64::from(ttl) * 1_000),
                    });
                    let _ = writeln!(
                        Diagnostic,
                        "lasper guest network: host0 discovered an LLDP neighbor"
                    );
                }
            }
        }
        Ok(())
    }

    pub(super) fn announce(&self, ttl: u16, hostname: &[u8]) -> Result<(), NetworkError> {
        let mut packet = [0; 128];
        let mut chassis = [4; 7];
        chassis[1..].copy_from_slice(&self.mac);
        let mut output: &mut [u8] = &mut packet;
        push(&mut output, 1, &chassis);
        push(&mut output, 2, b"\x05host0");
        push(&mut output, 3, &ttl.to_be_bytes());
        if ttl != 0 {
            if !hostname.is_empty() {
                push(&mut output, 5, hostname);
            }
            push(&mut output, 7, &[0, 0x94, 0, 0x80]); // Station, bridge and router; station enabled.
        }
        push(&mut output, 0, &[]);
        let length = 128 - output.len();
        match self.socket.send(&packet[..length]) {
            Ok(()) | Err(EAGAIN | ENETDOWN | ENODEV) => Ok(()),
            Err(errno) => Err(errno).at("send host0 LLDP announcement"),
        }
    }
}

fn push(output: &mut &mut [u8], kind: u16, data: &[u8]) {
    let header = (kind << 9) | data.len() as u16;
    let (field, tail) = core::mem::take(output).split_at_mut(data.len() + 2);
    field[..2].copy_from_slice(&header.to_be_bytes());
    field[2..].copy_from_slice(data);
    *output = tail;
}

fn neighbor(mut packet: &[u8]) -> Option<(u64, u16)> {
    let mut key = 0xcbf2_9ce4_8422_2325u64;
    let mut ttl = 0;
    for required in [1, 2, 3] {
        let (kind, value, tail) = field(packet)?;
        if kind != required {
            return None;
        }
        if kind == 3 {
            ttl = u16::from_be_bytes(value.try_into().ok()?);
        } else {
            if value.len() < 2 {
                return None;
            }
            for byte in [kind as u8].iter().chain(value) {
                key = (key ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }
        packet = tail;
    }
    while let Some((kind, value, tail)) = field(packet) {
        if kind == 0 {
            return value.is_empty().then_some((key, ttl));
        }
        packet = tail;
    }
    None
}

fn field(packet: &[u8]) -> Option<(u16, &[u8], &[u8])> {
    let header = u16::from_be_bytes(packet.get(..2)?.try_into().ok()?);
    let (data, tail) = packet[2..].split_at_checked(usize::from(header & 0x1ff))?;
    Some((header >> 9, data, tail))
}
