mod args;
mod outcome;
mod output;
mod paths;
mod session;
mod target;
mod terminal;

use anyhow::{bail, Context, Result};
use lasper_guest_host_transport::{
    ClientOptions, GuestClient, MachineTarget, Prepared, ProcessSpec, Program, SessionIo,
    StartOptions, StartOutcome, Stdio,
};
use lasper_guest_protocol::{FeatureSet, TerminalSize};
use session::SessionAction;
use std::{collections::BTreeMap, sync::Arc};
use tokio::time::{Duration, Instant};

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run(args::Args::parse()).await {
        Ok(status) => std::process::ExitCode::from(status),
        Err(error) => {
            eprintln!("guest test client: {error:#}");
            std::process::ExitCode::from(125)
        }
    }
}

async fn run(args: args::Args) -> Result<u8> {
    let mut stop = session::StopSignals::new(args.tty)?;
    let terminal = args.tty.then(terminal::Terminal::open).transpose()?;
    let size = terminal
        .as_ref()
        .map(terminal::Terminal::size)
        .transpose()?;
    let options = StartOptions {
        terminal_size: size,
        execution_timeout: args.execution_timeout,
    };
    let Prepared { mut session, io } = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest command cancelled before Start"),
        prepared = prepare(args, size) => prepared?,
    };
    // Check for a pending stop before polling Start, even when Prepare just succeeded.
    let start = tokio::select! {
        biased;
        _ = stop.recv() => None,
        result = session.start(options, Instant::now() + Duration::from_secs(5)) => Some(result),
    };
    let accepted = matches!(start, Some(Ok(StartOutcome::Accepted)));
    let drain = async {
        match io {
            SessionIo::Terminal(pty) if accepted => {
                terminal
                    .as_ref()
                    .context("missing host terminal")?
                    .relay(pty.into_owned_fd())
                    .await
            }
            SessionIo::Terminal(mut pty) => {
                output::copy(&mut pty, &mut tokio::io::stdout()).await?;
                Ok(())
            }
            SessionIo::Pipes {
                mut stdout,
                mut stderr,
            } => {
                let mut host_stdout = tokio::io::stdout();
                let mut host_stderr = tokio::io::stderr();
                output::pipes(
                    &mut stdout,
                    &mut stderr,
                    &mut host_stdout,
                    &mut host_stderr,
                    || async {
                        let _ = session.close().await;
                    },
                )
                .await?;
                Ok(())
            }
        }
    };
    let action = if accepted {
        SessionAction::WaitForExit
    } else {
        SessionAction::RequestCleanup
    };
    let completion =
        session::observe(action, session.wait(), session.close(), stop.recv(), drain).await;
    let Some(start) = start else {
        let snapshot = session.snapshot();
        return outcome::interrupted_start(
            completion.and_then(outcome::completion_status),
            snapshot.submission,
            snapshot.report.map(|report| report.execution()),
        );
    };
    let completion = completion?;
    if let StartOutcome::Unknown { cause } = start? {
        bail!("Start outcome is unknown; the command may have run: {cause}");
    }
    outcome::completion_status(completion)
}

async fn prepare(args: args::Args, size: Option<TerminalSize>) -> Result<Prepared> {
    let source = target::HostMachines::connect()
        .await
        .context("connect to host system bus")?;
    let target = Arc::new(
        MachineTarget::resolve(&source, &args.machine)
            .await
            .context("resolve registered machine")?,
    );
    let client = GuestClient::new(
        target,
        ClientOptions {
            endpoint: args.socket,
            required_features: if args.execution_timeout.is_some() {
                FeatureSet::EXECUTION_TIMEOUT
            } else {
                FeatureSet::from_bits(0)
            },
            ..ClientOptions::default()
        },
    )?;
    let mut environment = BTreeMap::new();
    if args.tty {
        for name in ["TERM", "COLORTERM", "NO_COLOR"] {
            if let Ok(value) = std::env::var(name) {
                environment.insert(name.into(), value);
            }
        }
    }
    let spec = ProcessSpec {
        user: args.user,
        program: if args.command.is_empty() {
            Program::LoginShell
        } else {
            Program::Argv(args.command)
        },
        stdio: match size {
            Some(size) => Stdio::Terminal { size },
            None => Stdio::Piped,
        },
        environment,
    };
    Ok(client
        .prepare(spec, Instant::now() + Duration::from_secs(5))
        .await?)
}
