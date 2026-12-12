use core::task::Poll;
use lasper_guest_protocol::{
    CleanupStatus, ErrorFrame, ExitFrame, ExitReport, GuestErrorCode, GuestOperation,
    PreparationId, PrepareRequestFrame, WireSessionPhase, CONTROL_FRAME_HEADER_BYTES,
};

use crate::linux::uapi::{
    errno::{EAGAIN, ECONNRESET, EINTR, EPIPE},
    poll::{POLLERR, POLLHUP, POLLIN, POLLOUT, POLLRDHUP},
};
use crate::transport::{IoBudget, TransportError, IO_BYTES_PER_TURN};

use super::super::error::SystemResultExt;
use super::super::reply::{Payload, ReplyKind};
use super::super::{
    CleanupReason, GuardianContext, GuardianError, GuardianObservation, SessionConnection,
    SessionGuardian, SessionPhase, SupervisorStatus,
};
use super::input::{Input, InputProgress};
use super::managed::Managed;
use super::report::ExecutionReports;
use crate::linux::{self, PollFd};

const MAX_EXIT_PAYLOAD_BYTES: usize = 4096;
const LOGIN_SLAVE_REOPEN_POLL_MS: u64 = 100;
// Allow enough nonblocking turns for a maximum-size reply and exit report.
const CLOCK_FAILURE_FLUSH_TURNS: usize =
    2 * (MAX_EXIT_PAYLOAD_BYTES + CONTROL_FRAME_HEADER_BYTES).div_ceil(IO_BYTES_PER_TURN);

// Wire ordering is committed when a complete reply has been sent. Worker state
// may already have advanced, so it remains with SessionGuardian during partial I/O.
struct ControlLoop<'context, 'request> {
    context: &'context GuardianContext,
    request: &'request PrepareRequestFrame<'request>,
    preparation: PreparationId,
    input: Option<Input<'context>>,
    wire: lasper_guest_protocol::WireSessionState,
    sending_reply: Option<(u64, GuestOperation, lasper_guest_protocol::WireReply)>,
    reported: Option<ExitReport>,
    terminal_drain: TerminalDrain,
    prepare_rejected: bool,
    failure: Option<GuardianError>,
}

#[derive(Clone, Copy)]
enum TerminalDrain {
    Attached,
    Draining { retry_at: Option<u64> },
    Unavailable,
}

pub(super) fn run<'request>(
    context: &GuardianContext,
    request: &'request PrepareRequestFrame<'request>,
    preparation: PreparationId,
    guardian: &mut SessionGuardian<'_, '_>,
    wire: lasper_guest_protocol::WireSessionState,
) -> Result<(), GuardianError> {
    ControlLoop {
        context,
        request,
        preparation,
        input: None,
        wire,
        sending_reply: None,
        reported: None,
        terminal_drain: TerminalDrain::Attached,
        prepare_rejected: false,
        failure: None,
    }
    .drive(guardian, linux::monotonic_ms)
}

