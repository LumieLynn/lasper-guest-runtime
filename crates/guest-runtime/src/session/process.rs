//! Guardian-side ownership of the worker's pidfd, channels and data endpoints.
//!
//! Ready transfers the data endpoints to the host. The guardian keeps the pidfd
//! and status pipe so it can observe exec and reap the worker independently of I/O.

use crate::linux::uapi::errno::EIO;
use core::marker::PhantomData;
use lasper_guest_protocol::{
    ExecutionKind, PreparationId, PrepareReady, PrepareRequestFrame, SessionPayloadError,
    StartRequest,
};

use super::children::{Children, CleanupProgress};
use super::error::SystemResultExt;
use super::lifecycle::ExecOutcome;
use crate::linux::children::visit_direct_children;
use crate::linux::{self, Descriptor, Pipe, Terminal};

use super::status::{WorkerFailure, WorkerStage, WorkerStatus};
use super::worker::{encode_start, WorkerBootstrap, WorkerChannels, START_BYTES};
use super::{GuardianError, WorkerExit};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerProcessObservation {
    /// Account, credentials, argv and environment are prepared. Ready delivery
    /// and Start eligibility belong to SessionLifecycle.
    pub prepared: bool,
    pub start_requested: bool,
    pub exec: Option<ExecOutcome>,
    pub exit: Option<WorkerExit>,
    pub failure: Option<WorkerFailure>,
    pub error: Option<GuardianError>,
    pub cleanup: CleanupProgress,
}

/// Kernel resources for one guardian's worker. SessionLifecycle decides which
/// operation wins; this owner performs it without replacing the assigned child.
///
/// Normal cleanup progresses through poll without blocking on child exit.
/// Drop force-kills remaining children and waits without a deadline, so the
/// owning guardian must keep polling until cleanup completes.
#[must_use = "the guardian must retain the worker until cleanup is complete"]
pub(super) struct GuardianWorker<'a> {
    request: &'a PrepareRequestFrame<'a>,
    preparation: PreparationId,
    pid: i32,
    pidfd: Option<Descriptor>,
    terminal: Option<Descriptor>,
    identity: Option<Descriptor>,
    stdout: Option<Descriptor>,
    stderr: Option<Descriptor>,
    start: StartDelivery,
    status: WorkerStatus,
    exec: Option<ExecOutcome>,
    exit: Option<WorkerExit>,
    error: Option<GuardianError>,
    children: Children,
    not_send: PhantomData<*mut ()>,
}

enum StartDelivery {
    Waiting(Descriptor),
    Sent,
    Failed,
    Cancelled,
}

impl StartDelivery {
    fn requested(&self) -> bool {
        matches!(self, Self::Sent | Self::Failed)
    }
}

