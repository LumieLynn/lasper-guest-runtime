//! IPv4 link-local address probing, announcement and defense.

use core::net::Ipv4Addr;

use super::configuration::Configuration;
use super::diagnostics::Ipv4ll;
use super::rtnetlink::RouteSocket;
use super::socket::ArpSocket;
use super::{random, NetworkError, NetworkResult};
use crate::linux::uapi::errno::EEXIST;

const PROBES: u8 = 3;
const ANNOUNCE_INTERVAL_MS: u64 = 2_000;
const DEFEND_INTERVAL_MS: u64 = 10_000;

pub(super) struct LinkLocal {
    arp: ArpSocket,
    mac: [u8; 6],
    address: Ipv4Addr,
    state: State,
    conflicts: u8,
}

enum State {
    Probing { remaining: u8, at: u64 },
    Announcing { at: u64 },
    Configured { defended: Option<u64> },
}

impl LinkLocal {
    pub(super) fn new(index: i32, mac: [u8; 6], now: u64) -> Result<Self, NetworkError> {
        let arp = ArpSocket::new(index).at("open IPv4 link-local ARP socket")?;
        let (address, state) = candidate(now, 0)?;
        Ok(Self {
            arp,
            mac,
            address,
            state,
            conflicts: 0,
        })
    }

    pub(super) fn raw(&self) -> i32 {
        self.arp.raw()
    }

    pub(super) fn deadline(&self) -> u64 {
        match self.state {
            State::Probing { at, .. } | State::Announcing { at } => at,
            State::Configured { .. } => u64::MAX,
        }
    }

    pub(super) fn progress(&self) -> Ipv4ll {
        match self.state {
            State::Probing { .. } => Ipv4ll::Probing,
            State::Announcing { .. } | State::Configured { .. } => Ipv4ll::Bound(self.address),
        }
    }

    pub(super) fn advance(
        &mut self,
        now: u64,
        arp_ready: bool,
        index: i32,
        rtnl: &mut RouteSocket,
        config: &mut Configuration,
    ) -> Result<(), NetworkError> {
        // A competing probe can arrive between poll's timeout and address assignment.
        if (arp_ready || now >= self.deadline())
            && self
                .arp
                .conflicts(
                    self.mac,
                    self.address,
                    matches!(self.state, State::Probing { .. }),
                )
                .at("read IPv4 link-local ARP")?
        {
            match self.state {
                State::Configured { defended }
                    if defended.is_none_or(|at| now.saturating_sub(at) >= DEFEND_INTERVAL_MS) =>
                {
                    self.announce()?;
                    self.state = State::Configured {
                        defended: Some(now),
                    };
                }
                _ => {
                    config
                        .remove_link_local(rtnl, index)
                        .at("remove conflicting IPv4 link-local address")?;
                    self.try_another(now)?;
                }
            }
        }
        if now < self.deadline() {
            return Ok(());
        }
        match self.state {
            State::Probing { remaining: 0, .. } => {
                match config.add_link_local(rtnl, index, self.address) {
                    Ok(()) => {}
                    Err(EEXIST) => return self.try_another(now),
                    Err(errno) => return Err(errno).at("configure IPv4 link-local address"),
                }
                self.announce()?;
                self.state = State::Announcing {
                    at: now.saturating_add(ANNOUNCE_INTERVAL_MS),
                };
            }
            State::Probing { remaining, .. } => {
                self.arp
                    .probe(self.mac, self.address, false)
                    .at("probe IPv4 link-local address")?;
                let delay = if remaining == 1 {
                    ANNOUNCE_INTERVAL_MS
                } else {
                    1_000 + u64::from(random().at("randomize IPv4 link-local probe")? % 1_000)
                };
                self.state = State::Probing {
                    remaining: remaining - 1,
                    at: now.saturating_add(delay),
                };
            }
            State::Announcing { .. } => {
                self.announce()?;
                self.state = State::Configured { defended: None };
            }
            State::Configured { .. } => {}
        }
        Ok(())
    }

    fn try_another(&mut self, now: u64) -> Result<(), NetworkError> {
        self.conflicts = self.conflicts.saturating_add(1);
        (self.address, self.state) = candidate(now, self.conflicts)?;
        Ok(())
    }

    fn announce(&self) -> Result<(), NetworkError> {
        self.arp
            .probe(self.mac, self.address, true)
            .at("announce IPv4 link-local address")
    }
}

fn candidate(now: u64, conflicts: u8) -> Result<(Ipv4Addr, State), NetworkError> {
    let choice = random().at("select IPv4 link-local address")? % (254 * 256);
    let address = Ipv4Addr::new(169, 254, 1 + (choice / 256) as u8, choice as u8);
    let delay = if conflicts >= 10 {
        60_000
    } else {
        u64::from(random().at("randomize IPv4 link-local delay")? % 1_000)
    };
    Ok((
        address,
        State::Probing {
            remaining: PROBES,
            at: now.saturating_add(delay),
        },
    ))
}
