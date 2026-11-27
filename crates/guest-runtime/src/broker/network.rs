//! Starts and supervises the broker's host0 network child.

use crate::linux::uapi::signal::{SIGCONT, SIGKILL, SIGTERM};
use crate::linux::{self, Descriptor, ProcessExit};
use crate::network::{self, diagnostics, BootNetwork};
use crate::socket::duplicate_cloexec;

use super::Listener;

const SHUTDOWN_MS: u64 = 2_000;

pub(super) struct Child {
    pid: i32,
    stop_at: Option<u64>,
    directory: Descriptor,
    // Hold the broker lock until the network child has been reaped.
    _lock: Descriptor,
}

impl Child {
    /// Start the client while the broker exclusively owns child creation and reaping.
    pub(super) unsafe fn start(config: BootNetwork, listener: &Listener) -> Option<Self> {
        if !config.enabled {
            return None;
        }
        let (directory, lock) = listener.directory_and_lock();
        diagnostics::starting(directory);
        match unsafe { Self::spawn(config, directory, lock) } {
            Ok(child) => Some(child),
            Err(error) => {
                diagnostics::start_failed(directory, error.operation, error.errno);
                None
            }
        }
    }

    unsafe fn spawn(
        config: BootNetwork,
        directory: &Descriptor,
        lock: &Descriptor,
    ) -> Result<Self, network::NetworkError> {
        use network::NetworkResult;

        let duplicate = |fd: &Descriptor| {
            duplicate_cloexec(fd.raw()).and_then(|raw| Descriptor::adopt(raw as isize))
        };
        let directory = duplicate(directory).at("retain network runtime directory")?;
        let lock = duplicate(lock).at("retain network runtime directory lock")?;
        let pid =
            unsafe { network::spawn(config, &directory, &lock) }.at("start host0 configuration")?;
        Ok(Self {
            pid,
            stop_at: None,
            directory,
            _lock: lock,
        })
    }

    pub(super) fn pid(&self) -> i32 {
        self.pid
    }

    pub(super) fn reaped(self, exit: ProcessExit) {
        diagnostics::reaped(&self.directory, self.pid, exit, self.stop_at.is_some());
    }

    pub(super) fn stop(&mut self) {
        if self.stop_at.is_none() {
            // The kernel reserves this PID until the broker reaps the child.
            let _ = linux::signal(self.pid, SIGTERM);
            let _ = linux::signal(self.pid, SIGCONT);
            self.stop_at =
                Some(linux::monotonic_ms().map_or(0, |now| now.saturating_add(SHUTDOWN_MS)));
        }
    }

    pub(super) fn shutdown_poll(&self, other: Option<u64>) -> Option<u64> {
        match self.stop_at {
            Some(deadline) => {
                let remaining = deadline
                    .saturating_sub(linux::monotonic_ms().unwrap_or(u64::MAX))
                    .max(1);
                Some(other.map_or(remaining, |retry| retry.min(remaining)))
            }
            None => other,
        }
    }

    pub(super) fn advance(&self) {
        if self
            .stop_at
            .is_some_and(|deadline| linux::monotonic_ms().unwrap_or(u64::MAX) >= deadline)
        {
            let _ = linux::signal(self.pid, SIGKILL);
        }
    }
}
