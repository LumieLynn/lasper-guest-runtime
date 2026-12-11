use super::*;
use lasper_guest_host_transport::{CleanupStatus, GuestFailure, GuestFailureStage};

fn completed(reason: ExitReason, status: ExitStatus) -> ExitReport {
    let execution = match reason {
        ExitReason::PreparationExpired
        | ExitReason::WorkerPreparationFailed
        | ExitReason::ReadyDeliveryFailed
        | ExitReason::Cancelled
        | ExitReason::LeaseExpired
        | ExitReason::WorkerExitedBeforeStart => ExecutionStatus::NotStarted,
        _ => ExecutionStatus::Started,
    };
    ExitReport::new(execution, Some(status), CleanupStatus::Complete, reason).unwrap()
}

#[test]
fn interrupted_start_preserves_a_known_exit_or_reports_uncertainty() {
    let submission = StartSubmission::Unconfirmed;
    let fast_exit = ExitReport::new(
        ExecutionStatus::Unknown,
        Some(ExitStatus::Exited(7)),
        CleanupStatus::Complete,
        ExitReason::WorkerExited,
    )
    .unwrap();
    assert_eq!(
        interrupted_start(
            exit_status(fast_exit),
            submission,
            Some(fast_exit.execution())
        )
        .unwrap(),
        7
    );
    let err =
        interrupted_start(Err(anyhow::anyhow!("lost connection")), submission, None).unwrap_err();
    let diagnostic = format!("{err:#}");
    assert!(diagnostic.contains("the command may have run"));
    assert!(diagnostic.contains("lost connection"));
}

#[test]
fn command_exit_codes_are_preserved() {
    for code in [0, 1, 7, 125, 126, 127, 255] {
        assert_eq!(
            exit_status(completed(
                ExitReason::WorkerExited,
                ExitStatus::Exited(code)
            ))
            .unwrap(),
            code
        );
    }
}

#[test]
fn command_signals_are_preserved() {
    for signal in [2, 9, 15] {
        assert_eq!(
            exit_status(completed(
                ExitReason::WorkerExited,
                ExitStatus::Signaled(signal)
            ))
            .unwrap(),
            128 + signal
        );
    }
}

#[test]
fn login_status_distinguishes_logout_from_supervisor_stop_and_exec_failure() {
    let launcher = LoginLauncherExit {
        status: ExitStatus::Exited(7),
        execution: ExecutionStatus::Started,
        reason: ExitReason::WorkerExited,
        failure: None,
    };
    assert_eq!(login_status(launcher).unwrap(), 7);

    let stopped = LoginLauncherExit {
        status: ExitStatus::Signaled(15),
        reason: ExitReason::SupervisorStopped,
        ..launcher
    };
    let error = login_status(stopped).unwrap_err();
    assert_eq!(error_status(&error), 125);
    assert!(error.to_string().contains("SupervisorStopped"));

    let failed = LoginLauncherExit {
        execution: ExecutionStatus::Failed {
            errno: libc::ENOENT,
        },
        reason: ExitReason::ExecFailed,
        ..launcher
    };
    assert_eq!(error_status(&login_status(failed).unwrap_err()), 127);
}

#[test]
fn reported_login_start_failures_use_the_same_exit_codes_as_relay_failures() {
    let id = "12".repeat(32).parse().unwrap();
    for (errno, code) in [
        (libc::ENOENT, 127),
        (libc::ENOTDIR, 127),
        (libc::EACCES, 126),
    ] {
        let report = ExitReport::new(
            ExecutionStatus::Failed { errno },
            Some(ExitStatus::Exited(126)),
            CleanupStatus::Complete,
            ExitReason::ExecFailed,
        )
        .unwrap();
        let error = LoginStartError::LaunchFailed { id, report }.into();
        assert_eq!(error_status(&error), code);
    }

    let report = completed(ExitReason::LeaseExpired, ExitStatus::Signaled(15));
    let error = LoginStartError::LaunchFailed { id, report }.into();
    assert_eq!(error_status(&error), 125);
}

