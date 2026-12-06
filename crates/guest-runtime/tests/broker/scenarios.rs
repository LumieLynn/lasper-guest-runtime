use super::{
    client,
    fixture::{self, Broker},
};
use lasper_guest_protocol::{
    endpoint::MANAGEMENT_SOCKET_NAME_STR,
    managed::{self, ExecutionId, Request, Status, Tree, RESPONSE_HEADER_BYTES, STATUS_BYTES},
    BrokerId,
};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

const REGISTRY_STRESS_FILE_LIMIT: libc::rlim_t = 4096;

fn concurrent(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    let mut first = broker.connect();
    let mut second = broker.connect();
    let id = client::hello(&mut first);
    assert_eq!(id, client::hello(&mut second));
    broker.wait_children(2);
    drop(first);
    broker.wait_children(1);
    // A new admission still uses this broker generation while the other
    // guardian owns its original connection.
    let mut third = broker.connect();
    assert_eq!(client::hello(&mut third), id);
    drop(third);
    drop(second);
    broker.wait_children(0);
    assert!(broker.stop().success());
}

fn stop_live_connections(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    let mut first = broker.connect();
    let mut second = broker.connect();
    client::hello(&mut first);
    client::hello(&mut second);
    broker.wait_children(2);
    assert!(broker.stop().success());
    for stream in [&mut first, &mut second] {
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    }
}

fn killed_guardian(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    let mut first = broker.connect();
    client::hello(&mut first);
    broker.wait_children(1);
    let victim = broker.children()[0];
    let mut second = broker.connect();
    let id = client::hello(&mut second);
    assert_eq!(unsafe { libc::kill(victim, libc::SIGKILL) }, 0);
    assert_eq!(first.read(&mut [0]).unwrap(), 0);
    broker.wait_children(1);
    let mut third = broker.connect();
    assert_eq!(client::hello(&mut third), id);
    drop(third);
    drop(second);
    assert!(broker.stop().success());
}

fn descriptor_exhaustion_preserves_sessions(privileged: bool) {
    let mut broker = Broker::with_guest(privileged);
    let mut session = broker.connect();
    let id = client::hello_managed(&mut session);
    let request = client::request_detached(&session, id, &["/bin/sleep", "60"]);
    let (ready, descriptors) = client::ready(&session, &request);
    let execution = ExecutionId {
        broker: id,
        preparation: ready.response().preparation_id(),
    };
    client::start(&session, &request, &ready);
    drop(session);

    // Lower the broker's soft FD limit to its first free descriptor. Existing FDs
    // stay open, and new allocations fail with EMFILE only in the broker.
    let pid = broker.child.id() as libc::pid_t;
    let mut descriptors_in_use: Vec<libc::rlim_t> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    descriptors_in_use.sort_unstable();
    let mut first_free = 0;
    for fd in descriptors_in_use {
        if fd != first_free {
            break;
        }
        first_free += 1;
    }
    let previous = file_limit(pid, None);
    file_limit(
        pid,
        Some(&libc::rlimit {
            rlim_cur: first_free,
            rlim_max: previous.rlim_max,
        }),
    );

    let mut rejected = broker.connect();
    assert_eq!(rejected.read(&mut [0]).unwrap(), 0);
    let active = manage_one(&broker, id, Request::List);
    assert_eq!(active.preparation, execution.preparation);
    assert_eq!(active.tree, Tree::Active);
    let mut worker = libc::pollfd {
        fd: descriptors[1].as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut worker, 1, 0) }, 0);

    let stopping = manage_one(&broker, id, Request::Stop(execution));
    assert_eq!(stopping.preparation, execution.preparation);
    assert_eq!(stopping.tree, Tree::Stopping);
    assert_eq!(unsafe { libc::poll(&mut worker, 1, 5000) }, 1);
    assert_ne!(worker.revents & libc::POLLIN, 0);
    broker.wait_children(0);
    assert_eq!(manage_one(&broker, id, Request::List).tree, Tree::Complete);

    file_limit(pid, Some(&previous));
    let mut recovered = broker.connect();
    assert_eq!(client::hello(&mut recovered), id);
    drop(recovered);
    broker.wait_children(0);
    assert!(broker.stop().success());
}

fn file_limit(pid: libc::pid_t, new: Option<&libc::rlimit>) -> libc::rlimit {
    let mut previous = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: The limit pointer is null or points to a live `rlimit`. `previous`
    // is writable for the duration of the call.
    let result = unsafe {
        libc::prlimit(
            pid,
            libc::RLIMIT_NOFILE,
            new.map_or(std::ptr::null(), std::ptr::from_ref),
            &mut previous,
        )
    };
    assert_eq!(result, 0, "prlimit: {}", std::io::Error::last_os_error());
    previous
}

