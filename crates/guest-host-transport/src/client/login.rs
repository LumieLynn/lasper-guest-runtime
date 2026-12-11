//! Prepares a login launcher and observes it independently of its process tree.

use super::{request, GuestClient, PrepareError, RequestError, StartOptions};
use crate::connection::ExtensionSelectError;
use crate::session::LauncherExit;
use crate::{
    BrokerSession, BrokerSessionError, ExecutionId, ExecutionStatus, ExitReason, ExitReport,
    ExitStatus, ExtensionExchangeError, ExtensionUnavailable, GuestFailure, PreparedIo, PtyMaster,
    SessionPhase, SessionSnapshot, StartError, StartOutcome, TerminalSize,
    WorkerIdentityObservation,
};
use lasper_guest_protocol::{extension::login, FeatureSet, PrepareRequest};
use std::{collections::BTreeMap, fmt, sync::Arc};
use tokio::sync::watch;
use tokio::time::Instant;

const LOGIN_FEATURES: login::FeatureSet =
    login::FeatureSet::MANAGED_LIFETIME.union(login::FeatureSet::TERMINAL_ENVIRONMENT);

/// Environment values supplied to the guest's login program.
#[derive(Clone, Debug, Default)]
pub struct LoginTerminal {
    pub term: Option<String>,
    pub colorterm: Option<String>,
    pub no_color: Option<String>,
}

/// Terminal settings for an interactive login. The guest chooses the account
/// and performs authentication through its login program.
#[derive(Clone, Debug)]
pub struct LoginSpec {
    pub size: TerminalSize,
    pub terminal: LoginTerminal,
}

#[derive(Debug)]
pub enum LoginPrepareError {
    Unavailable(ExtensionUnavailable),
    Negotiation(ExtensionExchangeError),
    Prepare(PrepareError),
}

impl fmt::Display for LoginPrepareError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(output, "managed login is unavailable: {reason}"),
            Self::Negotiation(error) => error.fmt(output),
            Self::Prepare(error) => error.fmt(output),
        }
    }
}

impl std::error::Error for LoginPrepareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable(_) => None,
            Self::Negotiation(error) => Some(error),
            Self::Prepare(error) => Some(error),
        }
    }
}

#[derive(Debug)]
pub enum LoginStartError {
    /// Start was not submitted or the guest explicitly rejected it.
    NotAccepted { id: ExecutionId, cause: StartError },
    /// The guest reported that the launcher did not start or that its exec failed.
    LaunchFailed { id: ExecutionId, report: ExitReport },
    /// No acknowledgement or guest report was observed. Inspect the original ID.
    Unconfirmed {
        id: ExecutionId,
        cause: Arc<BrokerSessionError>,
    },
    /// The guest reported that the launcher may have run. Inspect the same ID
    /// for later observations of launch or cleanup.
    LaunchUnconfirmed { id: ExecutionId, report: ExitReport },
}

impl LoginStartError {
    pub fn id(&self) -> ExecutionId {
        match *self {
            Self::NotAccepted { id, .. }
            | Self::LaunchFailed { id, .. }
            | Self::Unconfirmed { id, .. }
            | Self::LaunchUnconfirmed { id, .. } => id,
        }
    }
}

impl fmt::Display for LoginStartError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAccepted { id, .. } => write!(output, "Start was not accepted for login {id}"),
            Self::LaunchFailed { id, report } => {
                write!(output, "login {id} failed to start ({:?})", report.reason())?;
                if let Some(failure) = report.failure() {
                    write!(output, " at {:?}", failure.stage())?;
                }
                let errno = match report.execution() {
                    ExecutionStatus::Failed { errno } => Some(errno),
                    _ => report.failure().map(|failure| failure.errno()),
                };
                if let Some(errno) = errno {
                    write!(output, ": {}", std::io::Error::from_raw_os_error(errno))?;
                }
                Ok(())
            }
            Self::Unconfirmed { id, .. } => write!(output, "Start unconfirmed for login {id}"),
            Self::LaunchUnconfirmed { id, report } => {
                write!(
                    output,
                    "launch unconfirmed for login {id} ({:?})",
                    report.reason()
                )
            }
        }
    }
}

