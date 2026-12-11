//! Identity records for the runtime binary and the worker verification channel.

mod artifact;
mod channel;
mod codec;

pub use artifact::{Architecture, IdentityDecodeError, RuntimeIdentity, IDENTITY_FRAME_BYTES};
pub use channel::{
    GuestIdentityReply, IdentityChallenge, IdentityChannelError, IDENTITY_CHALLENGE_BYTES,
    MAX_IDENTITY_MESSAGE_BYTES,
};
