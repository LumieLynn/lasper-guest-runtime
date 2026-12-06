use std::{future::Future, io};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use lasper_guest_protocol::{
    managed::{CommandPreview, ExecutionId, ExecutionTimeout, Launch, Request, Status, Tree},
    BrokerId, ExitStatus,
};

const INSPECT_LABEL_WIDTH: usize = "Execution timeout".len();

pub fn managed(
    output: &mut impl io::Write,
    request: Request,
    broker: BrokerId,
    statuses: &[Status],
    command: Option<&CommandPreview>,
    execution_timeout: Option<ExecutionTimeout>,
) -> io::Result<()> {
    if request == Request::List {
        write_execution_list(output, broker, statuses)?;
    } else if let Some(status) = statuses.first() {
        let id = ExecutionId {
            broker,
            preparation: status.preparation,
        };
        writeln!(output, "Execution {id}")?;
        match request {
            Request::Inspect(_) => {
                if let Some(command) = command.filter(|command| !command.is_empty()) {
                    write_command(output, command)?;
                }
                if let Some(timeout) = execution_timeout {
                    write_execution_timeout(output, timeout)?;
                }
            }
            Request::Stop(_) if status.tree == Tree::Stopping => {
                write_field_label(output, "Stop request")?;
                writeln!(output, "Queued")?;
            }
            _ => {}
        }
        write_field_label(output, "Launch")?;
        write!(output, "{}", launch_label(status.launch))?;
        if let Launch::Failed(errno) = status.launch {
            write!(output, " ({})", io::Error::from_raw_os_error(errno))?;
        }
        writeln!(output)?;
        write_field_label(output, "Process tree")?;
        writeln!(output, "{}", tree_label(status.tree))?;
        write_field_label(output, "Primary process")?;
        write_primary(output, status.primary)?;
    }
    output.flush()
}

fn write_execution_list(
    output: &mut impl io::Write,
    broker: BrokerId,
    statuses: &[Status],
) -> io::Result<()> {
    if statuses.is_empty() {
        return writeln!(output, "No executions.");
    }
    writeln!(
        output,
        "{:<64}  {:<10}  {:<13}  PRIMARY PROCESS",
        "EXECUTION ID", "LAUNCH", "PROCESS TREE"
    )?;
    for status in statuses {
        let id = ExecutionId {
            broker,
            preparation: status.preparation,
        };
        write!(
            output,
            "{id}  {:<10}  {:<13}  ",
            launch_label(status.launch),
            tree_label(status.tree),
        )?;
        write_primary(output, status.primary)?;
    }
    Ok(())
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
        ExecutionTimeout::AfterMillis(milliseconds) if milliseconds % 1_000 == 0 => {
            writeln!(output, "{}s", milliseconds / 1_000)
        }
        ExecutionTimeout::AfterMillis(milliseconds) => writeln!(
            output,
            "{}.{:03}s",
            milliseconds / 1_000,
            milliseconds % 1_000
        ),
    }
}

fn write_command(output: &mut impl io::Write, command: &CommandPreview) -> io::Result<()> {
    write_field_label(output, "Command")?;
    write!(output, "[")?;
    for (index, argument) in command.as_bytes().split(|byte| *byte == 0).enumerate() {
        if index != 0 {
            output.write_all(b", ")?;
        }
        let argument = std::str::from_utf8(argument)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        write!(output, "{argument:?}")?;
    }
    write!(output, "]")?;
    if command.is_truncated() {
        write!(output, " (truncated)")?;
    }
    writeln!(output)
}

pub fn launch_label(launch: Launch) -> &'static str {
    match launch {
        Launch::Preparing => "Preparing",
        Launch::Starting => "Starting",
        Launch::Started => "Started",
        Launch::Failed(_) => "Failed",
        Launch::Unknown => "Unknown",
    }
}

pub fn tree_label(tree: Tree) -> &'static str {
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
