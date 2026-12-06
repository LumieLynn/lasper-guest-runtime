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
    StartOptions, StartOutcome, StartSubmission, Stdio,
};
use lasper_guest_protocol::{
    managed::{ExecutionId, Launch, Request, Tree},
    FeatureSet, TerminalSize,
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
    let terminal_mode = stdio == args::Stdio::Terminal;
    let detached = stdio == args::Stdio::Detached;
    let mut stop = session::StopSignals::new(terminal_mode)?;
    let terminal = terminal_mode.then(terminal::Terminal::open).transpose()?;
    let size = terminal
        .as_ref()
        .map(terminal::Terminal::size)
        .transpose()?;
    let options = StartOptions {
        terminal_size: size,
        execution_timeout,
    };
    let (client, Prepared { mut session, io }) = tokio::select! {
        biased;
        _ = stop.recv() => bail!("guest command cancelled before Start"),
        prepared = async {
            let client = connect(target, execution_timeout).await?;
            let prepared = prepare(&client, target, program, stdio, size).await?;
            Ok::<_, anyhow::Error>((client, prepared))
        } => prepared?,
    };
    // Check for a pending stop before polling Start, even when Prepare just succeeded.
    let start = tokio::select! {
        biased;
        _ = stop.recv() => None,
        result = session.start(options, Instant::now() + Duration::from_secs(5)) => Some(result),
    };
    if detached {
        let id = session
            .managed_execution_id()
            .context("detached execution has no managed ID")?;
        if start.is_none() && session.snapshot().submission == StartSubmission::NotSubmitted {
            bail!("guest command cancelled before Start");
        }
        if let Some(Err(error)) = start {
            return Err(error.into());
        }
        return confirm_detached(&client, id).await;
    }
    let accepted = matches!(start, Some(Ok(StartOutcome::Accepted)));
    let drain = async {
        match io {
            SessionIo::Detached => unreachable!("detached I/O is handled before relay"),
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

async fn run_management(target: &args::Target, request: Request) -> Result<u8> {
    let client = connect(target, None).await?;
    let response = client
        .manage(request, Instant::now() + Duration::from_secs(5))
        .await?;
    let status = response.statuses.first();
    if let Request::Inspect(id) | Request::Stop(id) = request {
        if status.is_none() {
            bail!("execution {id} was not found");
        }
    }
    output::managed(
        &mut std::io::stdout().lock(),
        request,
        response.broker,
        &response.statuses,
        response.command.as_ref(),
        response.execution_timeout,
    )?;
    if matches!(request, Request::Stop(_))
        && status.is_some_and(|status| status.tree == Tree::GuardianLost)
    {
        bail!("could not stop execution because the guardian was lost");
    }
    Ok(0)
}

async fn connect(
    target_options: &args::Target,
    execution_timeout: Option<Duration>,
) -> Result<GuestClient> {
    let source = target::HostMachines::connect()
        .await
        .context("connect to host system bus")?;
    let target = Arc::new(
        MachineTarget::resolve(&source, &target_options.machine)
            .await
            .context("resolve registered machine")?,
    );
    let mut features = FeatureSet::EMPTY;
    if execution_timeout.is_some() {
        features = features.union(FeatureSet::EXECUTION_TIMEOUT);
    }
    Ok(GuestClient::new(
        target,
        ClientOptions {
            endpoint: target_options.socket.clone(),
            required_features: features,
            ..ClientOptions::default()
        },
    )?)
}

async fn prepare(
    client: &GuestClient,
    target: &args::Target,
    program: args::Program,
    stdio: args::Stdio,
    size: Option<TerminalSize>,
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
        stdio: match (stdio, size) {
            (args::Stdio::Terminal, Some(size)) => Stdio::Terminal { size },
            (args::Stdio::Piped, None) => Stdio::Piped,
            (args::Stdio::Detached, None) => Stdio::Detached,
            _ => bail!("execution mode and host terminal do not match"),
        },
        environment,
    };
    Ok(client
        .prepare(spec, Instant::now() + Duration::from_secs(5))
        .await?)
}

async fn confirm_detached(client: &GuestClient, id: ExecutionId) -> Result<u8> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let response = client
            .manage(Request::Inspect(id), deadline)
            .await
            .with_context(|| format!("could not confirm detached execution {id}"))?;
        let status = response
            .statuses
            .first()
            .with_context(|| format!("execution {id} was not found"))?;
        match (status.launch, status.tree) {
            (Launch::Started, _) => {
                use std::io::Write;
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "{id}")?;
                stdout.flush()?;
                return Ok(0);
            }
            (Launch::Failed(errno), _) => {
                return Err(outcome::ExecFailure(errno)).with_context(|| format!("execution {id}"));
            }
            (Launch::Unknown, _) | (_, Tree::Complete | Tree::GuardianLost) => {
                bail!(
                    "could not confirm startup of execution {id} (launch: {}, tree: {})",
                    output::launch_label(status.launch),
                    output::tree_label(status.tree)
                );
            }
            _ if Instant::now() >= deadline => bail!("timed out confirming execution {id}"),
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}
