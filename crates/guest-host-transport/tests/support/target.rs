use lasper_guest_host_transport::{MachineRegistration, MachineTarget, MachineTargetSource};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;

pub async fn current_target() -> Arc<MachineTarget> {
    target_for(std::process::id()).await
}

pub async fn target_for(leader: u32) -> Arc<MachineTarget> {
    // The fixtures share this test process's namespaces and cgroup. This tests
    // resource matching, not discovery of an actual nspawn machine unit.
    let records = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let root = records
        .lines()
        .find_map(|line| {
            let mut fields = line.splitn(3, ':');
            fields.next()?;
            (fields.next()?.split(',').any(|name| name == "name=systemd"))
                .then(|| fields.next())
                .flatten()
        })
        .or_else(|| records.lines().find_map(|line| line.strip_prefix("0::")))
        .unwrap();
    Arc::new(
        MachineTarget::resolve(
            &FixtureSource {
                leader,
                root: root.into(),
            },
            "fixture",
        )
        .await
        .unwrap(),
    )
}

// Fixture-only runtime evidence. Production sources query machined/systemd;
// these tests deliberately use processes in the test runner's own cgroup.
pub struct FixtureSource {
    pub leader: u32,
    pub root: PathBuf,
}

impl MachineTargetSource for FixtureSource {
    async fn registration(&self, machine: &str) -> io::Result<MachineRegistration> {
        // SAFETY: The fixture leader stays alive during this acquisition.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, self.leader, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pidfd_open returned a new descriptor without another owner.
        let leader = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        let pidfd_id = std::fs::metadata(format!("/proc/self/fd/{}", leader.as_raw_fd()))?.ino();
        MachineRegistration::new(
            machine.into(),
            "fixture.scope".into(),
            self.leader,
            pidfd_id,
            leader,
        )
    }

    async fn control_group(&self, _: &str) -> io::Result<PathBuf> {
        Ok(self.root.clone())
    }
}
