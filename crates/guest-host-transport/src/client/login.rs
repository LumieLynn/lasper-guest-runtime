//! Prepares a login launcher and observes it independently of its process tree.

use super::{
    request, GuestClient, ManagedTerminalPreparation, ManagedTerminalPrepareError, PrepareError,
    RequestError,
};
use crate::{ExtensionExchangeError, TerminalSize};
use lasper_guest_protocol::{extension::login, PrepareRequest};
use std::collections::BTreeMap;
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

impl GuestClient {
    /// Prepares the guest's interactive login program and its PTY. A successful
    /// Start opens the terminal conversation with login.
    pub async fn prepare_login(
        &self,
        spec: LoginSpec,
        deadline: Instant,
    ) -> Result<ManagedTerminalPreparation, ManagedTerminalPrepareError> {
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
            .map_err(|error| {
                ManagedTerminalPrepareError::Prepare(PrepareError::InvalidRequest(error))
            })?;
        let offer = login::DEFINITION
            .offer_for_prepare(LOGIN_FEATURES.capabilities(), &request)
            .map_err(|_| {
                ManagedTerminalPrepareError::Negotiation(ExtensionExchangeError::InvalidExchange)
            })?;
        self.prepare_terminal_extension(offer, request, deadline)
            .await
    }
}
