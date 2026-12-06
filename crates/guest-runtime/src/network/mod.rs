//! Manages DHCPv4 configuration for nspawn's unbridged guest-side `host0`.
//!
//! The network child owns the DHCP sockets, lease state, and cleanup ledger for
//! addresses and routes installed on the link.

mod client;
mod configuration;
mod dhcp;
pub(crate) mod diagnostics;
mod files;
mod ipv4ll;
mod lease_info;
mod lldp;
mod namespace;
mod rtnetlink;
mod socket;

pub(crate) use namespace::BootNetwork;

use crate::failure::FailureClass;
use crate::linux::signals::{BlockedSignals, Signals, SupervisorSignal};
use crate::linux::uapi::{
    errno::{EACCES, EINTR, EIO, ENODEV},
    nr,
    random::GRND_NONBLOCK,
};
use crate::linux::{self, Descriptor, PollFd};
use crate::syscall::syscall3;

use client::Client;
use configuration::Configuration;
use dhcp::ClientId;
use diagnostics::{Ipv4ll, Phase, Progress, Reporter};
use lease_info::LeaseInfo;
use lldp::Lldp;
use namespace::Namespace;
use rtnetlink::{HostLink, Link, LinkEvents, RouteSocket};

const LINK_CHECK_MS: u64 = 2_000;
const SKIPPED_EXIT: i32 = FailureClass::Unavailable.exit_code();

pub(crate) unsafe fn spawn(
    options: BootNetwork,
    directory: &Descriptor,
    lock: &Descriptor,
) -> Result<i32, i32> {
    let parent = linux::pidfd(linux::pid())?;
    // SAFETY: the broker exclusively manages its children. The child exits via
    // linux::exit, so it skips drops for descriptors closed by close_unrelated.
    let pid = unsafe { linux::fork() }?;
    if pid == 0 {
        run_child(options, &parent, directory, lock);
    }
    Ok(pid)
}

// Keep the network state on the child's stack frames even with LTO.
#[inline(never)]
fn run_child(
    options: BootNetwork,
    parent: &Descriptor,
    directory: &Descriptor,
    lock: &Descriptor,
) -> ! {
    let mut reporter = Reporter::new(directory);
    // Hold the lock until network cleanup completes, even if the broker exits.
    let result = linux::close_unrelated(&[parent.raw(), directory.raw(), lock.raw()])
        .at("prune network child descriptors")
        .and_then(|()| run(options, parent, directory, &mut reporter));
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            reporter.error(error);
            reporter.finish(Phase::Failed);
            FailureClass::system(error.errno).exit_code()
        }
    };
    linux::exit(code);
}

fn run(
    options: BootNetwork,
    parent: &Descriptor,
    directory: &Descriptor,
    reporter: &mut Reporter<'_>,
) -> Result<i32, NetworkError> {
    reporter.save(linux::boottime_ms().unwrap_or(0));
    reporter.event(format_args!(
        "start host0 IPv4 client (pid {})",
        linux::pid()
    ));
    let namespace = match Namespace::check(options.host_netns) {
        Ok(namespace) => namespace,
        Err(EACCES) => {
            reporter.error(NetworkError {
                operation: "verify private guest network namespace",
                errno: EACCES,
            });
            reporter.finish(Phase::Skipped);
            return Ok(SKIPPED_EXIT);
        }
        Err(errno) => return Err(errno).at("verify guest network namespace"),
    };
    let signals = BlockedSignals::block()
        .and_then(BlockedSignals::finish)
        .at("initialize network signals")?;
    let events = LinkEvents::new().at("subscribe to guest network link changes")?;
    // Initialize the route ledger once, apart from the replaceable link state.
    let mut configuration = Configuration::default();
    let mut network = Network {
        rtnl: RouteSocket::new().at("open guest route netlink socket")?,
        info: LeaseInfo::new(directory, namespace.own_uts),
        configuration: &mut configuration,
        state: LinkState::Waiting {
            phase: Phase::WaitingForHost0,
            retry_at: 0,
        },
        check_at: 0,
        peer_namespace_missing: false,
    };
    let result = network.drive(&signals, parent, &events, reporter);
    network.finish(result.is_ok(), reporter);
    if result.is_ok() {
        reporter.save(linux::boottime_ms().unwrap_or(0));
    }
    result.map(|()| 0)
}

