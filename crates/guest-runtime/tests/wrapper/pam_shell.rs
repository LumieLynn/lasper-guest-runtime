use lasper_guest_protocol::extension::{shell, Selection};
use lasper_guest_protocol::managed::{
    ExecutionId, InspectionDetails, Launch, ManagedKind, Status, Tree,
};
use lasper_guest_protocol::{
    CleanupStatus, ExecutionStatus, ExitReason, ExitReport, ExitStatus, GuestFailureStage,
    NegotiatedProtocol, PrepareReadyFrame, PrepareRequest, PrepareRequestFrame, ProcessEnvironment,
    ShellCommand, TerminalSize,
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::{UnixDatagram, UnixStream},
        },
    },
    path::{Path, PathBuf},
};

use super::accounts::Fixture;
use super::managed_terminal::{exchange_identity, inspect, select_extension, wait_for};

const FEATURES: shell::FeatureSet = shell::FeatureSet::MANAGED_LIFETIME
    .union(shell::FeatureSet::COMMAND)
    .union(shell::FeatureSet::ENVIRONMENT);

const HOOK: &str = r#"#!/bin/sh
set -eu
case "$PAM_TYPE" in
    auth)
        : > /pam-test/authenticated
        exit 1
        ;;
    account)
        printf '%s\n' "$PAM_SERVICE" "$PAM_USER" "$PAM_TTY" > /pam-test/account
        if [ -e /pam-test/deny ]; then exit 1; fi
        ;;
    open_session)
        printf '%s\n' "$LASPER_FROM_HOST" "$LASPER_CONFLICT" > /pam-test/opened
        ;;
    close_session)
        : > /pam-test/closing
        attempts=0
        until [ -e /pam-test/release ]; do
            [ "$attempts" -lt 250 ] || exit 1
            attempts=$((attempts + 1))
            /bin/sleep 0.02
        done
        : > /pam-test/closed
        ;;
esac
"#;

const PROGRAM: &str = r#"
set -eu
printf '%s\n' "$0" "$#" "$1" "${2+set}:$2" "$USER" "$HOME" "$PWD" \
    "$TERM" "$LASPER_FROM_HOST" "$LASPER_FROM_PAM" "$LASPER_CONFLICT" > target-result
: > target-ready
read -r action
[ "$action" = quit ] || exit 98
exit 37
"#;

pub(super) fn install(root: &Fixture) {
    root.write_account("/home/alice", "/bin/sh", root.uid, root.gid);
    root.shell_script("printf '%s\\n' \"$0\" > \"$HOME/account-shell-argv0\"\n");
    // A glibc executor built for 2.17 also needs the compatibility SONAMEs
    // that ldd on current host programs will no longer discover.
    install_glibc_compatibility_libraries(root);
    let modules = pam_module_directory();
    let pam_exec = modules.join("pam_exec.so");
    let pam_env = modules.join("pam_env.so");
    for path in [&pam_exec, &pam_env] {
        root.install_elf(path, path.strip_prefix("/").unwrap());
    }
    // Use native PAM in the disposable root; never read or edit the host's PAM policy.
    fs::create_dir(root.path("etc/pam.d")).unwrap();
    fs::create_dir(root.path("pam-test")).unwrap();
    fs::write(
        root.path("etc/pam.d/login"),
        format!(
            "auth required {exec} type=auth /bin/pam-test-hook\n\
             account required {exec} /bin/pam-test-hook\n\
             session required {env} conffile=/dev/null envfile=/etc/pam-test.env readenv=1\n\
             session required {exec} /bin/pam-test-hook\n",
            exec = pam_exec.display(),
            env = pam_env.display(),
        ),
    )
    .unwrap();
    fs::write(
        root.path("etc/pam-test.env"),
        "LASPER_FROM_PAM=from-pam\nLASPER_CONFLICT=from-pam\n",
    )
    .unwrap();
    let hook = root.path("bin/pam-test-hook");
    fs::write(&hook, HOOK).unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
}

pub(super) fn exercise(root: &Path) {
    abandoned_preparation(root);
    program_and_cleanup(root);
    account_shell(root);
    account_denial(root);
}

fn abandoned_preparation(root: &Path) {
    let abandoned = prepare(root, None);
    let id = abandoned.id;
    drop(abandoned);
    wait_for("abandoned shell preparation was not reaped", || {
        status(root, id).tree == Tree::Complete
    });
    assert_no_pam_activity(root);
    println!("guest wrapper: abandoning PAM shell Prepare does not run PAM");
}