fn manage_one(broker: &Broker, id: BrokerId, request: Request) -> Status {
    let mut stream =
        UnixStream::connect(broker.directory.join(MANAGEMENT_SOCKET_NAME_STR)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    stream.write_all(&request.encode()).unwrap();
    let mut header = [0; RESPONSE_HEADER_BYTES];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(managed::decode_response_header(header), Some((id, 1)));
    let mut status = [0; STATUS_BYTES];
    stream.read_exact(&mut status).unwrap();
    Status::decode(status).unwrap()
}

fn hello_timeout(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    let mut partial = broker.connect();
    partial.write_all(b"L").unwrap();
    assert!(matches!(partial.read(&mut [0]), Ok(0)));
    broker.wait_children(0);
    let mut healthy = broker.connect();
    client::hello(&mut healthy);
    drop(healthy);
    assert!(broker.stop().success());
}

fn competing_broker(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    let inode = std::os::unix::fs::MetadataExt::ino(
        &fs::symlink_metadata(broker.directory.join("guest-exec.sock")).unwrap(),
    );
    let status = fixture::command(&broker.directory, privileged)
        .status()
        .unwrap();
    assert!(!status.success());
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(
            &fs::symlink_metadata(broker.directory.join("guest-exec.sock")).unwrap()
        ),
        inode
    );
    let mut healthy = broker.connect();
    client::hello(&mut healthy);
    drop(healthy);
    assert!(broker.stop().success());
}

fn permissions(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    assert_private_files(&broker);
    assert!(broker.stop().success());
    fs::set_permissions(&broker.directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!fixture::command(&broker.directory, privileged)
        .status()
        .unwrap()
        .success());
}

fn assert_private_files(broker: &Broker) {
    assert_eq!(
        fs::metadata(broker.directory.join("guest-exec.sock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(broker.directory.join("broker.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

fn inherited_umask(privileged: bool) {
    for mask in [0o777, 0o277, 0] {
        let mut broker = Broker::with_umask(privileged, mask);
        assert_private_files(&broker);
        assert_umask(&broker, mask);
        let mut connection = broker.connect();
        client::hello(&mut connection);
        drop(connection);
        assert!(broker.stop().success());

        let lock = broker.directory.join("broker.lock");
        let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&lock).unwrap());
        broker.restart_with_umask(privileged, Some(mask));
        assert_private_files(&broker);
        assert_umask(&broker, mask);
        assert_eq!(
            std::os::unix::fs::MetadataExt::ino(&fs::metadata(&lock).unwrap()),
            inode,
            "restart replaced the persistent lock"
        );
        let mut connection = broker.connect();
        client::hello(&mut connection);
        drop(connection);
        assert!(broker.stop().success());

        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        let status = fixture::command(&broker.directory, privileged)
            .args(["--umask", &format!("{mask:o}")])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(70));
        assert_eq!(
            fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o644
        );

        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink("untouched", &lock).unwrap();
        let status = fixture::command(&broker.directory, privileged)
            .args(["--umask", &format!("{mask:o}")])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(70));
        assert_eq!(
            fs::read_link(&lock).unwrap(),
            std::path::Path::new("untouched")
        );
        assert!(!broker.directory.join("untouched").exists());

        fs::remove_file(&lock).unwrap();
        let status = fixture::command(&broker.directory, privileged)
            .args(["--umask", &format!("{mask:o}"), "--fault", "bind"])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(70));
        assert!(!broker.directory.join("guest-exec.sock").exists());
        assert_eq!(
            fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

fn assert_umask(broker: &Broker, expected: libc::mode_t) {
    let status = fs::read_to_string(format!("/proc/{}/status", broker.child.id())).unwrap();
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .unwrap();
    assert_eq!(
        libc::mode_t::from_str_radix(value.trim(), 8).unwrap(),
        expected
    );
}

fn restart_stale(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    let mut first = broker.connect();
    let old = client::hello(&mut first);
    drop(first);
    broker.wait_children(0);
    broker.child.kill().unwrap();
    broker.wait();
    assert!(broker.directory.join("guest-exec.sock").exists());
    broker.restart(privileged);
    let mut next = broker.connect();
    assert_ne!(client::hello(&mut next), old);
    drop(next);
    assert!(broker.stop().success());
}

fn replacement_not_removed(privileged: bool) {
    let mut broker = Broker::spawn(privileged);
    let path = broker.directory.join("guest-exec.sock");
    fs::remove_file(&path).unwrap();
    let replacement = UnixListener::bind(&path).unwrap();
    assert_eq!(
        unsafe { libc::kill(broker.child.id() as i32, libc::SIGTERM) },
        0
    );
    assert!(broker.wait().success());
    assert!(path.exists());
    drop(replacement);
}

fn execution(privileged: bool) {
    let mut broker = Broker::with_guest(privileged);
    let mut first = broker.connect();
    let id = client::hello(&mut first);
    let request = client::request(&first, id);
    let (ready, descriptors) = client::ready(&first, &request);
    assert_eq!(descriptors.len(), 4);
    client::start(&first, &request, &ready);
    client::finish(&first, &request, &ready);
    let mut stdout = std::fs::File::from(descriptors[2].try_clone().unwrap());
    let mut output = Vec::new();
    stdout.read_to_end(&mut output).unwrap();
    assert_eq!(output, b"broker-output");
    drop(descriptors);
    drop(first);
    broker.wait_children(0);
    assert!(broker.stop().success());
    let _ = fs::remove_dir_all(
        std::env::temp_dir().join(format!("lasper-account-test-{}", broker.child.id())),
    );
}

fn orphan_cleanup(privileged: bool) {
    let mut broker = Broker::with_guest(privileged);
    let mut victim = broker.connect();
    let id = client::hello(&mut victim);
    let request = client::request_command(&victim, id, &["/bin/sh", "-c", "sleep 60 & wait"]);
    let (ready, descriptors) = client::ready(&victim, &request);
    client::start(&victim, &request, &ready);
    broker.wait_children(1);
    let guardian = broker.children()[0];
    let mut healthy = broker.connect();
    client::hello(&mut healthy);
    assert_eq!(unsafe { libc::kill(guardian, libc::SIGKILL) }, 0);
    // The pidfd is returned with Ready, so observe the assigned worker rather
    // than guessing which numeric descendant survived reparenting.
    let mut exited = libc::pollfd {
        fd: descriptors[1].as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut exited, 1, 5000) }, 1);
    broker.wait_children(1);
    let mut third = broker.connect();
    client::hello(&mut third);
    drop(third);
    drop(healthy);
    drop(victim);
    drop(descriptors);
    assert!(broker.stop().success());
    let _ = fs::remove_dir_all(
        std::env::temp_dir().join(format!("lasper-account-test-{}", broker.child.id())),
    );
}

