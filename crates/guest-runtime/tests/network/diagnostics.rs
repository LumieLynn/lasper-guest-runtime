extern crate std;

use std::{
    ffi::CString,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, DirBuilderExt, PermissionsExt},
    },
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;
use crate::linux::uapi::signal::SIGKILL;

struct Directory(PathBuf, Descriptor);

impl Directory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(std::format!(
            "lasper-network-diagnostics-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        let directory = linux::open(&name, true).unwrap();
        Self(path, directory)
    }

    fn read(&self, name: &str) -> std::string::String {
        fs::read_to_string(self.0.join(name)).unwrap()
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn status_keeps_the_childs_last_progress_and_error_after_reaping() {
    let directory = Directory::new();
    starting(&directory.1);
    let mut reporter = Reporter::new(&directory.1);
    let progress = Progress::new(Phase::Retrying, Ipv4ll::Off);
    let error = NetworkError {
        operation: "bind DHCPv4 UDP port 68",
        errno: libc::EADDRINUSE,
    };
    for _ in 0..3 {
        reporter.error(error);
    }
    reporter.update(progress, 1);
    let status = directory.read("host0.status");
    assert!(status.contains("STATE=retrying\n"));
    assert!(status.contains("LAST_OPERATION=bind DHCPv4 UDP port 68\n"));
    assert!(status.contains("ERROR_OCCURRENCES=3\n"));
    assert_eq!(
        directory.read("host0.log").matches(error.operation).count(),
        2
    );
    reporter.update(progress, 1 + REFRESH_MS);
    assert!(directory
        .read("host0.status")
        .contains("UPDATED_BOOTTIME_MS=30001\n"));

    fs::write(directory.0.join("host0.lease"), "stale lease").unwrap();
    reaped(
        &directory.1,
        reporter.pid,
        ProcessExit::Signaled(SIGKILL),
        false,
    );
    let status = directory.read("host0.status");
    assert!(status.contains("\nSTATE=exited\n"));
    assert!(status.contains("BROKER_STOP_REQUESTED=no\n"));
    assert!(status.contains("EXIT_SIGNAL=9\n"));
    assert!(status.contains("LAST_STATE=retrying\n"));
    assert!(status.contains("LAST_UPDATED_BOOTTIME_MS=30001\n"));
    assert!(status.contains("LAST_IPV4LL=off\n"));
    assert!(status.contains("LAST_OPERATION=bind DHCPv4 UDP port 68\n"));
    assert!(status.contains("LAST_ERRNO=98\n"));
    assert!(status.contains("LAST_ERROR_OCCURRENCES=3\n"));
    assert!(!status.contains("\nUPDATED_BOOTTIME_MS="));
    assert!(!status.contains("\nIPV4LL="));
    assert!(!status.contains("\nERROR_OCCURRENCES="));
    assert!(!directory.0.join("host0.lease").exists());
    assert!(!directory.0.join(".host0.status.new").exists());
}

#[test]
fn diagnostics_rotate_at_the_size_limit() {
    let directory = Directory::new();
    let line = [b'x'; 512];
    for _ in 0..LOG_BYTES as usize / line.len() {
        append(&directory.1, &line).unwrap();
    }
    assert_eq!(
        fs::metadata(directory.0.join("host0.log")).unwrap().len(),
        LOG_BYTES
    );
    let last = b"new event\n";
    append(&directory.1, last).unwrap();
    assert_eq!(
        fs::metadata(directory.0.join("host0.log.1")).unwrap().len(),
        LOG_BYTES
    );
    assert_eq!(directory.read("host0.log").as_bytes(), last);
    assert_eq!(
        fs::metadata(directory.0.join("host0.log"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn diagnostics_use_the_private_directory_without_following_a_log_symlink() {
    let directory = Directory::new();
    let target = directory.0.join("unrelated");
    fs::write(&target, "untouched").unwrap();
    symlink(&target, directory.0.join("host0.log")).unwrap();
    let mut reporter = Reporter::new(&directory.1);
    reporter.update(Progress::new(Phase::WaitingForHost0, Ipv4ll::Off), 1);
    assert_eq!(fs::read_to_string(target).unwrap(), "untouched");
    assert!(directory
        .read("host0.status")
        .contains("STATE=waiting-for-host0\n"));
}
