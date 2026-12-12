use std::{future::Future, io};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use lasper_guest_host_transport::{
    CommandPreview, ExecutionDetails, ExecutionId, ExecutionInspection, ExecutionSummary,
    ExecutionTimeout, ExitReason, ExitStatus, ExtensionUnavailable, Launch, ManagedKind,
    StopOutcome, StopResult, Tree,
};

const INSPECT_LABEL_WIDTH: usize = "Execution timeout".len();

pub fn login_session(output: &mut impl io::Write, id: ExecutionId) -> io::Result<()> {
    writeln!(output, "Managed login session")?;
    writeln!(output, "  Execution ID  {id}")?;
    output.flush()
}

pub fn shell_session(output: &mut impl io::Write, id: ExecutionId) -> io::Result<()> {
    writeln!(output, "Managed shell session")?;
    writeln!(output, "  Execution ID  {id}")?;
    output.flush()
}

pub fn shell_fallback(output: &mut impl io::Write, reason: ExtensionUnavailable) -> io::Result<()> {
    writeln!(
        output,
        "PAM shell session unavailable ({reason}); opening an attached session without PAM."
    )?;
    output.flush()
}

pub fn login_connected(output: &mut impl io::Write, machine: &str) -> io::Result<()> {
    writeln!(
        output,
        "Connected to machine {machine}. Press ^] three times within 1s to disconnect."
    )?;
    output.flush()
}

pub fn execution_list(
    output: &mut impl io::Write,
    executions: &[ExecutionSummary],
) -> io::Result<()> {
    if executions.is_empty() {
        writeln!(output, "No executions.")?;
        return output.flush();
    }
    writeln!(
        output,
        "{:<64}  {:<8}  {:<10}  {:<13}  PROCESS EXIT",
        "EXECUTION ID", "KIND", "LAUNCH", "PROCESS TREE"
    )?;
    for execution in executions {
        write!(
            output,
            "{}  {:<8}  {:<10}  {:<13}  ",
            execution.id,
            match execution.kind {
                ManagedKind::DetachedCommand => "Command",
                ManagedKind::LoginSession => "Login",
                ManagedKind::ShellSession => "Shell",
            },
            launch_label(execution.launch),
            tree_label(execution.tree),
        )?;
        write_primary(output, execution.primary)?;
    }
    output.flush()
}

pub fn execution_inspection(
    output: &mut impl io::Write,
    inspection: &ExecutionInspection,
) -> io::Result<()> {
    let summary = inspection.summary;
    write_execution_heading(output, summary.kind, summary.id)?;
    match &inspection.details {
        ExecutionDetails::DetachedCommand {
            command,
            execution_timeout,
        } => {
            if let Some(command) = command {
                write_command(output, command)?;
            }
            write_execution_timeout(output, *execution_timeout)?;
        }
        ExecutionDetails::LoginSession | ExecutionDetails::ShellSession => {}
    }
    write_status(
        output,
        summary.kind,
        summary.launch,
        summary.tree,
        summary.primary,
        summary.reason,
    )?;
    output.flush()
}

pub fn execution_stop(output: &mut impl io::Write, result: StopResult) -> io::Result<()> {
    write_execution_heading(output, result.kind, result.id)?;
    let tree = match result.outcome {
        StopOutcome::Stopping => {
            write_field_label(output, "Stop request")?;
            writeln!(output, "Queued")?;
            Tree::Stopping
        }
        StopOutcome::Complete => Tree::Complete,
        StopOutcome::GuardianLost => Tree::GuardianLost,
    };
    write_status(
        output,
        result.kind,
        result.launch,
        tree,
        result.primary,
        result.reason,
    )?;
    output.flush()
}

fn write_execution_heading(
    output: &mut impl io::Write,
    kind: ManagedKind,
    id: ExecutionId,
) -> io::Result<()> {
    match kind {
        ManagedKind::DetachedCommand => writeln!(output, "Execution {id}"),
        ManagedKind::LoginSession => writeln!(output, "Login session {id}"),
        ManagedKind::ShellSession => writeln!(output, "Shell session {id}"),
    }
}

fn write_status(
    output: &mut impl io::Write,
    kind: ManagedKind,
    launch: Launch,
    tree: Tree,
    primary: Option<ExitStatus>,
    reason: Option<ExitReason>,
) -> io::Result<()> {
    write_field_label(output, "Launch")?;
    write!(output, "{}", launch_label(launch))?;
    if let Launch::Failed(errno) = launch {
        write!(output, " ({})", io::Error::from_raw_os_error(errno))?;
    }
    writeln!(output)?;
    write_field_label(output, "Process tree")?;
    writeln!(output, "{}", tree_label(tree))?;
    let process = match kind {
        ManagedKind::DetachedCommand => "Primary process",
        ManagedKind::LoginSession => "Login launcher",
        ManagedKind::ShellSession => "Shell program",
    };
    write_field_label(output, process)?;
    write_primary(output, primary)?;
    write_field_label(output, "Exit reason")?;
    match reason {
        Some(reason) => writeln!(output, "{}", exit_reason_label(reason)),
        None => writeln!(output, "Not recorded"),
    }
}

