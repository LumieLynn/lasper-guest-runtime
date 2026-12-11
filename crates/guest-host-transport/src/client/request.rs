//! Owned process settings and their conversion to a Prepare request.

use super::RequestError;
use lasper_guest_protocol::{
    CommandArgv, ExecutionKind, GuestProcess, PrepareRequest, ProcessEnvironment, TerminalSize,
};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct ProcessSpec {
    pub user: String,
    pub program: Program,
    pub stdio: Stdio,
    pub environment: BTreeMap<String, String>,
}

/// A detached command managed by execution ID.
#[derive(Clone, Debug)]
pub struct DetachedProcessSpec {
    pub user: String,
    pub argv: Vec<String>,
    pub environment: BTreeMap<String, String>,
    /// Chosen when preparing the command. The guest starts the timer when it accepts Start.
    pub execution_timeout: Option<std::time::Duration>,
}

#[derive(Clone, Debug)]
pub enum Program {
    LoginShell,
    Argv(Vec<String>),
}

#[derive(Clone, Debug)]
pub enum Stdio {
    Terminal { size: TerminalSize },
    Piped,
}

pub(super) fn to_prepare_request(spec: &ProcessSpec) -> Result<PrepareRequest<'_>, RequestError> {
    let process = match &spec.program {
        Program::LoginShell => GuestProcess::LoginShell,
        Program::Argv(args) => command(args)?,
    };
    let (execution, size) = match spec.stdio {
        Stdio::Terminal { size } => (ExecutionKind::Terminal, Some(size)),
        Stdio::Piped => (ExecutionKind::Piped, None),
    };
    prepare_request(&spec.user, execution, process, &spec.environment, size)
}

pub(super) fn detached_request(
    spec: &DetachedProcessSpec,
) -> Result<PrepareRequest<'_>, RequestError> {
    prepare_request(
        &spec.user,
        ExecutionKind::Detached,
        command(&spec.argv)?,
        &spec.environment,
        None,
    )
}

fn command(argv: &[String]) -> Result<GuestProcess<'_>, RequestError> {
    CommandArgv::try_from_iter(argv.iter().map(String::as_str))
        .map(GuestProcess::Command)
        .map_err(|error| RequestError::invalid("program.argv", error))
}

fn prepare_request<'a>(
    user: &'a str,
    execution: ExecutionKind,
    process: GuestProcess<'a>,
    environment: &'a BTreeMap<String, String>,
    size: Option<TerminalSize>,
) -> Result<PrepareRequest<'a>, RequestError> {
    let environment = process_environment(environment)?;
    PrepareRequest::new(user, execution, process, environment, size)
        .map_err(|error| RequestError::invalid("process", error))
}

pub(super) fn process_environment(
    environment: &BTreeMap<String, String>,
) -> Result<ProcessEnvironment<'_>, RequestError> {
    ProcessEnvironment::new(
        environment
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    )
    .map_err(|error| RequestError::invalid("environment", error))
}

#[cfg(test)]
#[path = "../../tests/client/request.rs"]
mod tests;
