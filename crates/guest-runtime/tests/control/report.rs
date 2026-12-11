use super::*;
use crate::session::{WorkerFailure, WorkerStage};
use lasper_guest_protocol::managed::ManagedKind;

fn worker() -> WorkerProcessObservation {
    WorkerProcessObservation {
        prepared: false,
        start_requested: false,
        exec: None,
        exit: None,
        failure: None,
        error: None,
        cleanup: CleanupProgress::Terminating,
    }
}

#[test]
fn cleanup_causes_map_to_exit_reasons() {
    for (cleanup, expected) in [
        (
            CleanupReason::PreparationExpired,
            ExitReason::PreparationExpired,
        ),
        (
            CleanupReason::WorkerPreparationFailed,
            ExitReason::WorkerPreparationFailed,
        ),
        (
            CleanupReason::WorkerObservationFailed,
            ExitReason::WorkerObservationFailed,
        ),
        (CleanupReason::ClockFailed, ExitReason::ClockFailed),
        (
            CleanupReason::ReadyDeliveryFailed,
            ExitReason::ReadyDeliveryFailed,
        ),
        (CleanupReason::Cancelled, ExitReason::Cancelled),
        (CleanupReason::LeaseExpired, ExitReason::LeaseExpired),
        (CleanupReason::ClientClosed, ExitReason::ClientClosed),
        (CleanupReason::BrokerExited, ExitReason::BrokerExited),
        (
            CleanupReason::WorkerExitedBeforeStart,
            ExitReason::WorkerExitedBeforeStart,
        ),
        (CleanupReason::WorkerExited, ExitReason::WorkerExited),
        (
            CleanupReason::ExecFailed { errno: 2 },
            ExitReason::ExecFailed,
        ),
        (
            CleanupReason::StartOutcomeUnknown,
            ExitReason::StartOutcomeUnknown,
        ),
        (
            CleanupReason::SupervisorStopped,
            ExitReason::SupervisorStopped,
        ),
        (
            CleanupReason::ExecutionTimedOut,
            ExitReason::ExecutionTimedOut,
        ),
    ] {
        assert_eq!(exit_reason(cleanup), expected);
    }
}

#[test]
fn start_without_exec_evidence_stays_unknown_during_cleanup() {
    let observation = GuardianObservation {
        phase: SessionPhase::Closing,
        cleanup_reason: Some(CleanupReason::ClientClosed),
        worker: WorkerProcessObservation {
            start_requested: true,
            ..worker()
        },
    };
    let reports = ExecutionReports::new(&observation);
    let status = reports.managed_status(PreparationId::new([9; 16]), ManagedKind::DetachedCommand);
    let exit = reports.exit_report().unwrap().unwrap();

    assert_eq!(status.launch, Launch::Unknown);
    assert_eq!(status.tree, Tree::Stopping);
    assert_eq!(exit.execution(), ExecutionStatus::Unknown);
    assert_eq!(exit.cleanup(), CleanupStatus::InProgress);
}

#[test]
fn detached_primary_exit_is_reported_while_descendants_are_active() {
    let preparation = PreparationId::new([9; 16]);
    let running = GuardianObservation {
        phase: SessionPhase::Running,
        cleanup_reason: None,
        worker: WorkerProcessObservation {
            start_requested: true,
            exec: Some(ExecOutcome::Started),
            exit: Some(WorkerExit::Exited(42)),
            cleanup: CleanupProgress::NotStarted,
            ..worker()
        },
    };
    let reports = ExecutionReports::new(&running);
    let active = reports.managed_status(preparation, ManagedKind::DetachedCommand);
    assert_eq!(active.launch, Launch::Started);
    assert_eq!(active.primary, Some(ExitStatus::Exited(42)));
    assert_eq!(active.tree, Tree::Active);
    assert!(reports.exit_report().unwrap().is_none());

    let complete = GuardianObservation {
        phase: SessionPhase::Closed,
        cleanup_reason: Some(CleanupReason::WorkerExited),
        worker: WorkerProcessObservation {
            cleanup: CleanupProgress::Complete,
            ..running.worker
        },
    };
    let reports = ExecutionReports::new(&complete);
    let status = reports.managed_status(preparation, ManagedKind::DetachedCommand);
    let exit = reports.exit_report().unwrap().unwrap();

    assert_eq!(status.launch, active.launch);
    assert_eq!(status.primary, active.primary);
    assert_eq!(status.tree, Tree::Complete);
    assert_eq!(status.reason, Some(exit.reason()));
    assert_eq!(exit.execution(), ExecutionStatus::Started);
    assert_eq!(exit.exit(), active.primary);
    assert!(exit.is_final());
}