impl<'a> GuardianWorker<'a> {
    /// Forks exactly one worker and obtains its pidfd before any wait/reap.
    /// The entry function is trusted helper code, not a guest executable.
    ///
    /// # Safety
    ///
    /// Call only in a dedicated, single-threaded guardian with no existing
    /// children or other reaper. Entry must use fork-safe operations and end
    /// through exec or process exit. It must not unwind into the fork caller.
    pub unsafe fn spawn(
        request: &'a PrepareRequestFrame<'a>,
        preparation: PreparationId,
        profile: &'static lasper_guest_protocol::ProtocolProfile,
        entry: fn(WorkerBootstrap<'_>) -> !,
    ) -> Result<Self, GuardianError> {
        let mut existing = false;
        visit_direct_children(linux::pid(), linux::tid(), |_| {
            existing = true;
            Ok(())
        })
        .context("inspect guardian children")?;
        if existing {
            return Err(GuardianError::ExistingChildren);
        }
        let start = Pipe::new().context("create worker Start pipe")?;
        start
            .writer
            .nonblocking()
            .context("configure worker Start pipe")?;
        let status = Pipe::new().context("create worker status pipe")?;
        status
            .reader
            .nonblocking()
            .context("configure worker status pipe")?;
        let (identity, child_identity) =
            linux::identity_pair().context("create worker identity channel")?;
        let (terminal, stdout, stderr, input, output, error) = match request.request().execution() {
            ExecutionKind::Terminal => {
                let size = request
                    .request()
                    .initial_size()
                    .ok_or(GuardianError::NotPrepared)?;
                let terminal = Terminal::new(size).context("create worker terminal")?;
                if request.request().has_managed_terminal() {
                    terminal
                        .master
                        .nonblocking()
                        .context("configure managed terminal master")?;
                }
                (
                    Some(terminal.master),
                    None,
                    None,
                    terminal.slave,
                    None,
                    None,
                )
            }
            ExecutionKind::Detached => (
                None,
                None,
                None,
                linux::null_device().context("open detached standard I/O")?,
                None,
                None,
            ),
            ExecutionKind::Piped => {
                let stdout = Pipe::new().context("create worker stdout")?;
                let stderr = Pipe::new().context("create worker stderr")?;
                stdout
                    .reader
                    .nonblocking()
                    .context("configure worker stdout")?;
                stderr
                    .reader
                    .nonblocking()
                    .context("configure worker stderr")?;
                (
                    None,
                    Some(stdout.reader),
                    Some(stderr.reader),
                    linux::null_device().context("open worker stdin")?,
                    Some(stdout.writer),
                    Some(stderr.writer),
                )
            }
        };
        let child = WorkerChannels {
            start: start.reader,
            status: status.writer,
            identity: child_identity,
            input,
            output,
            error,
        };
        // SAFETY: The caller promises the dedicated guardian context. The
        // child prunes inherited FDs and never returns into this stack frame.
        let pid = unsafe { linux::fork() }.context("fork worker")?;
        if pid == 0 {
            // Entry never returns, so this child's inherited request frame
            // stays alive through exec without copying its argv views.
            entry(child.bootstrap(request, preparation, profile));
        }
        drop(child);
        // This guardian alone owns wait. Even an early-exit child keeps its
        // PID until we have obtained the assignment handle.
        let (pidfd, fault) = match linux::pidfd(pid) {
            Ok(pidfd) => (Some(pidfd), None),
            Err(errno) => (
                None,
                Some(GuardianError::System {
                    operation: "open assigned worker pidfd",
                    errno,
                }),
            ),
        };
        Ok(Self {
            request,
            preparation,
            pid,
            pidfd,
            terminal,
            identity: Some(identity),
            stdout,
            stderr,
            start: StartDelivery::Waiting(start.writer),
            status: WorkerStatus::new(status.reader, request.request().is_managed_shell()),
            exec: None,
            exit: None,
            error: fault,
            children: Children::new(pid),
            not_send: PhantomData,
        })
    }

    pub(super) fn managed(&self) -> bool {
        self.request.request().is_managed()
    }

    pub(super) fn is_pam_shell(&self) -> bool {
        self.request.request().is_managed_shell()
    }

    pub const fn pid(&self) -> i32 {
        self.pid
    }

    pub(super) const fn next_child_poll_ms(&self) -> Option<u64> {
        self.children.next_deadline_ms()
    }

    /// WNOWAIT leaves the primary waitable so cleanup can signal its process group.
    /// After detached exec, reap exited children while live descendants continue.
    pub fn poll(&mut self, now_ms: u64) -> WorkerProcessObservation {
        self.poll_status();
        if self.exit.is_none() && !self.children.worker_reaped() {
            match linux::observe_exit(self.pid) {
                Ok(Some(exit)) => self.exit = Some(exit),
                Ok(None) => {}
                Err(errno) => self.record_error(GuardianError::System {
                    operation: "observe assigned worker exit",
                    errno,
                }),
            }
        }
        // The worker may have written an error between the first pipe read
        // and waitid. Drain it before interpreting the observed exit.
        if self.exit.is_some() {
            self.poll_status();
        }
        self.update_exec_observation();
        if self.is_pam_shell()
            && self.exec == Some(ExecOutcome::Started)
            && self.exit.is_some()
            && self.status.target_exit().is_none()
            && self.children.progress() == CleanupProgress::NotStarted
        {
            self.record_error(GuardianError::InvalidStatus);
        }
        let running_managed = self.managed() && self.exec == Some(ExecOutcome::Started);
        if self.error.is_some()
            || self.status.failure().is_some()
            || (self.exit.is_some() && !running_managed)
        {
            self.begin_cleanup(now_ms);
        }
        if running_managed {
            if let Err(errno) = self.children.reap_exits(now_ms) {
                self.record_error(GuardianError::System {
                    operation: "reap managed execution descendants",
                    errno,
                });
            }
        }
        self.children.advance(now_ms);
        if self.exit.is_none() {
            if let Some(exit) = self.children.worker_exit() {
                self.exit = Some(exit);
                self.poll_status();
                self.update_exec_observation();
            }
        }
        self.observation()
    }

    fn poll_status(&mut self) {
        if let Err(error) = self.status.poll() {
            self.record_error(error);
        }
        if self.status.session_established() {
            self.children.group_established();
        }
    }

    fn update_exec_observation(&mut self) {
        if self.status.closed()
            && self.status.failure().is_none()
            && self.exit.is_none()
            && (!self.status.prepared() || !self.start.requested())
            && self.children.progress() == CleanupProgress::NotStarted
        {
            self.record_error(GuardianError::InvalidStatus);
        }
        let shell = self.is_pam_shell();
        if let Some(failure) = self.status.failure() {
            if failure.stage == WorkerStage::Exec || (shell && self.start.requested()) {
                self.exec = Some(ExecOutcome::Failed {
                    errno: failure.errno,
                });
                return;
            }
        }
        if shell && self.exec.is_none() && matches!(self.start, StartDelivery::Sent) {
            if self.status.target_executed() && self.error.is_none() {
                self.exec = Some(ExecOutcome::Started);
            } else if self.status.closed() || self.exit.is_some() {
                self.exec = Some(ExecOutcome::Unknown);
            }
            return;
        }
        if self.exec.is_some() || !self.start.requested() || !self.status.closed() {
            return;
        }
        // The guardian can observe a managed primary's exit before status-pipe
        // EOF. A normal exit confirms exec. After a signal, an adopted
        // descendant supplies the evidence that the worker reached exec.
        let exit_allows_confirmation = match self.exit {
            None => true,
            Some(_) if !self.managed() => false,
            Some(WorkerExit::Exited(_)) => true,
            Some(WorkerExit::Signaled(_)) => match self.children.has_descendants() {
                Ok(found) => found,
                Err(errno) => {
                    self.record_error(GuardianError::System {
                        operation: "inspect managed execution descendants",
                        errno,
                    });
                    false
                }
            },
        };
        self.exec = Some(
            if self.status.failure().is_some()
                || !exit_allows_confirmation
                || !matches!(self.start, StartDelivery::Sent)
                || self.error.is_some()
            {
                ExecOutcome::Unknown
            } else {
                ExecOutcome::Started
            },
        );
    }

    pub fn observation(&self) -> WorkerProcessObservation {
        WorkerProcessObservation {
            prepared: self.setup_ready(),
            start_requested: self.start.requested(),
            exec: self.exec,
            exit: if self.is_pam_shell() && self.start.requested() {
                self.status.target_exit()
            } else {
                self.exit
            },
            failure: self.status.failure(),
            error: self.error,
            cleanup: self.children.progress(),
        }
    }

    pub fn ready(
        &mut self,
        lease_ms: u32,
        send: impl FnOnce(lasper_guest_protocol::PrepareReadyFrame, &[i32]) -> Result<(), GuardianError>,
    ) -> Result<lasper_guest_protocol::PrepareReadyFrame, GuardianError> {
        if !self.setup_ready() {
            return Err(GuardianError::NotPrepared);
        }
        let ready = PrepareReady::new(self.preparation, self.request.broker_id(), lease_ms)
            .map_err(|_| GuardianError::NotPrepared)?;
        let frame = self
            .request
            .ready_frame(ready)
            .map_err(GuardianError::PrepareFrame)?;
        let pidfd = self.pidfd.as_ref().ok_or(GuardianError::NotPrepared)?;
        let identity = self.identity.take().ok_or(GuardianError::NotPrepared)?;
        let keep_terminal = self.request.request().has_managed_terminal();
        let stdout = self.stdout.take();
        let stderr = self.stderr.take();
        let (fds, count) = match self.terminal.as_ref() {
            Some(terminal) => ([terminal.raw(), identity.raw(), pidfd.raw(), -1], 3),
            None if self.managed() => ([identity.raw(), pidfd.raw(), -1, -1], 2),
            None => (
                [
                    identity.raw(),
                    pidfd.raw(),
                    stdout.as_ref().ok_or(GuardianError::NotPrepared)?.raw(),
                    stderr.as_ref().ok_or(GuardianError::NotPrepared)?.raw(),
                ],
                4,
            ),
        };
        // The pending sender takes its own copies before the guardian drops
        // these data endpoints. The pidfd remains available for observation.
        send(frame, &fds[..count])?;
        // Keep the same master alive across host disconnect so surviving
        // descendants can keep using the PTY.
        if !keep_terminal {
            self.terminal.take();
        }
        Ok(frame)
    }

    pub(super) fn managed_terminal(&self) -> Option<&Descriptor> {
        if self.request.request().has_managed_terminal() {
            self.terminal.as_ref()
        } else {
            None
        }
    }

    pub fn validate_start(&self, start: &StartRequest) -> Result<(), GuardianError> {
        if start.broker_id() != self.request.broker_id() {
            return Err(GuardianError::InvalidStart(
                SessionPayloadError::BrokerMismatch,
            ));
        }
        if start.preparation_id() != self.preparation {
            return Err(GuardianError::InvalidStart(
                SessionPayloadError::PreparationMismatch,
            ));
        }
        StartRequest::new(
            self.request,
            self.preparation,
            start.terminal_size(),
            start.execution_timeout_ms(),
        )
        .map_err(GuardianError::InvalidStart)?;
        Ok(())
    }

    /// Releases the worker with one atomic write to its private, empty pipe.
    /// Failure is reported without starting a replacement worker.
    pub fn start(&mut self, start: &StartRequest) -> Result<(), GuardianError> {
        if self.start.requested() {
            return Err(GuardianError::AlreadyStarted);
        }
        if !self.setup_ready() {
            return Err(GuardianError::NotPrepared);
        }
        let StartDelivery::Waiting(pipe) =
            core::mem::replace(&mut self.start, StartDelivery::Failed)
        else {
            return Err(GuardianError::NotPrepared);
        };
        match pipe.write(&encode_start(start)) {
            Ok(START_BYTES) => {
                self.start = StartDelivery::Sent;
                Ok(())
            }
            result => {
                let errno = result.err().unwrap_or(EIO);
                let error = GuardianError::System {
                    operation: "release worker Start",
                    errno,
                };
                self.record_error(error);
                Err(error)
            }
        }
    }

    pub fn begin_cleanup(&mut self, now_ms: u64) {
        if matches!(self.start, StartDelivery::Waiting(_)) {
            self.start = StartDelivery::Cancelled;
        }
        self.children.begin(now_ms);
    }

    pub fn force_cleanup(&mut self) {
        if matches!(self.start, StartDelivery::Waiting(_)) {
            self.start = StartDelivery::Cancelled;
        }
        self.children.force();
    }

    pub fn poll_descriptors(&self) -> [i32; 2] {
        [
            self.status.descriptor(),
            if self.exit.is_none() {
                self.pidfd.as_ref().map_or(-1, Descriptor::raw)
            } else {
                -1
            },
        ]
    }

    fn setup_ready(&self) -> bool {
        self.status.prepared()
            && !self.status.closed()
            && self.pidfd.is_some()
            && matches!(self.start, StartDelivery::Waiting(_))
            && self.status.failure().is_none()
            && self.error.is_none()
            && self.exit.is_none()
            && self.children.progress() == CleanupProgress::NotStarted
    }

    fn record_error(&mut self, error: GuardianError) {
        self.error.get_or_insert(error);
    }
}

impl Drop for GuardianWorker<'_> {
    fn drop(&mut self) {
        let _ = self.status.poll();
        if self.status.session_established() {
            self.children.group_established();
        }
        if matches!(self.start, StartDelivery::Waiting(_)) {
            self.start = StartDelivery::Cancelled;
        }
        self.children.finish_on_drop();
    }
}
