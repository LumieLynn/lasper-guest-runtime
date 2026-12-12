mod args;
mod outcome;
mod output;
mod paths;
mod session;
mod target;
mod terminal;

use anyhow::{bail, Context, Result};
use lasper_guest_host_transport::{
    ClientOptions, DetachedProcessSpec, DetachedStartError, ExecutionId, ExtensionUnavailable,
    GuestClient, LoginSpec, LoginTerminal, MachineTarget, ManagedTerminalPreparation,
    ManagedTerminalPrepareError, Prepared, ProcessSpec, Program, SessionIo, ShellProgram,
    ShellSpec, StartOptions, StartOutcome, Stdio, StopOutcome, TerminalSize,
};
use session::SessionAction;
use std::{collections::BTreeMap, sync::Arc};
use tokio::time::{Duration, Instant};

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run(args::Args::parse()).await {
        Ok(status) => std::process::ExitCode::from(status),
        Err(error) => {
            eprintln!("guest test client: {error:#}");
            std::process::ExitCode::from(outcome::error_status(&error))
        }
    }
}

async fn run(args: args::Args) -> Result<u8> {
    let args::Args { target, invocation } = args;
    match invocation {
        args::Invocation::Management(request) => run_management(&target, request).await,
        args::Invocation::Process(process) => run_process(&target, process).await,
        args::Invocation::Login => run_login(&target).await,
        args::Invocation::Shell {
            user,
            program,
            environment,
        } => run_shell(&target, user, program, environment).await,
    }
}

async fn run_process(target: &args::Target, process: args::Process) -> Result<u8> {
    if process.stdio == args::Stdio::Detached {
        return run_detached(target, process).await;
    }
    let terminal_mode = process.stdio == args::Stdio::Terminal;
    let mut stop = session::StopSignals::new(terminal_mode)?;
    let terminal = terminal_mode.then(terminal::Terminal::open).transpose()?;
    let options = StartOptions {
        terminal_size: terminal
            .as_ref()
            .map(terminal::Terminal::size)
            .transpose()?,
        execution_timeout: process.execution_timeout,
    };
    let spec = attached_process_spec(process, options.terminal_size)?;
    let prepared = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest command cancelled before Start"),
        prepared = async {
            let client = connect(target).await?;
            let deadline = Instant::now() + Duration::from_secs(5);
            Ok::<_, anyhow::Error>(client.prepare_with_start_options(spec, &options, deadline).await?)
        } => prepared?,
    };
    run_attached(prepared, terminal.as_ref(), options, &mut stop).await
}

async fn run_attached(
    Prepared { mut session, io }: Prepared,
    terminal: Option<&terminal::Terminal>,
    options: StartOptions,
    stop: &mut session::StopSignals,
) -> Result<u8> {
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
                terminal.context("missing host terminal")?.relay(pty).await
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

async fn run_login(target: &args::Target) -> Result<u8> {
    let mut stop = session::StopSignals::new(true)?;
    let terminal = terminal::Terminal::open()?;
    let spec = LoginSpec {
        size: terminal.size()?,
        terminal: LoginTerminal {
            term: std::env::var("TERM").ok(),
            colorterm: std::env::var("COLORTERM").ok(),
            no_color: std::env::var("NO_COLOR").ok(),
        },
    };
    let preparation = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest login cancelled before Start"),
        result = async {
            let client = connect(target).await?;
            let deadline = Instant::now() + Duration::from_secs(5);
            Ok::<_, anyhow::Error>(client.prepare_login(spec, deadline).await?)
        } => result?,
    };
    let id = preparation.id();
    output::login_session(&mut std::io::stderr().lock(), id)?;
    run_managed_terminal(target, terminal, stop, preparation).await
}

async fn run_shell(
    target: &args::Target,
    user: String,
    program: ShellProgram,
    environment: BTreeMap<String, String>,
) -> Result<u8> {
    let mut stop = session::StopSignals::new(true)?;
    let terminal = terminal::Terminal::open()?;
    let size = terminal.size()?;
    let spec = ShellSpec {
        user,
        program,
        environment: with_terminal_environment(environment),
        size,
    };
    let (client, deadline, result) = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest shell cancelled before Start"),
        result = async {
            let client = connect(target).await?;
            let deadline = Instant::now() + Duration::from_secs(5);
            let preparation = client.prepare_shell(spec.clone(), deadline).await;
            Ok::<_, anyhow::Error>((client, deadline, preparation))
        } => result?,
    };
    let preparation = match result {
        Ok(preparation) => preparation,
        Err(error) => {
            let (reason, spec) = attached_shell_fallback(spec, error)?;
            output::shell_fallback(&mut std::io::stderr().lock(), reason)?;
            let options = StartOptions {
                terminal_size: Some(size),
                ..Default::default()
            };
            let prepared = tokio::select! {
                biased;
                _ = stop.recv() => bail!("guest shell cancelled before Start"),
                result = client.prepare_with_start_options(spec, &options, deadline) => result?,
            };
            return run_attached(prepared, Some(&terminal), options, &mut stop).await;
        }
    };
    let id = preparation.id();
    output::shell_session(&mut std::io::stderr().lock(), id)?;
    run_managed_terminal(target, terminal, stop, preparation).await
}