#[test]
fn commands_that_exit_before_exec_can_be_observed_keep_their_status() {
    for status in [
        ExitStatus::Exited(0),
        ExitStatus::Exited(7),
        ExitStatus::Signaled(9),
    ] {
        let report = ExitReport::new(
            ExecutionStatus::Unknown,
            Some(status),
            CleanupStatus::Complete,
            ExitReason::WorkerExited,
        )
        .unwrap();
        let expected = match status {
            ExitStatus::Exited(code) => code,
            ExitStatus::Signaled(signal) => 128 + signal,
        };
        assert_eq!(exit_status(report).unwrap(), expected);
    }
}

#[test]
fn timeout_is_not_mistaken_for_a_command_exit() {
    for status in [
        ExitStatus::Exited(0),
        ExitStatus::Signaled(15),
        ExitStatus::Signaled(9),
    ] {
        let error = exit_status(completed(ExitReason::ExecutionTimedOut, status))
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeded its execution deadline"));
        assert!(error.contains("ExecutionTimedOut"));
    }
}

#[test]
fn session_failures_are_not_mistaken_for_successful_commands() {
    for reason in [
        ExitReason::PreparationExpired,
        ExitReason::WorkerPreparationFailed,
        ExitReason::WorkerObservationFailed,
        ExitReason::ClockFailed,
        ExitReason::ReadyDeliveryFailed,
        ExitReason::Cancelled,
        ExitReason::LeaseExpired,
        ExitReason::ClientClosed,
        ExitReason::BrokerExited,
        ExitReason::WorkerExitedBeforeStart,
        ExitReason::SupervisorStopped,
    ] {
        assert!(exit_status(completed(reason, ExitStatus::Exited(0))).is_err());
    }
}

#[test]
fn exec_failures_and_unknown_start_have_distinct_cli_statuses() {
    for (execution, reason, expected) in [
        (
            ExecutionStatus::Failed {
                errno: libc::ENOENT,
            },
            ExitReason::ExecFailed,
            127,
        ),
        (
            ExecutionStatus::Failed {
                errno: libc::ENOTDIR,
            },
            ExitReason::ExecFailed,
            127,
        ),
        (
            ExecutionStatus::Failed {
                errno: libc::EACCES,
            },
            ExitReason::ExecFailed,
            126,
        ),
        (
            ExecutionStatus::Failed {
                errno: libc::ENOEXEC,
            },
            ExitReason::ExecFailed,
            126,
        ),
        (
            ExecutionStatus::Unknown,
            ExitReason::StartOutcomeUnknown,
            125,
        ),
    ] {
        let report = ExitReport::new(
            execution,
            Some(ExitStatus::Exited(126)),
            CleanupStatus::Complete,
            reason,
        )
        .unwrap();
        let error = exit_status(report).unwrap_err().context("execution ID");
        assert_eq!(error_status(&error), expected);

        let detached = match execution {
            ExecutionStatus::Failed { errno } => DetachedLaunchError::ExecFailed(errno),
            _ => DetachedLaunchError::TimedOut,
        };
        let error = anyhow::Error::new(detached).context("execution ID");
        assert_eq!(error_status(&error), expected);
    }
}

#[test]
fn incomplete_cleanup_remains_an_error() {
    let report = ExitReport::new(
        ExecutionStatus::Started,
        Some(ExitStatus::Exited(0)),
        CleanupStatus::Pending { errno: Some(13) },
        ExitReason::WorkerExited,
    )
    .unwrap();
    assert!(exit_status(report).is_err());
}

#[test]
fn setup_failure_diagnostic_keeps_the_stage_and_errno() {
    let report = ExitReport::new(
        ExecutionStatus::NotStarted,
        Some(ExitStatus::Exited(78)),
        CleanupStatus::Complete,
        ExitReason::WorkerPreparationFailed,
    )
    .unwrap()
    .with_failure(Some(
        GuestFailure::new(GuestFailureStage::HomeDirectory, 2).unwrap(),
    ))
    .unwrap();
    let diagnostic = exit_status(report).unwrap_err().to_string();
    assert!(diagnostic.contains("HomeDirectory"));
    assert!(diagnostic.contains("errno: 2"));
}
