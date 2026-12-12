use crate::transport::{GuestControlStream, IoBudget};
use core::task::Poll;
use lasper_guest_protocol::{
    managed::ExecutionTimeout, PreparationControl, PreparationControlFrame, PreparationId,
    PrepareReadyFrame, PrepareRequestFrame, StartAcceptedFrame, StartFrame,
};

use super::process::GuardianWorker;
use super::reply::{Payload, PendingReply, ReplyKind};
use super::{
    CleanupProgress, CleanupReason, ExecOutcome, GuardianError, SessionAction, SessionConnection,
    SessionLifecycle, SessionPhase, StartDecision, WorkerBootstrap, WorkerProcessObservation,
};

// Managed Start can outlive the host connection. PAM can talk to other guest
// services before exec, unlike the local exec of a command or /bin/login.
const EXEC_CONFIRMATION_MS: u64 = 5_000;
const PAM_EXEC_CONFIRMATION_MS: u64 = 30_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuardianObservation {
    pub phase: SessionPhase,
    pub cleanup_reason: Option<CleanupReason>,
    pub worker: WorkerProcessObservation,
}

/// Applies lifecycle decisions to one assigned worker and its queued reply.
/// The control loop checks wire ordering separately, so accepting Start and
/// delivering StartAccepted are distinct events.
pub struct SessionGuardian<'a, 'control> {
    session: SessionLifecycle,
    worker: GuardianWorker<'a>,
    connection: &'control GuestControlStream,
    negotiated: lasper_guest_protocol::NegotiatedProtocol,
    pending: Option<PendingReply<'control>>,
    ready_frame: Option<PrepareReadyFrame>,
    completed_ready: Option<PrepareReadyFrame>,
    execution_deadline_ms: Option<u64>,
    execution_timeout: ExecutionTimeout,
    exec_confirmation_deadline_ms: Option<u64>,
}

