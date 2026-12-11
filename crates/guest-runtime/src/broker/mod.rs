//! Accepts connections and supervises one guardian child per connection.
//!
//! Guardians own the session protocol and their worker trees. The broker keeps
//! their records until wait reports guardian exit, and reaps descendants left
//! behind by a failed guardian.

mod listener;
mod management;
#[cfg(feature = "network-ipv4")]
mod network;
mod registry;
mod startup;
mod storage;

pub(crate) use startup::{Startup, STARTUP_TIMEOUT_MS};

use crate::diagnostic::Diagnostic;
use crate::failure::FailureClass;
use core::ffi::CStr;
use core::fmt::Write;
use lasper_guest_protocol::BrokerId;

use crate::linux::children::visit_direct_children;
use crate::linux::signals::{BlockedSignals, Signals};
use crate::linux::uapi::{
    errno::{EAGAIN, ECHILD, EINTR, EIO, EMFILE, ENFILE, ESRCH},
    nr,
    random::GRND_NONBLOCK,
    signal::SIGKILL,
};
use crate::linux::{self, Descriptor, PollFd, ProcessExit};
use crate::readiness::GuestWorkerReadiness;
use crate::session::{GuardianBootstrap, GuardianContext};
use crate::syscall::syscall3;
use crate::SupervisorSignal;
use listener::{Accepted, Listener};
use registry::Registry;
use storage::MappedVec;

// Signal FD, optional payload, execution listener and management descriptors.
const BASE_POLL_FDS: usize = 3 + management::POLL_FDS;
const EXECUTION_ACCEPTS_PER_TURN: usize = 8;
const ACCEPT_RETRY_MS: u64 = 250;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BrokerError {
    pub class: FailureClass,
    pub operation: &'static str,
    pub errno: i32,
}