fn failed_admission(privileged: bool) {
    for fault in ["fork", "pidfd"] {
        let mut broker = Broker::fault(privileged, fault);
        let baseline = fs::read_dir(format!("/proc/{}/fd", broker.child.id()))
            .unwrap()
            .count();
        for _ in 0..8 {
            let mut connection = broker.connect();
            assert_eq!(connection.read(&mut [0]).unwrap(), 0);
            broker.wait_children(0);
        }
        fixture::wait_until(|| {
            fs::read_dir(format!("/proc/{}/fd", broker.child.id()))
                .unwrap()
                .count()
                == baseline
        });
        assert!(broker.stop().success());
    }
}

fn registry_growth(privileged: bool) {
    if privileged {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0,
            "get privileged test process file descriptor limit: {}",
            std::io::Error::last_os_error()
        );
        assert!(
            limit.rlim_max >= REGISTRY_STRESS_FILE_LIMIT,
            "privileged registry stress test requires RLIMIT_NOFILE of at least {REGISTRY_STRESS_FILE_LIMIT}, soft limit is {}, hard limit is {}",
            limit.rlim_cur,
            limit.rlim_max
        );
        if limit.rlim_cur < REGISTRY_STRESS_FILE_LIMIT {
            limit.rlim_cur = REGISTRY_STRESS_FILE_LIMIT;
            assert_eq!(
                unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) },
                0,
                "raise privileged test process file descriptor limit: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    let mut broker = Broker::spawn(privileged);
    let mut connections = Vec::new();
    let mut paused = PausedGuardians(Vec::new());
    let count = 1024;
    for _ in 0..count {
        let before = broker.children();
        let mut connection = broker.connect();
        client::hello(&mut connection);
        let children = broker.children();
        let child = *children.iter().find(|pid| !before.contains(pid)).unwrap();
        assert_eq!(unsafe { libc::kill(child, libc::SIGSTOP) }, 0);
        paused.0.push(child);
        connections.push(connection);
    }
    broker.wait_children(count);
    // The oldest guardian still owns its connection after the registry grows.
    let first = paused.0.remove(0);
    assert_eq!(unsafe { libc::kill(first, libc::SIGCONT) }, 0);
    drop(connections.remove(0));
    broker.wait_children(count - 1);
    let mut admitted = broker.connect();
    let id = client::hello(&mut admitted);
    broker.wait_children(count);

    let pid = broker.child.id() as i32;
    let children = broker.children();
    wait_state(pid, "S (sleeping)");
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    wait_state(pid, "T (stopped)");
    drop(admitted);
    drop(connections);
    drop(paused);
    // Queue the whole batch while the broker cannot read SIGCHLD.
    for child in children {
        wait_state(child, "Z (zombie)");
    }
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    broker.wait_children(0);

    // Reuse the same broker after it has returned the batch's unused pages.
    let mut connections = Vec::new();
    for _ in 0..96 {
        let mut connection = broker.connect();
        assert_eq!(client::hello(&mut connection), id);
        connections.push(connection);
    }
    broker.wait_children(connections.len());
    drop(connections);
    broker.wait_children(0);
    assert!(broker.stop().success());
}