#[test]
fn preparation_expiry_is_not_replaced_by_a_later_worker_error() {
    for reason in [
        CleanupReason::PreparationExpired,
        CleanupReason::LeaseExpired,
    ] {
        for failure in [None, Some(WorkerFailure::new(WorkerStage::Account, 5))] {
            assert_eq!(
                prepare_error(
                    reason,
                    WorkerProcessObservation {
                        failure,
                        ..worker()
                    }
                ),
                PrepareError {
                    code: GuestErrorCode::Expired,
                    errno: None,
                    stage: None
                }
            );
        }
    }
}

#[test]
fn premature_worker_exit_is_distinct_from_unavailability_and_system_failure() {
    assert_eq!(
        prepare_error(
            CleanupReason::WorkerExitedBeforeStart,
            WorkerProcessObservation {
                exit: Some(WorkerExit::Exited(23)),
                ..worker()
            }
        ),
        PrepareError {
            code: GuestErrorCode::WorkerExitedBeforeStart,
            errno: None,
            stage: None
        }
    );
    assert_eq!(
        prepare_error(CleanupReason::WorkerPreparationFailed, worker()),
        PrepareError {
            code: GuestErrorCode::Unavailable,
            errno: None,
            stage: None
        }
    );
    for worker in [
        WorkerProcessObservation {
            failure: Some(WorkerFailure::new(WorkerStage::Account, 13)),
            ..worker()
        },
        WorkerProcessObservation {
            error: Some(GuardianError::System {
                operation: "observe assigned worker exit",
                errno: 13,
            }),
            ..worker()
        },
    ] {
        assert_eq!(
            prepare_error(CleanupReason::WorkerPreparationFailed, worker),
            PrepareError {
                code: GuestErrorCode::System,
                errno: Some(13),
                stage: worker.failure.map(|failure| failure.stage),
            }
        );
    }
}

#[test]
fn cleanup_reports_distinguish_progress_pending_and_completion() {
    for (progress, exit, expected) in [
        (
            CleanupProgress::Terminating,
            None,
            CleanupStatus::InProgress,
        ),
        (
            CleanupProgress::Pending { errno: Some(13) },
            None,
            CleanupStatus::Pending { errno: Some(13) },
        ),
        (
            CleanupProgress::Complete,
            Some(WorkerExit::Signaled(9)),
            CleanupStatus::Complete,
        ),
    ] {
        let report = ExecutionReports::new(&GuardianObservation {
            phase: if progress == CleanupProgress::Complete {
                SessionPhase::Closed
            } else {
                SessionPhase::Closing
            },
            cleanup_reason: Some(CleanupReason::Cancelled),
            worker: WorkerProcessObservation {
                cleanup: progress,
                exit,
                ..worker()
            },
        })
        .exit_report()
        .unwrap()
        .unwrap();
        assert_eq!(report.cleanup(), expected);
        assert_eq!(report.reason(), ExitReason::Cancelled);
        assert_eq!(report.is_final(), progress == CleanupProgress::Complete);
    }
}

#[test]
fn clock_failure_is_reported_separately_from_worker_observation_failure() {
    let report = ExecutionReports::new(&GuardianObservation {
        phase: SessionPhase::Closing,
        cleanup_reason: Some(CleanupReason::ClockFailed),
        worker: worker(),
    })
    .exit_report()
    .unwrap()
    .unwrap();
    assert_eq!(report.reason(), ExitReason::ClockFailed);
    assert_eq!(report.cleanup(), CleanupStatus::InProgress);
}

