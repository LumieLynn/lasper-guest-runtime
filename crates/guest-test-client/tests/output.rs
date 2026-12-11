use super::*;
use lasper_guest_host_transport::{ExecutionId, ExitReason};
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio::time::{timeout, Duration};

struct Broken;

impl AsyncWrite for Broken {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn sink_failure_does_not_wait_for_an_idle_guest_stream() {
    let mut stdout = b"diagnostic".as_slice();
    let (mut stderr, writer) = tokio::io::duplex(64);
    let writer = std::cell::RefCell::new(Some(writer));
    let error = timeout(
        Duration::from_secs(1),
        pipes(
            &mut stdout,
            &mut stderr,
            &mut Broken,
            &mut tokio::io::sink(),
            || async {
                writer.borrow_mut().take();
            },
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn both_streams_are_flushed_before_completion() {
    let (mut stdout, mut stderr) = (b"stdout".as_slice(), b"stderr".as_slice());
    let mut out = tokio::io::BufWriter::new(Vec::new());
    let mut err = tokio::io::BufWriter::new(Vec::new());
    pipes(&mut stdout, &mut stderr, &mut out, &mut err, || async {})
        .await
        .unwrap();
    assert_eq!(out.get_ref(), b"stdout");
    assert_eq!(err.get_ref(), b"stderr");
}

fn execution_id() -> ExecutionId {
    "0101010101010101010101010101010102020202020202020202020202020202"
        .parse()
        .unwrap()
}

#[test]
fn execution_inspect_keeps_primary_exit_and_live_tree_visible() {
    let id = execution_id();
    let mut bytes = Vec::new();
    execution_inspection(
        &mut bytes,
        &ExecutionInspection {
            summary: ExecutionSummary {
                id,
                kind: ManagedKind::DetachedCommand,
                launch: Launch::Started,
                tree: Tree::Active,
                primary: Some(ExitStatus::Exited(7)),
                reason: None,
            },
            details: ExecutionDetails::DetachedCommand {
                command: Some(CommandPreview {
                    arguments: ["/bin/sh", "-c", "echo hello"].map(String::from).into(),
                    truncated: false,
                }),
                execution_timeout: ExecutionTimeout::After(Duration::from_secs(180)),
            },
        },
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!(
            "Execution {id}\n  {:<17}  [\"/bin/sh\", \"-c\", \"echo hello\"]\n  {:<17}  180s\n  {:<17}  Started\n  {:<17}  Active\n  {:<17}  Exited with code 7\n  {:<17}  Not recorded\n",
            "Command",
            "Execution timeout",
            "Launch",
            "Process tree",
            "Primary process",
            "Exit reason"
        )
    );
}

#[test]
fn execution_inspect_escapes_arguments_and_marks_a_truncated_preview() {
    let mut bytes = Vec::new();
    execution_inspection(
        &mut bytes,
        &ExecutionInspection {
            summary: ExecutionSummary {
                id: execution_id(),
                kind: ManagedKind::DetachedCommand,
                launch: Launch::Started,
                tree: Tree::Active,
                primary: None,
                reason: None,
            },
            details: ExecutionDetails::DetachedCommand {
                command: Some(CommandPreview {
                    arguments: ["/bin/echo", "line\nbreak", "雪"].map(String::from).into(),
                    truncated: true,
                }),
                execution_timeout: ExecutionTimeout::Unbounded,
            },
        },
    )
    .unwrap();
    let output = String::from_utf8(bytes).unwrap();
    assert!(output.contains("[\"/bin/echo\", \"line\\nbreak\", \"雪\"] (truncated)\n"));
    assert!(output.contains("  Execution timeout  None\n"));
}

#[test]
fn execution_inspect_marks_not_started_timeout_and_list_hides_timeout() {
    let summary = ExecutionSummary {
        id: execution_id(),
        kind: ManagedKind::DetachedCommand,
        launch: Launch::Preparing,
        tree: Tree::Active,
        primary: None,
        reason: None,
    };
    let mut bytes = Vec::new();
    execution_inspection(
        &mut bytes,
        &ExecutionInspection {
            summary,
            details: ExecutionDetails::DetachedCommand {
                command: None,
                execution_timeout: ExecutionTimeout::NotStarted,
            },
        },
    )
    .unwrap();
    assert!(String::from_utf8(bytes)
        .unwrap()
        .contains("  Execution timeout  Not started\n"));

    let mut bytes = Vec::new();
    execution_list(&mut bytes, &[summary]).unwrap();
    assert!(!String::from_utf8(bytes)
        .unwrap()
        .contains("Execution timeout"));

    let mut bytes = Vec::new();
    write_execution_timeout(
        &mut bytes,
        ExecutionTimeout::After(Duration::from_millis(180_500)),
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "  Execution timeout  180.500s\n"
    );
}

#[test]
fn execution_inspect_displays_the_recorded_exit_reason() {
    let id = execution_id();
    let mut bytes = Vec::new();
    execution_inspection(
        &mut bytes,
        &ExecutionInspection {
            summary: ExecutionSummary {
                id,
                kind: ManagedKind::DetachedCommand,
                launch: Launch::Started,
                tree: Tree::Complete,
                primary: Some(ExitStatus::Signaled(9)),
                reason: Some(ExitReason::ExecutionTimedOut),
            },
            details: ExecutionDetails::DetachedCommand {
                command: None,
                execution_timeout: ExecutionTimeout::After(Duration::from_secs(5)),
            },
        },
    )
    .unwrap();

    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!(
            "Execution {id}\n  {:<17}  5s\n  {:<17}  Started\n  {:<17}  Complete\n  {:<17}  Terminated by signal 9\n  {:<17}  Execution timed out\n",
            "Execution timeout",
            "Launch",
            "Process tree",
            "Primary process",
            "Exit reason"
        )
    );
}

#[test]
fn login_inspect_shows_the_launcher_independently_of_the_tree() {
    let id = execution_id();
    let mut bytes = Vec::new();
    execution_inspection(
        &mut bytes,
        &ExecutionInspection {
            summary: ExecutionSummary {
                id,
                kind: ManagedKind::LoginSession,
                launch: Launch::Started,
                tree: Tree::Active,
                primary: Some(ExitStatus::Exited(7)),
                reason: None,
            },
            details: ExecutionDetails::LoginSession,
        },
    )
    .unwrap();

    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!(
            "Login session {id}\n  {:<17}  Started\n  {:<17}  Active\n  {:<17}  Exited with code 7\n  {:<17}  Not recorded\n",
            "Launch",
            "Process tree",
            "Login launcher",
            "Exit reason"
        )
    );
}