// Keep pending cleanup exclusive with a live client so they cannot both
// update the same kernel configuration.
#[allow(clippy::large_enum_variant)] // Keep fixed-size buffers inline in the no_std runtime.
enum LinkState {
    Waiting {
        phase: Phase,
        retry_at: u64,
    },
    Active(ActiveLink),
    Cleaning {
        pending: PendingCleanup,
        retry_at: u64,
    },
}

#[derive(Default)]
struct PacketReadiness {
    dhcp: bool,
    arp: bool,
    lldp: bool,
}

struct Network<'a> {
    rtnl: RouteSocket,
    info: LeaseInfo<'a>,
    configuration: &'a mut Configuration,
    state: LinkState,
    check_at: u64,
    peer_namespace_missing: bool,
}

impl Network<'_> {
    fn drive(
        &mut self,
        signals: &Signals,
        parent: &Descriptor,
        events: &LinkEvents,
        reporter: &mut Reporter<'_>,
    ) -> Result<(), NetworkError> {
        // A stop may already be pending when the child first reaches this loop.
        let mut deadline = 0u64;
        let mut sockets = [-1; 3];
        loop {
            let [dhcp, arp, lldp] = sockets;
            let mut fds = [
                PollFd::new(parent.raw()),
                PollFd::new(signals.raw()),
                PollFd::new(events.raw()),
                PollFd::new(dhcp),
                PollFd::new(arp),
                PollFd::new(lldp),
            ];
            let remaining =
                deadline.saturating_sub(linux::boottime_ms().at("read network poll clock")?);
            match linux::poll(&mut fds, Some(remaining)) {
                Ok(()) => {}
                Err(EINTR) => continue,
                Err(errno) => return Err(errno).at("poll guest network"),
            }
            let [parent_event, signal_event, link_event, dhcp, arp, lldp] = fds;
            if parent_event.ready() {
                return Ok(());
            }
            if signal_event.ready()
                && matches!(
                    signals.receive().at("read network shutdown signal")?,
                    Some(SupervisorSignal::Stop(_))
                )
            {
                return Ok(());
            }
            if link_event.ready() {
                events.drain().at("read guest link events")?;
                self.check_at = 0;
            }
            let mut readable = PacketReadiness {
                dhcp: dhcp.ready(),
                arp: arp.ready(),
                lldp: lldp.ready(),
            };
            let now = linux::boottime_ms().at("read DHCPv4 clock")?;
            if now >= self.check_at && !self.refresh_link(now, reporter)? {
                // A replacement client can reuse fd numbers from the old sockets.
                readable = PacketReadiness::default();
            }
            self.advance_client(now, readable, reporter);

            let progress;
            (progress, deadline, sockets) = match &self.state {
                LinkState::Active(active) => (
                    active.client.progress(),
                    self.check_at.min(active.deadline()),
                    active.descriptors(),
                ),
                LinkState::Waiting { phase, .. } => {
                    (Progress::new(*phase, Ipv4ll::Off), self.check_at, [-1; 3])
                }
                LinkState::Cleaning { .. } => (
                    Progress::new(Phase::Retrying, Ipv4ll::Off),
                    self.check_at,
                    [-1; 3],
                ),
            };
            reporter.update(progress, now);
        }
    }

    // Returns whether the active client's sockets survived the link check.
    fn refresh_link(
        &mut self,
        now: u64,
        reporter: &mut Reporter<'_>,
    ) -> Result<bool, NetworkError> {
        let (current, waiting_phase) = match self.rtnl.host0().at("inspect host0")? {
            HostLink::Present(link) if !link.bridged => {
                let phase = if link.up && link.carrier {
                    Phase::Retrying
                } else {
                    Phase::WaitingForCarrier
                };
                (Some(link), phase)
            }
            HostLink::Present(_) | HostLink::Unmanaged => (None, Phase::Unmanaged),
            HostLink::Missing => (None, Phase::WaitingForHost0),
        };
        let peer_namespace_missing = current.is_some_and(|link| link.peer_namespace.is_none());
        if peer_namespace_missing && !self.peer_namespace_missing {
            reporter.event(format_args!(
                "host0 veth has no peer network namespace ID; matching by local link identity"
            ));
        }
        self.peer_namespace_missing = peer_namespace_missing;
        // Periodic inspection recovers when the netlink multicast queue loses an event.
        self.check_at = now.saturating_add(LINK_CHECK_MS);

        if let LinkState::Active(active) = &self.state {
            if current.is_some_and(|link| active.link.same_device(link) && link.up && link.carrier)
            {
                return Ok(true);
            }
            reporter.event(format_args!("host0 link lost or changed"));
            self.stop_active(false, now, reporter);
        }
        if let LinkState::Cleaning { pending, retry_at } = &mut self.state {
            if now < *retry_at {
                return Ok(false);
            }
            if !pending.retry(&mut self.rtnl, self.configuration, reporter) {
                *retry_at = self.check_at;
                return Ok(false);
            }
            self.info.update(None, reporter);
            self.state = LinkState::Waiting {
                phase: waiting_phase,
                retry_at: now,
            };
        }

        let LinkState::Waiting { phase, retry_at } = &mut self.state else {
            return Ok(false);
        };
        *phase = waiting_phase;
        let Some(link) = current.filter(|_| now >= *retry_at) else {
            return Ok(false);
        };
        if !link.up {
            match self.rtnl.up(link) {
                Ok(()) | Err(ENODEV) => {}
                Err(errno) => {
                    reporter.error(NetworkError {
                        operation: "bring host0 up",
                        errno,
                    });
                    *phase = Phase::Retrying;
                    *retry_at = self.check_at;
                }
            }
        } else if link.carrier {
            match ActiveLink::new(link, now, reporter) {
                Ok(active) => self.state = LinkState::Active(active),
                Err(error) => {
                    reporter.error(error);
                    *retry_at = self.check_at;
                }
            }
        }
        Ok(false)
    }

    fn advance_client(&mut self, now: u64, readable: PacketReadiness, reporter: &mut Reporter<'_>) {
        let LinkState::Active(active) = &mut self.state else {
            return;
        };
        if let Err(error) = active.advance(
            &mut self.rtnl,
            self.configuration,
            &mut self.info,
            now,
            readable,
            reporter,
        ) {
            reporter.error(error);
            self.check_at = now.saturating_add(LINK_CHECK_MS);
            self.stop_active(false, self.check_at, reporter);
        }
    }

    fn stop_active(&mut self, release: bool, restart_at: u64, reporter: &mut Reporter<'_>) {
        if let LinkState::Active(active) = &self.state {
            self.state = match active.stop(
                &mut self.rtnl,
                self.configuration,
                &mut self.info,
                release,
                reporter,
            ) {
                Some(pending) => LinkState::Cleaning {
                    pending,
                    retry_at: self.check_at,
                },
                None => LinkState::Waiting {
                    phase: Phase::Retrying,
                    retry_at: restart_at,
                },
            };
        }
    }

    fn finish(&mut self, release: bool, reporter: &mut Reporter<'_>) {
        self.stop_active(release, 0, reporter);
        if let LinkState::Cleaning { pending, .. } = &mut self.state {
            for _ in 0..3 {
                if pending.retry(&mut self.rtnl, self.configuration, reporter) {
                    self.info.update(None, reporter);
                    break;
                }
            }
        }
    }
}