pub(crate) trait BrokerResult<T> {
    fn at(self, operation: &'static str) -> Result<T, BrokerError>;
    fn at_class(self, class: FailureClass, operation: &'static str) -> Result<T, BrokerError>;
}

impl<T> BrokerResult<T> for Result<T, i32> {
    fn at(self, operation: &'static str) -> Result<T, BrokerError> {
        self.map_err(|errno| BrokerError {
            class: FailureClass::system(errno),
            operation,
            errno,
        })
    }

    fn at_class(self, class: FailureClass, operation: &'static str) -> Result<T, BrokerError> {
        self.map_err(|errno| BrokerError {
            class,
            operation,
            errno,
        })
    }
}

/// Runs the guest listener and owns its guardians until they are reaped.
///
/// The socket directory must already exist, be owned by this guest's root, and
/// have mode 0700. A lock excludes another broker before a stale socket is removed.
///
/// # Safety
///
/// Call from a single-threaded process with no children and exclusive child
/// creation and reaping. Reserve `WORKER_STACK_BUDGET_BYTES` for worker setup in
/// addition to the live broker and guardian frames. `page_size` must be the
/// kernel page size.
///
/// Initialization closes inherited FDs. Their owners on the caller's stack must
/// not be used or dropped afterwards. The caller must exit when this returns
/// because signal state and subreaper status are not restored.
pub unsafe fn run(directory: &CStr, page_size: usize) -> Result<(), BrokerError> {
    unsafe {
        run_inner(
            directory,
            page_size,
            None,
            #[cfg(feature = "network-ipv4")]
            crate::network::BootNetwork::default(),
        )
    }
}

/// Runs the broker with host0 IPv4 configuration explicitly enabled.
///
/// # Safety
///
/// The caller must satisfy [`run`]'s requirements. `envp` must point to a
/// readable, null-terminated array of valid C-string pointers.
#[cfg(feature = "network-ipv4")]
pub unsafe fn run_with_network(
    directory: &CStr,
    page_size: usize,
    envp: *const *const core::ffi::c_char,
) -> Result<(), BrokerError> {
    let config = unsafe { crate::network::BootNetwork::from_envp(envp, true) };
    unsafe { run_inner(directory, page_size, None, config) }
}

/// Runs the broker with the wrapper's startup protocol.
///
/// # Safety
///
/// The caller must satisfy [`run`]'s requirements and supply the broker-side
/// endpoints described by [`Startup`].
pub(crate) unsafe fn run_wrapped(
    directory: &CStr,
    page_size: usize,
    startup: Startup,
    #[cfg(feature = "network-ipv4")] config: crate::network::BootNetwork,
) -> Result<(), BrokerError> {
    unsafe {
        run_inner(
            directory,
            page_size,
            Some(startup),
            #[cfg(feature = "network-ipv4")]
            config,
        )
    }
}

unsafe fn run_inner(
    directory: &CStr,
    page_size: usize,
    startup: Option<Startup>,
    #[cfg(feature = "network-ipv4")] config: crate::network::BootNetwork,
) -> Result<(), BrokerError> {
    let blocked = BlockedSignals::block().at("block broker signals")?;
    standard_streams().at("initialize broker standard streams")?;
    let signals = blocked.finish().at("initialize broker signals")?;
    let mut existing = false;
    visit_direct_children(linux::pid(), linux::tid(), |_| {
        existing = true;
        Ok(())
    })
    .at("check broker child ownership")?;
    if existing {
        return Err(BrokerError {
            class: FailureClass::Internal,
            operation: "broker already has children",
            errno: ECHILD,
        });
    }
    linux::set_subreaper().at("set broker subreaper")?;
    GuestWorkerReadiness::check().map_err(|error| BrokerError {
        class: FailureClass::Unavailable,
        operation: "check broker pidfd support",
        errno: match error {
            crate::readiness::GuestReadinessError::WorkerPidfdUnavailable { errno } => errno,
        },
    })?;
    let id = broker_id().at("generate broker ID")?;
    let listener = Listener::bind(directory).at("create broker listener")?;
    let [socket, directory, management, management_directory, lock] = listener.descriptors();
    let [ready, exec_status, parent] = startup.as_ref().map_or([-1; 3], Startup::descriptors);
    let keep = [
        socket,
        directory,
        management,
        management_directory,
        lock,
        signals.raw(),
        ready,
        exec_status,
        parent,
    ];
    linux::close_unrelated(&keep).at("close inherited broker descriptors")?;
    let accept_reserve = linux::null_device().at("reserve broker accept descriptor")?;
    let mut events = MappedVec::new();
    events
        .reserve_capacity(BASE_POLL_FDS)
        .at("allocate broker poll storage")?;
    let booted = startup.as_ref().is_some_and(|startup| startup.booted);
    let parent = startup
        .map(|startup| startup.handoff(&signals))
        .transpose()?;
    #[cfg(feature = "network-ipv4")]
    let network = unsafe { network::Child::start(config, &listener) };
    Broker {
        listener: Some(listener),
        signals,
        registry: Registry::new(),
        management: management::Management::new(),
        accept_reserve: Some(accept_reserve),
        accept_retry_at_ms: None,
        events,
        page_size,
        id,
        failure: None,
        orphan_scan_pending: false,
        signals_usable: true,
        parent,
        booted,
        #[cfg(feature = "network-ipv4")]
        network,
    }
    .drive()
}

fn standard_streams() -> Result<(), i32> {
    let null = linux::null_device()?;
    null.duplicate_to(0)?;
    null.duplicate_to(1)?;
    match linux::validate_descriptor(2) {
        Ok(()) => Ok(()),
        Err(crate::linux::uapi::errno::EBADF) => null.duplicate_to(2),
        Err(errno) => Err(errno),
    }
}

struct Broker {
    listener: Option<Listener>,
    signals: Signals,
    registry: Registry,
    management: management::Management,
    accept_reserve: Option<Descriptor>,
    accept_retry_at_ms: Option<u64>,
    events: MappedVec<PollFd>,
    page_size: usize,
    id: BrokerId,
    failure: Option<BrokerError>,
    orphan_scan_pending: bool,
    signals_usable: bool,
    parent: Option<Descriptor>,
    booted: bool,
    #[cfg(feature = "network-ipv4")]
    network: Option<network::Child>,
}

impl Broker {
    fn drive(mut self) -> Result<(), BrokerError> {
        loop {
            match self.advance() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    self.failure.get_or_insert(error);
                    self.stop();
                }
            }
            if self.listener.is_none() && self.registry.is_empty() {
                match linux::reap_one() {
                    Err(ECHILD) => return self.failure.map_or(Ok(()), Err),
                    Ok(Some(child)) => {
                        self.reaped(child);
                        continue;
                    }
                    Ok(None) => {}
                    Err(errno) => {
                        self.failure.get_or_insert(BrokerError {
                            class: FailureClass::System,
                            operation: "wait broker children",
                            errno,
                        });
                    }
                }
            }
            let previous_event_count = self.events.len();
            self.events.clear();
            if self.signals_usable {
                self.events.push(PollFd::new(self.signals.raw()));
            }
            if let Some(parent) = &self.parent {
                self.events.push(PollFd::new(parent.raw()));
            }
            self.registry.poll(&mut self.events);
            // Pause listener polling during the retry delay. Accepted management
            // requests remain in the poll set and can still complete.
            let accepting = self
                .listener
                .as_ref()
                .filter(|_| self.accept_retry_at_ms.is_none());
            if let Some(listener) = accepting {
                self.events.push(PollFd::new(listener.execution.raw()));
            }
            let management_deadline = self.management.poll(
                accepting.map(|listener| &listener.management),
                &mut self.events,
            );
            if self.events.len() < previous_event_count {
                self.events.reclaim_unused(self.page_size);
            }
            let socket_deadline = self
                .accept_retry_at_ms
                .into_iter()
                .chain(management_deadline)
                .min();
            let socket_retry = socket_deadline
                .map(|deadline| deadline.saturating_sub(linux::monotonic_ms().unwrap_or(deadline)));
            // A guardian can leave adopted children after its SIGCHLD was consumed.
            // Periodic polls keep cleanup moving without waiting for another exit.
            let retry = (self.orphan_scan_pending || !self.signals_usable).then_some(50);
            #[cfg(feature = "network-ipv4")]
            let retry = if let Some(network) = &self.network {
                network.shutdown_poll(retry)
            } else {
                retry
            };
            let retry = retry.into_iter().chain(socket_retry).min();
            if let Err(errno) = linux::poll(&mut self.events, retry) {
                if errno != EINTR {
                    self.failure.get_or_insert(BrokerError {
                        class: FailureClass::System,
                        operation: "poll broker",
                        errno,
                    });
                    self.stop();
                }
            }
        }
    }

