use lasper_guest_host_transport::{
    ClientOptions, DetachedProcessSpec, ExtensionUnavailable as ApiUnavailable, GuestClient,
    LoginSpec, LoginTerminal, ManagedTerminalPrepareError, PrepareCapacityError, PrepareError,
    ProcessSpec, Program, SessionPhase, StartOptions, StartSubmission, Stdio, TerminalSize,
};
use lasper_guest_protocol::extension::login::FeatureSet as LoginFeatures;
use lasper_guest_protocol::extension::{ExtensionRequest, Selection, REQUEST_BYTES};
use lasper_guest_protocol::{
    BrokerId, ControlFrameHeader, ControlLimits, ExecutionKind, FeatureSet, GuestProcess,
    HelloOffer, HelloRequest, HelloResponse, MessageKind, PrepareRequest, ProcessEnvironment,
    CONTROL_FRAME_HEADER_BYTES, HELLO_PAYLOAD_BUFFER_BYTES,
};
use std::{
    io::{Read, Write},
    os::unix::net::UnixListener,
    time::Duration,
};
use tokio::time::Instant;

#[path = "support/target.rs"]
mod target;

#[tokio::test]
async fn management_negotiates_before_submitting_stop_even_on_legacy_brokers() {
    use lasper_guest_protocol::{endpoint::MANAGEMENT_SOCKET_NAME_STR, managed::*, PreparationId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join(MANAGEMENT_SOCKET_NAME_STR);
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let client = GuestClient::new(
        target::current_target().await,
        ClientOptions {
            endpoint: directory
                .path()
                .join("broker.sock")
                .to_str()
                .unwrap()
                .into(),
            ..Default::default()
        },
    )
    .unwrap();
    let id = ExecutionId {
        broker: BrokerId::new([1; 16]),
        preparation: PreparationId::new([2; 16]),
    };
    for legacy in [true, false] {
        let broker = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = [0; REQUEST_BYTES];
            stream.read_exact(&mut bytes).await.unwrap();
            assert_eq!(
                Request::decode(bytes),
                Some(Request::AdvertiseKinds(ManagedKinds::SUPPORTED))
            );
            if legacy {
                drop(stream);
                stream = listener.accept().await.unwrap().0;
            } else {
                stream.write_all(&[KINDS_ACCEPTED]).await.unwrap();
            }
            stream.read_exact(&mut bytes).await.unwrap();
            assert_eq!(Request::decode(bytes), Some(Request::Stop(id)));
            stream
                .write_all(&response_header(id.broker, 0))
                .await
                .unwrap();
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let (result, ()) = tokio::time::timeout_at(deadline, async {
            tokio::join!(client.stop_execution(id, deadline), broker)
        })
        .await
        .unwrap();
        assert!(result.unwrap().is_none());
    }
}

#[tokio::test]
async fn client_rejects_invalid_paths_and_unrepresentable_budgets() {
    let target = target::current_target().await;
    for endpoint in ["relative", "/a/../b", "/./broker", "/broker\0", "/broker\n"] {
        let error = GuestClient::new(
            target.clone(),
            ClientOptions {
                endpoint: endpoint.into(),
                ..Default::default()
            },
        )
        .err()
        .unwrap();
        assert_eq!(error.field, "endpoint");
    }
    for field in 0..4 {
        for duration in [Duration::ZERO, Duration::MAX] {
            let mut options = ClientOptions::default();
            match field {
                0 => options.timeouts.connect_hello = duration,
                1 => options.timeouts.prepare = duration,
                2 => options.timeouts.operation = duration,
                _ => options.timeouts.cleanup_observation = duration,
            }
            assert_eq!(
                GuestClient::new(target.clone(), options)
                    .err()
                    .unwrap()
                    .field,
                "timeouts"
            );
        }
    }
}

#[test]
fn registered_prepare_fields_fit_the_profile_frame_even_with_maximum_json_expansion() {
    for profile in lasper_guest_protocol::protocol_profiles() {
        let caps = profile.capacities();
        // Every decoded string byte expands to at most six JSON bytes. The
        // extra 256 bytes per entry cover field names, delimiters and numbers.
        let strings = caps.user_name_bytes + caps.command_total_bytes + caps.environment_bytes;
        let structure = 256 * (caps.command_arguments + 1 + caps.environment_entries + 1);
        let maximum = CONTROL_FRAME_HEADER_BYTES + strings * 6 + structure;
        assert!(
            maximum <= caps.max_control_frame_bytes as usize,
            "profile {:?} needs exact oversize Prepare measurement",
            profile.version()
        );
    }
}

#[tokio::test]
async fn required_features_are_checked_against_the_build_manifest() {
    let target = target::current_target().await;
    let supported = FeatureSet::SUPPORTED;
    GuestClient::new(
        target.clone(),
        ClientOptions {
            required_features: supported,
            ..Default::default()
        },
    )
    .unwrap();
    for bit in 0..u64::BITS {
        let feature = FeatureSet::from_bits(1 << bit);
        let result = GuestClient::new(
            target.clone(),
            ClientOptions {
                required_features: feature,
                ..Default::default()
            },
        );
        if supported.contains(feature) {
            assert!(result.is_ok(), "manifest feature {feature:?} was rejected");
        } else {
            assert_eq!(
                result
                    .err()
                    .expect("unimplemented feature was accepted")
                    .field,
                "required_features"
            );
        }
    }
}

#[tokio::test]
async fn invalid_detached_timeouts_are_rejected_before_connecting() {
    let directory = tempfile::tempdir().unwrap();
    let endpoint = directory.path().join("broker.sock");
    let listener = UnixListener::bind(&endpoint).unwrap();
    listener.set_nonblocking(true).unwrap();
    let client = GuestClient::new(
        target::current_target().await,
        ClientOptions {
            endpoint: endpoint.to_str().unwrap().into(),
            ..Default::default()
        },
    )
    .unwrap();

    for timeout in [
        Duration::ZERO,
        StartOptions::MAX_EXECUTION_TIMEOUT + Duration::from_nanos(1),
        Duration::MAX,
    ] {
        let result = client
            .prepare_detached(
                DetachedProcessSpec {
                    user: "root".into(),
                    argv: vec!["/bin/true".into()],
                    environment: Default::default(),
                    execution_timeout: Some(timeout),
                },
                Instant::now() + Duration::from_secs(3),
            )
            .await;
        assert!(matches!(
            result,
            Err(PrepareError::InvalidRequest(error)) if error.field == "execution_timeout"
        ));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[tokio::test]
async fn invalid_attached_start_options_are_rejected_before_connecting() {
    let directory = tempfile::tempdir().unwrap();
    let endpoint = directory.path().join("broker.sock");
    let listener = UnixListener::bind(&endpoint).unwrap();
    listener.set_nonblocking(true).unwrap();
    let client = GuestClient::new(
        target::current_target().await,
        ClientOptions {
            endpoint: endpoint.to_str().unwrap().into(),
            ..Default::default()
        },
    )
    .unwrap();
    let spec = ProcessSpec {
        user: "root".into(),
        program: Program::Argv(vec!["/bin/true".into()]),
        stdio: Stdio::Piped,
        environment: Default::default(),
    };

    for (options, field) in [
        (
            StartOptions {
                terminal_size: Some(TerminalSize::new(80, 24).unwrap()),
                ..Default::default()
            },
            "terminal_size",
        ),
        (
            StartOptions {
                execution_timeout: Some(Duration::ZERO),
                ..Default::default()
            },
            "execution_timeout",
        ),
        (
            StartOptions {
                execution_timeout: Some(
                    StartOptions::MAX_EXECUTION_TIMEOUT + Duration::from_nanos(1),
                ),
                ..Default::default()
            },
            "execution_timeout",
        ),
    ] {
        let result = client
            .prepare_with_start_options(
                spec.clone(),
                &options,
                Instant::now() + Duration::from_secs(3),
            )
            .await;
        assert!(matches!(result, Err(PrepareError::InvalidRequest(error)) if error.field == field));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[tokio::test]
async fn prepare_declares_the_capabilities_of_a_timed_detached_start_in_hello() {
    use tokio::io::AsyncReadExt;

    let directory = tempfile::tempdir().unwrap();
    let endpoint = directory.path().join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    let client = GuestClient::new(
        target::current_target().await,
        ClientOptions {
            endpoint: endpoint.to_str().unwrap().into(),
            ..Default::default()
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let prepare = client.prepare_detached(
        DetachedProcessSpec {
            user: "root".into(),
            argv: vec!["/bin/true".into()],
            environment: Default::default(),
            execution_timeout: Some(Duration::from_secs(5)),
        },
        deadline,
    );
    let read_hello = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = [0; CONTROL_FRAME_HEADER_BYTES];
        stream.read_exact(&mut header).await.unwrap();
        let header = ControlFrameHeader::decode(&header).unwrap();
        assert_eq!(header.kind(), MessageKind::HelloRequest);
        let mut payload = [0; HELLO_PAYLOAD_BUFFER_BYTES];
        let payload = &mut payload[..header.payload_bytes() as usize];
        stream.read_exact(payload).await.unwrap();
        HelloRequest::decode_payload(payload).unwrap()
    };
    let (result, request) =
        tokio::time::timeout_at(deadline, async { tokio::join!(prepare, read_hello) })
            .await
            .unwrap();
    let required = FeatureSet::MANAGED_EXECUTION.union(FeatureSet::EXECUTION_TIMEOUT);
    assert!(request.required_features().contains(required));
    assert!(matches!(result, Err(PrepareError::Connect(_))));
}

#[tokio::test]
async fn prepare_login_negotiates_terminal_environment_and_retains_unavailability() {
    exercise_managed_terminal(false).await;
}

#[tokio::test]
async fn prepare_shell_negotiates_environment_and_retains_unavailability() {
    exercise_managed_terminal(true).await;
}

async fn exercise_managed_terminal(shell: bool) {
    use lasper_guest_host_transport::{ShellProgram, ShellSpec};
    use lasper_guest_protocol::extension::shell::FeatureSet as ShellFeatures;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (term, expected) in [
        (None, None),
        (Some("vt100"), Some(ApiUnavailable::MissingFeatures)),
        (None, Some(ApiUnavailable::NegotiationUnsupported)),
        (None, Some(ApiUnavailable::Disabled)),
        (None, Some(ApiUnavailable::MissingDependencies)),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("broker.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        let client = GuestClient::new(
            target::current_target().await,
            ClientOptions {
                endpoint: endpoint.to_str().unwrap().into(),
                ..Default::default()
            },
        )
        .unwrap();
        let (id, base, lifetime, with_environment) = if shell {
            let base = ShellFeatures::MANAGED_LIFETIME;
            (
                lasper_guest_protocol::extension::shell::DEFINITION.id(),
                base.capabilities(),
                base.into_wire(),
                base.union(ShellFeatures::ENVIRONMENT).into_wire(),
            )
        } else {
            let base = LoginFeatures::MANAGED_LIFETIME;
            (
                lasper_guest_protocol::extension::login::DEFINITION.id(),
                base.capabilities(),
                base.into_wire(),
                base.union(LoginFeatures::TERMINAL_ENVIRONMENT).into_wire(),
            )
        };
        let required = if term.is_some() {
            with_environment
        } else {
            lifetime
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let size = TerminalSize::new(80, 24).unwrap();
        let prepare = async {
            if shell {
                client
                    .prepare_shell(
                        ShellSpec {
                            user: "alice".into(),
                            size,
                            program: ShellProgram::AccountShell,
                            environment: term
                                .into_iter()
                                .map(|value| ("TERM".into(), value.to_owned()))
                                .collect(),
                        },
                        deadline,
                    )
                    .await
            } else {
                client
                    .prepare_login(
                        LoginSpec {
                            size,
                            terminal: LoginTerminal {
                                term: term.map(str::to_owned),
                                ..Default::default()
                            },
                        },
                        deadline,
                    )
                    .await
            }
        };
        let guest = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0; CONTROL_FRAME_HEADER_BYTES];
            stream.read_exact(&mut header).await.unwrap();
            let hello_header = ControlFrameHeader::decode(&header).unwrap();
            assert_eq!(hello_header.kind(), MessageKind::HelloRequest);
            let mut payload = [0; HELLO_PAYLOAD_BUFFER_BYTES];
            let length = hello_header.payload_bytes() as usize;
            stream.read_exact(&mut payload[..length]).await.unwrap();
            let request = HelloRequest::decode_payload(&payload[..length]).unwrap();
            assert_eq!(request.required_features(), FeatureSet::WORKER_PIDFD);
            let mut offer = HelloOffer::local(ControlLimits::CURRENT);
            if expected == Some(ApiUnavailable::MissingDependencies) {
                offer.supported_features = FeatureSet::WORKER_PIDFD;
            }
            if expected != Some(ApiUnavailable::NegotiationUnsupported) {
                offer = offer.with_extension_negotiation();
            }
            let (reply, protocol) =
                HelloResponse::accept(request, offer, BrokerId::new([1; 16])).unwrap();
            let length = reply.encode_payload(&mut payload).unwrap();
            let response = ControlFrameHeader::new_with_version(
                hello_header.protocol_version(),
                MessageKind::HelloResponse,
                hello_header.request_id(),
                length as u32,
                0,
            )
            .unwrap();
            stream.write_all(&response.encode()).await.unwrap();
            stream.write_all(&payload[..length]).await.unwrap();

            if !protocol.supports_extension_negotiation() {
                assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
                return;
            }

            stream.read_exact(&mut header).await.unwrap();
            let mut payload = [0; REQUEST_BYTES];
            stream.read_exact(&mut payload).await.unwrap();
            let request = ExtensionRequest::decode(
                protocol,
                ControlFrameHeader::decode(&header).unwrap(),
                &payload,
                hello_header.request_id(),
            )
            .unwrap();
            assert_eq!(request.id(), id);
            assert!(request.offer().supported().contains(required));
            assert_eq!(request.offer().required(), required);
            let offered = (expected != Some(ApiUnavailable::Disabled)).then_some(base);
            let (selection, response, payload) =
                request.encode_selection(protocol, offered).unwrap();
            stream.write_all(&response.encode()).await.unwrap();
            stream.write_all(&payload).await.unwrap();

            if matches!(selection, Selection::Unavailable(_)) {
                assert_eq!(
                    stream.read(&mut [0]).await.unwrap(),
                    0,
                    "rejected selection sent Prepare"
                );
            } else {
                let Selection::Selected(selected) = selection else {
                    panic!("{selection:?}");
                };
                assert_eq!(selected.id(), id);
                assert_eq!(selected.features(), lifetime);
                stream.read_exact(&mut header).await.unwrap();
                let prepare = ControlFrameHeader::decode(&header).unwrap();
                assert_eq!(prepare.kind(), MessageKind::PrepareRequest);
                assert_eq!(prepare.request_id(), request.request_id() + 1);
                let mut payload = vec![0; prepare.payload_bytes() as usize];
                stream.read_exact(&mut payload).await.unwrap();
            }
        };
        let (result, ()) =
            tokio::time::timeout_at(deadline, async { tokio::join!(prepare, guest) })
                .await
                .unwrap();
        if let Some(expected) = expected {
            assert!(
                matches!(result, Err(ManagedTerminalPrepareError::Unavailable(reason)) if reason == expected)
            );
        } else {
            assert!(matches!(
                result,
                Err(ManagedTerminalPrepareError::Prepare(_))
            ));
        }
    }
}

#[tokio::test]
async fn prepare_capacity_is_checked_after_hello_before_any_prepare_byte() {
    // An escaped value makes the frame budget differ from the environment budget.
    for (frame_bytes, descriptors, expected) in [
        (4095, 4, None),
        (4096, 4, None),
        (4097, 4, Some(false)),
        (4096, 3, Some(true)),
        (4097, 3, Some(false)),
    ] {
        let mut value = String::from("\n\"\\");
        let frame_length = |value: &str| {
            let request = PrepareRequest::new(
                "root",
                ExecutionKind::Piped,
                GuestProcess::LoginShell,
                ProcessEnvironment::new([("EXTRA", value)]).unwrap(),
                None,
            )
            .unwrap();
            let mut output = vec![0; 8192];
            lasper_guest_protocol::negotiate_hello(
                HelloRequest::new(FeatureSet::EMPTY, ControlLimits::CURRENT).unwrap(),
                HelloOffer::local(ControlLimits::CURRENT),
            )
            .unwrap()
            .encode_prepare(&request, &mut output)
            .unwrap()
                + CONTROL_FRAME_HEADER_BYTES
        };
        value.push_str(&"x".repeat(frame_bytes - frame_length(&value)));
        assert_eq!(frame_length(&value), frame_bytes);
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("broker.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut header = [0; CONTROL_FRAME_HEADER_BYTES];
            stream.read_exact(&mut header).unwrap();
            let header = ControlFrameHeader::decode(&header).unwrap();
            assert_eq!(header.kind(), MessageKind::HelloRequest);
            let mut payload = vec![0; header.payload_bytes() as usize];
            stream.read_exact(&mut payload).unwrap();
            let request = HelloRequest::decode_payload(&payload).unwrap();
            assert_eq!(
                request,
                HelloRequest::from_offer(
                    HelloOffer::local(request.limits()).with_extension_negotiation(),
                    FeatureSet::WORKER_PIDFD,
                )
                .unwrap()
            );
            let (response, _) = HelloResponse::accept(
                request,
                HelloOffer::local(ControlLimits::CURRENT),
                BrokerId::new([1; 16]),
            )
            .unwrap();
            let mut bytes = [0; HELLO_PAYLOAD_BUFFER_BYTES];
            let length = response.encode_payload(&mut bytes).unwrap();
            stream
                .write_all(
                    &ControlFrameHeader::new_with_version(
                        lasper_guest_protocol::ProtocolVersion { major: 1, minor: 0 },
                        MessageKind::HelloResponse,
                        header.request_id(),
                        length as u32,
                        0,
                    )
                    .unwrap()
                    .encode(),
                )
                .unwrap();
            stream.write_all(&bytes[..length]).unwrap();
            if expected.is_some() {
                assert_eq!(
                    stream.read(&mut [0; 1]).unwrap(),
                    0,
                    "capacity rejection sent Prepare bytes"
                );
            } else {
                let mut header = [0; CONTROL_FRAME_HEADER_BYTES];
                stream.read_exact(&mut header).unwrap();
                let header = ControlFrameHeader::decode(&header).unwrap();
                assert_eq!(header.kind(), MessageKind::PrepareRequest);
                assert_eq!(
                    header.payload_bytes() as usize + CONTROL_FRAME_HEADER_BYTES,
                    frame_bytes
                );
                let mut payload = vec![0; header.payload_bytes() as usize];
                stream.read_exact(&mut payload).unwrap();
            }
        });
        let client = GuestClient::new(
            target::current_target().await,
            ClientOptions {
                endpoint: endpoint.to_str().unwrap().into(),
                control_limits: ControlLimits::new(4096, descriptors).unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let result = client
            .prepare(
                ProcessSpec {
                    user: "root".into(),
                    program: Program::LoginShell,
                    stdio: Stdio::Piped,
                    environment: [("EXTRA".into(), value)].into(),
                },
                Instant::now() + Duration::from_secs(3),
            )
            .await;
        match (expected, result) {
            (
                Some(false),
                Err(PrepareError::Capacity(PrepareCapacityError::FrameBytes {
                    required,
                    available,
                })),
            ) => {
                assert_eq!(required, frame_bytes);
                assert_eq!(available, 4096);
            }
            (
                Some(true),
                Err(PrepareError::Capacity(PrepareCapacityError::ReadyDescriptors {
                    required: 4,
                    available: 3,
                })),
            ) => {}
            (None, Err(PrepareError::Session { last_snapshot, .. })) => {
                assert_eq!(last_snapshot.submission, StartSubmission::NotSubmitted);
                assert!(matches!(
                    last_snapshot.phase,
                    SessionPhase::Preparing | SessionPhase::Finished
                ))
            }
            (expected, Err(error)) => {
                panic!("unexpected Prepare capacity result for {expected:?}: {error}")
            }
            (expected, Ok(_)) => panic!("Prepare unexpectedly succeeded for {expected:?}"),
        }
        server.join().unwrap();
    }
}
