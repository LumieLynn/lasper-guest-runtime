use lasper_guest_protocol::managed::{CommandPreview, ExecutionTimeout, ManagedKind};
use lasper_guest_protocol::{GuestProcess, PreparationId, PrepareRequest};

use super::super::broker_channel::{self, ManagedStatus};
use super::super::{GuardianContext, GuardianError};
use super::report::ExecutionReports;
use crate::linux;
use crate::linux::uapi::{errno::EAGAIN, socket::MSG_NOSIGNAL};

pub(super) struct Managed {
    kind: ManagedKind,
    pending_command: Option<CommandPreview>,
    last_report: Option<ManagedStatus>,
}

impl Managed {
    pub(super) fn for_prepare(request: &PrepareRequest<'_>) -> Result<Option<Self>, GuardianError> {
        if !request.is_managed() {
            return Ok(None);
        }
        let (kind, pending_command) = match request.process() {
            GuestProcess::Command(argv) => (
                ManagedKind::DetachedCommand,
                Some(CommandPreview::from_argv(argv).map_err(|_| GuardianError::InvalidStatus)?),
            ),
            GuestProcess::ManagedLogin => (ManagedKind::LoginSession, None),
            GuestProcess::ManagedShell | GuestProcess::ManagedShellCommand(_) => {
                (ManagedKind::ShellSession, None)
            }
            GuestProcess::LoginShell => return Err(GuardianError::InvalidStatus),
        };
        Ok(Some(Self {
            kind,
            pending_command,
            last_report: None,
        }))
    }

    pub(super) fn publish(
        &mut self,
        context: &GuardianContext,
        reports: &ExecutionReports<'_>,
        preparation: PreparationId,
        execution_timeout: ExecutionTimeout,
    ) -> Result<bool, GuardianError> {
        let report = ManagedStatus {
            status: reports.managed_status(preparation, self.kind),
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
            let length = broker_channel::encode_command(command, &mut message)
                .ok_or(GuardianError::InvalidStatus)?;
            match linux::result_or_errno(crate::socket::send(fd, &message[..length], MSG_NOSIGNAL))
            {
                Ok(_) => self.pending_command = None,
                Err(EAGAIN) => return Ok(false),
                Err(errno) => {
                    return Err(GuardianError::System {
                        operation: "report managed command preview",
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
