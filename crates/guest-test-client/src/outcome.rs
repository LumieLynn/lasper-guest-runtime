use anyhow::{bail, Context, Result};
use lasper_guest_host_transport::{
    Completion, DetachedLaunchError, ExecutionStatus, ExitReason, ExitReport, ExitStatus,
    LoginLauncherExit, LoginStartError, StartSubmission,
};

#[derive(Debug)]
pub struct ExecFailure(pub i32);

impl std::fmt::Display for ExecFailure {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            output,
            "guest command could not be executed: {}",
            std::io::Error::from_raw_os_error(self.0)
        )
    }
}

impl std::error::Error for ExecFailure {}

pub fn error_status(error: &anyhow::Error) -> u8 {
    let exec_errno = error
        .downcast_ref::<ExecFailure>()
        .map(|failure| failure.0)
        .or_else(|| match error.downcast_ref::<DetachedLaunchError>() {
            Some(DetachedLaunchError::ExecFailed(errno)) => Some(*errno),
            _ => None,
        })
        .or_else(|| match error.downcast_ref::<LoginStartError>() {
            Some(LoginStartError::LaunchFailed { report, .. }) => match report.execution() {
                ExecutionStatus::Failed { errno } => Some(errno),
                _ => None,
            },
            _ => None,
        });
    match exec_errno {
        Some(libc::ENOENT | libc::ENOTDIR) => 127,
        Some(_) => 126,
        None => 125,
    }
}

pub fn interrupted_start(
    status: Result<u8>,
    submission: StartSubmission,
    execution: Option<ExecutionStatus>,
) -> Result<u8> {
    match (submission, execution) {
        (
            StartSubmission::Unconfirmed,
            None | Some(ExecutionStatus::Starting | ExecutionStatus::Unknown),
        ) => {
            status.context("Start was interrupted before acknowledgement; the command may have run")
        }
        _ => status,
    }
}

pub fn completion_status(completion: Completion) -> Result<u8> {
    if let Some(error) = completion.error {
        bail!("session observation failed: {error}");
    }
    exit_status(
        completion
            .report
            .context("session ended without a final exit report")?,
    )
}

pub fn login_status(launcher: LoginLauncherExit) -> Result<u8> {
    if launcher.reason == ExitReason::WorkerExited {
        return Ok(status_code(launcher.status));
    }
    Err(exit_error(launcher.reason, launcher.execution, launcher))
}

fn exit_status(report: ExitReport) -> Result<u8> {
    if let Some(status) = report.command_exit() {
        return Ok(status_code(status));
    }
    Err(exit_error(report.reason(), report.execution(), report))
}

fn exit_error(
    reason: ExitReason,
    execution: ExecutionStatus,
    observation: impl std::fmt::Debug,
) -> anyhow::Error {
    if let (ExitReason::ExecFailed, ExecutionStatus::Failed { errno }) = (reason, execution) {
        return ExecFailure(errno).into();
    }
    let failure = match reason {
        ExitReason::WorkerExited => "guest command exit could not be confirmed",
        ExitReason::PreparationExpired => "guest preparation expired",
        ExitReason::WorkerPreparationFailed => "guest process setup failed",
        ExitReason::WorkerObservationFailed => "guest process observation failed",
        ExitReason::ClockFailed => "guest session clock failed",
        ExitReason::ReadyDeliveryFailed => "guest readiness response could not be delivered",
        ExitReason::Cancelled => "guest command was cancelled",
        ExitReason::LeaseExpired => "guest preparation lease expired",
        ExitReason::ClientClosed => "guest control connection closed",
        ExitReason::BrokerExited => "guest broker exited",
        ExitReason::WorkerExitedBeforeStart => "guest worker exited before Start",
        ExitReason::ExecFailed => "guest command could not be executed",
        ExitReason::StartOutcomeUnknown => "guest command start outcome is unknown",
        ExitReason::SupervisorStopped => "guest session supervisor was stopped",
        ExitReason::ExecutionTimedOut => "guest command exceeded its execution deadline",
    };
    anyhow::anyhow!("{failure}: {observation:?}")
}

fn status_code(status: ExitStatus) -> u8 {
    match status {
        ExitStatus::Exited(code) => code,
        ExitStatus::Signaled(signal) => 128 + signal,
    }
}

#[cfg(test)]
#[path = "../tests/outcome.rs"]
mod tests;
