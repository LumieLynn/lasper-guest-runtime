use lasper_guest_protocol::{
    managed::{CommandPreview, ExecutionTimeout, Launch, Status, Tree},
    ExitStatus, PreparationId,
};

use super::super::broker_channel::{self, ManagedStatus};
use super::super::{
    ExecOutcome, GuardianContext, GuardianError, GuardianObservation, SessionPhase, WorkerExit,
};
use crate::linux;
use crate::linux::uapi::{errno::EAGAIN, socket::MSG_NOSIGNAL};

pub(super) struct Managed {
    pending_command: Option<CommandPreview>,
    last_report: Option<ManagedStatus>,
}

impl Managed {
    pub(super) fn new(command: Option<CommandPreview>) -> Self {
        Self {
            pending_command: command,
            last_report: None,
        }
    }

    pub(super) fn publish(
        &mut self,
        context: &GuardianContext,
        id: PreparationId,
        observation: GuardianObservation,
        execution_timeout: ExecutionTimeout,
    ) -> Result<bool, GuardianError> {
        let report = ManagedStatus {
            status: status(id, observation),
            timeout: execution_timeout,
        };
        if self.last_report == Some(report) {
            return Ok(true);
        }
        if !self.can_publish(context) {
            return Ok(false);
        }
        let [_, fd, _] = context.poll_descriptors();
        if let Some(command) = &self.pending_command {
            let mut message = [0; broker_channel::COMMAND_PACKET_BYTES];
            message[0] = broker_channel::COMMAND;
            let length = command
                .encode_into(&mut message[1..])
                .ok_or(GuardianError::InvalidStatus)?;
            match linux::result_or_errno(crate::socket::send(
                fd,
                &message[..length + 1],
                MSG_NOSIGNAL,
            )) {
                Ok(_) => self.pending_command = None,
                Err(EAGAIN) => return Ok(false),
                Err(errno) => {
                    return Err(GuardianError::System {
                        operation: "report managed command",
                        errno,
                    });
                }
            }
        }
        match linux::result_or_errno(crate::socket::send(fd, &report.encode(), MSG_NOSIGNAL)) {
            Ok(_) => {
                self.last_report = Some(report);
                Ok(true)
            }
            Err(EAGAIN) => Ok(false),
            Err(errno) => Err(GuardianError::System {
                operation: "report managed execution",
                errno,
            }),
        }
    }

    pub(super) fn can_publish(&self, context: &GuardianContext) -> bool {
        // The first report registers the execution. Wait for its acknowledgment
        // before sending updates.
        self.last_report.is_none() || context.registered()
    }
}

fn status(preparation: PreparationId, observation: GuardianObservation) -> Status {
    let launch = match observation.worker.exec {
        Some(ExecOutcome::Started) => Launch::Started,
        Some(ExecOutcome::Failed { errno }) => Launch::Failed(errno),
        Some(ExecOutcome::Unknown) => Launch::Unknown,
        None if observation.phase == SessionPhase::Starting => Launch::Starting,
        None if observation.worker.start_requested => Launch::Unknown,
        None => Launch::Preparing,
    };
    let primary = observation.worker.exit.map(|exit| match exit {
        WorkerExit::Exited(code) => ExitStatus::Exited(code as u8),
        WorkerExit::Signaled(signal) => ExitStatus::Signaled(signal as u8),
    });
    let tree = match observation.phase {
        SessionPhase::Closed => Tree::Complete,
        SessionPhase::Closing | SessionPhase::CleanupPending => Tree::Stopping,
        _ => Tree::Active,
    };
    Status {
        preparation,
        launch,
        primary,
        tree,
    }
}
