use super::{GuardianError, WorkerExit};
use crate::linux::uapi::errno::EAGAIN;
use crate::linux::Descriptor;

pub use lasper_guest_protocol::GuestFailureStage as WorkerStage;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerFailure {
    pub stage: WorkerStage,
    pub errno: i32,
}

impl WorkerFailure {
    pub const fn new(stage: WorkerStage, errno: i32) -> Self {
        Self { stage, errno }
    }

    pub const fn class(self) -> crate::failure::FailureClass {
        use crate::failure::FailureClass;
        match self.stage {
            WorkerStage::Exec => FailureClass::Exec,
            WorkerStage::Account
            | WorkerStage::GroupDatabase
            | WorkerStage::HomeDirectory
            | WorkerStage::LoginShell
            | WorkerStage::LoginDisabled
            | WorkerStage::Environment
            | WorkerStage::Pam => FailureClass::Configuration,
            WorkerStage::SupplementaryGroups
            | WorkerStage::GroupIdentity
            | WorkerStage::UserIdentity
            | WorkerStage::TerminalOwnership => FailureClass::Permission,
            WorkerStage::StandardIo | WorkerStage::Start => FailureClass::Io,
            WorkerStage::Identity | WorkerStage::ShellExecutor => FailureClass::Unavailable,
            WorkerStage::Descriptors
            | WorkerStage::Session
            | WorkerStage::Signals
            | WorkerStage::Memory => FailureClass::system(self.errno),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StatusMessage {
    SessionEstablished,
    Prepared,
    Failed(WorkerFailure),
}

impl StatusMessage {
    pub(super) fn send(self, pipe: &Descriptor) -> Result<(), i32> {
        let (stage, errno) = match self {
            Self::SessionEstablished => (u32::MAX, 0),
            Self::Prepared => (0, 0),
            Self::Failed(failure) => (failure.stage as u32, failure.errno),
        };
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&stage.to_le_bytes());
        bytes[4..].copy_from_slice(&errno.to_le_bytes());
        pipe.write_all(&bytes)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Setup {
    Creating,
    SessionEstablished,
    Prepared,
}

enum Target {
    Direct,
    Waiting,
    Executed,
    Exited(WorkerExit),
}

/// The pipe spans setup and exec. Eight-byte records report progress/failure;
/// a clean EOF is interpreted by the process owner together with wait status.
pub(super) struct WorkerStatus {
    pipe: Descriptor,
    bytes: [u8; 8],
    filled: usize,
    closed: bool,
    setup: Setup,
    failure: Option<WorkerFailure>,
    target: Target,
}

impl WorkerStatus {
    pub(super) fn new(pipe: Descriptor, managed_shell: bool) -> Self {
        Self {
            pipe,
            bytes: [0; 8],
            filled: 0,
            closed: false,
            setup: Setup::Creating,
            failure: None,
            target: if managed_shell {
                Target::Waiting
            } else {
                Target::Direct
            },
        }
    }

    pub(super) const fn failure(&self) -> Option<WorkerFailure> {
        self.failure
    }
    pub(super) const fn closed(&self) -> bool {
        self.closed
    }
    pub(super) const fn target_executed(&self) -> bool {
        matches!(self.target, Target::Executed | Target::Exited(_))
    }
    pub(super) const fn target_exit(&self) -> Option<WorkerExit> {
        match self.target {
            Target::Exited(exit) => Some(exit),
            _ => None,
        }
    }
    pub(super) fn prepared(&self) -> bool {
        self.setup == Setup::Prepared
    }
    pub(super) fn session_established(&self) -> bool {
        self.setup != Setup::Creating
    }
    pub(super) fn descriptor(&self) -> i32 {
        if self.closed {
            -1
        } else {
            self.pipe.raw()
        }
    }

    pub(super) fn poll(&mut self) -> Result<(), GuardianError> {
        while !self.closed {
            match self.pipe.read(&mut self.bytes[self.filled..]) {
                Ok(0) => {
                    self.closed = true;
                    if self.filled != 0 {
                        return Err(GuardianError::InvalidStatus);
                    }
                }
                Ok(count) => {
                    self.filled += count;
                    if self.filled == self.bytes.len() {
                        self.filled = 0;
                        self.apply_record()?;
                    }
                }
                Err(EAGAIN) => break,
                Err(errno) => {
                    return Err(GuardianError::System {
                        operation: "read worker status",
                        errno,
                    })
                }
            }
        }
        Ok(())
    }

    fn apply_record(&mut self) -> Result<(), GuardianError> {
        if self.failure.is_some() {
            return Err(GuardianError::InvalidStatus);
        }
        let stage = u32::from_le_bytes(self.bytes[..4].try_into().unwrap());
        let errno = i32::from_le_bytes(self.bytes[4..].try_into().unwrap());
        // The PAM executor keeps this writer open for both the target launch
        // and the target wait status. Its own exec and exit are not evidence.
        if self.setup == Setup::Prepared {
            const EXECUTED: u32 = u32::MAX - 1;
            const EXITED: u32 = u32::MAX - 2;
            const SIGNALED: u32 = u32::MAX - 3;
            match (stage, &self.target) {
                (EXECUTED, Target::Waiting) if errno == 0 => {
                    self.target = Target::Executed;
                    return Ok(());
                }
                (EXITED, Target::Executed) if (0..=255).contains(&errno) => {
                    self.target = Target::Exited(WorkerExit::Exited(errno));
                    return Ok(());
                }
                (SIGNALED, Target::Executed) if (1..=64).contains(&errno) => {
                    self.target = Target::Exited(WorkerExit::Signaled(errno));
                    return Ok(());
                }
                (_, Target::Executed | Target::Exited(_)) => {
                    return Err(GuardianError::InvalidStatus)
                }
                _ => {}
            }
        }
        match (stage, errno, self.setup) {
            (u32::MAX, 0, Setup::Creating) => self.setup = Setup::SessionEstablished,
            (0, 0, Setup::SessionEstablished) => self.setup = Setup::Prepared,
            _ => {
                let stage =
                    WorkerStage::try_from(stage).map_err(|_| GuardianError::InvalidStatus)?;
                if !(1..=4095).contains(&errno) {
                    return Err(GuardianError::InvalidStatus);
                }
                self.failure = Some(WorkerFailure::new(stage, errno));
            }
        }
        Ok(())
    }
}