impl ControlLoop<'_, '_> {
    fn drive(
        mut self,
        guardian: &mut SessionGuardian<'_, '_>,
        mut clock: impl FnMut() -> Result<u64, i32>,
    ) -> Result<(), GuardianError> {
        let mut last_now = self.context.hello_completed_at_ms();
        let mut managed = Managed::for_prepare(self.request.request())?;
        loop {
            let now = match clock().context("read guardian session clock") {
                Ok(now) => now,
                Err(error) => {
                    return self.finish_without_clock(guardian, last_now, error, managed.as_mut());
                }
            };
            last_now = now;
            let supervisor_alive = self.supervise(guardian, now);
            if !self.context.connection().can_continue()
                && self.wire.phase() != WireSessionPhase::ConnectionClosed
            {
                self.close_connection(guardian, now);
            }
            let observation = match guardian.poll(now) {
                Ok(observation) => observation,
                Err(error) => {
                    guardian.fail(now, CleanupReason::WorkerObservationFailed);
                    self.fail(guardian, now, error);
                    continue;
                }
            };
            if self
                .input_deadline(guardian)
                .is_some_and(|deadline| now >= deadline)
            {
                self.fail(guardian, now, GuardianError::ControlExpired);
            }
            let reports = ExecutionReports::new(&observation);
            let mut report_pending = false;
            let mut waiting_for_registration = false;
            if let Some(managed) = &mut managed {
                let registered = self.context.registered();
                // The host must be able to inspect the execution as soon as it
                // receives PrepareReady and learns the ID.
                waiting_for_registration =
                    !registered && observation.phase == SessionPhase::Prepared;
                if supervisor_alive || registered {
                    match managed.publish(
                        self.context,
                        &reports,
                        self.preparation,
                        guardian.execution_timeout(),
                    ) {
                        Ok(published) => report_pending = !published,
                        Err(error) if supervisor_alive => {
                            guardian.fail(now, CleanupReason::BrokerExited);
                            self.fail(guardian, now, error);
                        }
                        Err(_) => {}
                    }
                }
            }
            let mut budget = IoBudget::new();
            if !waiting_for_registration
                && !report_pending
                && self.context.connection().can_continue()
            {
                match self.advance(guardian, &reports, now, &mut budget) {
                    Ok(true) => return self.result(),
                    Ok(false) => {}
                    // The peer can close between POLLOUT and sendmsg, or
                    // reset the stream while a reply is still pending.
                    Err(GuardianError::Control(TransportError::Syscall(EPIPE | ECONNRESET))) => {
                        self.close_connection(guardian, now);
                    }
                    Err(error) => self.fail(guardian, now, error),
                }
            }
            if guardian.phase() == SessionPhase::Closed
                && !report_pending
                && (!self.context.connection().can_continue()
                    || (self.prepare_rejected && !guardian.has_reply()))
            {
                return self.result();
            }
            let deadline = [guardian.next_deadline_ms(), self.input_deadline(guardian)]
                .into_iter()
                .flatten()
                .min();
            let broker_writable = report_pending
                && managed
                    .as_ref()
                    .is_some_and(|managed| managed.can_publish(self.context));
            // A reply write may have discovered the disconnect in this turn.
            // Take over before sleeping, even if no child event is pending.
            if !self.context.connection().can_continue() {
                if let Some(master) = guardian.managed_terminal() {
                    self.drain_terminal(master, now);
                }
            }
            if let Err(error) = self.wait(
                guardian,
                observation.phase,
                supervisor_alive,
                now,
                deadline,
                broker_writable,
            ) {
                self.fail(guardian, now, error);
            }
        }
    }

    fn drain_terminal(&mut self, terminal: &linux::Descriptor, now: u64) {
        match self.terminal_drain {
            TerminalDrain::Attached => {
                // The exported master shares file status flags with this copy.
                // Restore nonblocking I/O once the guardian takes over reading.
                if let Err(error) = terminal.nonblocking().context("take over login terminal") {
                    self.failure.get_or_insert(error);
                    self.terminal_drain = TerminalDrain::Unavailable;
                    return;
                }
            }
            TerminalDrain::Draining { retry_at } if retry_at.is_some_and(|at| now < at) => return,
            TerminalDrain::Unavailable => return,
            TerminalDrain::Draining { .. } => {}
        }
        // One read per turn leaves time for broker requests and child reaping.
        let retry_at = match terminal.read(&mut [0; 4096]) {
            Ok(1..) | Err(EAGAIN) => None,
            _ => Some(now.saturating_add(LOGIN_SLAVE_REOPEN_POLL_MS)),
        };
        self.terminal_drain = TerminalDrain::Draining { retry_at };
    }

