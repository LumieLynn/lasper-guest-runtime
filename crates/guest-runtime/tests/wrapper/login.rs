use lasper_guest_protocol::extension::{login, ExtensionUnavailable, Selection};
use lasper_guest_protocol::managed::{
    self, ExecutionId, Inspection, InspectionDetails, Launch, ManagedKind, Request, Status, Tree,
};
use lasper_guest_protocol::*;
use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::PermissionsExt,
            net::{UnixDatagram, UnixStream},
        },
    },
    path::Path,
    time::{Duration, Instant},
};

pub(super) fn install() {
    fs::write(
        "/bin/login",
        r#"#!/bin/sh
[ "$#" -eq 0 ] || exit 77
[ "$TERM:$COLORTERM:$NO_COLOR" = 'vt100:truecolor:1' ] || exit 78
printf 'fixture login: '
read -r user || exit 79
[ "$user" = alice ] || exit 81
read -r action || exit 79
case "$action" in
    logout)
        (
            /usr/bin/setsid /bin/sh -c '
                : > /home/alice/background-ready
                until [ -e /home/alice/background-release ]; do /bin/sleep 0.02; done
            ' &
            until [ -e /home/alice/background-ready ]; do /bin/sleep 0.02; done
            printf 'launcher done\n'
            exit 7
        )
        exit "$?"
        ;;
    detach)
        exec /bin/sh -c '
            (
                i=0
                while [ "$i" -lt 128 ]; do
                    printf "%4096s" x || exit 80
                    i=$((i + 1))
                done
                : > /home/alice/background-written
            ) &
            read -r action || exit 79
        '
        ;;
    idle)
        : > /home/alice/idle-ready
        read -r action || exit 79
        ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions("/bin/login", fs::Permissions::from_mode(0o755)).unwrap();
}

pub(super) fn explicit_wrapper_disables_login(root: &Path) {
    let (mut stream, _, protocol, selection) = select(root, login::FeatureSet::EMPTY);
    assert_eq!(
        selection,
        Selection::Unavailable(ExtensionUnavailable::Disabled)
    );
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    assert!(protocol.supports_extension_negotiation());
}

pub(super) fn managed_lifecycle(root: &Path) {
    let Login {
        stream,
        mut master,
        id,
        protocol,
        request,
    } = start(root);
    master.write_all(b"logout\n").unwrap();
    let frame = super::wire::receive(stream.as_raw_fd()).unwrap();
    let report = protocol
        .decode_exit(
            &request,
            id.preparation,
            frame.header,
            &frame.payload,
            frame.descriptors.len(),
        )
        .unwrap()
        .report();
    assert_eq!(report.cleanup(), CleanupStatus::Draining);
    assert_eq!(report.exit(), Some(ExitStatus::Exited(7)));
    drop(master);
    drop(stream);

    let active = inspect(root, id).status;
    assert_eq!(active.kind, ManagedKind::LoginSession);
    assert_eq!(active.launch, Launch::Started);
    assert_eq!(active.primary, Some(ExitStatus::Exited(7)));
    assert_eq!(active.tree, Tree::Active);
    fs::write(root.join("home/alice/background-release"), []).unwrap();
    wait_for(
        "managed login tree did not finish after its descendant exited",
        || list(root, id).tree == Tree::Complete,
    );
    assert_eq!(
        inspect(root, id).status.primary,
        Some(ExitStatus::Exited(7))
    );
}

pub(super) fn detached_terminal(root: &Path) {
    for action in ["detach", "idle"] {
        let Login {
            stream,
            mut master,
            id,
            ..
        } = start(root);
        writeln!(master, "{action}").unwrap();
        if action == "idle" {
            wait_for("guest login did not become idle", || {
                root.join("home/alice/idle-ready").exists()
            });
            let fd = master.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(flags >= 0);
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) },
                0
            );
        }
        drop(master);
        drop(stream);

        if action == "detach" {
            let written = root.join("home/alice/background-written");
            wait_for(
                "guest login could not write to its PTY after disconnect",
                || written.exists(),
            );
        }
        let active = inspect(root, id).status;
        assert_eq!(active.tree, Tree::Active);
        assert_eq!(active.primary, None);
        let (mut stream, count) = manage(root, id.broker, Request::Stop(id));
        assert_eq!(count, 1);
        assert_eq!(read_status(&mut stream).tree, Tree::Stopping);
        wait_for("managed login was not reaped after stop", || {
            list(root, id).tree == Tree::Complete
        });
        assert_eq!(
            inspect(root, id).status.reason,
            Some(ExitReason::SupervisorStopped)
        );
    }
}

struct Login {
    stream: UnixStream,
    master: fs::File,
    id: ExecutionId,
    protocol: NegotiatedProtocol,
    request: PrepareRequestFrame<'static>,
}

