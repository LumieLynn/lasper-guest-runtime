use super::*;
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

#[test]
fn managed_inspect_keeps_primary_exit_and_live_tree_visible() {
    let broker = BrokerId::new([1; 16]);
    let preparation = lasper_guest_protocol::PreparationId::new([2; 16]);
    let id = ExecutionId {
        broker,
        preparation,
    };
    let status = Status {
        preparation,
        launch: Launch::Started,
        tree: Tree::Active,
        primary: Some(ExitStatus::Exited(7)),
    };
    let mut bytes = Vec::new();
    let argv = lasper_guest_protocol::CommandArgv::new(&["/bin/sh", "-c", "echo hello"]).unwrap();
    let command = lasper_guest_protocol::managed::CommandPreview::from_argv(&argv).unwrap();
    managed(
        &mut bytes,
        Request::Inspect(id),
        broker,
        &[status],
        Some(&command),
        Some(ExecutionTimeout::AfterMillis(180_000)),
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!(
            "Execution {id}\n  {:<17}  [\"/bin/sh\", \"-c\", \"echo hello\"]\n  {:<17}  180s\n  {:<17}  Started\n  {:<17}  Active\n  {:<17}  Exited with code 7\n",
            "Command",
            "Execution timeout",
            "Launch",
            "Process tree",
            "Primary process"
        )
    );
}

#[test]
fn managed_inspect_escapes_arguments_and_marks_a_truncated_preview() {
    let broker = BrokerId::new([1; 16]);
    let preparation = lasper_guest_protocol::PreparationId::new([2; 16]);
    let id = ExecutionId {
        broker,
        preparation,
    };
    let status = Status {
        preparation,
        launch: Launch::Started,
        tree: Tree::Active,
        primary: None,
    };
    let long_argument = "雪".repeat(1300);
    let argv =
        lasper_guest_protocol::CommandArgv::new(&["/bin/echo", "line\nbreak", &long_argument])
            .unwrap();
    let command = lasper_guest_protocol::managed::CommandPreview::from_argv(&argv).unwrap();
    let mut bytes = Vec::new();
    managed(
        &mut bytes,
        Request::Inspect(id),
        broker,
        &[status],
        Some(&command),
        Some(ExecutionTimeout::Unbounded),
    )
    .unwrap();
    let output = String::from_utf8(bytes).unwrap();
    assert!(output.contains("[\"/bin/echo\", \"line\\nbreak\", \""));
    assert!(output.contains("] (truncated)\n"));
    assert!(output.contains("  Execution timeout  None\n"));
}

#[test]
fn managed_inspect_marks_not_started_timeout_and_list_hides_timeout() {
    let broker = BrokerId::new([1; 16]);
    let preparation = lasper_guest_protocol::PreparationId::new([2; 16]);
    let status = Status {
        preparation,
        launch: Launch::Preparing,
        tree: Tree::Active,
        primary: None,
    };
    let id = ExecutionId {
        broker,
        preparation,
    };
    let mut bytes = Vec::new();
    managed(
        &mut bytes,
        Request::Inspect(id),
        broker,
        &[status],
        None,
        Some(ExecutionTimeout::NotStarted),
    )
    .unwrap();
    assert!(String::from_utf8(bytes)
        .unwrap()
        .contains("  Execution timeout  Not started\n"));

    let mut bytes = Vec::new();
    managed(
        &mut bytes,
        Request::List,
        broker,
        &[status],
        None,
        Some(ExecutionTimeout::AfterMillis(180_500)),
    )
    .unwrap();
    assert!(!String::from_utf8(bytes)
        .unwrap()
        .contains("Execution timeout"));

    let mut bytes = Vec::new();
    write_execution_timeout(&mut bytes, ExecutionTimeout::AfterMillis(180_500)).unwrap();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "  Execution timeout  180.500s\n"
    );
}
