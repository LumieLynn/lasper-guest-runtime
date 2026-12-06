//! DHCPv4 client state and timers for a link with carrier.

use core::net::Ipv4Addr;

use crate::linux::uapi::errno::{EADDRNOTAVAIL, EAGAIN, EINTR, ENETUNREACH};

use super::configuration::Configuration;
use super::dhcp::{elapsed_secs, ClientId, Lease, Message, Reply, Request, BROADCAST, UNSPECIFIED};
use super::diagnostics::{Ipv4ll, Phase, Progress, Reporter};
use super::ipv4ll::LinkLocal;
use super::rtnetlink::{Link, RouteSocket};
use super::socket::{ArpSocket, DhcpSocket};
use super::{random, NetworkError, NetworkResult};

const MAX_REQUEST_ATTEMPTS: u8 = 5;
const TRANSIENT_FAILURE_ATTEMPTS: u8 = 3;
const MAX_NAK_DELAY_MS: u64 = 30 * 60_000;

#[allow(clippy::large_enum_variant)] // Keep the lease inline in the no_std runtime.
enum State {
    Selecting,
    Requesting { address: Ipv4Addr, server: Ipv4Addr },
    Leased { lease: Lease, phase: LeasePhase },
}

#[derive(Clone, Copy)]
enum LeasePhase {
    Bound,
    Renewing,
    Rebinding,
}

impl LeasePhase {
    // Lease parsing orders T1, T2, and expiry, even for invalid timer options.
    fn deadline(self, lease: &Lease) -> u64 {
        match self {
            Self::Bound => lease.renew_at,
            Self::Renewing => lease.rebind_at,
            Self::Rebinding => lease.expires_at,
        }
    }
}

pub(super) struct Client {
    socket: DhcpSocket,
    id: ClientId,
    link: Link,
    xid: u32,
    state: State,
    started: u64,
    next: u64,
    attempts: u8,
    nak_delay: u64,
    fallback: Option<LinkLocal>,
}

impl Client {
    pub(super) fn new(link: Link, id: ClientId, now: u64) -> Result<Self, NetworkError> {
        let socket = DhcpSocket::new(link.index)?;
        let xid = random().at("generate DHCPv4 transaction ID")?;
        Ok(Self {
            socket,
            id,
            link,
            xid,
            state: State::Selecting,
            started: now,
            next: now.saturating_add(u64::from(xid % 1_000)),
            attempts: 0,
            nak_delay: 0,
            fallback: None,
        })
    }

    pub(super) fn descriptors(&self) -> [i32; 2] {
        [
            self.socket.raw(),
            self.fallback.as_ref().map_or(-1, LinkLocal::raw),
        ]
    }

    pub(super) fn deadline(&self) -> u64 {
        let mut deadline = self.next;
        if let State::Leased { lease, phase } = &self.state {
            deadline = deadline.min(phase.deadline(lease));
        }
        if let Some(fallback) = &self.fallback {
            deadline = deadline.min(fallback.deadline());
        }
        deadline
    }

    pub(super) fn progress(&self) -> Progress {
        let phase = match &self.state {
            State::Selecting => Phase::Selecting,
            State::Requesting { .. } => Phase::Requesting,
            State::Leased { phase, .. } => match phase {
                LeasePhase::Bound => Phase::Bound,
                LeasePhase::Renewing => Phase::Renewing,
                LeasePhase::Rebinding => Phase::Rebinding,
            },
        };
        Progress::new(
            phase,
            self.fallback
                .as_ref()
                .map_or(Ipv4ll::Off, LinkLocal::progress),
        )
    }