fn program_and_cleanup(root: &Path) {
    let mut session = prepare(root, Some(command()));
    session.start();
    let home = root.join("home/alice");
    wait_for("PAM shell target did not become ready", || {
        session.assert_no_early_exit();
        home.join("target-ready").exists()
    });
    let target_file = home.join("target-result");
    assert_eq!(
        fs::read_to_string(&target_file).unwrap(),
        "fixture-argv\n2\nwith space\nset:\nalice\n/home/alice\n/home/alice\nxterm\nfrom-host\nfrom-pam\nfrom-pam\n"
    );
    let owner = fs::metadata(&target_file).unwrap();
    let home_owner = fs::metadata(&home).unwrap();
    assert_ne!(home_owner.uid(), 0);
    assert_eq!(
        (owner.uid(), owner.gid()),
        (home_owner.uid(), home_owner.gid())
    );
    assert!(!root.join("pam-test/authenticated").exists());
    let account = fs::read_to_string(root.join("pam-test/account")).unwrap();
    assert!(
        account.starts_with("login\nalice\n/dev/pts/"),
        "{account:?}"
    );
    assert_eq!(
        fs::read(root.join("pam-test/opened")).unwrap(),
        b"from-host\nfrom-pam\n"
    );
    println!("guest wrapper: PAM shell starts the selected account and applies PAM's environment");

    session.master.write_all(b"quit\n").unwrap();
    finish_session(root, session, 37);
    println!("guest wrapper: PAM shell reports the program exit before PAM cleanup completes");
}

fn account_shell(root: &Path) {
    let mut session = prepare(root, None);
    session.start();
    session.master.write_all(b"exit 23\n").unwrap();
    finish_session(root, session, 23);
    assert_eq!(
        fs::read(root.join("home/alice/account-shell-argv0")).unwrap(),
        b"-sh\n"
    );
    println!("guest wrapper: PAM shell starts the default account shell as a login shell");
}

fn finish_session(root: &Path, session: PreparedShell, code: u8) {
    let report = session.receive_exit();
    let program_exit = Some(ExitStatus::Exited(code));
    assert_eq!(report.execution(), ExecutionStatus::Started);
    assert_eq!(report.exit(), program_exit);
    assert_eq!(report.reason(), ExitReason::WorkerExited);
    assert_eq!(report.cleanup(), CleanupStatus::Draining);
    let id = session.id;
    drop(session);

    wait_for("executor did not enter pam_close_session", || {
        root.join("pam-test/closing").exists()
    });
    // The report and the broker's registry update travel on separate sockets.
    wait_for(
        "broker did not publish the target exit during PAM cleanup",
        || {
            let closing = status(root, id);
            assert_eq!(closing.tree, Tree::Active);
            closing.launch == Launch::Started && closing.primary == program_exit
        },
    );
    fs::write(root.join("pam-test/release"), []).unwrap();
    wait_for(
        "PAM shell tree was not reaped after pam_close_session",
        || status(root, id).tree == Tree::Complete,
    );
    assert!(root.join("pam-test/closed").exists());
    assert_eq!(status(root, id).primary, program_exit);

    for marker in ["account", "opened", "closing", "closed", "release"] {
        fs::remove_file(root.join("pam-test").join(marker)).unwrap();
    }
}

fn account_denial(root: &Path) {
    let denied = prepare(root, None);
    fs::write(root.join("pam-test/deny"), []).unwrap();
    denied.start();
    let report = denied.receive_exit();
    assert_eq!(report.reason(), ExitReason::LaunchFailed);
    assert_eq!(report.exit(), None);
    let failure = report
        .failure()
        .expect("PAM rejection must include its failure stage");
    assert_eq!(failure.stage(), GuestFailureStage::Pam);
    assert_eq!(
        report.execution(),
        ExecutionStatus::Failed {
            errno: failure.errno()
        }
    );
    assert!(root.join("pam-test/account").exists());
    for marker in ["authenticated", "opened", "closing", "closed"] {
        assert!(!root.join("pam-test").join(marker).exists());
    }
    wait_for("denied PAM shell was not reaped", || {
        status(root, denied.id).tree == Tree::Complete
    });
    let denied_status = status(root, denied.id);
    assert_eq!(denied_status.reason, Some(ExitReason::LaunchFailed));
    assert_eq!(denied_status.primary, None);
    println!(
        "guest wrapper: PAM account denial is reported as a launch failure, not a program exit"
    );
}

fn pam_module_directory() -> PathBuf {
    library_directories()
        .into_iter()
        .map(|path| path.join("security"))
        .find(|path| path.join("pam_exec.so").is_file() && path.join("pam_env.so").is_file())
        .expect("PAM shell test requires native Linux-PAM (pam_exec.so and pam_env.so)")
}

