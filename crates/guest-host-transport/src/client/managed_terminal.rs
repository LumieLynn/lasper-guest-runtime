//! The common Ready/Start handoff for extension-backed terminals.

use std::{fmt, sync::Arc};

use lasper_guest_protocol::{extension::ExtensionOffer, FeatureSet, PrepareRequest};
use tokio::time::Instant;

use super::{GuestClient, PrepareError, StartOptions};
use crate::{
    connection::ExtensionSelectError, BrokerSession, BrokerSessionError, ExecutionId, ExitReport,
    ExtensionExchangeError, ExtensionUnavailable, PreparedIo, PtyMaster, StartError, StartOutcome,
};
use crate::{session::LauncherExit, SessionPhase, SessionSnapshot, WorkerIdentityObservation};
use tokio::sync::watch;

#[derive(Debug)]
pub enum ManagedTerminalPrepareError {
    Unavailable(ExtensionUnavailable),
    Negotiation(ExtensionExchangeError),
    Prepare(PrepareError),
}

impl fmt::Display for ManagedTerminalPrepareError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => {
                write!(output, "managed terminal is unavailable: {reason}")
            }
            Self::Negotiation(error) => error.fmt(output),
            Self::Prepare(error) => error.fmt(output),
        }
    }
}

impl std::error::Error for ManagedTerminalPrepareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable(_) => None,
            Self::Negotiation(error) => Some(error),
            Self::Prepare(error) => Some(error),
        }
    }
}

/// PTY and session ownership after Start submission. A report can arrive
/// before the reply to Start, including a launch failure with PTY diagnostics.
#[must_use]
pub struct ManagedTerminalStart {
    pub session: ManagedTerminalSession,
    pub pty: PtyMaster,
    /// An accepted Start has no immediate report and does not prove exec.
    pub report: Option<ExitReport>,
}

#[derive(Debug)]
pub enum ManagedTerminalStartError {
    /// Start was not sent or the guest rejected it.
    NotAccepted { id: ExecutionId, cause: StartError },
    /// Start may have reached the guest. Inspect this ID rather than starting again.
    Unconfirmed {
        id: ExecutionId,
        cause: Arc<BrokerSessionError>,
    },
}

impl ManagedTerminalStartError {
    pub const fn id(&self) -> ExecutionId {
        match self {
            Self::NotAccepted { id, .. } | Self::Unconfirmed { id, .. } => *id,
        }
    }
}

impl fmt::Display for ManagedTerminalStartError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAccepted { id, .. } => write!(output, "Start was not accepted for {id}"),
            Self::Unconfirmed { id, .. } => write!(output, "Start unconfirmed for {id}"),
        }
    }
}

impl std::error::Error for ManagedTerminalStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotAccepted { cause, .. } => Some(cause),
            Self::Unconfirmed { cause, .. } => Some(cause.as_ref()),
        }
    }
}

pub(super) fn start_report(
    id: ExecutionId,
    outcome: Result<StartOutcome, StartError>,
    observed: Option<ExitReport>,
) -> Result<Option<ExitReport>, ManagedTerminalStartError> {
    match (outcome, observed) {
        (_, Some(report)) | (Ok(StartOutcome::Reported(report)), None) => Ok(Some(report)),
        (Ok(StartOutcome::Accepted), None) => Ok(None),
        (Ok(StartOutcome::Unknown { cause }), None) => {
            Err(ManagedTerminalStartError::Unconfirmed { id, cause })
        }
        (Err(cause), None) => Err(ManagedTerminalStartError::NotAccepted { id, cause }),
    }
}

