use super::*;
use crate::{
    CleanupStatus, ExecutionStatus, ExitReason, ExitStatus, GuestFailure, GuestFailureStage,
    StartSubmission,
};
use std::{future::Future, task::Poll};

const ID: ExecutionId = ExecutionId {
    broker: lasper_guest_protocol::BrokerId::new([1; 16]),
    preparation: lasper_guest_protocol::PreparationId::new([2; 16]),
};

#[test]
fn start_preserves_a_lease_expiry_report_even_before_submission() {
    let report = ExitReport::new(
        ExecutionStatus::NotStarted,
        None,
        CleanupStatus::InProgress,
        ExitReason::LeaseExpired,
    )
    .unwrap();
    for (outcome, observed) in [
        (Ok(StartOutcome::Reported(report)), None),
        (Ok(StartOutcome::Accepted), Some(report)),
        (
            Err(StartError::NotSubmitted(BrokerSessionError::DriverStopped)),
            Some(report),
        ),
    ] {
        assert_eq!(start_report(ID, outcome, observed).unwrap(), Some(report));
    }
}

#[test]
fn start_preserves_exec_failure_details() {
    let report = ExitReport::new(
        ExecutionStatus::Failed {
            errno: libc::ENOENT,
        },
        Some(ExitStatus::Exited(126)),
        CleanupStatus::Complete,
        ExitReason::ExecFailed,
    )
    .unwrap()
    .with_failure(Some(
        GuestFailure::new(GuestFailureStage::Exec, libc::ENOENT).unwrap(),
    ))
    .unwrap();
    assert_eq!(
        start_report(ID, Ok(StartOutcome::Reported(report)), None).unwrap(),
        Some(report)
    );
}

#[test]
fn start_separates_an_early_launcher_exit_from_interactive_acceptance() {
    assert_eq!(
        start_report(ID, Ok(StartOutcome::Accepted), None).unwrap(),
        None
    );
    for execution in [ExecutionStatus::Started, ExecutionStatus::Unknown] {
        let report = ExitReport::new(
            execution,
            Some(ExitStatus::Exited(7)),
            CleanupStatus::Complete,
            ExitReason::WorkerExited,
        )
        .unwrap();
        for (outcome, observed) in [
            (Ok(StartOutcome::Reported(report)), None),
            (Ok(StartOutcome::Accepted), Some(report)),
        ] {
            assert_eq!(start_report(ID, outcome, observed).unwrap(), Some(report));
        }
    }
}

#[test]
fn unconfirmed_start_keeps_the_id_and_the_available_evidence() {
    let cause = Arc::new(BrokerSessionError::Deadline);
    let error = start_report(
        ID,
        Ok(StartOutcome::Unknown {
            cause: cause.clone(),
        }),
        None,
    )
    .unwrap_err();
    assert!(
        matches!(error, ManagedTerminalStartError::Unconfirmed { id: ID, cause: observed }
        if Arc::ptr_eq(&observed, &cause))
    );

    let report = ExitReport::new(
        ExecutionStatus::Unknown,
        Some(ExitStatus::Signaled(libc::SIGKILL as u8)),
        CleanupStatus::Complete,
        ExitReason::StartOutcomeUnknown,
    )
    .unwrap();
    assert_eq!(
        start_report(ID, Ok(StartOutcome::Reported(report)), None).unwrap(),
        Some(report)
    );
}

fn snapshot(report: ExitReport) -> SessionSnapshot {
    SessionSnapshot {
        phase: SessionPhase::Closing,
        submission: StartSubmission::Accepted,
        report: Some(report),
        error: None,
    }
}

fn stopped(status: Option<ExitStatus>, cleanup: CleanupStatus) -> ExitReport {
    ExitReport::new(
        ExecutionStatus::Started,
        status,
        cleanup,
        ExitReason::SupervisorStopped,
    )
    .unwrap()
}

#[tokio::test]
async fn stop_progress_waits_for_the_launcher_status() {
    let launcher_exit = LauncherExit::default();
    let (sender, receiver) = watch::channel(snapshot(stopped(None, CleanupStatus::InProgress)));
    let mut wait = std::pin::pin!(wait_for_primary(receiver, &launcher_exit));
    assert!(matches!(
        std::future::poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx))).await,
        Poll::Pending
    ));

    let cleanup = CleanupStatus::Pending {
        errno: Some(libc::EBUSY),
    };
    sender.send(snapshot(stopped(None, cleanup))).unwrap();
    assert!(matches!(
        std::future::poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx))).await,
        Poll::Pending
    ));

    let status = ExitStatus::Signaled(libc::SIGTERM as u8);
    let report = stopped(Some(status), cleanup);
    launcher_exit.record(report);
    sender.send(snapshot(report)).unwrap();
    assert_eq!(wait.await.unwrap(), report);
}

#[tokio::test]
async fn logout_survives_later_tree_reports_and_loss_of_observation() {
    let status = ExitStatus::Exited(7);
    let report = ExitReport::new(
        ExecutionStatus::Started,
        Some(status),
        CleanupStatus::Draining,
        ExitReason::WorkerExited,
    )
    .unwrap();
    let launcher_exit = LauncherExit::default();
    let (sender, receiver) = watch::channel(snapshot(stopped(None, CleanupStatus::InProgress)));
    launcher_exit.record(report);
    sender.send(snapshot(report)).unwrap();
    let final_report = stopped(Some(status), CleanupStatus::Complete);
    launcher_exit.record(final_report);
    sender.send_modify(|snapshot| {
        snapshot.phase = SessionPhase::Finished;
        snapshot.error = Some(Arc::new(BrokerSessionError::DriverStopped));
        snapshot.report = Some(final_report);
    });
    drop(sender);

    let observed = wait_for_primary(receiver, &launcher_exit).await.unwrap();
    assert_eq!(observed, report);
}

#[tokio::test]
async fn wait_failure_preserves_the_last_guest_report_and_cause() {
    let report = stopped(None, CleanupStatus::InProgress);
    let cause = Arc::new(BrokerSessionError::Deadline);
    let (_sender, receiver) = watch::channel(SessionSnapshot {
        phase: SessionPhase::Finished,
        error: Some(cause.clone()),
        ..snapshot(report)
    });

    let error = wait_for_primary(receiver, &LauncherExit::default())
        .await
        .unwrap_err();
    assert_eq!(error.last_report, Some(report));
    assert!(Arc::ptr_eq(&error.cause, &cause));
}

#[tokio::test]
async fn final_failure_without_a_wait_status_is_a_primary_result() {
    let report = ExitReport::new(
        ExecutionStatus::NotStarted,
        None,
        CleanupStatus::Complete,
        ExitReason::LeaseExpired,
    )
    .unwrap();
    let primary = LauncherExit::default();
    primary.record(report);
    let (_sender, receiver) = watch::channel(snapshot(report));
    assert_eq!(wait_for_primary(receiver, &primary).await.unwrap(), report);
}

#[test]
fn rejected_start_keeps_the_execution_id() {
    let error = start_report(
        ID,
        Err(StartError::NotSubmitted(BrokerSessionError::DriverStopped)),
        None,
    )
    .unwrap_err();
    assert_eq!(error.id(), ID);
    assert!(matches!(
        error,
        ManagedTerminalStartError::NotAccepted { .. }
    ));
}