fn exit_reason_label(reason: ExitReason) -> &'static str {
    match reason {
        ExitReason::PreparationExpired => "Preparation expired",
        ExitReason::WorkerPreparationFailed => "Worker preparation failed",
        ExitReason::WorkerObservationFailed => "Worker observation failed",
        ExitReason::ClockFailed => "Clock failed",
        ExitReason::ReadyDeliveryFailed => "Ready delivery failed",
        ExitReason::Cancelled => "Cancelled",
        ExitReason::LeaseExpired => "Preparation lease expired",
        ExitReason::ClientClosed => "Client closed",
        ExitReason::BrokerExited => "Broker exited",
        ExitReason::WorkerExitedBeforeStart => "Worker exited before Start",
        ExitReason::WorkerExited => "Worker exited",
        ExitReason::ExecFailed => "Exec failed",
        ExitReason::LaunchFailed => "Session launch failed",
        ExitReason::StartOutcomeUnknown => "Start outcome unknown",
        ExitReason::SupervisorStopped => "Supervisor stopped",
        ExitReason::ExecutionTimedOut => "Execution timed out",
    }
}

fn write_field_label(output: &mut impl io::Write, label: &str) -> io::Result<()> {
    write!(output, "  {label:<width$}  ", width = INSPECT_LABEL_WIDTH)
}

fn write_execution_timeout(
    output: &mut impl io::Write,
    timeout: ExecutionTimeout,
) -> io::Result<()> {
    write_field_label(output, "Execution timeout")?;
    match timeout {
        ExecutionTimeout::NotStarted => writeln!(output, "Not started"),
        ExecutionTimeout::Unbounded => writeln!(output, "None"),
        ExecutionTimeout::After(duration) => {
            let seconds = duration.as_secs();
            let milliseconds = duration.subsec_millis();
            if milliseconds == 0 {
                writeln!(output, "{seconds}s")
            } else {
                writeln!(output, "{seconds}.{milliseconds:03}s")
            }
        }
    }
}

fn write_command(output: &mut impl io::Write, command: &CommandPreview) -> io::Result<()> {
    write_field_label(output, "Command")?;
    write!(output, "[")?;
    for (index, argument) in command.arguments.iter().enumerate() {
        if index != 0 {
            output.write_all(b", ")?;
        }
        write!(output, "{argument:?}")?;
    }
    write!(output, "]")?;
    if command.truncated {
        write!(output, " (truncated)")?;
    }
    writeln!(output)
}

fn launch_label(launch: Launch) -> &'static str {
    match launch {
        Launch::Preparing => "Preparing",
        Launch::Starting => "Starting",
        Launch::Started => "Started",
        Launch::Failed(_) => "Failed",
        Launch::Unknown => "Unknown",
    }
}

fn tree_label(tree: Tree) -> &'static str {
    match tree {
        Tree::Active => "Active",
        Tree::Stopping => "Stopping",
        Tree::Complete => "Complete",
        Tree::GuardianLost => "Guardian lost",
    }
}

fn write_primary(output: &mut impl io::Write, primary: Option<ExitStatus>) -> io::Result<()> {
    match primary {
        Some(ExitStatus::Exited(code)) => writeln!(output, "Exited with code {code}"),
        Some(ExitStatus::Signaled(signal)) => writeln!(output, "Terminated by signal {signal}"),
        None => writeln!(output, "No exit recorded"),
    }
}

pub async fn copy(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    tokio::io::copy(reader, writer).await?;
    writer.flush().await
}

pub async fn pipes<F>(
    stdout: &mut (impl AsyncRead + Unpin),
    stderr: &mut (impl AsyncRead + Unpin),
    host_stdout: &mut (impl AsyncWrite + Unpin),
    host_stderr: &mut (impl AsyncWrite + Unpin),
    close: impl Fn() -> F,
) -> io::Result<()>
where
    F: Future<Output = ()>,
{
    let forward = async {
        let result = copy(stdout, host_stdout).await;
        if result.is_err() {
            close().await;
        }
        result
    };
    let diagnostic = async {
        let result = copy(stderr, host_stderr).await;
        if result.is_err() {
            close().await;
        }
        result
    };
    // Request cleanup on either sink failure while the other stream keeps
    // draining. Waiting for both copies before closing can deadlock a writer.
    let (out, err) = tokio::join!(forward, diagnostic);
    out?;
    err?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/output.rs"]
mod tests;
