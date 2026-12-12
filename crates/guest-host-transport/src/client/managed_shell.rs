//! An account-selected PAM session, independent of the guest login program.

use std::collections::BTreeMap;

use lasper_guest_protocol::{extension::shell, PrepareRequest, ShellCommand};
use tokio::time::Instant;

use super::{
    request::process_environment, GuestClient, ManagedTerminalPreparation,
    ManagedTerminalPrepareError, PrepareError, RequestError,
};
use crate::{ExtensionExchangeError, TerminalSize};

const FEATURES: shell::FeatureSet = shell::FeatureSet::MANAGED_LIFETIME
    .union(shell::FeatureSet::COMMAND)
    .union(shell::FeatureSet::ENVIRONMENT);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ShellProgram {
    /// The account's configured shell, with a login-shell argv[0].
    #[default]
    AccountShell,
    /// An absolute guest path and exact argv. An empty argv uses the path as argv[0].
    Command {
        executable: String,
        argv: Vec<String>,
    },
}

/// Opens the guest's `login` PAM account and session stacks without a password
/// conversation. Guest PAM policy can change the initial environment.
#[derive(Clone, Debug)]
pub struct ShellSpec {
    pub user: String,
    pub program: ShellProgram,
    pub environment: BTreeMap<String, String>,
    pub size: TerminalSize,
}

impl GuestClient {
    /// Prepares an interactive account-selected shell. No PAM hooks run until
    /// Start. The same entry can start an explicit program instead of a shell.
    pub async fn prepare_shell(
        &self,
        spec: ShellSpec,
        deadline: Instant,
    ) -> Result<ManagedTerminalPreparation, ManagedTerminalPrepareError> {
        use ManagedTerminalPrepareError as Error;
        let deadline = deadline.min(Instant::now() + self.options.timeouts.prepare);
        let request = shell_request(&spec)
            .map_err(|error| Error::Prepare(PrepareError::InvalidRequest(error)))?;
        let offer = shell::DEFINITION
            .offer_for_prepare(FEATURES.capabilities(), &request)
            .map_err(|_| Error::Negotiation(ExtensionExchangeError::InvalidExchange))?;
        self.prepare_terminal_extension(offer, request, deadline)
            .await
    }
}

fn shell_request(spec: &ShellSpec) -> Result<PrepareRequest<'_>, RequestError> {
    let command = match &spec.program {
        ShellProgram::AccountShell => None,
        ShellProgram::Command { executable, argv } => Some(
            ShellCommand::try_from_iter(executable, argv.iter().map(String::as_str))
                .map_err(|error| RequestError::invalid("shell.program", error))?,
        ),
    };
    PrepareRequest::managed_shell(
        &spec.user,
        command,
        process_environment(&spec.environment)?,
        spec.size,
    )
    .map_err(|error| RequestError::invalid("shell", error))
}
