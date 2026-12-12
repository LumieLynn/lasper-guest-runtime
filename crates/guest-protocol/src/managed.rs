//! Requests and responses for the broker's session management endpoint.
//!
//! Clients may first advertise the status kinds they understand. After the
//! acknowledgement, send one ordinary request on the same connection.
//! A response starts with a broker ID and a status count. Inspect appends
//! command details when its single status describes a detached command.

use crate::{BrokerId, ExitReason, PreparationId};

pub const REQUEST_BYTES: usize = 37;
pub const STATUS_BYTES: usize = 27;
pub const RESPONSE_HEADER_BYTES: usize = 24;
pub const COMMAND_PREVIEW_BYTES: usize = 1024;
pub const COMMAND_PREVIEW_HEADER_BYTES: usize = 3;
pub const EXECUTION_TIMEOUT_BYTES: usize = 9;
const COMMAND_INSPECTION_PREFIX_BYTES: usize = STATUS_BYTES + COMMAND_PREVIEW_HEADER_BYTES;
pub const INSPECTION_MAX_BYTES: usize =
    COMMAND_INSPECTION_PREFIX_BYTES + COMMAND_PREVIEW_BYTES + EXECUTION_TIMEOUT_BYTES;
const MAGIC: [u8; 4] = *b"LGS3";
pub const KINDS_ACCEPTED: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecutionId {
    pub broker: BrokerId,
    pub preparation: PreparationId,
}