    pub(super) fn receive(
        &mut self,
        rtnl: &mut RouteSocket,
        configuration: &mut Configuration,
        hostname: &[u8],
        now: u64,
        reporter: &mut Reporter<'_>,
    ) -> Result<bool, NetworkError> {
        let mut buffer = [0; super::dhcp::MAX_PACKET_BYTES];
        for _ in 0..16 {
            let Some(packet) = self
                .socket
                .receive(&mut buffer)
                .at("receive DHCPv4 reply")?
            else {
                break;
            };
            let Some(reply) = Reply::parse(packet, self.id, self.xid) else {
                continue;
            };
            match (&self.state, reply.message) {
                (State::Selecting, Message::Offer) => {
                    self.state = State::Requesting {
                        address: reply.address,
                        server: reply.server,
                    };
                    self.attempts = 0;
                    self.next = now;
                    self.send_if_due(hostname, now, reporter)?;
                    return Ok(false);
                }
                (State::Selecting, Message::Ack) if reply.rapid_commit => {}
                (State::Requesting { address, server }, Message::Ack)
                    if (reply.address, reply.server) == (*address, *server) => {}
                // networkd allows the server identifier to change on renewal.
                (
                    State::Leased {
                        phase: LeasePhase::Renewing | LeasePhase::Rebinding,
                        ..
                    },
                    Message::Ack,
                ) => {}
                (State::Requesting { server, .. }, Message::Nak)
                | (
                    State::Leased {
                        lease: Lease { server, .. },
                        phase: LeasePhase::Renewing | LeasePhase::Rebinding,
                    },
                    Message::Nak,
                ) if reply.server == *server => {
                    self.reject_lease(rtnl, configuration, reply.server, now, reporter)?;
                    return Ok(true);
                }
                _ => continue,
            }
            let Some(lease) = reply.lease(now) else {
                continue;
            };
            let changed = self
                .lease()
                .is_none_or(|previous| previous.address != lease.address);
            configuration
                .apply(rtnl, self.link.index, &lease, now, |message| {
                    reporter.event(message)
                })
                .at("apply DHCPv4 address and routes")?;
            if changed {
                // Announce the installed address to refresh peers' ARP caches.
                // DHCP configuration is active before this best-effort announcement.
                let _ = ArpSocket::new(self.link.index)
                    .and_then(|arp| arp.probe(self.id.mac, lease.address, true));
            }
            let action = if changed { "acquired" } else { "renewed" };
            reporter.event(format_args!(
                "host0 {action} {}/{} via {}",
                lease.address, lease.prefix, lease.server
            ));
            self.fallback = None;
            self.state = State::Leased {
                lease,
                phase: LeasePhase::Bound,
            };
            self.next = u64::MAX;
            self.nak_delay = 0;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn advance(
        &mut self,
        rtnl: &mut RouteSocket,
        configuration: &mut Configuration,
        hostname: &[u8],
        now: u64,
        arp_ready: bool,
        reporter: &mut Reporter<'_>,
    ) -> Result<bool, NetworkError> {
        let mut changed = false;
        if let State::Leased { lease, phase } = &mut self.state {
            if now >= lease.expires_at {
                reporter.event(format_args!("host0 DHCPv4 lease expired"));
                self.lose_lease(rtnl, configuration, now)?;
                changed = true;
            } else if now >= phase.deadline(lease) {
                // Like networkd, keep XID and secs tied to the original
                // acquisition through T1 and T2.
                *phase = if now >= lease.rebind_at {
                    LeasePhase::Rebinding
                } else {
                    LeasePhase::Renewing
                };
                self.next = now;
            }
        }
        self.send_if_due(hostname, now, reporter)?;
        if matches!(self.state, State::Selecting)
            && self.fallback.is_none()
            && self.attempts >= TRANSIENT_FAILURE_ATTEMPTS
        {
            self.fallback = Some(LinkLocal::new(self.link.index, self.id.mac, now)?);
        }
        if let Some(fallback) = &mut self.fallback {
            fallback.advance(now, arp_ready, self.link.index, rtnl, configuration)?;
        }
        Ok(changed)
    }

    pub(super) fn lease(&self) -> Option<&Lease> {
        match &self.state {
            State::Leased { lease, .. } => Some(lease),
            State::Selecting | State::Requesting { .. } => None,
        }
    }

    pub(super) fn release(&self) -> Result<(), NetworkError> {
        if let Some(lease) = self.lease() {
            let now = crate::linux::boottime_ms().at("read DHCPv4 release clock")?;
            let request = Request {
                message: Message::Release,
                xid: self.xid,
                secs: elapsed_secs(self.started, now),
                address: lease.address,
                requested: None,
                server: Some(lease.server),
                broadcast: false,
            };
            self.socket
                .send(&request, self.id, &[], lease.server)
                .at("send DHCPv4 release")?;
        }
        Ok(())
    }

    fn lose_lease(
        &mut self,
        rtnl: &mut RouteSocket,
        configuration: &mut Configuration,
        now: u64,
    ) -> Result<(), NetworkError> {
        configuration
            .remove_lease(rtnl, self.link.index)
            .at("remove DHCPv4 lease configuration")?;
        self.begin_discovery(now)
    }

    fn reject_lease(
        &mut self,
        rtnl: &mut RouteSocket,
        configuration: &mut Configuration,
        server: Ipv4Addr,
        now: u64,
        reporter: &mut Reporter<'_>,
    ) -> Result<(), NetworkError> {
        reporter.event(format_args!("host0 received a DHCPv4 NAK from {server}"));
        self.lose_lease(rtnl, configuration, now)?;
        self.nak_delay = (self.nak_delay * 2).clamp(1_000, MAX_NAK_DELAY_MS);
        self.next = now.saturating_add(self.nak_delay);
        Ok(())
    }

    fn begin_discovery(&mut self, now: u64) -> Result<(), NetworkError> {
        self.state = State::Selecting;
        self.xid = random().at("generate DHCPv4 transaction ID")?;
        self.started = now;
        self.next = now;
        self.attempts = 0;
        Ok(())
    }

    fn send_if_due(
        &mut self,
        hostname: &[u8],
        now: u64,
        reporter: &mut Reporter<'_>,
    ) -> Result<(), NetworkError> {
        if now < self.next {
            return Ok(());
        }
        if matches!(self.state, State::Requesting { .. }) && self.attempts >= MAX_REQUEST_ATTEMPTS {
            reporter.event(format_args!("host0 DHCPv4 request timed out"));
            self.begin_discovery(now)?;
        }
        let mut request = Request {
            message: Message::Request,
            xid: self.xid,
            secs: elapsed_secs(self.started, now),
            address: UNSPECIFIED,
            requested: None,
            server: None,
            // The packet socket receives unicast replies before address assignment.
            broadcast: false,
        };
        let mut destination = BROADCAST;
        let mut retry_until = None;
        match &self.state {
            State::Selecting => request.message = Message::Discover,
            State::Requesting { address, server } => {
                request.requested = Some(*address);
                request.server = Some(*server);
            }
            State::Leased { lease, phase } => {
                match phase {
                    LeasePhase::Bound => return Ok(()),
                    LeasePhase::Renewing => destination = lease.server,
                    LeasePhase::Rebinding => {}
                }
                request.address = lease.address;
                retry_until = Some(phase.deadline(lease));
            }
        }
        match self.socket.send(&request, self.id, hostname, destination) {
            Ok(()) | Err(EAGAIN | EINTR) => {}
            Err(errno @ (ENETUNREACH | EADDRNOTAVAIL)) => reporter.error(NetworkError {
                operation: "send DHCPv4 request",
                errno,
            }),
            Err(errno) => return Err(errno).at("send DHCPv4 request"),
        }
        self.attempts = self.attempts.saturating_add(1);
        self.next = if let Some(until) = retry_until {
            now.saturating_add((until.saturating_sub(now) / 2).max(60_000))
                .min(until)
        } else {
            let jitter = u64::from(random().at("randomize DHCPv4 retry")? % 2_001);
            now.saturating_add((4_000 << (self.attempts - 1).min(4)) - 1_000 + jitter)
        };
        Ok(())
    }
}