impl std::error::Error for LoginStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotAccepted { cause, .. } => Some(cause),
            Self::LaunchFailed { .. } | Self::LaunchUnconfirmed { .. } => None,
            Self::Unconfirmed { cause, .. } => Some(cause.as_ref()),
        }
    }
}

/// The result of submitting Start for a managed login.
#[must_use]
pub enum LoginStartOutcome {
    /// The guest accepted Start. The PTY is ready for relay while the launcher
    /// starts. Acceptance alone does not confirm exec or login success.
    Accepted {
        session: LoginSession,
        pty: PtyMaster,
    },
    /// An exit or cleanup report is already available. Drain terminal output
    /// without forwarding input, and use the session to observe the wait status.
    Reported {
        session: LoginSession,
        pty: PtyMaster,
        report: ExitReport,
    },
}

/// A verified login launcher and PTY awaiting Start. Dropping this before
/// Start abandons the preparation.
#[must_use]
pub struct LoginPreparation {
    session: LoginSession,
    pty: PtyMaster,
}

impl LoginPreparation {
    pub fn id(&self) -> ExecutionId {
        self.session.id()
    }

    /// Returns the verified identity of the guest-root launcher before Start.
    pub fn launcher(&self) -> &WorkerIdentityObservation {
        self.session.inner.observation()
    }

    /// Submits Start once. Save the ID first so it can be inspected if this
    /// future is cancelled. Use [`LoginSession::wait_for_launcher`] to observe
    /// the launcher after Start.
    pub async fn start(mut self, deadline: Instant) -> Result<LoginStartOutcome, LoginStartError> {
        let outcome = self
            .session
            .inner
            .start_until(StartOptions::default(), deadline)
            .await;
        let report = start_report(self.id(), outcome, self.session.inner.snapshot().report)?;
        let Self { session, pty } = self;
        match report {
            None => Ok(LoginStartOutcome::Accepted { session, pty }),
            Some(report) => Ok(LoginStartOutcome::Reported {
                session,
                pty,
                report,
            }),
        }
    }
}

fn start_report(
    id: ExecutionId,
    outcome: Result<StartOutcome, StartError>,
    observed: Option<ExitReport>,
) -> Result<Option<ExitReport>, LoginStartError> {
    // A lease can expire during the identity recheck. Retain the guest's
    // failure report even if the driver never sent Start.
    let report = match (outcome, observed) {
        (_, Some(report)) | (Ok(StartOutcome::Reported(report)), None) => report,
        (Ok(StartOutcome::Accepted), None) => return Ok(None),
        (Ok(StartOutcome::Unknown { cause }), None) => {
            return Err(LoginStartError::Unconfirmed { id, cause });
        }
        (Err(cause), None) => return Err(LoginStartError::NotAccepted { id, cause }),
    };
    match report.execution() {
        ExecutionStatus::NotStarted | ExecutionStatus::Failed { .. } => {
            Err(LoginStartError::LaunchFailed { id, report })
        }
        ExecutionStatus::Started => Ok(Some(report)),
        // A launcher wait status survives a race with exec observation.
        ExecutionStatus::Unknown if report.reason() == ExitReason::WorkerExited => Ok(Some(report)),
        ExecutionStatus::Starting | ExecutionStatus::Unknown => {
            Err(LoginStartError::LaunchUnconfirmed { id, report })
        }
    }
}

/// The observed wait status of the launcher, together with facts about its exec.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoginLauncherExit {
    pub status: ExitStatus,
    pub execution: ExecutionStatus,
    pub reason: ExitReason,
    pub failure: Option<GuestFailure>,
}

/// Launcher observation ended before a wait status arrived. The last report
/// may carry guest-side progress. Query the original ID for further updates.
#[derive(Debug)]
pub struct LoginWaitError {
    pub cause: Arc<BrokerSessionError>,
    pub last_report: Option<ExitReport>,
}

impl fmt::Display for LoginWaitError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("could not observe login launcher exit")?;
        if let Some(report) = self.last_report {
            write!(output, " (last guest report: {report:?})")?;
        }
        Ok(())
    }
}