struct ActiveLink {
    link: Link,
    client: Client,
    lldp: Option<Lldp>,
}

impl ActiveLink {
    fn new(link: Link, now: u64, reporter: &mut Reporter<'_>) -> Result<Self, NetworkError> {
        let mut udev = [0; 4_096];
        let id = ClientId::new(
            link.mac,
            persistent_name(link.index, &mut udev),
            machine_id(),
        );
        let client = Client::new(link, id, now)?;
        let lldp = match Lldp::new(link, now) {
            Ok(lldp) => Some(lldp),
            Err(error) => {
                reporter.error(error);
                None
            }
        };
        Ok(Self { link, client, lldp })
    }

    fn deadline(&self) -> u64 {
        self.client
            .deadline()
            .min(self.lldp.as_ref().map_or(u64::MAX, Lldp::deadline))
    }

    fn descriptors(&self) -> [i32; 3] {
        let [dhcp, arp] = self.client.descriptors();
        [dhcp, arp, self.lldp.as_ref().map_or(-1, Lldp::raw)]
    }

    fn advance(
        &mut self,
        rtnl: &mut RouteSocket,
        configuration: &mut Configuration,
        info: &mut LeaseInfo<'_>,
        now: u64,
        readable: PacketReadiness,
        reporter: &mut Reporter<'_>,
    ) -> Result<(), NetworkError> {
        if self.client.advance(
            rtnl,
            configuration,
            info.hostname(),
            now,
            readable.arp,
            reporter,
        )? {
            info.update(self.client.lease(), reporter);
        }
        if readable.dhcp
            && self
                .client
                .receive(rtnl, configuration, info.hostname(), now, reporter)?
        {
            info.update(self.client.lease(), reporter);
        }
        if let Some(lldp) = &mut self.lldp {
            if let Err(error) = lldp.advance(now, info.hostname(), readable.lldp) {
                reporter.error(error);
                self.lldp = None;
            }
        }
        Ok(())
    }

