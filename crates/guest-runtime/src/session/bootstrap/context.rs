use core::cell::Cell;
use core::marker::PhantomData;
use lasper_guest_protocol::{BrokerId, EnforcedControlLimits, PreparationId, PrepareRequestFrame};

use crate::session::{GuardianError, SessionGuardian, WorkerBootstrap};
use crate::transport::GuestControlStream;

use super::hello::CompletedHello;
use super::supervisor::{Supervisor, SupervisorStatus};
use crate::SupervisorSignal;

/// Process-local authority to create one worker after broker admission and the Hello exchange.
/// The connection, broker liveness and signal FD stay with this guardian.
pub struct GuardianContext {
    connection: GuestControlStream,
    supervisor: Supervisor,
    broker_id: BrokerId,
    hello: CompletedHello,
    booted: bool,
    session_created: Cell<bool>,
    not_send: PhantomData<*mut ()>,
}

impl GuardianContext {
    pub(super) fn new(
        connection: GuestControlStream,
        supervisor: Supervisor,
        broker_id: BrokerId,
        hello: CompletedHello,
        booted: bool,
    ) -> Self {
        Self {
            connection,
            supervisor,
            broker_id,
            hello,
            booted,
            session_created: Cell::new(false),
            not_send: PhantomData,
        }
    }

    pub(in crate::session) const fn hello_request_id(&self) -> u64 {
        self.hello.request_id
    }

    pub(in crate::session) const fn booted(&self) -> bool {
        self.booted
    }

    /// Owns this connection through Prepare, execution and descendant cleanup.
    /// Returns only after all assigned children have been reaped.
    pub fn run_session(self) -> Result<(), GuardianError> {
        super::super::control::run(&self)
    }

    pub const fn broker_id(&self) -> BrokerId {
        self.broker_id
    }

    pub const fn connection(&self) -> &GuestControlStream {
        &self.connection
    }

    pub const fn negotiated_limits(&self) -> EnforcedControlLimits {
        self.hello.negotiated.limits()
    }

    pub const fn negotiated_protocol(&self) -> lasper_guest_protocol::NegotiatedProtocol {
        self.hello.negotiated
    }

    pub const fn hello_completed_at_ms(&self) -> u64 {
        self.hello.completed_at_ms
    }

    /// Control readability, broker liveness and pending supervisor signals.
    pub fn poll_descriptors(&self) -> [i32; 3] {
        let [broker, signals] = self.supervisor.descriptors();
        [self.connection.as_raw_fd(), broker, signals]
    }

    pub fn receive_signal(&self) -> Result<Option<SupervisorSignal>, GuardianError> {
        self.supervisor.receive_signal()
    }

    /// The broker has recorded this managed execution and can answer queries for it.
    pub(in crate::session) fn registered(&self) -> bool {
        self.supervisor.registered()
    }

    pub fn supervisor_status(&self) -> Result<SupervisorStatus, GuardianError> {
        self.supervisor.status()
    }

    /// After request and supervisor checks pass, failures still consume this
    /// context's only worker creation attempt.
    pub fn spawn<'a>(
        &self,
        request: &'a PrepareRequestFrame<'a>,
        preparation: PreparationId,
        now_ms: u64,
        entry: fn(WorkerBootstrap<'_>) -> !,
    ) -> Result<SessionGuardian<'a, '_>, GuardianError> {
        if self.session_created.get() {
            return Err(GuardianError::SessionAlreadyCreated);
        }
        if request.broker_id() != self.broker_id {
            return Err(GuardianError::MismatchedBroker {
                expected: self.broker_id,
                actual: request.broker_id(),
            });
        }
        // Ready transfers every execution endpoint in one frame. Check descriptor
        // capacity before fork so the host can receive them all together.
        let required = lasper_guest_protocol::PrepareReady::descriptor_count_for(
            request.request().execution(),
        );
        let available = self.negotiated_limits().get().max_descriptors();
        if required > available {
            return Err(GuardianError::ReadyDescriptorCapacity {
                required,
                available,
            });
        }
        self.supervisor.ensure_alive()?;
        self.session_created.set(true);
        // SAFETY: Only the non-returning fork entry can create this context.
        // It owns child creation/reaping and permits only one worker attempt.
        unsafe {
            SessionGuardian::spawn(
                &self.connection,
                self.hello.negotiated,
                request,
                preparation,
                now_ms,
                entry,
            )
        }
    }
}