impl GuestClient {
    pub(super) async fn prepare_terminal_extension(
        &self,
        offer: ExtensionOffer,
        request: PrepareRequest<'_>,
        deadline: Instant,
    ) -> Result<ManagedTerminalPreparation, ManagedTerminalPrepareError> {
        use ManagedTerminalPrepareError as Error;
        let connection = self
            .connect(deadline, FeatureSet::EMPTY)
            .await
            .map_err(|error| Error::Prepare(PrepareError::Connect(error)))?;
        let connection = connection
            .select_extension(offer, deadline)
            .await
            .map_err(|error| match error {
                ExtensionSelectError::Unavailable(reason) => Error::Unavailable(reason),
                ExtensionSelectError::Exchange(error) => Error::Negotiation(error),
            })?;
        let (mut session, info) = self
            .prepare_on(connection, request, deadline)
            .await
            .map_err(Error::Prepare)?;
        let Some(PreparedIo::Terminal(master)) = session.take_io() else {
            unreachable!("managed terminal Ready supplies a PTY");
        };
        let pty = PtyMaster::for_managed_terminal(master).map_err(|error| {
            Error::Prepare(PrepareError::Session {
                error: error.into(),
                last_snapshot: session.snapshot(),
            })
        })?;
        let id = ExecutionId {
            broker: info.hello.response().broker_id(),
            preparation: session.preparation_id(),
        };
        Ok(ManagedTerminalPreparation {
            session: ManagedTerminalSession { id, inner: session },
            pty,
        })
    }
}

impl ManagedTerminalStart {
    /// Enable input only when Start was accepted without an early Exit report.
    pub fn accepts_input(&self) -> bool {
        self.report.is_none()
    }
}

/// A verified root launcher and PTY. Dropping this abandons Prepare.
#[must_use]
pub struct ManagedTerminalPreparation {
    session: ManagedTerminalSession,
    pty: PtyMaster,
}

impl ManagedTerminalPreparation {
    pub const fn id(&self) -> ExecutionId {
        self.session.id()
    }

    /// The authenticated worker is the guest-root launcher, not the eventual user process.
    pub fn launcher(&self) -> &WorkerIdentityObservation {
        self.session.inner.observation()
    }

    /// Submits Start once. Save the ID before calling this if you need to
    /// recover the result after losing the control connection.
    pub async fn start(
        mut self,
        deadline: Instant,
    ) -> Result<ManagedTerminalStart, ManagedTerminalStartError> {
        let outcome = self
            .session
            .inner
            .start_until(StartOptions::default(), deadline)
            .await;
        let report = start_report(self.id(), outcome, self.session.inner.snapshot().report)?;
        Ok(ManagedTerminalStart {
            session: self.session,
            pty: self.pty,
            report,
        })
    }
}

/// Observation ended before the primary result arrived. The last report
/// may carry guest-side progress. Query the original ID for further updates.
#[derive(Debug)]
pub struct ManagedTerminalWaitError {
    pub cause: Arc<BrokerSessionError>,
    pub last_report: Option<ExitReport>,
}

impl fmt::Display for ManagedTerminalWaitError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("could not observe managed terminal result")?;
        if let Some(report) = self.last_report {
            write!(output, " (last guest report: {report:?})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ManagedTerminalWaitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Observes a login launcher or shell program. Drop disconnects the observer.
/// Use [`GuestClient::stop_execution`] to stop the whole process tree.
#[must_use]
pub struct ManagedTerminalSession {
    id: ExecutionId,
    inner: BrokerSession,
}

impl ManagedTerminalSession {
    pub const fn id(&self) -> ExecutionId {
        self.id
    }

    /// Returns the first login launcher or shell program result, including a
    /// final failure without an exit code. PAM teardown and descendants may
    /// still be active. Use [`GuestClient::inspect_execution`] for tree state.
    pub async fn wait_for_primary(&self) -> Result<ExitReport, ManagedTerminalWaitError> {
        wait_for_primary(self.inner.subscribe(), self.inner.launcher_exit()).await
    }
}

async fn wait_for_primary(
    mut state: watch::Receiver<SessionSnapshot>,
    primary: &LauncherExit,
) -> Result<ExitReport, ManagedTerminalWaitError> {
    let snapshot = state
        .wait_for(|snapshot| snapshot.phase == SessionPhase::Finished || primary.report().is_some())
        .await
        .map(|snapshot| snapshot.clone())
        .unwrap_or_else(|_| state.borrow().clone());
    primary.report().ok_or_else(|| ManagedTerminalWaitError {
        cause: snapshot
            .error
            .unwrap_or_else(|| Arc::new(BrokerSessionError::DriverStopped)),
        last_report: snapshot.report,
    })
}

#[cfg(test)]
#[path = "../../tests/client/login.rs"]
mod tests;
