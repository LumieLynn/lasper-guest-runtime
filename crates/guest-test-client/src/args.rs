use clap::{
    builder::NonEmptyStringValueParser, error::ErrorKind, CommandFactory, Parser, Subcommand,
};
use lasper_guest_host_transport::{ExecutionId, StartOptions};
use std::ffi::OsString;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "lasper-guest-test-client",
    about = "Run commands, shells and interactive logins through a guest runtime",
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Run a command in the guest
    Exec(ExecOptions),
    /// Open the selected guest account's login shell
    Shell(AccountTarget),
    /// Open a terminal and let the guest prompt for login
    Login(Target),
    /// List, inspect or stop managed executions
    Session {
        #[command(flatten)]
        target: AccountTarget,
        #[command(subcommand)]
        operation: Management,
    },
}

#[derive(Debug, Eq, PartialEq, Subcommand)]
pub(super) enum Management {
    /// Show all active executions and recently retained results
    List,
    Inspect {
        id: ExecutionId,
    },
    Stop {
        id: ExecutionId,
    },
}

#[derive(Debug, clap::Args)]
pub(super) struct Target {
    /// Registered machine name on the host
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub(super) machine: String,
    /// Broker socket path inside the guest root
    #[arg(long, value_name = "PATH", default_value = crate::paths::BROKER_SOCKET, value_parser = absolute_guest_path)]
    pub(super) socket: String,
}

#[derive(Debug, clap::Args)]
struct AccountTarget {
    #[command(flatten)]
    target: Target,
    /// Existing guest account to run as
    #[arg(long, value_name = "USER", default_value = "root", value_parser = NonEmptyStringValueParser::new())]
    user: String,
}

#[derive(Debug, clap::Args)]
struct ExecOptions {
    #[command(flatten)]
    target: AccountTarget,
    /// Use an interactive PTY; requires a host terminal
    #[arg(long)]
    tty: bool,
    /// Return an execution ID and leave the command running in the guest
    #[arg(short = 'd', long, conflicts_with = "tty")]
    detach: bool,
    /// Limit execution to this many seconds (default: unlimited)
    #[arg(
        long,
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..=StartOptions::MAX_EXECUTION_TIMEOUT.as_secs())
    )]
    timeout: Option<u64>,
    /// Absolute guest program path followed by its arguments
    #[arg(last = true, required = true, num_args = 1.., value_name = "PROGRAM")]
    command: Vec<String>,
}

fn absolute_guest_path(value: &str) -> Result<String, &'static str> {
    if value.starts_with('/') {
        Ok(value.into())
    } else {
        Err("expected an absolute path inside the guest")
    }
}

#[derive(Debug)]
pub struct Args {
    pub(super) target: Target,
    pub(super) invocation: Invocation,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Invocation {
    Process(Process),
    Login,
    Management(Management),
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Process {
    pub(super) user: String,
    pub(super) program: Program,
    pub(super) stdio: Stdio,
    pub(super) execution_timeout: Option<Duration>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Program {
    LoginShell,
    Argv(Vec<String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Stdio {
    Terminal,
    Piped,
    Detached,
}

impl Args {
    pub fn parse() -> Self {
        Self::try_parse_from(std::env::args_os()).unwrap_or_else(|error| error.exit())
    }

    fn try_parse_from<I, T>(arguments: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let (target, invocation) = match Cli::try_parse_from(arguments)?.command {
            Action::Exec(options) => {
                if options
                    .command
                    .first()
                    .is_some_and(|path| !path.starts_with('/'))
                {
                    let mut cli = Cli::command();
                    cli.build();
                    return Err(cli.find_subcommand_mut("exec").unwrap().error(
                        ErrorKind::ValueValidation,
                        "the guest executable must be an absolute path",
                    ));
                }
                let stdio = if options.tty {
                    Stdio::Terminal
                } else if options.detach {
                    Stdio::Detached
                } else {
                    Stdio::Piped
                };
                (
                    options.target.target,
                    Invocation::Process(Process {
                        user: options.target.user,
                        program: Program::Argv(options.command),
                        stdio,
                        execution_timeout: options.timeout.map(Duration::from_secs),
                    }),
                )
            }
            Action::Shell(AccountTarget { target, user }) => (
                target,
                Invocation::Process(Process {
                    user,
                    program: Program::LoginShell,
                    stdio: Stdio::Terminal,
                    execution_timeout: None,
                }),
            ),
            Action::Login(target) => (target, Invocation::Login),
            Action::Session { target, operation } => {
                (target.target, Invocation::Management(operation))
            }
        };
        Ok(Self { target, invocation })
    }
}

#[cfg(test)]
#[path = "../tests/args.rs"]
mod tests;
