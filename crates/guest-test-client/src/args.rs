use clap::{
    builder::NonEmptyStringValueParser, error::ErrorKind, CommandFactory, Parser, Subcommand,
};
use lasper_guest_host_transport::{ExecutionId, ShellProgram, StartOptions};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "lasper-guest-test-client",
    about = "Run commands and open interactive sessions in a guest",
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
    /// Open a shell as a guest user
    #[command(
        after_help = "The guest uses PAM to set up the session without a login prompt. You can disconnect without ending the session. If the guest does not offer PAM shell sessions, the shell runs without PAM and ends when you disconnect."
    )]
    Shell(ShellOptions),
    /// Open a shell that ends when you disconnect
    #[command(
        name = "shell-attached",
        after_help = "Run the account's configured shell directly, without PAM."
    )]
    AttachedShell(ShellTarget),
    /// Log in with guest credentials
    #[command(
        after_help = "The guest's /bin/login prompts for your account and handles authentication. Disconnecting does not stop the session. To stop it, pass its execution ID to session stop."
    )]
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
    /// Override the broker socket path inside the guest
    #[arg(
        long, value_name = "PATH", default_value = crate::paths::BROKER_SOCKET,
        hide_default_value = true, value_parser = absolute_guest_path
    )]
    pub(super) socket: String,
}

#[derive(Debug, clap::Args)]
struct AccountTarget {
    #[command(flatten)]
    target: Target,
    /// Guest account to run as (root if omitted)
    #[arg(
        long, value_name = "USER", default_value = "root",
        hide_default_value = true, value_parser = NonEmptyStringValueParser::new()
    )]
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

#[derive(Debug, clap::Args)]
struct ShellTarget {
    #[command(flatten)]
    account: AccountTarget,
    /// Set an environment variable in the guest (repeatable)
    #[arg(short = 'E', long, value_name = "NAME=VALUE", value_parser = environment_entry)]
    env: Vec<(String, String)>,
}

#[derive(Debug, clap::Args)]
struct ShellOptions {
    #[command(flatten)]
    target: ShellTarget,
    /// Absolute guest program path and arguments; omit to use the account's shell
    #[arg(last = true, num_args = 1.., value_name = "PROGRAM")]
    command: Vec<String>,
}

fn environment_entry(value: &str) -> Result<(String, String), &'static str> {
    let (name, value) = value.split_once('=').ok_or("expected NAME=VALUE")?;
    if name.is_empty() {
        return Err("expected an environment variable name");
    }
    Ok((name.into(), value.into()))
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
    Shell {
        user: String,
        program: ShellProgram,
        environment: BTreeMap<String, String>,
    },
    Login,
    Management(Management),
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Process {
    pub(super) user: String,
    pub(super) program: Program,
    pub(super) stdio: Stdio,
    pub(super) execution_timeout: Option<Duration>,
    pub(super) environment: BTreeMap<String, String>,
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
                        environment: BTreeMap::new(),
                    }),
                )
            }
            Action::Shell(options) => {
                let ShellTarget {
                    account: AccountTarget { target, user },
                    env,
                } = options.target;
                let mut command = options.command.into_iter();
                let program = if let Some(executable) = command.next() {
                    if !executable.starts_with('/') {
                        return Err(Cli::command().error(
                            ErrorKind::ValueValidation,
                            "the guest executable must be an absolute path",
                        ));
                    }
                    let argv = std::iter::once(executable.clone()).chain(command).collect();
                    ShellProgram::Command { executable, argv }
                } else {
                    ShellProgram::AccountShell
                };
                (
                    target,
                    Invocation::Shell {
                        user,
                        program,
                        environment: env.into_iter().collect(),
                    },
                )
            }
            Action::AttachedShell(ShellTarget {
                account: AccountTarget { target, user },
                env,
            }) => (
                target,
                Invocation::Process(Process {
                    user,
                    program: Program::LoginShell,
                    stdio: Stdio::Terminal,
                    execution_timeout: None,
                    environment: env.into_iter().collect(),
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
