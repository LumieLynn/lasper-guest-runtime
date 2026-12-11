use super::control::{unexpected_reply, CleanupRequest, ExpectedReply, Outbound, RequestPurpose};
use super::Owner;
use crate::session::{
    wire, BrokerSessionError, PreparedSession, Reply, SessionPhase, StartError, StartOutcome,
    StartReply,
};
use crate::WorkerIdentityObservation;
use lasper_guest_protocol::{ControlFrameHeader, MessageKind, PreparationControlKind};
use std::future::pending;
use std::io;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::time::Instant;

pub(super) struct StartPlan {
    pub payload: Box<[u8]>,
    pub reply: StartReply,
    pub delivered: oneshot::Receiver<()>,
}

pub(super) enum CheckPurpose {
    Recheck(Reply<WorkerIdentityObservation>),
    Start(StartPlan),
}

pub(super) enum Operation {
    Prepare {
        reply: Reply<PreparedSession>,
        deadline: Instant,
    },
    Check {
        purpose: CheckPurpose,
        deadline: Instant,
    },
    ReadyToStart {
        start: StartPlan,
        deadline: Instant,
    },
    Starting {
        reply: StartReply,
        delivered: oneshot::Receiver<()>,
        deadline: Instant,
    },
    Delivering {
        received: oneshot::Receiver<()>,
        deadline: Instant,
    },
}

pub(super) enum OperationEvent {
    PrepareAbandoned,
    StartWithdrawn,
    StartAbandoned,
    Delivered(bool),
}

impl Operation {
    pub fn deadline(&self) -> Instant {
        match self {
            Self::Prepare { deadline, .. }
            | Self::Check { deadline, .. }
            | Self::ReadyToStart { deadline, .. }
            | Self::Starting { deadline, .. }
            | Self::Delivering { deadline, .. } => *deadline,
        }
    }

    pub async fn advance(&mut self) -> OperationEvent {
        match self {
            Self::Prepare { reply, .. } => {
                reply.closed().await;
                OperationEvent::PrepareAbandoned
            }
            Self::Starting { reply, .. } => {
                reply.closed().await;
                OperationEvent::StartAbandoned
            }
            Self::Delivering { received, .. } => OperationEvent::Delivered(received.await.is_ok()),
            Self::ReadyToStart { start, .. } => {
                start.reply.closed().await;
                OperationEvent::StartWithdrawn
            }
            // Finish a started observation even if its caller is gone. A later
            // operation must not consume the abandoned challenge's reply.
            Self::Check { .. } => pending().await,
        }
    }

    pub fn reject(self, error: BrokerSessionError) -> BrokerSessionError {
        match self {
            Self::Prepare { reply, .. } => {
                let _ = reply.send(Err(error.clone()));
            }
            Self::Check {
                purpose: CheckPurpose::Recheck(reply),
                ..
            } => {
                let _ = reply.send(Err(error.clone()));
            }
            Self::Check {
                purpose: CheckPurpose::Start(start),
                ..
            }
            | Self::ReadyToStart { start, .. } => {
                let _ = start
                    .reply
                    .send(Err(StartError::NotSubmitted(error.clone())));
            }
            Self::Starting { reply, .. } => {
                let outcome = match &error {
                    BrokerSessionError::Rejected(frame) => Err(StartError::Rejected(*frame)),
                    _ => Ok(StartOutcome::Unknown {
                        cause: Arc::new(error.clone()),
                    }),
                };
                let _ = reply.send(outcome);
            }
            Self::Delivering { .. } => {}
        }
        error
    }
}