impl<'a, 'control> SessionGuardian<'a, 'control> {
    pub(super) unsafe fn spawn(
        connection: &'control GuestControlStream,
        negotiated: lasper_guest_protocol::NegotiatedProtocol,
        request: &'a PrepareRequestFrame<'a>,
        preparation: PreparationId,
        now_ms: u64,
        entry: fn(WorkerBootstrap<'_>) -> !,
    ) -> Result<Self, GuardianError> {
        let lifecycle = SessionLifecycle::preparing(
            request.broker_id(),
            preparation,
            now_ms,
            crate::policy::prepared_lease_ms(),
        )
        .map_err(GuardianError::Lifecycle)?;
        // SAFETY: The caller guarantees exclusive child ownership and a fork-safe entry.
        let worker =
            unsafe { GuardianWorker::spawn(request, preparation, negotiated.profile(), entry) }?;
        Ok(Self {
            session: lifecycle,
            worker,
            connection,
            negotiated,
            pending: None,
            ready_frame: None,
            completed_ready: None,
            execution_deadline_ms: None,
            execution_timeout: ExecutionTimeout::NotStarted,
            exec_confirmation_deadline_ms: None,
        })
    }

    pub(super) fn managed(&self) -> bool {
        self.worker.managed()
    }

    pub(super) fn managed_terminal(&self) -> Option<&crate::linux::Descriptor> {
        self.worker.managed_terminal()
    }

    pub const fn pid(&self) -> i32 {
        self.worker.pid()
    }

    pub(super) const fn negotiated_protocol(&self) -> lasper_guest_protocol::NegotiatedProtocol {
        self.negotiated
    }

    pub const fn phase(&self) -> SessionPhase {
        self.session.phase()
    }

    pub const fn execution_timeout(&self) -> ExecutionTimeout {
        self.execution_timeout
    }

    pub fn next_deadline_ms(&self) -> Option<u64> {
        let phase = self.phase();
        let execution = match phase {
            SessionPhase::Starting | SessionPhase::Running => self.execution_deadline_ms,
            _ => None,
        };
        let transition = match phase {
            SessionPhase::Preparing
            | SessionPhase::Prepared
            | SessionPhase::DeliveringReady
            | SessionPhase::AwaitingStart => Some(self.session.deadline_ms()),
            SessionPhase::Starting => self.exec_confirmation_deadline_ms,
            SessionPhase::Running if self.managed() => self.worker.next_child_poll_ms(),
            SessionPhase::Closing | SessionPhase::CleanupPending => {
                self.worker.next_child_poll_ms()
            }
            SessionPhase::Running | SessionPhase::Closed => None,
        };
        [
            execution,
            transition,
            self.pending.as_ref().map(|reply| reply.deadline_ms()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn accepts_commands(&self) -> bool {
        matches!(
            self.phase(),
            SessionPhase::AwaitingStart | SessionPhase::Starting | SessionPhase::Running
        )
    }
    pub(super) fn remaining_lease_ms(&self, now_ms: u64) -> u32 {
        self.session
            .deadline_ms()
            .saturating_sub(now_ms)
            .min(u32::MAX as u64) as u32
    }
    pub(super) const fn completed_ready(&self) -> Option<PrepareReadyFrame> {
        self.completed_ready
    }
    pub(super) fn has_reply(&self) -> bool {
        self.pending.is_some()
    }

    /// Uses the event loop's monotonic clock and advances worker cleanup.
    /// A timeout or closed connection does not reap children, so polling must continue.
    pub fn poll(&mut self, now_ms: u64) -> Result<GuardianObservation, GuardianError> {
        if matches!(self.phase(), SessionPhase::Starting | SessionPhase::Running)
            && self
                .execution_deadline_ms
                .is_some_and(|deadline| now_ms >= deadline)
        {
            self.fail(now_ms, CleanupReason::ExecutionTimedOut);
        }
        if let Some(action) = self.session.tick(now_ms) {
            self.perform(action, now_ms);
        }
        if self.session.cleanup_reason().is_some() && self.phase() != SessionPhase::Closed {
            self.worker.begin_cleanup(now_ms);
        }
        let worker = self.worker.poll(now_ms);
        if self.phase() == SessionPhase::Starting
            && worker.exec.is_none()
            && self
                .exec_confirmation_deadline_ms
                .is_some_and(|deadline| now_ms >= deadline)
        {
            self.fail(now_ms, CleanupReason::StartOutcomeUnknown);
        }
        if self.phase() == SessionPhase::Preparing && worker.prepared {
            let action = self
                .session
                .worker_prepared(now_ms)
                .map_err(GuardianError::Lifecycle)?;
            self.perform(action, now_ms);
        }
        // Keep a reported exec failure visible after exit. A known exit can
        // complete the session even if no Running observation was sent.
        let action = match (self.phase(), worker.exec) {
            (SessionPhase::Starting, Some(ExecOutcome::Failed { errno })) => match worker.failure {
                Some(failure) if failure.stage != super::WorkerStage::Exec => {
                    self.session.fail(CleanupReason::LaunchFailed)
                }
                _ => self
                    .session
                    .exec_outcome(ExecOutcome::Failed { errno })
                    .map_err(GuardianError::Lifecycle)?,
            },
            _ if worker.failure.is_some() => self.session.worker_failed(),
            _ if worker.error.is_some() => {
                self.session.fail(CleanupReason::WorkerObservationFailed)
            }
            (SessionPhase::Starting, Some(outcome)) if self.managed() || worker.exit.is_none() => {
                self.session
                    .exec_outcome(outcome)
                    .map_err(GuardianError::Lifecycle)?
            }
            _ if worker.exit.is_some()
                && !(self.managed() && self.phase() == SessionPhase::Running) =>
            {
                self.session.worker_exited()
            }
            _ => SessionAction::Noop,
        };
        self.perform(action, now_ms);
        if self.managed()
            && self.phase() == SessionPhase::Running
            && worker.cleanup == CleanupProgress::Complete
        {
            self.session.tree_exited();
        }
        match (self.phase(), worker.cleanup) {
            (SessionPhase::Closing | SessionPhase::CleanupPending, CleanupProgress::Complete) => {
                self.session
                    .cleanup_result(true)
                    .map_err(GuardianError::Lifecycle)?;
            }
            (SessionPhase::Closing, CleanupProgress::Pending { .. }) => {
                self.session
                    .cleanup_result(false)
                    .map_err(GuardianError::Lifecycle)?;
            }
            _ => {}
        }
        Ok(GuardianObservation {
            phase: self.phase(),
            cleanup_reason: self.session.cleanup_reason(),
            worker: self.worker.observation(),
        })
    }

    /// Incrementally sends Ready on this session's connection. Pending keeps
    /// the FD copies and byte offset here, leaving poll free to drive cleanup.
    pub fn deliver_ready(
        &mut self,
        now_ms: u64,
        budget: &mut IoBudget,
    ) -> Result<Poll<PrepareReadyFrame>, GuardianError> {
        self.poll(now_ms)?;
        if self.phase() == SessionPhase::AwaitingStart {
            return Err(GuardianError::ReadyAlreadyDelivered);
        }
        if self.phase() == SessionPhase::Prepared {
            self.queue_ready(now_ms)?;
        }
        if self.phase() != SessionPhase::DeliveringReady {
            return Err(GuardianError::NotPrepared);
        }
        match self.flush(now_ms, budget)? {
            Poll::Ready(ReplyKind::Ready) => Ok(Poll::Ready(
                self.ready_frame.ok_or(GuardianError::NotPrepared)?,
            )),
            _ => Ok(Poll::Pending),
        }
    }

    pub(super) fn queue_ready(&mut self, now_ms: u64) -> Result<(), GuardianError> {
        if self.pending.is_some() {
            return Err(GuardianError::ReplyPending);
        }
        self.session
            .begin_ready_delivery()
            .map_err(GuardianError::Lifecycle)?;
        let remaining = self.remaining_lease_ms(now_ms);
        let result = self.worker.ready(remaining, |frame, descriptors| {
            let frame = Payload::ready(frame, self.negotiated)?;
            self.pending = Some(PendingReply::new(
                self.connection,
                self.negotiated.limits(),
                ReplyKind::Ready,
                now_ms,
                frame,
                descriptors,
            )?);
            Ok(())
        });
        match result {
            Ok(frame) => {
                self.ready_frame = Some(frame);
                Ok(())
            }
            Err(error) => {
                self.fail(now_ms, CleanupReason::ReadyDeliveryFailed);
                Err(error)
            }
        }
    }

    pub(super) fn queue_reply(
        &mut self,
        kind: ReplyKind,
        now_ms: u64,
        frame: (lasper_guest_protocol::ControlFrameHeader, Payload),
    ) -> Result<(), GuardianError> {
        if self.pending.is_some() {
            return Err(GuardianError::ReplyPending);
        }
        self.pending = Some(PendingReply::new(
            self.connection,
            self.negotiated.limits(),
            kind,
            now_ms,
            frame,
            &[],
        )?);
        Ok(())
    }

    pub(super) fn flush(
        &mut self,
        now_ms: u64,
        budget: &mut IoBudget,
    ) -> Result<Poll<ReplyKind>, GuardianError> {
        let Some(reply) = self.pending.as_mut() else {
            return Ok(Poll::Pending);
        };
        match reply.advance(now_ms, budget) {
            Ok(Poll::Ready(kind)) => {
                self.pending.take();
                if kind == ReplyKind::Ready {
                    self.session
                        .ready_delivered()
                        .map_err(GuardianError::Lifecycle)?;
                    self.completed_ready = self.ready_frame;
                }
                Ok(Poll::Ready(kind))
            }
            Ok(Poll::Pending) => Ok(Poll::Pending),
            Err(error) => {
                let kind = reply.kind();
                self.pending.take();
                self.fail(
                    now_ms,
                    if kind == ReplyKind::Ready {
                        CleanupReason::ReadyDeliveryFailed
                    } else {
                        CleanupReason::ClientClosed
                    },
                );
                Err(error)
            }
        }
    }

    pub(super) fn fail(&mut self, now_ms: u64, reason: CleanupReason) {
        if reason == CleanupReason::ClientClosed {
            return self.connection_closed(now_ms, SessionConnection::Client);
        }
        let action = self.session.fail(reason);
        self.perform(action, now_ms);
    }

    pub(super) fn force_cleanup(&mut self, reason: CleanupReason) {
        self.session.fail(reason);
        if self
            .pending
            .as_ref()
            .is_some_and(|reply| reply.kind() == ReplyKind::Ready)
        {
            self.pending.take();
        }
        self.worker.force_cleanup();
    }

    /// Handles control EOF or broker-channel closure. The event loop retains this
    /// owner through Pending cleanup and releases it when poll reports Closed.
    pub fn connection_closed(&mut self, now_ms: u64, connection: SessionConnection) {
        let survives_disconnect = connection == SessionConnection::Client
            && self.managed()
            && matches!(self.phase(), SessionPhase::Starting | SessionPhase::Running);
        if !survives_disconnect {
            let action = self.session.connection_closed(connection);
            self.perform(action, now_ms);
        }
        if connection == SessionConnection::Client {
            self.pending.take();
        }
    }

    /// Releases the assigned worker and constructs StartAccepted. The caller
    /// sends that acknowledgment; exec evidence arrives separately through poll.
    pub fn start(
        &mut self,
        now_ms: u64,
        frame: StartFrame,
    ) -> Result<StartAcceptedFrame, GuardianError> {
        self.poll(now_ms)?;
        self.negotiated
            .validate_start(frame.request())
            .map_err(GuardianError::InvalidStart)?;
        self.worker.validate_start(frame.request())?;
        let execution_deadline_ms = frame
            .request()
            .execution_timeout_ms()
            .map(|timeout| {
                now_ms
                    .checked_add(timeout)
                    .ok_or(GuardianError::InvalidStart(
                        lasper_guest_protocol::SessionPayloadError::InvalidExecutionTimeout,
                    ))
            })
            .transpose()?;
        let execution_timeout =
            ExecutionTimeout::from_millis(frame.request().execution_timeout_ms());
        let request_id = frame.request_id();
        let token = PreparationControl::new(
            frame.request().broker_id(),
            frame.request().preparation_id(),
        );
        let decision = self
            .session
            .accept_start(now_ms, frame)
            .map_err(GuardianError::Lifecycle)?;
        let start = match decision {
            StartDecision::Accepted(start) => start,
            StartDecision::BeginCleanup(reason) => {
                self.perform(SessionAction::BeginCleanup(reason), now_ms);
                return Err(GuardianError::NotPrepared);
            }
        };
        self.execution_timeout = execution_timeout;
        if let Err(error) = self.worker.start(&start) {
            let action = self
                .session
                .exec_outcome(ExecOutcome::Unknown)
                .map_err(GuardianError::Lifecycle)?;
            self.perform(action, now_ms);
            return Err(error);
        }
        self.execution_deadline_ms = execution_deadline_ms;
        if self.managed() {
            let budget = if self.worker.is_pam_shell() {
                PAM_EXEC_CONFIRMATION_MS
            } else {
                EXEC_CONFIRMATION_MS
            };
            self.exec_confirmation_deadline_ms = Some(now_ms.saturating_add(budget));
        }
        Ok(StartAcceptedFrame::new(request_id, token))
    }

    pub fn control(
        &mut self,
        now_ms: u64,
        frame: PreparationControlFrame,
    ) -> Result<SessionAction, GuardianError> {
        self.poll(now_ms)?;
        let action = self
            .session
            .control(now_ms, frame)
            .map_err(GuardianError::Lifecycle)?;
        self.perform(action, now_ms);
        Ok(action)
    }

    /// Worker status and exit notification. Data endpoints belong to Ready.
    pub fn poll_descriptors(&self) -> [i32; 2] {
        self.worker.poll_descriptors()
    }

    fn perform(&mut self, action: SessionAction, now_ms: u64) {
        if let SessionAction::BeginCleanup(_) = action {
            if matches!(
                self.pending.as_ref().map(|reply| reply.kind()),
                Some(ReplyKind::Ready)
            ) {
                self.pending.take();
            }
            self.worker.begin_cleanup(now_ms);
        }
    }
}