    fn input_deadline(&self, guardian: &SessionGuardian<'_, '_>) -> Option<u64> {
        if guardian.accepts_commands() {
            self.input.as_ref().and_then(Input::deadline_ms)
        } else {
            // Keep a partial reader alive through cleanup and Exit delivery.
            // Dropping it now would poison the connection; its deadline no longer applies.
            None
        }
    }

    fn finish_without_clock(
        &mut self,
        guardian: &mut SessionGuardian<'_, '_>,
        last_now: u64,
        error: GuardianError,
        mut managed: Option<&mut Managed>,
    ) -> Result<(), GuardianError> {
        // Clock failure makes grace and reply deadlines unusable. Force cleanup
        // and allow a bounded exit-report attempt without reading another command.
        self.failure.get_or_insert(error);
        guardian.force_cleanup(CleanupReason::ClockFailed);
        let mut first_observation = true;
        loop {
            match guardian.poll(last_now) {
                Ok(observation) => {
                    let closed = observation.phase == SessionPhase::Closed;
                    if first_observation || closed {
                        let reports = ExecutionReports::new(&observation);
                        self.report_without_clock(guardian, &reports, last_now);
                        if closed {
                            if let Some(managed) = &mut managed {
                                let _ = managed.publish(
                                    self.context,
                                    &reports,
                                    self.preparation,
                                    guardian.execution_timeout(),
                                );
                            }
                            self.close_connection(guardian, last_now);
                            return self.result();
                        }
                        first_observation = false;
                    }
                }
                Err(_) => guardian.force_cleanup(CleanupReason::ClockFailed),
            }
            let [status, pidfd] = guardian.poll_descriptors();
            let _ = linux::poll(&mut [PollFd::new(status), PollFd::new(pidfd)], Some(10));
        }
    }

    fn report_without_clock(
        &mut self,
        guardian: &mut SessionGuardian<'_, '_>,
        reports: &ExecutionReports<'_>,
        last_now: u64,
    ) {
        if !self.context.connection().can_continue() {
            return;
        }
        // Keep the last valid timestamp in replies. A fixed turn budget bounds
        // retries because no send deadline can be checked.
        for _ in 0..CLOCK_FAILURE_FLUSH_TURNS {
            let mut budget = IoBudget::new();
            match self.advance(guardian, reports, last_now, &mut budget) {
                Ok(true) => return,
                Ok(false) if !guardian.has_reply() => return,
                Ok(false) if !budget.available() => continue,
                _ => break,
            }
        }
        self.close_connection(guardian, last_now);
    }

    fn supervise(&mut self, guardian: &mut SessionGuardian<'_, '_>, now: u64) -> bool {
        match self.context.supervisor_status() {
            Ok(SupervisorStatus::Alive) => return true,
            Ok(SupervisorStatus::BrokerDisconnected) => {
                guardian.connection_closed(now, SessionConnection::Broker)
            }
            Ok(SupervisorStatus::Stopped(_)) => {
                guardian.connection_closed(now, SessionConnection::Supervisor)
            }
            Err(error) => {
                guardian.connection_closed(now, SessionConnection::Supervisor);
                self.fail(guardian, now, error);
            }
        }
        false
    }

    fn fail(&mut self, guardian: &mut SessionGuardian<'_, '_>, now: u64, error: GuardianError) {
        self.failure.get_or_insert(error);
        self.close_connection(guardian, now);
    }

    fn close_connection(&mut self, guardian: &mut SessionGuardian<'_, '_>, now: u64) {
        let connection = self.context.connection();
        if connection.can_continue() {
            connection.poison();
        }
        self.wire.disconnect();
        self.input.take();
        self.sending_reply.take();
        guardian.connection_closed(now, SessionConnection::Client);
    }

    fn result(&self) -> Result<(), GuardianError> {
        self.failure.map_or(Ok(()), Err)
    }