fn install_glibc_compatibility_libraries(root: &Fixture) {
    for name in ["libdl.so.2", "libpthread.so.0"] {
        if let Some(path) = library_directories()
            .into_iter()
            .map(|directory| directory.join(name))
            .find(|path| path.is_file())
        {
            root.install_program(&path, path.strip_prefix("/").unwrap());
        }
    }
}

fn library_directories() -> [PathBuf; 6] {
    let arch = std::env::consts::ARCH;
    [
        PathBuf::from(format!("/lib/{arch}-linux-gnu")),
        PathBuf::from(format!("/usr/lib/{arch}-linux-gnu")),
        PathBuf::from("/lib64"),
        PathBuf::from("/usr/lib64"),
        PathBuf::from("/lib"),
        PathBuf::from("/usr/lib"),
    ]
}

fn assert_no_pam_activity(root: &Path) {
    assert!(fs::read_dir(root.join("pam-test"))
        .unwrap()
        .next()
        .is_none());
}

fn command() -> ShellCommand<'static> {
    ShellCommand::new(
        "/bin/sh",
        &["sh", "-c", PROGRAM, "fixture-argv", "with space", ""],
    )
    .unwrap()
}

fn status(root: &Path, id: ExecutionId) -> Status {
    let status = inspect(root, id, InspectionDetails::ShellSession);
    assert_eq!(status.kind, ManagedKind::ShellSession);
    status
}

struct PreparedShell {
    stream: UnixStream,
    master: File,
    // The worker still polls this channel until Start or cancellation.
    _identity: UnixDatagram,
    id: ExecutionId,
    protocol: NegotiatedProtocol,
    request: PrepareRequestFrame<'static>,
    ready: PrepareReadyFrame,
}

impl PreparedShell {
    fn start(&self) {
        super::client::start_with_protocol(&self.stream, self.protocol, &self.request, &self.ready);
    }

    fn receive_exit(&self) -> ExitReport {
        let frame = super::wire::receive(self.stream.as_raw_fd()).unwrap();
        self.protocol
            .decode_exit(
                &self.request,
                self.id.preparation,
                frame.header,
                &frame.payload,
                frame.descriptors.len(),
            )
            .unwrap()
            .report()
    }

    fn assert_no_early_exit(&mut self) {
        let mut event = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: event is a writable pollfd for one open control stream.
        if unsafe { libc::poll(&mut event, 1, 0) } > 0 {
            let mut output = [0; 4096];
            let count = self.master.read(&mut output).unwrap_or(0);
            panic!(
                "PAM shell exited before target was ready: {:?}\nPTY: {}",
                self.receive_exit(),
                String::from_utf8_lossy(&output[..count])
            );
        }
    }
}

fn prepare(root: &Path, command: Option<ShellCommand<'static>>) -> PreparedShell {
    let request = PrepareRequest::managed_shell(
        "alice",
        command,
        ProcessEnvironment::new([
            ("LASPER_CONFLICT", "from-host"),
            ("LASPER_FROM_HOST", "from-host"),
            ("TERM", "xterm"),
        ])
        .unwrap(),
        TerminalSize::new(80, 24).unwrap(),
    )
    .unwrap();
    let offer = shell::DEFINITION
        .offer_for_prepare(FEATURES.capabilities(), &request)
        .unwrap();
    let (stream, broker, protocol, selection) = select_extension(root, offer);
    let Selection::Selected(selected) = selection else {
        panic!("PAM shell selection failed: {selection:?}; build the binary with pam-shell");
    };
    assert_eq!(shell::FeatureSet::selected(selected), Some(FEATURES));
    let request = PrepareRequestFrame::new(3, broker, request);
    super::client::send_prepare(&stream, protocol, &request);
    let (ready, descriptors) = super::client::receive_ready(&stream, protocol, &request);
    let [master, identity, _pidfd] = descriptors
        .try_into()
        .expect("shell Ready must supply PTY, identity and pidfd");
    let identity = UnixDatagram::from(identity);
    let observed = exchange_identity(&identity, protocol, &ready, request.request());
    assert!(observed.is_shell_launcher());
    assert_eq!(observed.guest_uid(), 0);
    assert_eq!(observed.guest_user(), None);
    let id = ExecutionId {
        broker,
        preparation: ready.response().preparation_id(),
    };
    assert_eq!(status(root, id).launch, Launch::Preparing);
    assert_no_pam_activity(root);
    PreparedShell {
        stream,
        master: File::from(master),
        _identity: identity,
        id,
        protocol,
        request,
        ready,
    }
}