struct PausedGuardians(Vec<i32>);
impl Drop for PausedGuardians {
    fn drop(&mut self) {
        for child in &self.0 {
            unsafe {
                libc::kill(*child, libc::SIGCONT);
            }
        }
    }
}

fn stop_paused_guardian(privileged: bool) {
    let mut broker = Broker::with_guest(privileged);
    let mut connection = broker.connect();
    let id = client::hello(&mut connection);
    let request = client::request_command(&connection, id, &["/bin/sh", "-c", "sleep 60 & wait"]);
    let (ready, descriptors) = client::ready(&connection, &request);
    client::start(&connection, &request, &ready);
    broker.wait_children(1);
    let guardian = broker.children()[0];
    assert_eq!(unsafe { libc::kill(guardian, libc::SIGSTOP) }, 0);
    wait_state(guardian, "T (stopped)");
    // Leave the guardian stopped so broker shutdown must wake it for cleanup.
    assert!(broker.stop().success());
    let mut event = libc::pollfd {
        fd: descriptors[1].as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        unsafe { libc::poll(&mut event, 1, 0) },
        1,
        "assigned worker survived the stopped guardian's shutdown"
    );
}

fn wait_state(pid: i32, state: &str) {
    let path = format!("/proc/{pid}/status");
    fixture::wait_until(|| {
        fs::read_to_string(&path)
            .unwrap()
            .lines()
            .any(|line| line.starts_with("State:") && line.contains(state))
    });
}

fn stop_workers(privileged: bool) {
    let mut broker = Broker::with_guest(privileged);
    let mut clients = Vec::new();
    for _ in 0..2 {
        let mut stream = broker.connect();
        let id = client::hello(&mut stream);
        let request = client::request_command(&stream, id, &["/bin/sh", "-c", "sleep 60 & wait"]);
        let (ready, descriptors) = client::ready(&stream, &request);
        client::start(&stream, &request, &ready);
        clients.push((stream, descriptors));
    }
    assert!(broker.stop().success());
    for (_, descriptors) in clients {
        let mut event = libc::pollfd {
            fd: descriptors[1].as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut event, 1, 0) },
            1,
            "broker returned with an assigned worker alive"
        );
    }
    let _ = fs::remove_dir_all(
        std::env::temp_dir().join(format!("lasper-account-test-{}", broker.child.id())),
    );
}

pub fn standalone(binary: &str) {
    let mut broker = Broker::binary(binary);
    assert_private_files(&broker);
    let limits = fs::read_to_string(format!("/proc/{}/limits", broker.child.id())).unwrap();
    let stack_limit = limits
        .lines()
        .find(|line| line.starts_with("Max stack size"))
        .unwrap();
    assert!(
        stack_limit
            .split_whitespace()
            .skip(3)
            .take(2)
            .all(|value| value == "262144"),
        "{stack_limit}"
    );
    let maps = fs::read_to_string(format!("/proc/{}/maps", broker.child.id())).unwrap();
    let executable: Vec<_> = maps
        .lines()
        .filter(|line| line.ends_with("/bin/guest-exec"))
        .collect();
    assert!(executable
        .iter()
        .any(|line| line.split_whitespace().nth(1) == Some("r-xp")));
    let mappings: Vec<_> = maps.lines().collect();
    assert_relro_read_only(binary, &executable, &mappings);
    let mut stream = broker.connect();
    let id = client::hello(&mut stream);
    let request = client::request(&stream, id);
    let (ready, descriptors) = client::ready(&stream, &request);
    client::start(&stream, &request, &ready);
    client::finish(&stream, &request, &ready);
    drop(descriptors);
    drop(stream);
    broker.wait_children(0);
    standalone_environment(&broker);
    broker.wait_children(0);
    assert!(broker.stop().success());
}

