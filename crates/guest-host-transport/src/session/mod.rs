//! Prepared workers keep their lease while callers are idle. Dropping the
//! session requests cleanup; snapshots remain available to observers.
//!
//! BrokerSession sends commands to a background driver that owns the connection,
//! renews the prepared lease and observes cleanup. Dropping the command sender
//! wakes that driver; snapshot receivers and data descriptors do not retain it.

mod driver;
mod error;
mod prepare;
mod start;
mod wire;

pub use error::BrokerSessionError;
pub(crate) use prepare::EncodedPrepare;
pub use start::{StartError, StartOutcome};
pub(crate) use wire::execution_timeout_ms;

use crate::{BrokerConnection, StartOptions, WorkerIdentityObservation};
use lasper_guest_protocol::{ExitReport, PreparationId, PrepareRequest};
use std::sync::{Arc, OnceLock};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{timeout_at, Instant};

/// Host-side progress from `Prepare` through cleanup. `Prepared` means the guest
/// is ready and host identity verification has succeeded. WireSessionState
/// independently validates frame ordering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPhase {
    Preparing,
    Prepared,
    /// Start is queued for sending. Cancelling can no longer guarantee that
    /// the worker will not execute.
    Starting,
    /// The guest accepted Start; only Exit can establish whether exec succeeded.
    Accepted,
    /// Cleanup is being observed; progress reports do not extend its deadline.
    Closing,
    Finished,
}

/// The latest submission facts, validated guest report and host observation error.
#[derive(Clone, Debug)]
pub struct SessionSnapshot {
    pub phase: SessionPhase,
    pub submission: StartSubmission,
    pub report: Option<lasper_guest_protocol::ExitReport>,
    pub error: Option<Arc<BrokerSessionError>>,
}

impl SessionSnapshot {
    pub fn phase(&self) -> SessionPhase {
        self.phase
    }