impl std::error::Error for LoginWaitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Dropping this handle disconnects the observer. Stop the process tree using
/// [`GuestClient::stop_execution`] and this session's ID.
#[must_use]
pub struct LoginSession {
    inner: BrokerSession,
    id: ExecutionId,
}

impl LoginSession {
    pub fn id(&self) -> ExecutionId {
        self.id
    }

    /// Waits for the launcher's wait status, including exits caused by a stop
    /// request or a launch failure. The first reported status and its reason
    /// remain available after later tree updates or loss of control observation.
    /// Descendants may still be running or being reaped.
    /// Use [`GuestClient::inspect_execution`] to observe the process tree.
    pub async fn wait_for_launcher(&self) -> Result<LoginLauncherExit, LoginWaitError> {
        wait_for_launcher(self.inner.subscribe(), self.inner.launcher_exit()).await
    }
}

async fn wait_for_launcher(
    mut state: watch::Receiver<SessionSnapshot>,
    launcher_exit: &LauncherExit,
) -> Result<LoginLauncherExit, LoginWaitError> {
    let snapshot = state
        .wait_for(|snapshot| {
            snapshot.phase == SessionPhase::Finished || launcher_exit.report().is_some()
        })
        .await
        .map(|snapshot| snapshot.clone())
        .unwrap_or_else(|_| state.borrow().clone());

    if let Some(report) = launcher_exit.report() {
        if let Some(status) = report.exit() {
            return Ok(LoginLauncherExit {
                status,
                execution: report.execution(),
                reason: report.reason(),
                failure: report.failure(),
            });
        }
    }

    Err(LoginWaitError {
        cause: snapshot
            .error
            .unwrap_or_else(|| Arc::new(BrokerSessionError::DriverStopped)),
        last_report: snapshot.report,
    })
}

impl GuestClient {
    /// Prepares the guest's interactive login program and its PTY. A successful
    /// Start opens the terminal conversation with login.
    pub async fn prepare_login(
        &self,
        spec: LoginSpec,
        deadline: Instant,
    ) -> Result<LoginPreparation, LoginPrepareError> {
        let deadline = deadline.min(Instant::now() + self.options.timeouts.prepare);
        let environment = [
            ("TERM", spec.terminal.term),
            ("COLORTERM", spec.terminal.colorterm),
            ("NO_COLOR", spec.terminal.no_color),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (name.to_owned(), value)))
        .collect::<BTreeMap<_, _>>();
        let request = request::process_environment(&environment)
            .and_then(|environment| {
                PrepareRequest::managed_login(environment, spec.size)
                    .map_err(|error| RequestError::invalid("login", error))
            })
            .map_err(|error| LoginPrepareError::Prepare(PrepareError::InvalidRequest(error)))?;
        let offer = login::DEFINITION
            .offer_for_prepare(LOGIN_FEATURES.capabilities(), &request)
            .map_err(|_| LoginPrepareError::Negotiation(ExtensionExchangeError::InvalidExchange))?;
        let connection = self
            .connect(deadline, FeatureSet::EMPTY)
            .await
            .map_err(|error| LoginPrepareError::Prepare(PrepareError::Connect(error)))?;
        let connection = connection
            .select_extension(offer, deadline)
            .await
            .map_err(|error| match error {
                ExtensionSelectError::Unavailable(reason) => LoginPrepareError::Unavailable(reason),
                ExtensionSelectError::Exchange(error) => LoginPrepareError::Negotiation(error),
            })?;
        let (mut inner, info) = self
            .prepare_on(connection, request, deadline)
            .await
            .map_err(LoginPrepareError::Prepare)?;
        let Some(PreparedIo::Terminal(master)) = inner.take_io() else {
            unreachable!("login Ready supplies a PTY");
        };
        let pty = PtyMaster::for_login(master).map_err(|error| {
            LoginPrepareError::Prepare(PrepareError::Session {
                error: error.into(),
                last_snapshot: inner.snapshot(),
            })
        })?;
        let id = ExecutionId {
            broker: info.hello.response().broker_id(),
            preparation: inner.preparation_id(),
        };
        Ok(LoginPreparation {
            session: LoginSession { inner, id },
            pty,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/client/login.rs"]
mod tests;