    fn stop(
        &self,
        rtnl: &mut RouteSocket,
        configuration: &mut Configuration,
        info: &mut LeaseInfo<'_>,
        release: bool,
        reporter: &mut Reporter<'_>,
    ) -> Option<PendingCleanup> {
        let pending = match rtnl.link(self.link.index) {
            Ok(HostLink::Present(link)) if self.link.same_device(link) => {
                if release && link.carrier && !link.bridged {
                    if let Err(error) = self.client.release() {
                        reporter.error(error);
                    }
                    if let Some(lldp) = &self.lldp {
                        if let Err(error) = lldp.announce(0, info.hostname()) {
                            reporter.error(error);
                        }
                    }
                }
                match configuration.clear(rtnl, self.link.index) {
                    Ok(()) => None,
                    Err(errno) => {
                        reporter.error(NetworkError {
                            operation: "remove configuration from host0",
                            errno,
                        });
                        Some(PendingCleanup {
                            link: self.link,
                            unmanaged_reported: false,
                        })
                    }
                }
            }
            Ok(HostLink::Unmanaged) => {
                reporter.event(format_args!(
                    "host0 identity is incomplete before cleanup; retaining DHCP configuration ownership"
                ));
                Some(PendingCleanup {
                    link: self.link,
                    unmanaged_reported: true,
                })
            }
            Err(errno) => {
                reporter.error(NetworkError {
                    operation: "recheck host0 before cleanup",
                    errno,
                });
                Some(PendingCleanup {
                    link: self.link,
                    unmanaged_reported: false,
                })
            }
            Ok(HostLink::Missing | HostLink::Present(_)) => {
                configuration.forget();
                None
            }
        };
        if pending.is_none() {
            info.update(None, reporter);
        }
        pending
    }
}

// Keep the old ownership ledger until cleanup succeeds or the device identity
// changes. A replacement client can then start with an empty resource ledger.
struct PendingCleanup {
    link: Link,
    unmanaged_reported: bool,
}

