//! Messages and ordering for the lifetime of a preparation on one connection.

mod codec;
mod control;
mod error;
mod exit;
mod failure;
mod frame;
pub(crate) mod prepare;
mod start;
mod state;

pub use control::{
    ControlReplyFrame, ControlReplyStatus, PreparationControl, PreparationControlFrame,
    PreparationControlKind,
};
pub use error::{ErrorFrame, GuestErrorCode, GuestOperation};
pub use exit::{CleanupStatus, ExecutionStatus, ExitFrame, ExitReason, ExitReport, ExitStatus};
pub use failure::{GuestFailure, GuestFailureStage};
pub use frame::{SessionFrameError, SessionPayloadError};
pub use prepare::{
    CommandArgv, EnvironmentEntry, ExecutionKind, GuestProcess, PreparationId,
    PrepareDecodeStorage, PrepareFrameError, PrepareReady, PrepareReadyDescriptorRole,
    PrepareReadyFrame, PrepareRequest, PrepareRequestField, PrepareRequestFrame,
    ProcessEnvironment, ShellCommand, TerminalSize, MAX_COMMAND_ARGUMENTS,
    MAX_COMMAND_ARGUMENT_BYTES, MAX_COMMAND_TOTAL_BYTES, MAX_DEFAULT_PROCESS_ENVIRONMENT_BYTES,
    MAX_GUEST_USER_NAME_BYTES, MAX_PREPARED_LEASE_MS, MAX_PREPARE_UNESCAPE_BYTES,
    MAX_PROCESS_ENVIRONMENT_BYTES, MAX_PROCESS_ENVIRONMENT_ENTRIES,
};
pub use start::{StartAcceptedFrame, StartFrame, StartRequest, MAX_EXECUTION_TIMEOUT_MS};
pub use state::{WireReply, WireSessionError, WireSessionPhase, WireSessionState};
