//! Translate guardian observations into host replies and broker status updates.

use super::super::{
    CleanupProgress, CleanupReason, ExecOutcome, GuardianError, GuardianObservation, SessionPhase,
    WorkerExit, WorkerProcessObservation,
};
use lasper_guest_protocol::{
    managed::{Launch, Status, Tree},
    CleanupStatus, ExecutionStatus, ExitReason, ExitReport, ExitStatus, GuestErrorCode,
    GuestFailure, GuestFailureStage, PreparationId,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PrepareError {
    pub code: GuestErrorCode,
    pub errno: Option<i32>,
    pub stage: Option<GuestFailureStage>,
}

pub(super) fn prepare_error(
    reason: CleanupReason,
    worker: WorkerProcessObservation,
) -> PrepareError {
    // Cleanup may subsequently record a worker failure. Keep the reason that
    // ended preparation instead of reporting that secondary failure as its cause.
    let (code, errno, stage) = match reason {
        CleanupReason::PreparationExpired | CleanupReason::LeaseExpired => {
            (GuestErrorCode::Expired, None, None)
        }
        CleanupReason::WorkerExitedBeforeStart => {
            (GuestErrorCode::WorkerExitedBeforeStart, None, None)
        }
        _ => match (worker.failure, worker.error) {
            (Some(failure), _) if reason == CleanupReason::WorkerPreparationFailed => (
                GuestErrorCode::System,
                Some(failure.errno),
                Some(failure.stage),
            ),
            (_, Some(GuardianError::System { errno, .. }))
                if matches!(
                    reason,
                    CleanupReason::WorkerPreparationFailed | CleanupReason::WorkerObservationFailed
                ) =>
            {
                (GuestErrorCode::System, Some(errno), None)
            }
            _ => (GuestErrorCode::Unavailable, None, None),
        },
    };
    PrepareError { code, errno, stage }
}

const fn exit_reason(reason: CleanupReason) -> ExitReason {
    match reason {
        CleanupReason::PreparationExpired => ExitReason::PreparationExpired,
        CleanupReason::WorkerPreparationFailed => ExitReason::WorkerPreparationFailed,
        CleanupReason::WorkerObservationFailed => ExitReason::WorkerObservationFailed,
        CleanupReason::ClockFailed => ExitReason::ClockFailed,
        CleanupReason::ReadyDeliveryFailed => ExitReason::ReadyDeliveryFailed,
        CleanupReason::Cancelled => ExitReason::Cancelled,
        CleanupReason::LeaseExpired => ExitReason::LeaseExpired,
        CleanupReason::ClientClosed => ExitReason::ClientClosed,
        CleanupReason::BrokerExited => ExitReason::BrokerExited,
        CleanupReason::WorkerExitedBeforeStart => ExitReason::WorkerExitedBeforeStart,
        CleanupReason::WorkerExited => ExitReason::WorkerExited,
        CleanupReason::ExecFailed { .. } => ExitReason::ExecFailed,
        CleanupReason::LaunchFailed => ExitReason::LaunchFailed,
        CleanupReason::StartOutcomeUnknown => ExitReason::StartOutcomeUnknown,
        CleanupReason::SupervisorStopped => ExitReason::SupervisorStopped,
        CleanupReason::ExecutionTimedOut => ExitReason::ExecutionTimedOut,
    }
}

/// Interprets one guardian poll for the client's exit report and the broker's
/// managed status. Their views of the primary process and cleanup cause agree.
pub(super) struct ExecutionReports<'a> {
    pub(super) observation: &'a GuardianObservation,
    execution: ExecutionStatus,
    primary_exit: Option<ExitStatus>,
    reason: Option<ExitReason>,
}

impl<'a> ExecutionReports<'a> {
    pub(super) fn new(observation: &'a GuardianObservation) -> Self {
        let execution = match observation.worker.exec {
            Some(ExecOutcome::Started) => ExecutionStatus::Started,
            Some(ExecOutcome::Failed { errno }) => ExecutionStatus::Failed { errno },
            Some(ExecOutcome::Unknown) => ExecutionStatus::Unknown,
            None if observation.phase == SessionPhase::Starting => ExecutionStatus::Starting,
            // Cleanup can begin after Start was submitted but before exec is confirmed.
            None if observation.worker.start_requested => ExecutionStatus::Unknown,
            None => ExecutionStatus::NotStarted,
        };
        let primary_exit = observation.worker.exit.map(|exit| match exit {
            WorkerExit::Exited(code) => ExitStatus::Exited(code as u8),
            WorkerExit::Signaled(signal) => ExitStatus::Signaled(signal as u8),
        });
        Self {
            observation,
            execution,
            primary_exit,
            reason: observation.cleanup_reason.map(exit_reason),
        }
    }

    pub(super) fn managed_status(
        &self,
        preparation: PreparationId,
        kind: lasper_guest_protocol::managed::ManagedKind,
    ) -> Status {
        let launch = match self.execution {
            ExecutionStatus::NotStarted => Launch::Preparing,
            ExecutionStatus::Starting => Launch::Starting,
            ExecutionStatus::Started => Launch::Started,
            ExecutionStatus::Failed { errno } => Launch::Failed(errno),
            ExecutionStatus::Unknown => Launch::Unknown,
        };
        // A detached primary can be reaped while its descendants are still running.
        let tree = match self.observation.phase {
            SessionPhase::Closed => Tree::Complete,
            SessionPhase::Closing | SessionPhase::CleanupPending => Tree::Stopping,
            _ => Tree::Active,
        };
        Status {
            preparation,
            kind,
            launch,
            primary: self.primary_exit,
            tree,
            reason: self.reason,
        }
    }

    pub(super) fn exit_report(&self) -> Result<Option<ExitReport>, GuardianError> {
        let Some(reason) = self.reason else {
            return Ok(None);
        };
        let cleanup = match self.observation.worker.cleanup {
            CleanupProgress::NotStarted | CleanupProgress::Terminating => CleanupStatus::InProgress,
            CleanupProgress::Pending { errno } => CleanupStatus::Pending { errno },
            CleanupProgress::Complete => CleanupStatus::Complete,
        };
        let report = ExitReport::new(self.execution, self.primary_exit, cleanup, reason)
            .map_err(|_| GuardianError::ReplyEncoding)?;
        // Optional failure details must not suppress the primary exit facts.
        let failure = if matches!(
            reason,
            ExitReason::WorkerPreparationFailed | ExitReason::ExecFailed | ExitReason::LaunchFailed
        ) {
            self.observation
                .worker
                .failure
                .and_then(|failure| GuestFailure::new(failure.stage, failure.errno).ok())
        } else {
            None
        };
        Ok(Some(report.with_failure(failure).unwrap_or(report)))
    }

    pub(super) fn terminal_exit_report(&self) -> Result<Option<ExitReport>, GuardianError> {
        if self.reason.is_none()
            && self.execution == ExecutionStatus::Started
            && self.primary_exit.is_some()
        {
            return ExitReport::new(
                self.execution,
                self.primary_exit,
                CleanupStatus::Draining,
                ExitReason::WorkerExited,
            )
            .map(Some)
            .map_err(|_| GuardianError::ReplyEncoding);
        }
        self.exit_report()
    }
}

#[cfg(test)]
#[path = "../../../tests/control/report.rs"]
mod tests;