impl Owner<'_> {
    pub(super) fn observed(
        &mut self,
        observed: io::Result<WorkerIdentityObservation>,
    ) -> Result<(), BrokerSessionError> {
        // An identity error blocks Start. The control stream can still report
        // worker exit and descendant cleanup.
        let observed = match observed.and_then(|observed| {
            self.connection.recheck()?;
            Ok(observed)
        }) {
            Ok(observed) => observed,
            Err(error) => return self.invalidate_preparation(error.into()),
        };
        self.check_deadlines()?;
        let phase = self.phase();
        if !matches!(phase, SessionPhase::Preparing | SessionPhase::Prepared) {
            return Ok(());
        }
        match (phase, self.operation.take()) {
            (SessionPhase::Preparing, Some(Operation::Prepare { reply, .. })) => {
                self.set_phase(SessionPhase::Prepared);
                if reply
                    .send(Ok(PreparedSession {
                        preparation: self.token.preparation_id(),
                        observation: observed,
                        io: self.worker.take_io(),
                        launcher_exit: self.launcher_exit.clone(),
                    }))
                    .is_err()
                {
                    self.abandon_start()?;
                }
            }
            (
                SessionPhase::Prepared,
                Some(Operation::Check {
                    purpose: CheckPurpose::Recheck(reply),
                    ..
                }),
            ) => {
                let _ = reply.send(Ok(observed));
            }
            (
                SessionPhase::Prepared,
                Some(Operation::Check {
                    purpose: CheckPurpose::Start(start),
                    deadline,
                }),
            ) => {
                if start.reply.is_closed() {
                    return Ok(());
                }
                self.operation = Some(Operation::ReadyToStart { start, deadline });
            }
            (_, operation) => {
                self.operation = operation;
                return Err(unexpected_reply());
            }
        }
        Ok(())
    }

    pub(super) fn submit_start(&mut self) -> Result<(), BrokerSessionError> {
        if !self.control_available() {
            return Ok(());
        }
        let (start, deadline) = match self.operation.take() {
            Some(Operation::ReadyToStart { start, deadline }) => (start, deadline),
            other => {
                self.operation = other;
                return Ok(());
            }
        };
        if start.reply.is_closed() {
            return Ok(());
        }
        if let Err(error) = self.worker.verify() {
            self.operation = Some(Operation::ReadyToStart { start, deadline });
            return self.invalidate_preparation(error.into());
        }
        // Keep may have used more request IDs while identity was pending.
        // Assign Start's ID at submission so the guest sees increasing IDs.
        let header = self.request_id().and_then(|id| {
            ControlFrameHeader::new_with_version(
                self.hello.version(),
                MessageKind::Start,
                id,
                start.payload.len() as u32,
                0,
            )
            .map_err(wire::encoding)
        });
        let header = match header {
            Ok(header) => header,
            Err(error) => {
                let _ = start
                    .reply
                    .send(Err(StartError::NotSubmitted(error.clone())));
                return Err(error);
            }
        };
        let expected = ExpectedReply::Start(header);
        self.operation = Some(Operation::Starting {
            reply: start.reply,
            delivered: start.delivered,
            deadline,
        });
        if let Err(error) = self.exchange(
            Outbound {
                header,
                payload: start.payload,
            },
            expected,
            RequestPurpose::Start,
            deadline.min(self.lease_deadline),
        ) {
            // Queueing failed before the Start submission boundary.
            if let Some(Operation::Starting { reply, .. }) = self.operation.take() {
                let _ = reply.send(Err(StartError::NotSubmitted(error.clone())));
            }
            return Err(error);
        }
        self.state.send_modify(|s| {
            s.phase = SessionPhase::Starting;
            s.submission = crate::StartSubmission::Unconfirmed;
        });
        Ok(())
    }

    pub(super) fn invalidate_preparation(
        &mut self,
        error: BrokerSessionError,
    ) -> Result<(), BrokerSessionError> {
        if let Some(operation) = self.operation.take() {
            operation.reject(error.clone());
        }
        self.state.send_modify(|state| {
            state.error.get_or_insert_with(|| Arc::new(error));
        });
        self.begin_cleanup(CleanupRequest {
            kind: PreparationControlKind::Close,
            deadline: Instant::now() + self.timeouts.cleanup_observation,
            reply: None,
        })
    }

    pub(super) fn operation_event(
        &mut self,
        event: OperationEvent,
    ) -> Result<(), BrokerSessionError> {
        match event {
            OperationEvent::PrepareAbandoned | OperationEvent::StartAbandoned => {
                self.abandon_start()?
            }
            OperationEvent::StartWithdrawn => {
                self.operation.take();
            }
            OperationEvent::Delivered(delivered) => {
                self.operation.take();
                if !delivered {
                    self.abandon_start()?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn abandon_start(&mut self) -> Result<(), BrokerSessionError> {
        if self.request.request().is_managed() {
            self.start_result_abandoned = true;
            return Ok(());
        }
        self.begin_cleanup(CleanupRequest {
            kind: PreparationControlKind::Close,
            deadline: Instant::now() + self.timeouts.cleanup_observation,
            reply: None,
        })
    }
}
