#![no_std]
#![forbid(unsafe_code)]

//! Wire formats and validation shared by the host and guest.
//!
//! [`ControlFrame`] parses framing within this build's storage bounds.
//! [`ControlConnectionState`] checks Hello order and negotiated header constraints.
//! [`ProtocolProfile`] describes the registered schemas and capacities.
//! [`NegotiatedProtocol`] encodes and decodes session messages with the selected
//! schemas, connection limits and feature gates. [`WireSessionState`] checks
//! session message order.
//!
//! Transports own the descriptors and apply these checks before acting on a
//! message. Process supervision and cleanup belong to the guest guardian.

mod connection;
pub mod endpoint;
pub mod extension;
mod features;
mod identity;
mod json;
pub mod managed;
pub mod profile;
mod session;
mod version;

pub use connection::{
    negotiate_hello, BootstrapManifest, BootstrapMessageSchema, BootstrapSchemaId, BrokerId,
    CompatibilityError, ControlConnectionState, ControlFrame, ControlFrameError,
    ControlFrameHeader, ControlFrameHeaderError, ControlLimitError, ControlLimits,
    ControlSessionError, EnforcedControlLimits, HelloOffer, HelloRejected, HelloRequest,
    HelloResponse, HelloSelection, MessageKind, NegotiatedProtocol, ProtocolRange,
    BOOTSTRAP_MANIFEST, CONTROL_FRAME_DESCRIPTOR_ANCHOR_BYTES, CONTROL_FRAME_HEADER_BYTES,
    HELLO_CONTROL_FRAME_BYTES, HELLO_CONTROL_LIMITS, HELLO_PAYLOAD_BUFFER_BYTES,
    MAX_CONTROL_DESCRIPTORS, MAX_CONTROL_PAYLOAD_BYTES, MIN_NEGOTIATED_CONTROL_FRAME_BYTES,
};
pub use features::FeatureSet;
pub use identity::{
    Architecture, GuestIdentityReply, IdentityChallenge, IdentityChannelError, IdentityDecodeError,
    RuntimeIdentity, IDENTITY_CHALLENGE_BYTES, IDENTITY_FRAME_BYTES, MAX_IDENTITY_MESSAGE_BYTES,
};
pub use json::PayloadCodecError;
pub use profile::{
    protocol_profile, protocol_profiles, Direction, FeatureDefinition, FeatureField,
    IdentitySchemaId, MessageSchema, ProfileCapacities, ProtocolProfile, RequiredBehavior,
    SchemaId, BUILD_CAPACITIES, BUILD_MERGED_ENVIRONMENT_BYTES, FEATURE_MANIFEST, V1_0_CAPACITIES,
};
pub use session::{
    CleanupStatus, CommandArgv, ControlReplyFrame, ControlReplyStatus, EnvironmentEntry,
    ErrorFrame, ExecutionKind, ExecutionStatus, ExitFrame, ExitReason, ExitReport, ExitStatus,
    GuestErrorCode, GuestFailure, GuestFailureStage, GuestOperation, GuestProcess,
    PreparationControl, PreparationControlFrame, PreparationControlKind, PreparationId,
    PrepareDecodeStorage, PrepareFrameError, PrepareReady, PrepareReadyDescriptorRole,
    PrepareReadyFrame, PrepareRequest, PrepareRequestField, PrepareRequestFrame,
    ProcessEnvironment, SessionFrameError, SessionPayloadError, ShellCommand, StartAcceptedFrame,
    StartFrame, StartRequest, TerminalSize, WireReply, WireSessionError, WireSessionPhase,
    WireSessionState, MAX_COMMAND_ARGUMENTS, MAX_COMMAND_ARGUMENT_BYTES, MAX_COMMAND_TOTAL_BYTES,
    MAX_DEFAULT_PROCESS_ENVIRONMENT_BYTES, MAX_EXECUTION_TIMEOUT_MS, MAX_GUEST_USER_NAME_BYTES,
    MAX_PREPARED_LEASE_MS, MAX_PREPARE_UNESCAPE_BYTES, MAX_PROCESS_ENVIRONMENT_BYTES,
    MAX_PROCESS_ENVIRONMENT_ENTRIES,
};
pub use version::{ProtocolVersion, ProtocolVersionMismatch};

pub const MAX_CONTROL_FRAME_BYTES: u32 = BUILD_CAPACITIES.max_control_frame_bytes;
