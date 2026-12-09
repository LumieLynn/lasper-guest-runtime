//! Submits detached commands and observes startup by execution ID.

use std::{fmt, io, sync::Arc};
use tokio::time::{sleep_until, Duration, Instant};

use super::{request, DetachedProcessSpec, GuestClient, PrepareError, StartOptions};
use crate::{
    BrokerSession, BrokerSessionError, ExecutionId, Launch, StartError, StartOutcome, Tree,
};
use lasper_guest_protocol::FeatureSet;

const INSPECT_INTERVAL: Duration = Duration::from_millis(20);

/// A detached command awaiting its one Start attempt. Dropping an unstarted
/// preparation releases the worker. To stop a submitted execution, use
/// [`GuestClient::stop_execution`] with its ID.
#[must_use]
pub struct DetachedPreparation {
    inner: BrokerSession,
    id: ExecutionId,
    execution_timeout: Option<Duration>,
}

impl DetachedPreparation {
    /// Available before Start, including when the caller may cancel the Start future.
    pub fn id(&self) -> ExecutionId {
        self.id
    }

    /// Submits Start once and releases the control connection. An acknowledgement
    /// or an early exit report returns the ID. Use [`GuestClient::wait_for_detached_launch`]
    /// to confirm exec, including after an unconfirmed submission.
    ///
    /// Save [`Self::id`] before calling if you may cancel this future. Once
    /// Start has been queued, the guest may accept it after the caller stops
    /// waiting. Inspect the saved ID before deciding whether to submit again.
    pub async fn start(mut self, deadline: Instant) -> Result<ExecutionId, DetachedStartError> {
        let options = StartOptions {
            terminal_size: None,
            execution_timeout: self.execution_timeout,
        };
        match self.inner.start_until(options, deadline).await {
            Ok(StartOutcome::Accepted | StartOutcome::Reported(_)) => Ok(self.id),
            Ok(StartOutcome::Unknown { cause }) => {
                Err(DetachedStartError::Unconfirmed { id: self.id, cause })
            }
            Err(error) => Err(DetachedStartError::NotAccepted(error)),
        }
    }
}

#[derive(Debug)]
pub enum DetachedStartError {
    /// This attempt did not submit Start, or the guest explicitly rejected it.
    NotAccepted(StartError),
    /// The command may have run. Inspect this ID without submitting another command.
    Unconfirmed {
        id: ExecutionId,
        cause: Arc<BrokerSessionError>,
    },
}

impl fmt::Display for DetachedStartError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAccepted(error) => error.fmt(output),
            Self::Unconfirmed { id, .. } => write!(output, "Start unconfirmed for execution {id}"),
        }
    }
}

impl std::error::Error for DetachedStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotAccepted(error) => Some(error),
            Self::Unconfirmed { cause, .. } => Some(cause.as_ref()),
        }
    }
}

/// Only `ExecFailed` establishes that the command failed to exec. After any
/// other error, the caller can inspect the same ID for further observations.
#[derive(Debug)]
pub enum DetachedLaunchError {
    ExecFailed(i32),
    Unconfirmed { launch: Launch, tree: Tree },
    RecordMissing,
    TimedOut,
    Inspect(io::Error),
}

impl fmt::Display for DetachedLaunchError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExecFailed(errno) => write!(
                output,
                "guest command could not be executed: {}",
                io::Error::from_raw_os_error(*errno),
            ),
            Self::Unconfirmed { launch, tree } => write!(
                output,
                "startup unconfirmed (launch {launch:?}, tree {tree:?})"
            ),
            Self::RecordMissing => output.write_str("execution record was not found"),
            Self::TimedOut => output.write_str("timed out waiting for the startup result"),
            Self::Inspect(_) => output.write_str("could not inspect execution"),
        }
    }
}

impl std::error::Error for DetachedLaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Inspect(error) => Some(error),
            _ => None,
        }
    }
}

impl GuestClient {
    /// Prepares a detached command and registers its execution ID before Start.
    /// Validates the execution timeout against this build's limits before connecting.
    pub async fn prepare_detached(
        &self,
        spec: DetachedProcessSpec,
        deadline: Instant,
    ) -> Result<DetachedPreparation, PrepareError> {
        let request = request::detached_request(&spec).map_err(PrepareError::InvalidRequest)?;
        let (inner, info) = self
            .prepare_request(
                request,
                FeatureSet::MANAGED_EXECUTION,
                spec.execution_timeout,
                deadline,
            )
            .await?;
        let id = ExecutionId {
            broker: info.hello.response().broker_id(),
            preparation: inner.preparation_id(),
        };
        Ok(DetachedPreparation {
            inner,
            id,
            execution_timeout: spec.execution_timeout,
        })
    }

    /// Waits for the exec result of a detached execution, even if its Start
    /// reply was lost or its process tree has already completed. This uses the
    /// management connection only. The deadline bounds host observation.
    pub async fn wait_for_detached_launch(
        &self,
        id: ExecutionId,
        deadline: Instant,
    ) -> Result<(), DetachedLaunchError> {
        while Instant::now() < deadline {
            let inspection = self
                .inspect_execution(id, deadline)
                .await
                .map_err(|error| match error.kind() {
                    io::ErrorKind::TimedOut => DetachedLaunchError::TimedOut,
                    _ => DetachedLaunchError::Inspect(error),
                })?
                .ok_or(DetachedLaunchError::RecordMissing)?;
            let launch = inspection.summary.launch;
            let tree = inspection.summary.tree;
            match (launch, tree) {
                (Launch::Started, _) => return Ok(()),
                (Launch::Failed(errno), _) => return Err(DetachedLaunchError::ExecFailed(errno)),
                (Launch::Unknown, _) | (_, Tree::Complete | Tree::GuardianLost) => {
                    return Err(DetachedLaunchError::Unconfirmed { launch, tree });
                }
                _ => sleep_until((Instant::now() + INSPECT_INTERVAL).min(deadline)).await,
            }
        }
        Err(DetachedLaunchError::TimedOut)
    }
}
