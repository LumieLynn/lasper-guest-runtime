use lasper_guest_host_transport::raw::{BrokerConnection, BrokerSession};
use lasper_guest_host_transport::{
    BrokerSessionError, CommandPreview, ExecutionDetails, ExecutionTimeout, SessionPhase,
    StartError, StartOptions, StartOutcome,
};
use lasper_guest_protocol::{
    CommandArgv, ControlLimits, ExecutionKind, ExecutionStatus, ExitReason, ExitStatus,
    GuestProcess, PrepareRequest, ProcessEnvironment, TerminalSize,
};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use tokio::time::{timeout, Duration, Instant};

async fn connect(
    target: &Arc<lasper_guest_host_transport::MachineTarget>,
    path: &std::path::Path,
) -> BrokerConnection {
    BrokerConnection::connect(
        Arc::clone(target),
        path.to_str().unwrap(),
        ControlLimits::CURRENT,
        Instant::now() + Duration::from_secs(1),
    )
    .await
    .unwrap()
}

async fn exercise(target: Arc<lasper_guest_host_transport::MachineTarget>, path: &std::path::Path) {
    let connection = connect(&target, path).await;
    let mut session = {
        let command = String::from("printf session-output; printf session-error >&2; exit 7");
        let prepare = request(ExecutionKind::Piped, &["/bin/sh", "-c", &command]);
        BrokerSession::prepare(connection, prepare, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap()
    };
    assert_eq!(session.snapshot().phase(), SessionPhase::Prepared);
    assert_eq!(session.observation().reply().guest_user(), Some("root"));
    let output = drain_pipes(&mut session);
    session.recheck().await.unwrap();
    assert!(matches!(
        session.start(StartOptions::default()).await.unwrap(),
        StartOutcome::Accepted
    ));
    let exit = finish(&mut session).await;
    assert_eq!(exit.exit(), Some(ExitStatus::Exited(7)));
    let (stdout, stderr) = output.await.unwrap();
    assert_eq!(stdout, b"session-output");
    assert_eq!(stderr, b"session-error");
    assert!(matches!(
        session.start(StartOptions::default()).await,
        Err(StartError::NotSubmitted(BrokerSessionError::DriverStopped))
    ));

    let mut session = BrokerSession::prepare(
        connect(&target, path).await,
        request(ExecutionKind::Piped, &["/bin/sleep", "30"]),
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    session.cancel().await.unwrap();
    assert_eq!(
        finish(&mut session).await.execution(),
        lasper_guest_protocol::ExecutionStatus::NotStarted
    );

    let mut session = BrokerSession::prepare(
        connect(&target, path).await,
        request(ExecutionKind::Terminal, &["/bin/sh", "-c", "exit 0"]),
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    let Some(lasper_guest_host_transport::raw::PreparedIo::Terminal(terminal)) = session.take_io()
    else {
        panic!("missing Ready PTY");
    };
    let StartOutcome::Accepted = session
        .start(StartOptions {
            terminal_size: Some(TerminalSize::new(100, 30).unwrap()),
            ..Default::default()
        })
        .await
        .unwrap()
    else {
        panic!("interactive Start was not accepted with a PTY");
    };
    assert!(terminal.as_raw_fd() >= 0);
    assert_eq!(
        finish(&mut session).await.exit(),
        Some(ExitStatus::Exited(0))
    );
    drop(terminal);
}

async fn failed_exec(
    target: &Arc<lasper_guest_host_transport::MachineTarget>,
    path: &std::path::Path,
) {
    let mut session = BrokerSession::prepare(
        connect(target, path).await,
        request(ExecutionKind::Piped, &["/nonexistent/lasper-test-command"]),
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(matches!(
        session.start(StartOptions::default()).await.unwrap(),
        StartOutcome::Accepted
    ));
    let exit = finish(&mut session).await;
    assert_eq!(
        exit.execution(),
        ExecutionStatus::Failed {
            errno: libc::ENOENT
        }
    );
    assert_eq!(exit.reason(), ExitReason::ExecFailed);
    assert!(session.snapshot().error().is_none());
}

async fn large_request_and_output(
    target: &Arc<lasper_guest_host_transport::MachineTarget>,
    path: &std::path::Path,
) {
    let mut session = {
        let argument = "argument-".repeat(450);
        let prepare = request(
            ExecutionKind::Piped,
            &[
                "/bin/sh",
                "-c",
                r#"test "${#1}" = 4050 && test "$1" = "$2" && test "$2" = "$3" || exit 19; printf '\377\000'; dd if=/dev/zero bs=1024 count=128 2>/dev/null"#,
                "sh",
                &argument,
                &argument,
                &argument,
            ],
        );
        BrokerSession::prepare(
            connect(target, path).await,
            prepare,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap()
    };
    let output = drain_pipes(&mut session);
    assert!(matches!(
        session.start(StartOptions::default()).await.unwrap(),
        StartOutcome::Accepted
    ));
    let exit = finish(&mut session).await;
    assert_eq!(exit.exit(), Some(ExitStatus::Exited(0)));
    let (stdout, stderr) = output.await.unwrap();
    assert_eq!(stdout.len(), 128 * 1024 + 2);
    assert_eq!(&stdout[..2], &[255, 0]);
    assert!(stderr.is_empty());
}

async fn concurrent_sessions(
    target: &Arc<lasper_guest_host_transport::MachineTarget>,
    path: &std::path::Path,
) {
    let mut first = BrokerSession::prepare(
        connect(target, path).await,
        request(ExecutionKind::Piped, &["/bin/sleep", "30"]),
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    let mut second = BrokerSession::prepare(
        connect(target, path).await,
        request(ExecutionKind::Piped, &["/bin/sleep", "30"]),
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_ne!(first.preparation_id(), second.preparation_id());
    assert!(matches!(
        first.start(StartOptions::default()).await.unwrap(),
        StartOutcome::Accepted
    ));
    assert!(matches!(
        second.start(StartOptions::default()).await.unwrap(),
        StartOutcome::Accepted
    ));
    let first_state = first.subscribe();
    drop(first);
    assert_eq!(
        observe_exit(first_state).await.reason(),
        ExitReason::ClientClosed
    );
    assert_eq!(second.snapshot().phase(), SessionPhase::Accepted);
    second.close().await.unwrap();
    assert_eq!(finish(&mut second).await.reason(), ExitReason::ClientClosed);
}

async fn generic_environment(
    target: &Arc<lasper_guest_host_transport::MachineTarget>,
    path: &std::path::Path,
) {
    let display = "/arbitrary/environment-\"\\\n";
    let prepare = PrepareRequest::new(
        "root",
        ExecutionKind::Terminal,
        GuestProcess::Command(
            CommandArgv::new(&[
                "/bin/sh",
                "-c",
                r#"test "$WAYLAND_DISPLAY" = "$1""#,
                "sh",
                display,
            ])
            .unwrap(),
        ),
        ProcessEnvironment::new([("TERM", ""), ("WAYLAND_DISPLAY", display)]).unwrap(),
        Some(TerminalSize::new(80, 24).unwrap()),
    )
    .unwrap();
    let mut session = BrokerSession::prepare(
        connect(target, path).await,
        prepare,
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    let Some(lasper_guest_host_transport::raw::PreparedIo::Terminal(terminal)) = session.take_io()
    else {
        panic!("missing Ready PTY");
    };
    let StartOutcome::Accepted = session
        .start(StartOptions {
            terminal_size: Some(TerminalSize::new(80, 24).unwrap()),
            ..Default::default()
        })
        .await
        .unwrap()
    else {
        panic!("Start not accepted");
    };
    assert_eq!(
        finish(&mut session).await.exit(),
        Some(ExitStatus::Exited(0))
    );
    drop(terminal);
}

fn drain_pipes(session: &mut BrokerSession) -> tokio::task::JoinHandle<(Vec<u8>, Vec<u8>)> {
    use std::io::Read;
    let Some(lasper_guest_host_transport::raw::PreparedIo::Pipes { stdout, stderr }) =
        session.take_io()
    else {
        panic!("missing Ready pipes");
    };
    tokio::task::spawn_blocking(move || {
        let read = |fd: std::os::fd::OwnedFd| {
            // The fixture dedicates one blocking reader to each data stream.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
            assert!(flags >= 0);
            assert_eq!(
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) },
                0
            );
            let mut bytes = Vec::new();
            std::fs::File::from(fd).read_to_end(&mut bytes).unwrap();
            bytes
        };
        let err = std::thread::spawn(move || read(stderr));
        (read(stdout), err.join().unwrap())
    })
}

fn request<'a>(execution: ExecutionKind, argv: &[&'a str]) -> PrepareRequest<'a> {
    let interactive = execution == ExecutionKind::Terminal;
    PrepareRequest::new(
        "root",
        execution,
        GuestProcess::Command(CommandArgv::new(argv).unwrap()),
        lasper_guest_protocol::ProcessEnvironment::default(),
        interactive.then(|| TerminalSize::new(80, 24).unwrap()),
    )
    .unwrap()
}

async fn finish(session: &mut BrokerSession) -> lasper_guest_protocol::ExitReport {
    observe_exit(session.subscribe()).await
}

async fn observe_exit(
    mut state: tokio::sync::watch::Receiver<lasper_guest_host_transport::SessionSnapshot>,
) -> lasper_guest_protocol::ExitReport {
    timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = state.borrow_and_update().clone();
            if snapshot.phase() == SessionPhase::Finished {
                assert!(snapshot.error().is_none(), "{:?}", snapshot.error());
                return snapshot.report.unwrap();
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap()
}

pub(super) async fn run() {
    println!("host broker: session owns Prepare, identity, Start, cancellation and final output");
    let mut broker = super::fixture::Broker::with_accounts();
    let target = super::target::target_for(broker.pid()).await;
    broker.start();
    exercise(Arc::clone(&target), &broker.socket()).await;
    failed_exec(&target, &broker.socket()).await;
    large_request_and_output(&target, &broker.socket()).await;
    concurrent_sessions(&target, &broker.socket()).await;
    generic_environment(&target, &broker.socket()).await;
    client_api(&target, &broker.socket()).await;
    detached_command(&target, &broker.socket()).await;
    let mut prepared = BrokerSession::prepare(
        connect(&target, &broker.socket()).await,
        request(ExecutionKind::Piped, &["/bin/true"]),
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    broker.stop().await;
    assert_eq!(
        finish(&mut prepared).await.reason(),
        ExitReason::BrokerExited
    );
    println!("host broker: session scenarios passed");
}

async fn client_api(
    target: &Arc<lasper_guest_host_transport::MachineTarget>,
    path: &std::path::Path,
) {
    use lasper_guest_host_transport::{
        ClientOptions, GuestClient, Prepared, ProcessSpec, Program, SessionIo, StartOptions,
        StartSubmission, Stdio,
    };
    use tokio::io::AsyncReadExt;
    let value = "a\n\\\"".repeat((lasper_guest_protocol::MAX_PROCESS_ENVIRONMENT_BYTES - 13) / 4);
    let client = GuestClient::new(
        Arc::clone(target),
        ClientOptions {
            endpoint: path.to_str().unwrap().into(),
            ..Default::default()
        },
    )
    .unwrap();
    let probe = client
        .probe(Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    let range = lasper_guest_protocol::ProtocolRange::CURRENT;
    let version = probe.hello.profile().version();
    assert_eq!(
        (version.major, version.minor),
        (range.major, range.max_minor)
    );
    assert!(probe.hello.protocol().supports_extension_negotiation());
    let Prepared { mut session, io } = client
        .prepare(
            ProcessSpec {
                user: "root".into(),
                program: Program::Argv(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '%s' \"$EXTRA\"; printf diagnostic >&2; exit 7".into(),
                ]),
                stdio: Stdio::Piped,
                environment: [
                    ("EXTRA".into(), value.clone()),
                    ("TERM".into(), String::new()),
                ]
                .into(),
            },
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(matches!(
        session
            .start(
                StartOptions::default(),
                Instant::now() + Duration::from_secs(5)
            )
            .await
            .unwrap(),
        StartOutcome::Accepted
    ));
    let SessionIo::Pipes {
        mut stdout,
        mut stderr,
    } = io
    else {
        panic!("expected pipes");
    };
    let drain = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let (out_result, err_result) =
            tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
        out_result.unwrap();
        err_result.unwrap();
        (out, err)
    };
    let (completion, (out, err)) = tokio::join!(session.wait(), drain);
    assert_eq!(out, value.as_bytes());
    assert_eq!(err, b"diagnostic");
    assert_eq!(completion.submission, StartSubmission::Accepted);
    assert_eq!(
        completion.report.unwrap().exit(),
        Some(ExitStatus::Exited(7))
    );
    assert!(completion.error.is_none());
    let (first, second) = tokio::join!(session.close(), session.close());
    assert_eq!(first.report, second.report);
}

fn detached_details(details: ExecutionDetails) -> (CommandPreview, ExecutionTimeout) {
    let ExecutionDetails::DetachedCommand {
        command: Some(command),
        execution_timeout,
    } = details
    else {
        panic!("expected detached command details, got {details:?}");
    };
    (command, execution_timeout)
}

async fn detached_command(
    target: &Arc<lasper_guest_host_transport::MachineTarget>,
    path: &std::path::Path,
) {
    use lasper_guest_host_transport::{
        ClientOptions, DetachedLaunchError, DetachedProcessSpec, GuestClient, Launch, StopOutcome,
        Tree,
    };
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    let client = GuestClient::new(
        Arc::clone(target),
        ClientOptions {
            endpoint: path.to_str().unwrap().into(),
            ..Default::default()
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let execution_timeout = Duration::from_millis(180_500);
    let prepared = client
        .prepare_detached(
            DetachedProcessSpec {
                user: "root".into(),
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "setsid /bin/sleep 60 & exit 7".into(),
                ],
                environment: Default::default(),
                execution_timeout: Some(execution_timeout),
            },
            deadline,
        )
        .await
        .unwrap();
    let id = prepared.id();
    {
        let start = prepared.start(deadline);
        tokio::pin!(start);
        // Submit Start without observing its reply. Wait for the broker to see
        // the configured timeout before dropping the submitting connection.
        assert!(poll_fn(|context| Poll::Ready(start.as_mut().poll(context)))
            .await
            .is_pending());
        loop {
            let inspection = client
                .inspect_execution(id, deadline)
                .await
                .unwrap()
                .unwrap();
            let (_, timeout) = detached_details(inspection.details);
            if timeout != ExecutionTimeout::NotStarted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    client.wait_for_detached_launch(id, deadline).await.unwrap();

    loop {
        let inspection = client
            .inspect_execution(id, deadline)
            .await
            .unwrap()
            .unwrap();
        let status = inspection.summary;
        let (command, timeout) = detached_details(inspection.details);
        assert_eq!(
            command.arguments,
            ["/bin/sh", "-c", "setsid /bin/sleep 60 & exit 7"]
        );
        assert_eq!(timeout, ExecutionTimeout::After(execution_timeout));
        assert_eq!(status.tree, Tree::Active);
        if status.primary == Some(ExitStatus::Exited(7)) {
            assert_eq!(status.launch, Launch::Started);
            assert_eq!(status.reason, None);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Keep 300 preparations active while inspecting, listing and stopping another execution.
    let mut held = Vec::new();
    for _ in 0..300 {
        held.push(
            client
                .prepare_detached(
                    DetachedProcessSpec {
                        user: "root".into(),
                        argv: vec!["/bin/true".into()],
                        environment: Default::default(),
                        execution_timeout: None,
                    },
                    deadline,
                )
                .await
                .unwrap(),
        );
    }
    let held_inspection = client
        .inspect_execution(held[0].id(), deadline)
        .await
        .unwrap()
        .unwrap();
    let (command, timeout) = detached_details(held_inspection.details);
    assert_eq!(command.arguments, ["/bin/true"]);
    assert_eq!(timeout, ExecutionTimeout::NotStarted);
    let active = client.list_executions(deadline).await.unwrap();
    assert_eq!(active.len(), held.len() + 1);
    assert!(active.iter().any(|status| status.id == id));
    let stopped = client.stop_execution(id, deadline).await.unwrap().unwrap();
    assert_eq!(stopped.outcome, StopOutcome::Stopping);
    assert_eq!(stopped.reason, None);
    loop {
        let inspection = client
            .inspect_execution(id, deadline)
            .await
            .unwrap()
            .unwrap();
        let status = inspection.summary;
        let (command, _) = detached_details(inspection.details);
        assert_eq!(
            command.arguments,
            ["/bin/sh", "-c", "setsid /bin/sleep 60 & exit 7"]
        );
        assert_eq!(status.primary, Some(ExitStatus::Exited(7)));
        if status.tree == Tree::Complete {
            assert_eq!(status.reason, Some(ExitReason::SupervisorStopped));
            break;
        }
        assert_eq!(status.tree, Tree::Stopping);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stopped = client.stop_execution(id, deadline).await.unwrap().unwrap();
    assert_eq!(stopped.outcome, StopOutcome::Complete);
    assert_eq!(stopped.reason, Some(ExitReason::SupervisorStopped));

    for (program, expected_launch, expected_exit, expected_reason) in [
        (
            "/bin/true",
            Launch::Started,
            Some(ExitStatus::Exited(0)),
            ExitReason::WorkerExited,
        ),
        (
            "/nonexistent/lasper-test-command",
            Launch::Failed(libc::ENOENT),
            None,
            ExitReason::ExecFailed,
        ),
    ] {
        let prepared = client
            .prepare_detached(
                DetachedProcessSpec {
                    user: "root".into(),
                    argv: vec![program.into()],
                    environment: Default::default(),
                    execution_timeout: None,
                },
                deadline,
            )
            .await
            .unwrap();
        let id = prepared.id();
        assert_eq!(prepared.start(deadline).await.unwrap(), id);
        loop {
            let executions = client.list_executions(deadline).await.unwrap();
            assert!(executions
                .iter()
                .all(|execution| execution.id.broker == id.broker));
            if let Some(status) = executions
                .iter()
                .find(|status| status.id == id && status.tree == Tree::Complete)
            {
                assert_eq!(
                    executions
                        .iter()
                        .filter(|status| status.tree == Tree::Active)
                        .count(),
                    held.len(),
                );
                assert_eq!(status.launch, expected_launch);
                assert_eq!(status.reason, Some(expected_reason));
                if let Some(exit) = expected_exit {
                    assert_eq!(status.primary, Some(exit));
                }
                let inspection = client
                    .inspect_execution(id, deadline)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(inspection.summary, *status);
                let (command, timeout) = detached_details(inspection.details);
                assert_eq!(command.arguments, [program]);
                assert_eq!(timeout, ExecutionTimeout::Unbounded);
                let confirmed = client.wait_for_detached_launch(id, deadline).await;
                if let Launch::Failed(expected) = expected_launch {
                    assert!(matches!(
                        confirmed,
                        Err(DetachedLaunchError::ExecFailed(errno)) if errno == expected
                    ));
                } else {
                    confirmed.unwrap();
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    for _ in 0..16 {
        let prepared = client
            .prepare_detached(
                DetachedProcessSpec {
                    user: "root".into(),
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "sleep 60 & kill -TERM $$".into(),
                    ],
                    environment: Default::default(),
                    execution_timeout: None,
                },
                deadline,
            )
            .await
            .unwrap();
        let signaled_id = prepared.start(deadline).await.unwrap();

        loop {
            let inspection = client
                .inspect_execution(signaled_id, deadline)
                .await
                .unwrap()
                .unwrap();
            let status = inspection.summary;
            if status.primary == Some(ExitStatus::Signaled(libc::SIGTERM as u8)) {
                assert_eq!(status.launch, Launch::Started);
                assert_eq!(status.tree, Tree::Active);
                break;
            }
            assert_ne!(status.launch, Launch::Unknown);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let stopped = client
            .stop_execution(signaled_id, deadline)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stopped.outcome, StopOutcome::Stopping);
        loop {
            let inspection = client
                .inspect_execution(signaled_id, deadline)
                .await
                .unwrap()
                .unwrap();
            let status = inspection.summary;
            if status.tree == Tree::Complete {
                assert_eq!(status.launch, Launch::Started);
                assert_eq!(status.reason, Some(ExitReason::SupervisorStopped));
                assert_eq!(
                    status.primary,
                    Some(ExitStatus::Signaled(libc::SIGTERM as u8))
                );
                break;
            }
            assert_eq!(status.tree, Tree::Stopping);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    drop(held);
    let retained = loop {
        let executions = client.list_executions(deadline).await.unwrap();
        if executions.len() == 64 {
            break executions
                .iter()
                .find(|status| status.launch == Launch::Preparing)
                .expect("a retained preparation from the batch")
                .id;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let inspection = client
        .inspect_execution(retained, deadline)
        .await
        .unwrap()
        .unwrap();
    let (command, timeout) = detached_details(inspection.details);
    assert_eq!(command.arguments, ["/bin/true"]);
    assert_eq!(timeout, ExecutionTimeout::NotStarted);
    assert!(client
        .inspect_execution(id, deadline)
        .await
        .unwrap()
        .is_none());
    assert!(client.stop_execution(id, deadline).await.unwrap().is_none());
    assert!(matches!(
        client.wait_for_detached_launch(id, deadline).await,
        Err(DetachedLaunchError::RecordMissing)
    ));
}
