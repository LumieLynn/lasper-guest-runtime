//! Cross-connection operations on the broker's managed executions.

use lasper_guest_protocol::managed::Request;
use std::{io, time::Duration};
use tokio::time::Instant;

use super::GuestClient;
use crate::connection::management;
use crate::{ExecutionId, ExitReason, ExitStatus, Launch, ManagedKind, Tree};

/// Current state of an active or recently retained execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecutionSummary {
    pub id: ExecutionId,
    pub kind: ManagedKind,
    pub launch: Launch,
    pub tree: Tree,
    /// Exit of the command or login launcher. The tree can still be active.
    pub primary: Option<ExitStatus>,
    /// The cleanup cause recorded by the guardian, when cleanup has begun.
    pub reason: Option<ExitReason>,
}

/// A managed execution's summary and the details recorded for inspection.
#[derive(Debug)]
pub struct ExecutionInspection {
    pub summary: ExecutionSummary,
    pub details: ExecutionDetails,
}

/// Information recorded for the kind of execution returned by Inspect.
#[derive(Debug, Eq, PartialEq)]
pub enum ExecutionDetails {
    DetachedCommand {
        command: Option<CommandPreview>,
        execution_timeout: ExecutionTimeout,
    },
    /// The login launcher and tree are described by the summary.
    LoginSession,
    /// The shell program's result and the remaining tree are in the summary.
    ShellSession,
}

/// The prefix of the command retained by the broker.
#[derive(Debug, Eq, PartialEq)]
pub struct CommandPreview {
    /// Argument strings in order, starting with the program path.
    pub arguments: Vec<String>,
    /// More command text was supplied. The last argument may be partial.
    pub truncated: bool,
}

/// The configured execution timeout recorded at Start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionTimeout {
    NotStarted,
    Unbounded,
    After(Duration),
}

/// State observed by the broker when handling a stop request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StopResult {
    pub id: ExecutionId,
    pub kind: ManagedKind,
    pub launch: Launch,
    pub primary: Option<ExitStatus>,
    /// The cleanup cause recorded by the guardian, when available.
    pub reason: Option<ExitReason>,
    pub outcome: StopOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopOutcome {
    /// Cleanup was requested or was already in progress.
    Stopping,
    /// The broker had already recorded completion of the process tree.
    Complete,
    /// The broker lost contact with the guardian without confirming cleanup.
    GuardianLost,
}

impl GuestClient {
    /// Lists active executions and results still retained by the broker.
    pub async fn list_executions(&self, deadline: Instant) -> io::Result<Vec<ExecutionSummary>> {
        management::exchange(
            &self.target,
            &self.options.endpoint,
            Request::List,
            deadline,
            management::read_list,
        )
        .await
    }

    /// Reads the execution's current state and its kind-specific details. A
    /// missing record in the current generation returns `None`. A different
    /// broker generation returns [`io::ErrorKind::NotFound`].
    pub async fn inspect_execution(
        &self,
        id: ExecutionId,
        deadline: Instant,
    ) -> io::Result<Option<ExecutionInspection>> {
        management::exchange(
            &self.target,
            &self.options.endpoint,
            Request::Inspect(id),
            deadline,
            async |stream| management::read_inspection(stream, id).await,
        )
        .await
    }

    /// Requests cleanup of the process tree. After [`StopOutcome::Stopping`],
    /// use [`Self::inspect_execution`] to check for completion. An exchange error
    /// can occur after the broker has received the request.
    ///
    /// A missing record in the current generation returns `None`. A different
    /// broker generation returns [`io::ErrorKind::NotFound`].
    pub async fn stop_execution(
        &self,
        id: ExecutionId,
        deadline: Instant,
    ) -> io::Result<Option<StopResult>> {
        management::exchange(
            &self.target,
            &self.options.endpoint,
            Request::Stop(id),
            deadline,
            async |stream| management::read_stop(stream, id).await,
        )
        .await
    }
}