async fn run_managed_terminal(
    target: &args::Target,
    terminal: terminal::Terminal,
    mut stop: session::StopSignals,
    preparation: ManagedTerminalPreparation,
) -> Result<u8> {
    let id = preparation.id();
    let started = tokio::select! {
        biased;
        _ = stop.recv() => bail!("terminal startup interrupted for execution {id}. Use session inspect with the same machine and socket"),
        result = preparation.start(Instant::now() + Duration::from_secs(5)) => result?,
    };
    let interactive = started.accepts_input();
    if interactive {
        let _ = output::login_connected(&mut std::io::stderr().lock(), &target.machine);
    }
    tokio::select! {
        _ = stop.recv() => Ok(128 + libc::SIGTERM as u8),
        result = terminal.relay_managed(started.pty, interactive, started.session.wait_for_primary()) => match result? {
            Some(report) => outcome::terminal_status(report),
            None => Ok(0),
        },
    }
}

fn attached_shell_fallback(
    spec: ShellSpec,
    error: ManagedTerminalPrepareError,
) -> Result<(ExtensionUnavailable, ProcessSpec), ManagedTerminalPrepareError> {
    // Unavailable is returned before Prepare; no execution can have started.
    let ManagedTerminalPrepareError::Unavailable(reason) = error else {
        return Err(error);
    };
    let program = match spec.program {
        ShellProgram::AccountShell => Program::LoginShell,
        // The CLI already puts the executable path in argv[0].
        ShellProgram::Command { argv, .. } => Program::Argv(argv),
    };
    Ok((
        reason,
        ProcessSpec {
            user: spec.user,
            program,
            stdio: Stdio::Terminal { size: spec.size },
            environment: spec.environment,
        },
    ))
}

async fn run_detached(target: &args::Target, process: args::Process) -> Result<u8> {
    let args::Program::Argv(argv) = process.program else {
        bail!("detached execution requires a command");
    };
    let mut stop = session::StopSignals::new(false)?;
    let (client, preparation) = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest command cancelled before Start"),
        result = async {
            let client = connect(target).await?;
            let preparation = client.prepare_detached(
                DetachedProcessSpec {
                    user: process.user,
                    argv,
                    environment: process.environment,
                    execution_timeout: process.execution_timeout,
                },
                Instant::now() + Duration::from_secs(5),
            ).await?;
            Ok::<_, anyhow::Error>((client, preparation))
        } => result?,
    };
    let id = preparation.id();
    tokio::select! {
        biased;
        _ = stop.recv() => bail!(
            "startup wait interrupted for execution {id}. Use session inspect with the same machine and socket"
        ),
        result = async {
            let id = match preparation.start(Instant::now() + Duration::from_secs(5)).await {
                Ok(id) | Err(DetachedStartError::Unconfirmed { id, .. }) => id,
                Err(error) => return Err(error.into()),
            };
            report_detached_launch(&client, id).await
        } => result,
    }
}

async fn run_management(target: &args::Target, operation: args::Management) -> Result<u8> {
    let client = connect(target).await?;
    let deadline = Instant::now() + Duration::from_secs(5);
    match operation {
        args::Management::List => {
            let executions = client.list_executions(deadline).await?;
            output::execution_list(&mut std::io::stdout().lock(), &executions)?;
        }
        args::Management::Inspect { id } => {
            let inspection = client
                .inspect_execution(id, deadline)
                .await?
                .with_context(|| format!("execution {id} was not found"))?;
            output::execution_inspection(&mut std::io::stdout().lock(), &inspection)?;
        }
        args::Management::Stop { id } => {
            let result = client
                .stop_execution(id, deadline)
                .await?
                .with_context(|| format!("execution {id} was not found"))?;
            output::execution_stop(&mut std::io::stdout().lock(), result)?;
            if result.outcome == StopOutcome::GuardianLost {
                bail!("could not stop execution because the guardian was lost");
            }
        }
    }
    Ok(0)
}

async fn connect(target_options: &args::Target) -> Result<GuestClient> {
    let source = target::HostMachines::connect()
        .await
        .context("connect to host system bus")?;
    let target = Arc::new(
        MachineTarget::resolve(&source, &target_options.machine)
            .await
            .context("resolve registered machine")?,
    );
    Ok(GuestClient::new(
        target,
        ClientOptions {
            endpoint: target_options.socket.clone(),
            ..ClientOptions::default()
        },
    )?)
}

fn attached_process_spec(
    process: args::Process,
    terminal_size: Option<TerminalSize>,
) -> Result<ProcessSpec> {
    let (stdio, environment) = match (process.stdio, terminal_size) {
        (args::Stdio::Terminal, Some(size)) => (
            Stdio::Terminal { size },
            with_terminal_environment(process.environment),
        ),
        (args::Stdio::Piped, None) => (Stdio::Piped, process.environment),
        _ => bail!("execution mode and host terminal do not match"),
    };
    let program = match process.program {
        args::Program::Argv(argv) => Program::Argv(argv),
        args::Program::LoginShell => Program::LoginShell,
    };
    Ok(ProcessSpec {
        user: process.user,
        program,
        stdio,
        environment,
    })
}

fn with_terminal_environment(
    mut environment: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    for name in ["TERM", "COLORTERM", "NO_COLOR"] {
        if let Ok(value) = std::env::var(name) {
            environment.entry(name.into()).or_insert(value);
        }
    }
    environment
}

async fn report_detached_launch(client: &GuestClient, id: ExecutionId) -> Result<u8> {
    use std::io::Write;

    let deadline = Instant::now() + Duration::from_secs(5);
    client
        .wait_for_detached_launch(id, deadline)
        .await
        .with_context(|| format!("execution {id}"))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{id}")
        .and_then(|()| stdout.flush())
        .with_context(|| format!("failed to write ID for started execution {id}"))?;
    Ok(0)
}

#[cfg(test)]
#[path = "../tests/shell.rs"]
mod shell_tests;