impl core::fmt::Display for ExecutionId {
    fn fmt(&self, output: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for byte in self
            .broker
            .as_bytes()
            .iter()
            .chain(self.preparation.as_bytes())
        {
            write!(output, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl core::str::FromStr for ExecutionId {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        fn hex(byte: u8) -> Result<u8, &'static str> {
            match byte {
                b'0'..=b'9' => Ok(byte - b'0'),
                b'a'..=b'f' => Ok(byte - b'a' + 10),
                b'A'..=b'F' => Ok(byte - b'A' + 10),
                _ => Err("expected hexadecimal execution ID"),
            }
        }
        if value.len() != 64 {
            return Err("expected a 64-digit execution ID");
        }
        let mut broker = [0; 16];
        let mut preparation = [0; 16];
        for (byte, &[high, low]) in broker
            .iter_mut()
            .chain(&mut preparation)
            .zip(value.as_bytes().as_chunks::<2>().0)
        {
            *byte = (hex(high)? << 4) | hex(low)?;
        }
        Ok(Self {
            broker: BrokerId::new(broker),
            preparation: PreparationId::new(preparation),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request {
    List,
    Inspect(ExecutionId),
    Stop(ExecutionId),
    AdvertiseKinds(ManagedKinds),
}

impl Request {
    pub fn encode(self) -> [u8; REQUEST_BYTES] {
        let mut bytes = [0; REQUEST_BYTES];
        bytes[..4].copy_from_slice(&MAGIC);
        let (operation, id) = match self {
            Self::List => return bytes,
            Self::AdvertiseKinds(kinds) => {
                bytes[4] = 3;
                bytes[5..].copy_from_slice(&kinds.0);
                return bytes;
            }
            Self::Inspect(id) => (1, id),
            Self::Stop(id) => (2, id),
        };
        bytes[4] = operation;
        bytes[5..21].copy_from_slice(id.broker.as_bytes());
        bytes[21..].copy_from_slice(id.preparation.as_bytes());
        bytes
    }

    pub fn decode(bytes: [u8; REQUEST_BYTES]) -> Option<Self> {
        if bytes[..4] != MAGIC {
            return None;
        }
        let id = ExecutionId {
            broker: BrokerId::new(bytes[5..21].try_into().ok()?),
            preparation: PreparationId::new(bytes[21..].try_into().ok()?),
        };
        match bytes[4] {
            0 if bytes[5..].iter().all(|&byte| byte == 0) => Some(Self::List),
            1 => Some(Self::Inspect(id)),
            2 => Some(Self::Stop(id)),
            3 => Some(Self::AdvertiseKinds(ManagedKinds(
                bytes[5..].try_into().ok()?,
            ))),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Launch {
    Preparing,
    Starting,
    Started,
    Failed(i32),
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tree {
    Active,
    Stopping,
    Complete,
    GuardianLost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    pub preparation: PreparationId,
    pub kind: ManagedKind,
    pub launch: Launch,
    pub primary: Option<crate::ExitStatus>,
    pub tree: Tree,
    /// The guardian's cleanup cause, when cleanup has begun.
    pub reason: Option<ExitReason>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ManagedKind {
    DetachedCommand = 0,
    LoginSession = 1,
    ShellSession = 2,
}

/// One bit per wire kind. Unknown bits do not affect known records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagedKinds([u8; 32]);

impl ManagedKinds {
    pub const EMPTY: Self = Self([0; 32]);
    /// Original LGS3 clients reject a whole list on an unknown status kind.
    pub const LEGACY: Self = Self::EMPTY
        .with(ManagedKind::DetachedCommand)
        .with(ManagedKind::LoginSession);
    pub const SUPPORTED: Self = Self::LEGACY.with(ManagedKind::ShellSession);

    pub const fn with(mut self, kind: ManagedKind) -> Self {
        let code = kind as usize;
        self.0[code / 8] |= 1 << (code % 8);
        self
    }

    pub const fn contains(self, kind: ManagedKind) -> bool {
        let code = kind as usize;
        self.0[code / 8] & (1 << (code % 8)) != 0
    }
}

/// The execution timeout state exposed by a managed execution inspection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionTimeout {
    /// The execution has not accepted `Start` yet.
    NotStarted,
    /// `Start` was accepted without an execution timeout.
    Unbounded,
    /// `Start` was accepted with this configured timeout duration.
    AfterMillis(u64),
}

impl ExecutionTimeout {
    pub const fn from_millis(timeout: Option<u64>) -> Self {
        match timeout {
            Some(timeout) => Self::AfterMillis(timeout),
            None => Self::Unbounded,
        }
    }

    pub const fn encode(self) -> [u8; EXECUTION_TIMEOUT_BYTES] {
        let mut bytes = [0; EXECUTION_TIMEOUT_BYTES];
        match self {
            Self::NotStarted => bytes[0] = 0,
            Self::Unbounded => bytes[0] = 1,
            Self::AfterMillis(timeout) => {
                bytes[0] = 2;
                // Keep bytewise writes so this encoder remains const.
                let timeout = timeout.to_le_bytes();
                let mut index = 0;
                while index < timeout.len() {
                    bytes[index + 1] = timeout[index];
                    index += 1;
                }
            }
        }
        bytes
    }

    pub fn decode(bytes: [u8; EXECUTION_TIMEOUT_BYTES]) -> Option<Self> {
        let timeout = u64::from_le_bytes(bytes[1..].try_into().ok()?);
        match bytes[0] {
            0 if timeout == 0 => Some(Self::NotStarted),
            1 if timeout == 0 => Some(Self::Unbounded),
            2 if (1..=crate::MAX_EXECUTION_TIMEOUT_MS).contains(&timeout) => {
                Some(Self::AfterMillis(timeout))
            }
            _ => None,
        }
    }
}

/// A bounded NUL-separated prefix of the command's UTF-8 arguments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandPreview {
    bytes: [u8; COMMAND_PREVIEW_BYTES],
    length: u16,
    truncated: bool,
}

impl CommandPreview {
    pub fn from_argv(argv: &crate::CommandArgv<'_>) -> Result<Self, crate::PayloadCodecError> {
        let mut preview = Self {
            bytes: [0; COMMAND_PREVIEW_BYTES],
            length: 0,
            truncated: false,
        };
        let (length, truncated) = argv.write_nul_separated_prefix_into(&mut preview.bytes)?;
        preview.length = length as u16;
        preview.truncated = truncated;
        Ok(preview)
    }

    pub const fn empty() -> Self {
        Self {
            bytes: [0; COMMAND_PREVIEW_BYTES],
            length: 0,
            truncated: false,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }

    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn encode_into(&self, output: &mut [u8]) -> Option<usize> {
        let length = usize::from(self.length);
        let encoded_length = COMMAND_PREVIEW_HEADER_BYTES.checked_add(length)?;
        if output.len() < encoded_length {
            return None;
        }
        output[..2].copy_from_slice(&self.length.to_le_bytes());
        output[2] = u8::from(self.truncated);
        output[COMMAND_PREVIEW_HEADER_BYTES..encoded_length].copy_from_slice(&self.bytes[..length]);
        Some(encoded_length)
    }

    fn decode_header(header: &[u8]) -> Option<(usize, bool)> {
        let &[low, high, truncated] = header else {
            return None;
        };
        let length = usize::from(u16::from_le_bytes([low, high]));
        if length > COMMAND_PREVIEW_BYTES || truncated > 1 || (length == 0 && truncated != 0) {
            return None;
        }
        Some((length, truncated != 0))
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (length, truncated) = Self::decode_header(bytes.get(..COMMAND_PREVIEW_HEADER_BYTES)?)?;
        let command = &bytes[COMMAND_PREVIEW_HEADER_BYTES..];
        if command.len() != length {
            return None;
        }
        if length != 0 {
            let mut arguments = command.split(|byte| *byte == 0);
            let program = core::str::from_utf8(arguments.next()?).ok()?;
            if !program.starts_with('/') {
                return None;
            }
            for argument in arguments {
                core::str::from_utf8(argument).ok()?;
            }
        }
        let mut preview = Self {
            bytes: [0; COMMAND_PREVIEW_BYTES],
            length: length as u16,
            truncated,
        };
        preview.bytes[..length].copy_from_slice(command);
        Some(preview)
    }
}

/// The kind-specific details of a managed execution.
#[allow(clippy::large_enum_variant)] // Keep the bounded preview inline in the guest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InspectionDetails {
    DetachedCommand {
        command: Option<CommandPreview>,
        execution_timeout: ExecutionTimeout,
    },
    LoginSession,
    ShellSession,
}

/// Body of an Inspect response that found an execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inspection {
    pub status: Status,
    pub details: InspectionDetails,
}

impl Inspection {
    /// Bytes needed to determine the complete length of this kind of Inspect body.
    pub const fn prefix_len(kind: ManagedKind) -> usize {
        match kind {
            ManagedKind::DetachedCommand => COMMAND_INSPECTION_PREFIX_BYTES,
            ManagedKind::LoginSession | ManagedKind::ShellSession => STATUS_BYTES,
        }
    }

    pub fn encoded_len(&self) -> usize {
        match &self.details {
            InspectionDetails::DetachedCommand { command, .. } => {
                COMMAND_INSPECTION_PREFIX_BYTES
                    + command
                        .as_ref()
                        .map_or(0, |command| command.as_bytes().len())
                    + EXECUTION_TIMEOUT_BYTES
            }
            InspectionDetails::LoginSession | InspectionDetails::ShellSession => STATUS_BYTES,
        }
    }

    pub fn encode_into(&self, output: &mut [u8]) -> Option<usize> {
        let encoded_length = self.encoded_len();
        let output = output.get_mut(..encoded_length)?;
        let (status, details) = output.split_at_mut(STATUS_BYTES);
        match (self.status.kind, &self.details) {
            (
                ManagedKind::DetachedCommand,
                InspectionDetails::DetachedCommand {
                    command,
                    execution_timeout,
                },
            ) => {
                let (command_bytes, timeout) =
                    details.split_at_mut(details.len() - EXECUTION_TIMEOUT_BYTES);
                if let Some(command) = command {
                    command.encode_into(command_bytes)?;
                } else {
                    command_bytes.fill(0);
                }
                timeout.copy_from_slice(&execution_timeout.encode());
            }
            (ManagedKind::LoginSession, InspectionDetails::LoginSession)
            | (ManagedKind::ShellSession, InspectionDetails::ShellSession) => {}
            _ => return None,
        }
        status.copy_from_slice(&self.status.encode());
        Some(encoded_length)
    }

    /// Determines the body size once `prefix_len` bytes have been received.
    pub fn encoded_len_from_prefix(prefix: &[u8]) -> Option<usize> {
        let status = Status::decode(prefix.get(..STATUS_BYTES)?.try_into().ok()?)?;
        Self::validate_length(status.kind, prefix)
    }

    fn validate_length(kind: ManagedKind, prefix: &[u8]) -> Option<usize> {
        let prefix_length = Self::prefix_len(kind);
        if prefix.len() != prefix_length {
            return None;
        }
        match kind {
            ManagedKind::DetachedCommand => {
                let (length, _) = CommandPreview::decode_header(&prefix[STATUS_BYTES..])?;
                Some(prefix_length + length + EXECUTION_TIMEOUT_BYTES)
            }
            ManagedKind::LoginSession | ManagedKind::ShellSession => Some(prefix_length),
        }
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let status = Status::decode(bytes.first_chunk().copied()?)?;
        let prefix = bytes.get(..Self::prefix_len(status.kind))?;
        let encoded_length = Self::validate_length(status.kind, prefix)?;
        if bytes.len() != encoded_length {
            return None;
        }
        let details = match status.kind {
            ManagedKind::DetachedCommand => {
                let command_end = encoded_length - EXECUTION_TIMEOUT_BYTES;
                let command = CommandPreview::decode(&bytes[STATUS_BYTES..command_end])?;
                let execution_timeout =
                    ExecutionTimeout::decode(bytes[command_end..].try_into().ok()?)?;
                InspectionDetails::DetachedCommand {
                    command: (!command.is_empty()).then_some(command),
                    execution_timeout,
                }
            }
            ManagedKind::LoginSession => InspectionDetails::LoginSession,
            ManagedKind::ShellSession => InspectionDetails::ShellSession,
        };
        Some(Self { status, details })
    }
}

impl Status {
    pub fn encode(self) -> [u8; STATUS_BYTES] {
        let mut bytes = [0; STATUS_BYTES];
        bytes[..16].copy_from_slice(self.preparation.as_bytes());
        bytes[16] = match self.launch {
            Launch::Preparing => 0,
            Launch::Starting => 1,
            Launch::Started => 2,
            Launch::Failed(errno) => {
                bytes[17..21].copy_from_slice(&errno.to_le_bytes());
                3
            }
            Launch::Unknown => 4,
        };
        (bytes[21], bytes[22]) = match self.primary {
            None => (0, 0),
            Some(crate::ExitStatus::Exited(code)) => (1, code),
            Some(crate::ExitStatus::Signaled(signal)) => (2, signal),
        };
        bytes[23] = match self.tree {
            Tree::Active => 0,
            Tree::Stopping => 1,
            Tree::Complete => 2,
            Tree::GuardianLost => 3,
        };
        // Keep wire reason codes stable across changes to the Rust enum layout.
        bytes[24] = match self.reason {
            None => 0,
            Some(ExitReason::PreparationExpired) => 1,
            Some(ExitReason::WorkerPreparationFailed) => 2,
            Some(ExitReason::WorkerObservationFailed) => 3,
            Some(ExitReason::ClockFailed) => 4,
            Some(ExitReason::ReadyDeliveryFailed) => 5,
            Some(ExitReason::Cancelled) => 6,
            Some(ExitReason::LeaseExpired) => 7,
            Some(ExitReason::ClientClosed) => 8,
            Some(ExitReason::BrokerExited) => 9,
            Some(ExitReason::WorkerExitedBeforeStart) => 10,
            Some(ExitReason::WorkerExited) => 11,
            Some(ExitReason::ExecFailed) => 12,
            Some(ExitReason::StartOutcomeUnknown) => 13,
            Some(ExitReason::SupervisorStopped) => 14,
            Some(ExitReason::ExecutionTimedOut) => 15,
            Some(ExitReason::LaunchFailed) => 16,
        };
        bytes[25] = self.kind as u8;
        bytes
    }

    pub fn decode(bytes: [u8; STATUS_BYTES]) -> Option<Self> {
        if bytes[26] != 0 || (bytes[16] != 3 && bytes[17..21] != [0; 4]) {
            return None;
        }
        Some(Self {
            preparation: PreparationId::new(bytes[..16].try_into().ok()?),
            kind: match bytes[25] {
                0 => ManagedKind::DetachedCommand,
                1 => ManagedKind::LoginSession,
                2 => ManagedKind::ShellSession,
                _ => return None,
            },
            launch: match bytes[16] {
                0 => Launch::Preparing,
                1 => Launch::Starting,
                2 => Launch::Started,
                3 => {
                    let errno = i32::from_le_bytes(bytes[17..21].try_into().ok()?);
                    if errno <= 0 {
                        return None;
                    }
                    Launch::Failed(errno)
                }
                4 => Launch::Unknown,
                _ => return None,
            },
            primary: match (bytes[21], bytes[22]) {
                (0, 0) => None,
                (1, code) => Some(crate::ExitStatus::Exited(code)),
                (2, signal @ 1..=64) => Some(crate::ExitStatus::Signaled(signal)),
                _ => return None,
            },
            tree: match bytes[23] {
                0 => Tree::Active,
                1 => Tree::Stopping,
                2 => Tree::Complete,
                3 => Tree::GuardianLost,
                _ => return None,
            },
            reason: match bytes[24] {
                0 => None,
                1 => Some(ExitReason::PreparationExpired),
                2 => Some(ExitReason::WorkerPreparationFailed),
                3 => Some(ExitReason::WorkerObservationFailed),
                4 => Some(ExitReason::ClockFailed),
                5 => Some(ExitReason::ReadyDeliveryFailed),
                6 => Some(ExitReason::Cancelled),
                7 => Some(ExitReason::LeaseExpired),
                8 => Some(ExitReason::ClientClosed),
                9 => Some(ExitReason::BrokerExited),
                10 => Some(ExitReason::WorkerExitedBeforeStart),
                11 => Some(ExitReason::WorkerExited),
                12 => Some(ExitReason::ExecFailed),
                13 => Some(ExitReason::StartOutcomeUnknown),
                14 => Some(ExitReason::SupervisorStopped),
                15 => Some(ExitReason::ExecutionTimedOut),
                16 => Some(ExitReason::LaunchFailed),
                _ => return None,
            },
        })
    }
}

pub fn response_header(broker: BrokerId, count: u32) -> [u8; RESPONSE_HEADER_BYTES] {
    let mut bytes = [0; RESPONSE_HEADER_BYTES];
    bytes[..4].copy_from_slice(&MAGIC);
    bytes[4..20].copy_from_slice(broker.as_bytes());
    bytes[20..24].copy_from_slice(&count.to_le_bytes());
    bytes
}

pub fn decode_response_header(bytes: [u8; RESPONSE_HEADER_BYTES]) -> Option<(BrokerId, usize)> {
    if bytes[..4] != MAGIC {
        return None;
    }
    Some((
        BrokerId::new(bytes[4..20].try_into().ok()?),
        u32::from_le_bytes(bytes[20..24].try_into().ok()?) as usize,
    ))
}