    /// Retains the first host-side failure even if cleanup later completes.
    /// A finished session can have both an error and a final Exit.
    pub fn error(&self) -> Option<&BrokerSessionError> {
        self.error.as_deref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartSubmission {
    NotSubmitted,
    Unconfirmed,
    Accepted,
    Rejected,
}

#[derive(Clone, Debug)]
pub struct Completion {
    pub submission: StartSubmission,
    pub report: Option<lasper_guest_protocol::ExitReport>,
    pub error: Option<Arc<BrokerSessionError>>,
}

/// Dropping an attached handle requests cleanup and observes it for up to the
/// configured cleanup-observation period. Dropping a detached handle closes the
/// host connection while the guest guardian keeps owning the process tree.
#[must_use]
pub struct BrokerSession {
    preparation: PreparationId,
    observation: WorkerIdentityObservation,
    io: Option<crate::PreparedIo>,
    commands: mpsc::Sender<Command>,
    state: watch::Receiver<SessionSnapshot>,
    launcher_exit: Option<Arc<LauncherExit>>,
    timeouts: crate::ClientTimeouts,
}

type Reply<T> = oneshot::Sender<Result<T, BrokerSessionError>>;
type StartReply = oneshot::Sender<Result<StartOutcome, StartError>>;

struct PreparedSession {
    preparation: PreparationId,
    observation: WorkerIdentityObservation,
    io: crate::PreparedIo,
    launcher_exit: Option<Arc<LauncherExit>>,
}

/// The terminal's primary result is independent of later tree reports.
#[derive(Default)]
pub(crate) struct LauncherExit(OnceLock<ExitReport>);

impl LauncherExit {
    pub(crate) fn record(&self, report: ExitReport) {
        if report.exit().is_some() || report.is_final() {
            let _ = self.0.set(report);
        }
    }

    pub(crate) fn report(&self) -> Option<ExitReport> {
        self.0.get().copied()
    }
}

// The task can be aborted before its first poll or while awaiting I/O. Publish
// the end of observation to every subscriber without claiming guest cleanup.
struct DriverObservation(watch::Sender<SessionSnapshot>);

impl Drop for DriverObservation {
    fn drop(&mut self) {
        self.0.send_modify(|snapshot| {
            if snapshot.phase != SessionPhase::Finished {
                snapshot.phase = SessionPhase::Finished;
                snapshot
                    .error
                    .get_or_insert_with(|| Arc::new(BrokerSessionError::DriverStopped));
            }
        });
    }
}

enum Command {
    Recheck {
        deadline: Instant,
        reply: Reply<WorkerIdentityObservation>,
    },
    Start {
        deadline: Instant,
        options: StartOptions,
        reply: StartReply,
        delivered: oneshot::Receiver<()>,
    },
    Cancel {
        deadline: Instant,
        reply: Reply<()>,
    },
    Close {
        deadline: Instant,
        reply: Reply<()>,
    },
}

impl Command {
    fn deadline(&self) -> Instant {
        match self {
            Self::Recheck { deadline, .. }
            | Self::Start { deadline, .. }
            | Self::Cancel { deadline, .. }
            | Self::Close { deadline, .. } => *deadline,
        }
    }

    fn is_abandoned(&self) -> bool {
        match self {
            Self::Recheck { reply, .. } => reply.is_closed(),
            Self::Start { reply, .. } => reply.is_closed(),
            Self::Cancel { reply, .. } | Self::Close { reply, .. } => reply.is_closed(),
        }
    }

    async fn closed(&mut self) {
        match self {
            Self::Recheck { reply, .. } => reply.closed().await,
            Self::Start { reply, .. } => reply.closed().await,
            Self::Cancel { reply, .. } | Self::Close { reply, .. } => reply.closed().await,
        }
    }

    fn reject(self, error: BrokerSessionError) {
        match self {
            Self::Recheck { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Start { reply, .. } => {
                let _ = reply.send(Err(StartError::NotSubmitted(error)));
            }
            Self::Cancel { reply, .. } | Self::Close { reply, .. } => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

impl BrokerSession {
    /// The driver retains an encoded copy of the request so later identity
    /// checks do not depend on the caller keeping its data alive. Preparation
    /// and delivery to the caller share a five-second budget, shortened by
    /// the supplied deadline. Cancelling does not wait for guest cleanup.
    pub async fn prepare(
        connection: BrokerConnection,
        request: PrepareRequest<'_>,
        deadline: Instant,
    ) -> Result<Self, BrokerSessionError> {
        let timeouts = crate::ClientTimeouts::default();
        let deadline = deadline.min(Instant::now() + timeouts.prepare);
        if Instant::now() >= deadline {
            return Err(BrokerSessionError::Deadline);
        }
        let encoded = EncodedPrepare::encode(&connection, request).map_err(wire::encoding)?;
        Self::prepare_encoded(connection, encoded, deadline, timeouts)
            .await
            .map_err(|(error, _)| error)
    }

    pub(crate) async fn prepare_encoded(
        connection: BrokerConnection,
        encoded: EncodedPrepare,
        deadline: Instant,
        timeouts: crate::ClientTimeouts,
    ) -> Result<Self, (BrokerSessionError, SessionSnapshot)> {
        let (state, snapshots) = watch::channel(SessionSnapshot {
            phase: SessionPhase::Preparing,
            submission: StartSubmission::NotSubmitted,
            report: None,
            error: None,
        });
        let last_snapshot = snapshots.clone();
        let result = async {
            let deadline = deadline.min(Instant::now() + timeouts.prepare);
            if Instant::now() >= deadline {
                return Err(BrokerSessionError::Deadline);
            }
            let EncodedPrepare { header, payload } = encoded;
            let (commands, receiver) = mpsc::channel(1);
            let (ready, received) = oneshot::channel();
            let observation = DriverObservation(state.clone());
            let driver_timeouts = timeouts.clone();
            tokio::spawn(async move {
                let _observation = observation;
                driver::run(
                    connection,
                    header,
                    payload,
                    receiver,
                    state,
                    ready,
                    deadline,
                    driver_timeouts,
                )
                .await;
            });
            let prepared = timeout_at(deadline, received)
                .await
                .map_err(|_| BrokerSessionError::Deadline)?
                .map_err(|_| BrokerSessionError::DriverStopped)??;
            if Instant::now() >= deadline {
                return Err(BrokerSessionError::Deadline);
            }
            Ok(Self {
                preparation: prepared.preparation,
                observation: prepared.observation,
                io: Some(prepared.io),
                commands,
                state: snapshots,
                launcher_exit: prepared.launcher_exit,
                timeouts,
            })
        }
        .await;
        result.map_err(|error| (error, last_snapshot.borrow().clone()))
    }

    pub fn take_io(&mut self) -> Option<crate::PreparedIo> {
        self.io.take()
    }

    pub fn preparation_id(&self) -> PreparationId {
        self.preparation
    }

    pub fn observation(&self) -> &WorkerIdentityObservation {
        &self.observation
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.state.borrow().clone()
    }

    /// Subscriptions keep the last snapshot readable, but do not keep a worker
    /// prepared after the session handle is dropped.
    pub fn subscribe(&self) -> watch::Receiver<SessionSnapshot> {
        self.state.clone()
    }

    pub(crate) fn launcher_exit(&self) -> &LauncherExit {
        self.launcher_exit
            .as_deref()
            .expect("managed terminals record the primary result")
    }

    /// Intermediate updates may be skipped. If this returns DriverStopped,
    /// `snapshot()` still contains the driver's last report or failure.
    pub async fn changed(&mut self) -> Result<SessionSnapshot, BrokerSessionError> {
        self.state
            .changed()
            .await
            .map_err(|_| BrokerSessionError::DriverStopped)?;
        Ok(self.snapshot())
    }

    /// A cancelled recheck leaves the caller's previous observation unchanged.
    /// Queueing and identity verification share the operation budget.
    pub async fn recheck(&mut self) -> Result<&WorkerIdentityObservation, BrokerSessionError> {
        self.recheck_until(Instant::now() + self.timeouts.operation)
            .await
    }

    pub(crate) async fn recheck_until(
        &mut self,
        deadline: Instant,
    ) -> Result<&WorkerIdentityObservation, BrokerSessionError> {
        let (reply, received) = oneshot::channel();
        self.send(Command::Recheck {
            deadline: deadline.min(Instant::now() + self.timeouts.operation),
            reply,
        })
        .await?;
        self.observation = received
            .await
            .map_err(|_| BrokerSessionError::DriverStopped)??;
        Ok(&self.observation)
    }

    /// Queueing and identity checks share the operation budget.
    /// Acceptance does not confirm exec success.
    ///
    /// Before Start is queued for sending, an observed cancellation preserves
    /// preparation. Cancellation racing with that point requests Close, since
    /// the worker may already execute. A lost acknowledgement is reported as
    /// Unknown and is never retried. Err means this attempt was not submitted
    /// or was explicitly rejected. Losing the driver after queueing is Unknown.
    pub async fn start(&mut self, options: StartOptions) -> Result<StartOutcome, StartError> {
        self.start_until(options, Instant::now() + self.timeouts.operation)
            .await
    }

    pub(crate) async fn start_until(
        &mut self,
        options: StartOptions,
        deadline: Instant,
    ) -> Result<StartOutcome, StartError> {
        let (reply, received) = oneshot::channel();
        let (delivered, delivery) = oneshot::channel();
        self.send(Command::Start {
            deadline: deadline.min(Instant::now() + self.timeouts.operation),
            options,
            reply,
            delivered: delivery,
        })
        .await
        .map_err(StartError::NotSubmitted)?;
        start::receive(received, delivered).await
    }

    pub async fn cancel(&self) -> Result<(), BrokerSessionError> {
        let (reply, received) = oneshot::channel();
        self.send(Command::Cancel {
            deadline: Instant::now() + self.timeouts.cleanup_observation,
            reply,
        })
        .await?;
        received
            .await
            .map_err(|_| BrokerSessionError::DriverStopped)?
    }

    /// Ok confirms the cleanup request, not that descendants have been reaped.
    /// Continue observing snapshots for the final Exit. Without it, the
    /// cleanup deadline ends observation with Finished and a Deadline error.
    pub async fn close(&self) -> Result<(), BrokerSessionError> {
        let (reply, received) = oneshot::channel();
        self.send(Command::Close {
            deadline: Instant::now() + self.timeouts.cleanup_observation,
            reply,
        })
        .await?;
        received
            .await
            .map_err(|_| BrokerSessionError::DriverStopped)?
    }

    pub async fn wait(&self) -> Completion {
        let mut state = self.state.clone();
        loop {
            let snapshot = state.borrow().clone();
            if snapshot.phase == SessionPhase::Finished || state.has_changed().is_err() {
                return Completion {
                    submission: snapshot.submission,
                    report: snapshot.report,
                    error: snapshot.error.or_else(|| {
                        snapshot
                            .report
                            .filter(|r| r.is_final())
                            .is_none()
                            .then(|| Arc::new(BrokerSessionError::DriverStopped))
                    }),
                };
            }
            let _ = state.changed().await;
        }
    }

    async fn send(&self, command: Command) -> Result<(), BrokerSessionError> {
        timeout_at(command.deadline(), self.commands.send(command))
            .await
            .map_err(|_| BrokerSessionError::Deadline)?
            .map_err(|_| BrokerSessionError::DriverStopped)
    }
}