    fn advance(
        &mut self,
        guardian: &mut SessionGuardian<'_, '_>,
        reports: &ExecutionReports<'_>,
        now: u64,
        budget: &mut IoBudget,
    ) -> Result<bool, GuardianError> {
        let report = if guardian.completed_ready().is_none() {
            None
        } else if self.request.request().has_managed_terminal() {
            reports.terminal_exit_report()?
        } else {
            reports.exit_report()?
        };
        // Send any queued command reply before reporting exit. A launcher can
        // exit before StartAccepted is sent, with no child event left to wake us.
        loop {
            if !guardian.has_reply() {
                self.queue_reply(guardian, reports.observation, report, now)?;
            }
            match guardian.flush(now, budget)? {
                Poll::Ready(kind) => {
                    self.reply_sent(kind)?;
                    if kind == ReplyKind::Exit(CleanupStatus::Complete) {
                        self.wire.disconnect();
                        return Ok(true);
                    }
                    if report.is_some() {
                        continue;
                    }
                    break;
                }
                _ => break,
            }
        }
        if !guardian.has_reply() && !self.prepare_rejected && guardian.accepts_commands() {
            let reader = match self.input.take() {
                Some(reader) => reader,
                None => Input::new(self.context.connection())?,
            };
            match reader.advance(now, budget)? {
                InputProgress::Disconnected => self.close_connection(guardian, now),
                InputProgress::Pending(reader) => self.input = Some(reader),
                InputProgress::Complete(frame) => {
                    self.sending_reply = super::dispatch::dispatch(
                        guardian,
                        self.request,
                        self.preparation,
                        &mut self.wire,
                        frame,
                        now,
                    )?
                }
            }
        }
        Ok(false)
    }

    fn reply_sent(&mut self, kind: ReplyKind) -> Result<(), GuardianError> {
        use lasper_guest_protocol::WireReply;
        match kind {
            ReplyKind::Ready => self.wire.reply(
                self.request.request_id(),
                GuestOperation::Prepare,
                WireReply::Ready,
            ),
            ReplyKind::Command => match self.sending_reply.take() {
                Some((id, operation, reply)) => self.wire.reply(id, operation, reply),
                None => Ok(()), // An unregistered request was rejected without changing the session.
            },
            ReplyKind::Exit(cleanup) => self.wire.exit(self.request.request_id(), cleanup),
        }
        .map_err(|_| GuardianError::InvalidStatus)
    }

    fn queue_reply(
        &mut self,
        guardian: &mut SessionGuardian<'_, '_>,
        observation: &GuardianObservation,
        report: Option<ExitReport>,
        now: u64,
    ) -> Result<(), GuardianError> {
        if observation.phase == SessionPhase::Prepared {
            return guardian.queue_ready(now);
        }
        if guardian.completed_ready().is_none() {
            return match observation.cleanup_reason {
                Some(reason) => self.reject_prepare(guardian, reason, observation, now),
                None => Ok(()),
            };
        }
        let Some(report) = report else {
            return Ok(());
        };
        if self.reported == Some(report) {
            return Ok(());
        }
        let exit = ExitFrame::new(self.request, self.preparation, report)
            .map_err(|_| GuardianError::ReplyEncoding)?;
        let capacity = (self
            .context
            .negotiated_limits()
            .get()
            .max_control_frame_bytes() as usize)
            .min(MAX_EXIT_PAYLOAD_BYTES);
        let payload = Payload::encode(capacity, |bytes| {
            self.context
                .negotiated_protocol()
                .encode_exit(&exit, bytes)
                .map_err(GuardianError::SessionFrame)
        })?;
        guardian.queue_reply(ReplyKind::Exit(report.cleanup()), now, payload)?;
        self.reported = Some(report);
        Ok(())
    }