#[test]
fn worker_failures_keep_their_stage_without_overwriting_cleanup_causes() {
    for (stage, execution, reason) in [
        (
            WorkerStage::UserIdentity,
            None,
            CleanupReason::WorkerPreparationFailed,
        ),
        (
            WorkerStage::Exec,
            Some(ExecOutcome::Failed { errno: 13 }),
            CleanupReason::ExecFailed { errno: 13 },
        ),
    ] {
        let observation = GuardianObservation {
            phase: SessionPhase::Closing,
            cleanup_reason: Some(reason),
            worker: WorkerProcessObservation {
                failure: Some(WorkerFailure::new(stage, 13)),
                exec: execution,
                ..worker()
            },
        };
        let failure = ExecutionReports::new(&observation)
            .exit_report()
            .unwrap()
            .unwrap()
            .failure()
            .unwrap();
        assert_eq!(failure.stage(), stage);
        assert_eq!(failure.errno(), 13);
        let causes = match stage {
            WorkerStage::UserIdentity => [
                CleanupReason::Cancelled,
                CleanupReason::ClockFailed,
                CleanupReason::PreparationExpired,
            ],
            WorkerStage::Exec => [
                CleanupReason::ClockFailed,
                CleanupReason::BrokerExited,
                CleanupReason::SupervisorStopped,
            ],
            _ => unreachable!("test covers only identity and exec failures"),
        };
        for cause in causes {
            let report = ExecutionReports::new(&GuardianObservation {
                cleanup_reason: Some(cause),
                ..observation
            })
            .exit_report()
            .unwrap()
            .unwrap();
            assert!(report.failure().is_none());
        }
    }
}

#[test]
fn preparation_rejection_does_not_promote_a_secondary_observation_error() {
    let error = prepare_error(
        CleanupReason::SupervisorStopped,
        WorkerProcessObservation {
            error: Some(GuardianError::System {
                operation: "reap worker",
                errno: 5,
            }),
            failure: Some(WorkerFailure::new(WorkerStage::Account, 2)),
            ..worker()
        },
    );
    assert_eq!(
        error,
        PrepareError {
            code: GuestErrorCode::Unavailable,
            errno: None,
            stage: None
        }
    );
}

#[test]
fn inconsistent_failure_details_preserve_the_primary_exit_report() {
    for (reason, exec, failure) in [
        (
            CleanupReason::WorkerPreparationFailed,
            None,
            WorkerFailure::new(WorkerStage::Exec, 2),
        ),
        (
            CleanupReason::WorkerPreparationFailed,
            None,
            WorkerFailure::new(WorkerStage::Account, 0),
        ),
        (
            CleanupReason::WorkerPreparationFailed,
            None,
            WorkerFailure::new(WorkerStage::Account, 4096),
        ),
        (
            CleanupReason::ExecFailed { errno: 2 },
            Some(ExecOutcome::Failed { errno: 2 }),
            WorkerFailure::new(WorkerStage::Account, 2),
        ),
        (
            CleanupReason::ExecFailed { errno: 2 },
            Some(ExecOutcome::Failed { errno: 2 }),
            WorkerFailure::new(WorkerStage::Exec, 13),
        ),
    ] {
        for (phase, cleanup, exit) in [
            (SessionPhase::Closing, CleanupProgress::Terminating, None),
            (
                SessionPhase::Closing,
                CleanupProgress::Pending { errno: Some(13) },
                None,
            ),
            (
                SessionPhase::Closed,
                CleanupProgress::Complete,
                Some(WorkerExit::Exited(126)),
            ),
        ] {
            let observation = GuardianObservation {
                phase,
                cleanup_reason: Some(reason),
                worker: WorkerProcessObservation {
                    exec,
                    exit,
                    cleanup,
                    ..worker()
                },
            };
            let expected = ExecutionReports::new(&observation)
                .exit_report()
                .unwrap()
                .unwrap();
            let actual = ExecutionReports::new(&GuardianObservation {
                worker: WorkerProcessObservation {
                    failure: Some(failure),
                    ..observation.worker
                },
                ..observation
            })
            .exit_report()
            .unwrap()
            .unwrap();
            assert_eq!(actual, expected, "{reason:?}, {cleanup:?}, {failure:?}");
            assert!(actual.failure().is_none());
        }
    }
}

#[test]
fn invalid_primary_exit_facts_still_fail_validation() {
    assert_eq!(
        ExecutionReports::new(&GuardianObservation {
            phase: SessionPhase::Closed,
            cleanup_reason: Some(CleanupReason::ExecFailed { errno: 0 }),
            worker: WorkerProcessObservation {
                exec: Some(ExecOutcome::Failed { errno: 0 }),
                exit: Some(WorkerExit::Exited(126)),
                cleanup: CleanupProgress::Complete,
                failure: Some(WorkerFailure::new(WorkerStage::Exec, 2)),
                ..worker()
            },
        })
        .exit_report(),
        Err(GuardianError::ReplyEncoding)
    );
}