    fn advance(&mut self) -> Result<bool, BrokerError> {
        if let Some(parent) = &self.parent {
            let mut events = [PollFd::new(parent.raw())];
            linux::poll(&mut events, Some(0)).at("check payload lifetime")?;
            if events[0].ready() {
                self.parent = None;
                self.stop();
            }
        }
        for _ in 0..32 {
            if !self.signals_usable {
                break;
            }
            match self.signals.receive() {
                Ok(Some(SupervisorSignal::Stop(_))) => self.stop(),
                Ok(Some(SupervisorSignal::ChildChanged)) => {}
                Ok(None) => break,
                Err(errno) => {
                    self.failure.get_or_insert(BrokerError {
                        class: FailureClass::System,
                        operation: "read broker signal",
                        errno,
                    });
                    self.signals_usable = false;
                    self.stop();
                    break;
                }
            }
        }
        self.registry.advance(&self.events);
        let guardian_count = self.registry.len();
        let reap_again = self.reap()?;
        let reaped_guardians = self.registry.len() < guardian_count;
        if self.listener.is_some() {
            self.advance_connections()?;
        }
        if reaped_guardians {
            self.registry.reclaim_unused(self.page_size);
        }
        #[cfg(feature = "network-ipv4")]
        if let Some(network) = &mut self.network {
            network.advance();
        }
        if self.orphan_scan_pending {
            match self.clean_orphans() {
                Ok(found) => self.orphan_scan_pending = found,
                // Keep the cleanup scheduled if procfs enumeration needs to
                // wait for a descriptor to become available.
                Err(error) if matches!(error.errno, EMFILE | ENFILE) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(reap_again)
    }

    fn advance_connections(&mut self) -> Result<(), BrokerError> {
        let now = linux::monotonic_ms().at("read broker connection clock")?;
        self.management.advance(now, self.id, &mut self.registry);
        if self
            .accept_retry_at_ms
            .is_some_and(|deadline| now < deadline)
        {
            return Ok(());
        }
        if let Err(error) = self.accept_connections(now) {
            if !matches!(error.errno, EMFILE | ENFILE) {
                return Err(error);
            }
            self.defer_accepts(now, error.operation, error.errno);
        }
        Ok(())
    }

    fn defer_accepts(&mut self, now: u64, operation: &str, errno: i32) {
        let next = now.saturating_add(ACCEPT_RETRY_MS);
        if self.accept_retry_at_ms.replace(next).is_none() {
            let _ = writeln!(
                Diagnostic,
                "lasper guest runtime: defer broker accepts after {operation} (errno {errno})"
            );
        }
    }

    fn accept_connections(&mut self, now: u64) -> Result<(), BrokerError> {
        let Some(listener) = &self.listener else {
            return Ok(());
        };
        if self.accept_reserve.is_none() {
            self.accept_reserve = Some(linux::null_device().at("restore broker accept reserve")?);
        }
        // Management goes first so a queued stop can use the spare descriptor
        // even while the execution listener has a backlog.
        let reserve_errno = self
            .management
            .accept(&listener.management, now, &mut self.accept_reserve)
            .at_class(FailureClass::Io, "accept management connection")?;
        if let Some(errno) = reserve_errno {
            self.defer_accepts(now, "accept management connection", errno);
            return Ok(());
        }
        for _ in 0..EXECUTION_ACCEPTS_PER_TURN {
            let Some(listener) = &self.listener else {
                break;
            };
            let control = match listener
                .execution
                .accept_with_reserve(&mut self.accept_reserve)
            {
                Ok(Accepted::Socket(control)) => control,
                Err(EAGAIN) => break,
                // Admission cannot proceed at the descriptor limit. Drop the
                // reserve-accepted socket so the client sees the failure.
                Ok(Accepted::WithReserve { socket, errno }) => {
                    drop(socket);
                    self.defer_accepts(now, "accept broker connection", errno);
                    return Ok(());
                }
                Err(errno) => {
                    return Err(errno).at_class(FailureClass::Io, "accept broker connection");
                }
            };
            let accepted_at = linux::monotonic_ms().at("read connection acceptance clock")?;
            if let Err(error) = self.admit(control, accepted_at) {
                if matches!(error.errno, EMFILE | ENFILE) {
                    return Err(error);
                }
                let _ = writeln!(
                    Diagnostic,
                    "lasper guest runtime: guardian admission failed: {error:?}"
                );
            }
        }
        self.accept_retry_at_ms = None;
        Ok(())
    }

    fn admit(&mut self, control: Descriptor, accepted_at: u64) -> Result<(), BrokerError> {
        // Reserve poll and registry storage before fork so every child can be
        // recorded. Allocation failure leaves existing guardians supervised.
        self.events
            .reserve_capacity(BASE_POLL_FDS + self.registry.len() + 1)
            .at("grow broker poll storage")?;
        let slot = self.registry.reserve().at("grow guardian registry")?;
        Self::spawn(self.id, slot, control, accepted_at, self.booted)
    }

    fn spawn(
        id: BrokerId,
        slot: registry::Reservation<'_>,
        control: Descriptor,
        accepted_at: u64,
        booted: bool,
    ) -> Result<(), BrokerError> {
        let (broker, guardian) = linux::seqpacket_pair().at("create guardian channel")?;
        broker.nonblocking().at("configure guardian channel")?;
        // SAFETY: run requires a single-threaded, exclusive child owner. The
        // child immediately enters the non-returning FD-pruning bootstrap.
        let pid = unsafe { linux::fork() }.at("fork guardian")?;
        if pid == 0 {
            unsafe {
                GuardianBootstrap::run(
                    control.raw(),
                    guardian.raw(),
                    id,
                    accepted_at,
                    booted,
                    session_entry,
                )
            }
        }
        drop(control);
        drop(guardian);
        slot.register(pid, broker)
            .at("register and release guardian")
    }

    fn reap(&mut self) -> Result<bool, BrokerError> {
        for _ in 0..256 {
            match linux::reap_one() {
                Ok(Some(child)) => self.reaped(child),
                Ok(None) | Err(ECHILD) => return Ok(false),
                Err(errno) => {
                    return Err(BrokerError {
                        class: FailureClass::System,
                        operation: "reap broker child",
                        errno,
                    });
                }
            }
        }
        // One SIGCHLD can cover more exits than this batch. Run another turn
        // before polling so the remaining children need no new notification.
        Ok(true)
    }

    fn reaped(&mut self, child: linux::ReapedChild) {
        // As a subreaper, the broker can adopt descendants when a child exits.
        self.orphan_scan_pending = true;
        #[cfg(feature = "network-ipv4")]
        if self
            .network
            .as_ref()
            .is_some_and(|network| network.pid() == child.pid)
        {
            self.network.take().unwrap().reaped(child.exit);
            return;
        }
        let guardian = self.registry.reaped(child.pid);
        if guardian && child.exit != ProcessExit::Exited(0) {
            let _ = writeln!(
                Diagnostic,
                "lasper guest runtime: guardian {} exited {:?}; adopted descendants will be cleaned",
                child.pid, child.exit
            );
        }
    }

    fn clean_orphans(&self) -> Result<bool, BrokerError> {
        let mut found = false;
        visit_direct_children(linux::pid(), linux::tid(), |pid| {
            #[cfg(feature = "network-ipv4")]
            if self
                .network
                .as_ref()
                .is_some_and(|network| network.pid() == pid)
            {
                return Ok(());
            }
            if self.registry.contains(pid) {
                return Ok(());
            }
            found = true;
            // These are our unreaped direct children, so their numeric PIDs
            // cannot be reused between enumeration and signal delivery.
            match linux::signal(pid, SIGKILL) {
                Ok(()) | Err(ESRCH) => Ok(()),
                Err(errno) => Err(errno),
            }
        })
        .at("clean adopted broker children")?;
        Ok(found)
    }

    fn stop(&mut self) {
        self.listener.take();
        self.management = management::Management::new();
        self.accept_reserve.take();
        self.accept_retry_at_ms = None;
        #[cfg(feature = "network-ipv4")]
        if let Some(network) = &mut self.network {
            network.stop();
        }
        if let Err(errno) = self.registry.stop() {
            self.failure.get_or_insert(BrokerError {
                class: FailureClass::System,
                operation: "resume guardians for shutdown",
                errno,
            });
        }
    }
}

fn session_entry(context: GuardianContext) -> i32 {
    match context.run_session() {
        Ok(()) => 0,
        Err(
            crate::session::GuardianError::Control(crate::transport::TransportError::UnexpectedEof)
            | crate::session::GuardianError::BrokerDisconnected
            | crate::session::GuardianError::SupervisorStopped(_),
        ) => 0,
        Err(error) => {
            let _ = writeln!(
                Diagnostic,
                "lasper guest runtime: guardian session failed: {error:?}"
            );
            error.class().exit_code()
        }
    }
}

fn broker_id() -> Result<BrokerId, i32> {
    let mut bytes = [0; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        // SAFETY: getrandom writes only into the remaining nonce storage.
        let result = unsafe {
            syscall3(
                nr::GETRANDOM,
                bytes[filled..].as_mut_ptr() as usize,
                bytes.len() - filled,
                GRND_NONBLOCK,
            )
        };
        if result == -(EINTR as isize) {
            continue;
        }
        let count = linux::result_or_errno(result)?;
        if count == 0 {
            return Err(EIO);
        }
        filled += count;
    }
    Ok(BrokerId::new(bytes))
}