    fn reject_prepare(
        &mut self,
        guardian: &mut SessionGuardian<'_, '_>,
        reason: CleanupReason,
        observation: &GuardianObservation,
        now: u64,
    ) -> Result<(), GuardianError> {
        if self.prepare_rejected {
            return Ok(());
        }
        let failure = match (reason, self.failure) {
            (CleanupReason::ClockFailed, Some(GuardianError::System { errno, .. })) => {
                super::report::PrepareError {
                    code: GuestErrorCode::System,
                    errno: Some(errno),
                    stage: None,
                }
            }
            _ => super::report::prepare_error(reason, observation.worker),
        };
        let error = ErrorFrame::new(
            self.request.request_id(),
            self.request.broker_id(),
            None,
            GuestOperation::Prepare,
            failure.code,
            failure.errno,
        )
        .and_then(|error| error.with_stage(failure.stage))
        .map_err(|_| GuardianError::ReplyEncoding)?;
        let payload = Payload::encode(4096, |bytes| {
            self.context
                .negotiated_protocol()
                .encode_error(&error, bytes)
                .map_err(GuardianError::SessionFrame)
        })?;
        guardian.queue_reply(ReplyKind::Command, now, payload)?;
        self.sending_reply = Some((
            self.request.request_id(),
            GuestOperation::Prepare,
            lasper_guest_protocol::WireReply::Rejected,
        ));
        self.prepare_rejected = true;
        Ok(())
    }

    fn wait(
        &self,
        guardian: &SessionGuardian<'_, '_>,
        observed_phase: SessionPhase,
        supervisor_alive: bool,
        now: u64,
        deadline: Option<u64>,
        broker_writable: bool,
    ) -> Result<(), GuardianError> {
        // Dispatch can observe worker exit and complete cleanup after the
        // earlier poll. Rebuild the reply from that new state before waiting;
        // a Closed worker has no remaining FD or deadline to wake this loop.
        if guardian.phase() != observed_phase {
            return Ok(());
        }
        if deadline.is_some_and(|deadline| deadline <= now) {
            return Ok(());
        }
        let [control, broker, signals] = self.context.poll_descriptors();
        let [status, pidfd] = guardian.poll_descriptors();
        let connected = self.context.connection().can_continue();
        let (terminal, retry) = match self.terminal_drain {
            // HUP stays ready while the slave is closed. Disarm the master
            // until the retry deadline so login's reopen does not spin the loop.
            TerminalDrain::Draining { retry_at: Some(at) } if now < at => (-1, Some(at)),
            TerminalDrain::Draining { .. } => (
                guardian
                    .managed_terminal()
                    .map_or(-1, linux::Descriptor::raw),
                None,
            ),
            TerminalDrain::Attached | TerminalDrain::Unavailable => (-1, None),
        };
        let deadline = [deadline, retry].into_iter().flatten().min();
        let mut descriptors = [
            PollFd::new(if connected { control } else { -1 }),
            PollFd::new(if supervisor_alive || broker_writable {
                broker
            } else {
                -1
            }),
            PollFd::new(if supervisor_alive { signals } else { -1 }),
            PollFd::new(status),
            PollFd::new(pidfd),
            PollFd::new(terminal),
        ];
        descriptors[1].events = (if supervisor_alive { POLLIN } else { 0 })
            | (if broker_writable { POLLOUT } else { 0 });
        descriptors[0].events = (if guardian.has_reply() {
            POLLOUT
        } else if guardian.accepts_commands() {
            POLLIN
        } else {
            0
        }) | POLLRDHUP;
        match linux::poll(
            &mut descriptors,
            deadline.map(|deadline| deadline.saturating_sub(now)),
        ) {
            Err(EINTR) => Ok(()),
            Err(errno) => Err(GuardianError::System {
                operation: "wait for guardian session",
                errno,
            }),
            Ok(_) if descriptors[0].returned & (POLLHUP | POLLERR | POLLRDHUP) != 0 => {
                self.context.connection().poison();
                Ok(())
            }
            Ok(_) => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/control/driver_failures.rs"]
mod failure_tests;

#[cfg(test)]
#[path = "../../../tests/control/wait.rs"]
mod wait_tests;
