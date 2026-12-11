//! Control-stream framing, Hello negotiation and established header checks.

mod bootstrap;
mod frame;
mod hello;
mod limits;
pub(crate) mod negotiation;
mod state;

pub use bootstrap::{
    BootstrapManifest, BootstrapMessageSchema, BootstrapSchemaId, BOOTSTRAP_MANIFEST,
};
pub use frame::{
    ControlFrame, ControlFrameError, ControlFrameHeader, ControlFrameHeaderError, MessageKind,
    CONTROL_FRAME_DESCRIPTOR_ANCHOR_BYTES, CONTROL_FRAME_HEADER_BYTES, MAX_CONTROL_DESCRIPTORS,
    MAX_CONTROL_PAYLOAD_BYTES,
};
pub use hello::{BrokerId, HelloRejected, HelloRequest, HelloResponse};
pub use limits::{
    ControlLimitError, ControlLimits, EnforcedControlLimits, HELLO_CONTROL_FRAME_BYTES,
    HELLO_CONTROL_LIMITS, HELLO_PAYLOAD_BUFFER_BYTES, MIN_NEGOTIATED_CONTROL_FRAME_BYTES,
};
pub use negotiation::{
    negotiate_hello, CompatibilityError, HelloOffer, HelloSelection, NegotiatedProtocol,
    ProtocolRange,
};
pub use state::{ControlConnectionState, ControlSessionError};