fn start(root: &Path) -> Login {
    use login::FeatureSet as LoginFeatures;
    let (stream, broker, protocol, selection) = select(root, LoginFeatures::TERMINAL_ENVIRONMENT);
    let Selection::Selected(selected) = selection else {
        panic!("login selection failed: {selection:?}");
    };
    assert!(LoginFeatures::selected(selected)
        .unwrap()
        .contains(LoginFeatures::MANAGED_LIFETIME.union(LoginFeatures::TERMINAL_ENVIRONMENT)));
    let request = PrepareRequestFrame::new(
        3,
        broker,
        PrepareRequest::managed_login(
            ProcessEnvironment::new([
                ("TERM", "vt100"),
                ("COLORTERM", "truecolor"),
                ("NO_COLOR", "1"),
            ])
            .unwrap(),
            TerminalSize::new(80, 24).unwrap(),
        )
        .unwrap(),
    );
    let mut bytes = [0; 4096];
    let length = protocol.encode_prepare_frame(&request, &mut bytes).unwrap();
    let header = ControlFrameHeader::decode(&bytes[..CONTROL_FRAME_HEADER_BYTES]).unwrap();
    super::wire::send(
        stream.as_raw_fd(),
        header,
        &bytes[CONTROL_FRAME_HEADER_BYTES..length],
        &[],
    )
    .unwrap();
    let (ready, mut descriptors) = super::client::ready(&stream, &request);
    let mut master = fs::File::from(descriptors.remove(0));
    let id = ExecutionId {
        broker,
        preparation: ready.response().preparation_id(),
    };
    let identity = UnixDatagram::from(descriptors.remove(0));
    identity
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let challenge = ready.identity_challenge([7; 32]);
    let profile = protocol.profile();
    let mut packet = [0; MAX_IDENTITY_MESSAGE_BYTES];
    let length = profile
        .encode_identity_challenge(challenge, &mut packet)
        .unwrap();
    identity.send(&packet[..length]).unwrap();
    let length = identity.recv(&mut packet).unwrap();
    let observed = profile
        .decode_identity_reply(&packet[..length], challenge, request.request())
        .unwrap();
    assert!(observed.is_login_launcher());
    assert_eq!(observed.guest_user(), None);
    assert_eq!(observed.guest_uid(), 0);
    assert_eq!(inspect(root, id).status.launch, Launch::Preparing);
    super::client::start(&stream, &request, &ready);
    let mut prompt = [0; b"fixture login: ".len()];
    let mut received = 0;
    wait_for("login did not prompt", || {
        match master.read(&mut prompt[received..]) {
            Ok(0) => panic!("login terminal closed before the prompt"),
            Ok(count) => {
                received += count;
                received == prompt.len()
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                false
            }
            Err(error) => panic!("read login prompt: {error}"),
        }
    });
    assert_eq!(&prompt, b"fixture login: ");
    master.write_all(b"alice\n").unwrap();
    Login {
        stream,
        master,
        id,
        protocol,
        request,
    }
}

fn select(
    root: &Path,
    required: login::FeatureSet,
) -> (UnixStream, BrokerId, NegotiatedProtocol, Selection) {
    let mut stream = UnixStream::connect(root.join("var/opt/lasper/guest-exec.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let request = HelloRequest::from_offer(
        HelloOffer::local(ControlLimits::CURRENT).with_extension_negotiation(),
        FeatureSet::WORKER_PIDFD,
    )
    .unwrap();
    let (broker, protocol) = super::client::exchange_hello(&mut stream, request);
    let request = login::DEFINITION
        .offer(
            login::FeatureSet::MANAGED_LIFETIME
                .union(login::FeatureSet::TERMINAL_ENVIRONMENT)
                .capabilities(),
            required.into_wire(),
        )
        .unwrap()
        .request(2);
    let (header, payload) = request.encode(protocol).unwrap();
    super::wire::send(stream.as_raw_fd(), header, &payload, &[]).unwrap();
    let frame = super::wire::receive(stream.as_raw_fd()).unwrap();
    let selection = request
        .decode_selection(protocol, frame.header, &frame.payload)
        .unwrap();
    (stream, broker, protocol, selection)
}

fn list(root: &Path, id: ExecutionId) -> Status {
    let (mut stream, count) = manage(root, id.broker, Request::List);
    (0..count)
        .map(|_| read_status(&mut stream))
        .find(|status| status.preparation == id.preparation)
        .unwrap()
}

fn inspect(root: &Path, id: ExecutionId) -> Inspection {
    let (mut stream, count) = manage(root, id.broker, Request::Inspect(id));
    assert_eq!(count, 1);
    let mut bytes = [0; managed::STATUS_BYTES];
    stream.read_exact(&mut bytes).unwrap();
    let inspection = Inspection::decode(&bytes).unwrap();
    assert_eq!(inspection.status.preparation, id.preparation);
    assert_eq!(inspection.details, InspectionDetails::LoginSession);
    inspection
}

fn wait_for(message: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !condition() {
        assert!(Instant::now() < deadline, "{message}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn manage(root: &Path, broker: BrokerId, request: Request) -> (UnixStream, usize) {
    let mut stream = UnixStream::connect(
        root.join("var/opt/lasper")
            .join(lasper_guest_protocol::endpoint::MANAGEMENT_SOCKET_NAME_STR),
    )
    .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    stream.write_all(&request.encode()).unwrap();
    let mut bytes = [0; managed::RESPONSE_HEADER_BYTES];
    stream.read_exact(&mut bytes).unwrap();
    let (actual_broker, count) = managed::decode_response_header(bytes).unwrap();
    assert_eq!(broker, actual_broker);
    (stream, count)
}

fn read_status(stream: &mut UnixStream) -> Status {
    let mut bytes = [0; managed::STATUS_BYTES];
    stream.read_exact(&mut bytes).unwrap();
    Status::decode(bytes).unwrap()
}
