mod args;
mod outcome;
mod output;
mod paths;
mod session;
mod target;
mod terminal;

use anyhow::{bail, Context, Result};
use lasper_guest_host_transport::{
    ClientOptions, DetachedProcessSpec, DetachedStartError, ExecutionId, GuestClient,
    MachineTarget, Prepared, ProcessSpec, Program, SessionIo, StartOptions, StartOutcome, Stdio,
    StopOutcome,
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
    }
}

async fn run_process(target: &args::Target, process: args::Process) -> Result<u8> {
    let args::Process {
        program,
        stdio,
        execution_timeout,
    } = process;
    if stdio == args::Stdio::Detached {
        let args::Program::Argv(argv) = program else {
            bail!("detached execution requires a command");
        };
        return run_detached(target, argv, execution_timeout).await;
    }
    let terminal_mode = stdio == args::Stdio::Terminal;
    let mut stop = session::StopSignals::new(terminal_mode)?;
    let terminal = terminal_mode.then(terminal::Terminal::open).transpose()?;
    let options = StartOptions {
        terminal_size: terminal
            .as_ref()
            .map(terminal::Terminal::size)
            .transpose()?,
        execution_timeout,
    };
    let Prepared { mut session, io } = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest command cancelled before Start"),
        prepared = async {
            let client = connect(target).await?;
            prepare(&client, target, program, stdio, &options).await
        } => prepared?,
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
                    .relay(pty)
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

async fn run_detached(
    target: &args::Target,
    argv: Vec<String>,
    execution_timeout: Option<Duration>,
) -> Result<u8> {
    let mut stop = session::StopSignals::new(false)?;
    let (client, preparation) = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest command cancelled before Start"),
        result = async {
            let client = connect(target).await?;
            let preparation = client.prepare_detached(
                DetachedProcessSpec {
                    user: target.user.clone(),
                    argv,
                    environment: BTreeMap::new(),
                    execution_timeout,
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

async fn prepare(
    client: &GuestClient,
    target: &args::Target,
    program: args::Program,
    stdio: args::Stdio,
    options: &StartOptions,
) -> Result<Prepared> {
    let mut environment = BTreeMap::new();
    if stdio == args::Stdio::Terminal {
        for name in ["TERM", "COLORTERM", "NO_COLOR"] {
            if let Ok(value) = std::env::var(name) {
                environment.insert(name.into(), value);
            }
        }
    }
    let spec = ProcessSpec {
        user: target.user.clone(),
        program: match program {
            args::Program::LoginShell => Program::LoginShell,
            args::Program::Argv(argv) => Program::Argv(argv),
        },
        stdio: match (stdio, options.terminal_size) {
            (args::Stdio::Terminal, Some(size)) => Stdio::Terminal { size },
            (args::Stdio::Piped, None) => Stdio::Piped,
            _ => bail!("execution mode and host terminal do not match"),
        },
        environment,
    };
    Ok(client
        .prepare_with_start_options(spec, options, Instant::now() + Duration::from_secs(5))
        .await?)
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