impl PendingCleanup {
    fn retry(
        &mut self,
        rtnl: &mut RouteSocket,
        configuration: &mut Configuration,
        reporter: &mut Reporter<'_>,
    ) -> bool {
        match rtnl.link(self.link.index) {
            Ok(HostLink::Present(link)) if self.link.same_device(link) => {
                match configuration.clear(rtnl, self.link.index) {
                    Ok(()) => true,
                    Err(errno) => {
                        reporter.error(NetworkError {
                            operation: "retry host0 configuration cleanup",
                            errno,
                        });
                        false
                    }
                }
            }
            Ok(HostLink::Missing | HostLink::Present(_)) => {
                configuration.forget();
                true
            }
            Ok(HostLink::Unmanaged) => {
                if !self.unmanaged_reported {
                    reporter.event(format_args!(
                        "host0 identity is incomplete during cleanup; retaining DHCP configuration ownership"
                    ));
                    self.unmanaged_reported = true;
                }
                false
            }
            Err(errno) => {
                reporter.error(NetworkError {
                    operation: "recheck host0 before cleanup retry",
                    errno,
                });
                false
            }
        }
    }
}

fn persistent_name(index: i32, bytes: &mut [u8]) -> Option<&[u8]> {
    use core::ffi::CStr;

    const PREFIX: &[u8] = b"/run/udev/data/n";
    let mut digits = [0; 10];
    let mut start = digits.len();
    let mut index = u32::try_from(index).ok()?;
    while index != 0 {
        start -= 1;
        digits[start] = b'0' + (index % 10) as u8;
        index /= 10;
    }
    let mut name = [0; PREFIX.len() + 11];
    name[..PREFIX.len()].copy_from_slice(PREFIX);
    name[PREFIX.len()..PREFIX.len() + digits.len() - start].copy_from_slice(&digits[start..]);
    let fd = linux::open(CStr::from_bytes_until_nul(&name).ok()?, false).ok()?;
    let count = fd.read(bytes).ok()?;
    let lines = bytes.get(..count)?;
    for property in [
        b"E:ID_NET_NAME_ONBOARD=".as_slice(),
        b"E:ID_NET_NAME_SLOT=",
        b"E:ID_NET_NAME_PATH=",
        b"E:ID_NET_NAME_MAC=",
    ] {
        if let Some(name) = lines
            .split(|byte| *byte == b'\n')
            .find_map(|line| line.strip_prefix(property))
        {
            return Some(name);
        }
    }
    None
}

fn machine_id() -> Option<[u8; 16]> {
    for path in [c"/etc/machine-id", c"/var/lib/dbus/machine-id"] {
        let Ok(file) = linux::open(path, false) else {
            continue;
        };
        let mut buffer = [0; 40];
        if let Ok(count) = file.read(&mut buffer) {
            let value = core::str::from_utf8(&buffer[..count]).ok().map(str::trim);
            if let Some(value) = value.filter(|value| value.len() == 32) {
                if let Ok(id) = u128::from_str_radix(value, 16) {
                    if id != 0 {
                        return Some(id.to_be_bytes());
                    }
                }
            }
        }
    }
    None
}

fn random() -> Result<u32, i32> {
    let mut bytes = [0; 4];
    let mut remaining = &mut bytes[..];
    while !remaining.is_empty() {
        // SAFETY: getrandom writes within this exclusive slice.
        let result = unsafe {
            syscall3(
                nr::GETRANDOM,
                remaining.as_mut_ptr() as usize,
                remaining.len(),
                GRND_NONBLOCK,
            )
        };
        match linux::result_or_errno(result) {
            Ok(0) => return Err(EIO),
            Ok(count) => remaining = &mut remaining[count..],
            Err(EINTR) => {}
            Err(errno) => return Err(errno),
        }
    }
    Ok(u32::from_ne_bytes(bytes))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NetworkError {
    pub(crate) operation: &'static str,
    pub(crate) errno: i32,
}

pub(crate) trait NetworkResult<T> {
    fn at(self, operation: &'static str) -> Result<T, NetworkError>;
}

impl<T> NetworkResult<T> for Result<T, i32> {
    fn at(self, operation: &'static str) -> Result<T, NetworkError> {
        self.map_err(|errno| NetworkError { operation, errno })
    }
}
