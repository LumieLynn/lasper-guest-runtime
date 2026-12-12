use lasper_guest_protocol::extension::{login, ExtensionUnavailable, Selection};
use lasper_guest_protocol::managed::{
    ExecutionId, InspectionDetails, Launch, ManagedKind, Request, Tree,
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
};

use super::managed_terminal::{
    exchange_identity, inspect, list, manage, read_status, select_extension, wait_for,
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

    let active = inspect(root, id, InspectionDetails::LoginSession);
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
        inspect(root, id, InspectionDetails::LoginSession).primary,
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
        let active = inspect(root, id, InspectionDetails::LoginSession);
        assert_eq!(active.tree, Tree::Active);
        assert_eq!(active.primary, None);
        let (mut stream, count) = manage(root, id.broker, Request::Stop(id));
        assert_eq!(count, 1);
        assert_eq!(read_status(&mut stream).tree, Tree::Stopping);
        wait_for("managed login was not reaped after stop", || {
            list(root, id).tree == Tree::Complete
        });
        assert_eq!(
            inspect(root, id, InspectionDetails::LoginSession).reason,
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
    super::client::send_prepare(&stream, protocol, &request);
    let (ready, mut descriptors) = super::client::receive_ready(&stream, protocol, &request);
    let mut master = fs::File::from(descriptors.remove(0));
    let id = ExecutionId {
        broker,
        preparation: ready.response().preparation_id(),
    };
    let identity = UnixDatagram::from(descriptors.remove(0));
    let observed = exchange_identity(&identity, protocol, &ready, request.request());
    assert!(observed.is_login_launcher());
    assert_eq!(observed.guest_user(), None);
    assert_eq!(observed.guest_uid(), 0);
    assert_eq!(
        inspect(root, id, InspectionDetails::LoginSession).launch,
        Launch::Preparing
    );
    super::client::start_with_protocol(&stream, protocol, &request, &ready);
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
    let offer = login::DEFINITION
        .offer(
            login::FeatureSet::MANAGED_LIFETIME
                .union(login::FeatureSet::TERMINAL_ENVIRONMENT)
                .capabilities(),
            required.into_wire(),
        )
        .unwrap();
    select_extension(root, offer)
}