fn standalone_environment(broker: &Broker) {
    use lasper_guest_protocol::{ProcessEnvironment, MAX_PROCESS_ENVIRONMENT_BYTES};
    let entries = [("HOME", "/chosen"), ("PAYLOAD", ""), ("TERM", "")];
    let overhead: usize = entries
        .iter()
        .map(|(name, value)| name.len() + value.len() + 2)
        .sum();
    let value = "\n".repeat(MAX_PROCESS_ENVIRONMENT_BYTES - overhead);
    let script = format!(
        "test \"${{#PAYLOAD}}\" -eq {} && test \"$HOME\" = /chosen && test \"${{TERM+x}}\" = x && test -z \"$TERM\"",
        value.len()
    );
    let mut stream = broker.connect();
    let id = client::hello(&mut stream);
    let request = client::request_with_environment(
        &stream,
        id,
        &["/bin/sh", "-c", &script],
        ProcessEnvironment::new([("HOME", "/chosen"), ("PAYLOAD", &value), ("TERM", "")]).unwrap(),
    );
    let (ready, descriptors) = client::ready(&stream, &request);
    client::start(&stream, &request, &ready);
    client::finish(&stream, &request, &ready);
    drop(descriptors);
}

fn assert_relro_read_only(binary: &str, executable: &[&str], maps: &[&str]) {
    let elf = fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(binary),
    )
    .unwrap();
    let u16_at = |at| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap()) as usize;
    let u32_at = |at| u32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
    let u64_at = |at| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap()) as usize;
    let offset = u64_at(32);
    let size = u16_at(54);
    let relro = (0..u16_at(56))
        .map(|index| offset + index * size)
        .find(|&at| u32_at(at) == 0x6474_e552)
        .expect("ELF has GNU_RELRO");
    let base = executable
        .iter()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let range = fields.next()?;
            fields.next()?;
            (fields.next()? == "00000000")
                .then(|| usize::from_str_radix(range.split('-').next().unwrap(), 16).unwrap())
        })
        .unwrap();
    let start = base + u64_at(relro + 16);
    let end = start + u64_at(relro + 40);
    let mut covered = 0;
    for line in maps {
        let mut fields = line.split_whitespace();
        let (low, high) = fields.next().unwrap().split_once('-').unwrap();
        let low = usize::from_str_radix(low, 16).unwrap();
        let high = usize::from_str_radix(high, 16).unwrap();
        if low < end && high > start {
            assert!(
                !fields.next().unwrap().contains('w'),
                "writable RELRO: {line}"
            );
            covered += high.min(end) - low.max(start);
        }
    }
    assert_eq!(covered, end - start, "RELRO is not fully mapped");
}

pub const SCENARIOS: &[super::Scenario] = &[
    (
        "broker resumes a stopped guardian and reaps its worker tree",
        stop_paused_guardian,
    ),
    (
        "guardian registry grows and reaps children across the old limit",
        registry_growth,
    ),
    (
        "broker stop waits for both active worker trees",
        stop_workers,
    ),
    (
        "fork and assigned pidfd failures release connections and reap children",
        failed_admission,
    ),
    (
        "worker executes through broker Ready, Start and bounded Exit",
        execution,
    ),
    (
        "a killed guardian leaves no worker and preserves a healthy guardian",
        orphan_cleanup,
    ),
    (
        "concurrent Hello sessions have independent lifetimes",
        concurrent,
    ),
    (
        "broker stop reaches both guardians without inherited pipe writers",
        stop_live_connections,
    ),
    (
        "killing one guardian preserves another session",
        killed_guardian,
    ),
    (
        "descriptor exhaustion preserves sessions and management",
        descriptor_exhaustion_preserves_sessions,
    ),
    (
        "partial Hello expires without blocking new admissions",
        hello_timeout,
    ),
    (
        "another broker cannot replace the live endpoint",
        competing_broker,
    ),
    (
        "private directory and socket permissions are enforced",
        permissions,
    ),
    (
        "launch umask does not change private file modes or relax existing lock checks",
        inherited_umask,
    ),
    (
        "a stopped generation leaves a recoverable stale socket",
        restart_stale,
    ),
    (
        "shutdown leaves a replacement endpoint untouched",
        replacement_not_removed,
    ),
];
