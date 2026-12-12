//! Challenge and identity metadata exchanged with a prepared worker over its
//! dedicated socket. Payload correlation does not replace the host's kernel
//! credential and machine-membership checks.

use heapless::String;
use serde::{Deserialize, Serialize};

use crate::json::{decode_bounded_json, encode_bounded_json};
use crate::{
    GuestProcess, PayloadCodecError, PreparationId, PrepareRequest, MAX_GUEST_USER_NAME_BYTES,
};

pub const IDENTITY_CHALLENGE_BYTES: usize = 32;
pub const MAX_IDENTITY_MESSAGE_BYTES: usize = 64 * 1024;

/// The worker echoes both fields so the host can associate its reply with
/// the current preparation and challenge.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct IdentityChallenge {
    preparation_id: PreparationId,
    nonce: [u8; IDENTITY_CHALLENGE_BYTES],
}

impl IdentityChallenge {
    pub(crate) const fn new(
        preparation_id: PreparationId,
        nonce: [u8; IDENTITY_CHALLENGE_BYTES],
    ) -> Self {
        Self {
            preparation_id,
            nonce,
        }
    }

    pub const fn preparation_id(self) -> PreparationId {
        self.preparation_id
    }

    pub const fn nonce(&self) -> &[u8; IDENTITY_CHALLENGE_BYTES] {
        &self.nonce
    }

    pub(super) fn encode_packet(self, output: &mut [u8]) -> Result<usize, IdentityChannelError> {
        encode_packet(&self, output)
    }

    pub(super) fn decode_packet(bytes: &[u8]) -> Result<Self, IdentityChannelError> {
        let wire: WireIdentityChallenge = decode_packet(bytes)?;
        Ok(Self::new(wire.preparation_id, wire.nonce))
    }
}

/// UID and GID here are guest-reported values. The kernel supplies sender
/// credentials separately through SCM_CREDENTIALS.
///
/// Decoding checks the pending request and challenge. The guest helper remains
/// responsible for resolving the requested account to UID and GID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestIdentityReply {
    preparation_id: PreparationId,
    challenge: [u8; IDENTITY_CHALLENGE_BYTES],
    identity: WorkerIdentity,
    guest_uid: u32,
    guest_gid: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum WorkerIdentity {
    GuestUser(String<MAX_GUEST_USER_NAME_BYTES>),
    LoginLauncher,
    ShellLauncher,
}

impl GuestIdentityReply {
    pub fn new(
        challenge: IdentityChallenge,
        request: &PrepareRequest<'_>,
        guest_user: &str,
        guest_uid: u32,
        guest_gid: u32,
    ) -> Result<Self, IdentityChannelError> {
        if request.has_managed_terminal() || request.user() != Some(guest_user) {
            return Err(IdentityChannelError::UserMismatch);
        }
        Ok(Self::with_identity(
            challenge,
            WorkerIdentity::GuestUser(bounded_name(guest_user)?),
            guest_uid,
            guest_gid,
        ))
    }

    /// Reports the root worker before login asks for an account.
    pub fn login_launcher(
        challenge: IdentityChallenge,
        request: &PrepareRequest<'_>,
        guest_gid: u32,
    ) -> Result<Self, IdentityChannelError> {
        if !matches!(request.process(), GuestProcess::ManagedLogin) {
            return Err(IdentityChannelError::UserMismatch);
        }
        Ok(Self::with_identity(
            challenge,
            WorkerIdentity::LoginLauncher,
            0,
            guest_gid,
        ))
    }

    /// Reports the root worker that will open PAM and start the selected account.
    pub fn shell_launcher(
        challenge: IdentityChallenge,
        request: &PrepareRequest<'_>,
        guest_gid: u32,
    ) -> Result<Self, IdentityChannelError> {
        if !request.is_managed_shell() {
            return Err(IdentityChannelError::UserMismatch);
        }
        Ok(Self::with_identity(
            challenge,
            WorkerIdentity::ShellLauncher,
            0,
            guest_gid,
        ))
    }

    fn with_identity(
        challenge: IdentityChallenge,
        identity: WorkerIdentity,
        guest_uid: u32,
        guest_gid: u32,
    ) -> Self {
        Self {
            preparation_id: challenge.preparation_id(),
            challenge: *challenge.nonce(),
            identity,
            guest_uid,
            guest_gid,
        }
    }

    pub const fn preparation_id(&self) -> PreparationId {
        self.preparation_id
    }

    pub const fn challenge(&self) -> &[u8; IDENTITY_CHALLENGE_BYTES] {
        &self.challenge
    }

    pub fn guest_user(&self) -> Option<&str> {
        match &self.identity {
            WorkerIdentity::GuestUser(user) => Some(user.as_str()),
            WorkerIdentity::LoginLauncher | WorkerIdentity::ShellLauncher => None,
        }
    }

    pub const fn is_login_launcher(&self) -> bool {
        matches!(self.identity, WorkerIdentity::LoginLauncher)
    }

    pub const fn is_shell_launcher(&self) -> bool {
        matches!(self.identity, WorkerIdentity::ShellLauncher)
    }

    pub const fn guest_uid(&self) -> u32 {
        self.guest_uid
    }

    pub const fn guest_gid(&self) -> u32 {
        self.guest_gid
    }

    pub(super) fn encode_packet(&self, output: &mut [u8]) -> Result<usize, IdentityChannelError> {
        #[derive(Serialize)]
        struct Reply<'a> {
            preparation_id: PreparationId,
            challenge: &'a [u8; IDENTITY_CHALLENGE_BYTES],
            #[serde(skip_serializing_if = "Option::is_none")]
            guest_user: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            login_launcher: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            shell_launcher: Option<bool>,
            guest_uid: u32,
            guest_gid: u32,
        }
        encode_packet(
            &Reply {
                preparation_id: self.preparation_id,
                challenge: &self.challenge,
                guest_user: self.guest_user(),
                login_launcher: self.is_login_launcher().then_some(true),
                shell_launcher: self.is_shell_launcher().then_some(true),
                guest_uid: self.guest_uid,
                guest_gid: self.guest_gid,
            },
            output,
        )
    }

    pub(super) fn decode_for(
        bytes: &[u8],
        challenge: IdentityChallenge,
        request: &PrepareRequest<'_>,
    ) -> Result<Self, IdentityChannelError> {
        let wire: WireGuestIdentityReply = decode_packet(bytes)?;
        wire.into_reply(challenge, request)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireIdentityChallenge {
    preparation_id: PreparationId,
    nonce: [u8; IDENTITY_CHALLENGE_BYTES],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireGuestIdentityReply {
    preparation_id: PreparationId,
    challenge: [u8; IDENTITY_CHALLENGE_BYTES],
    guest_user: Option<String<MAX_GUEST_USER_NAME_BYTES>>,
    login_launcher: Option<bool>,
    shell_launcher: Option<bool>,
    guest_uid: u32,
    guest_gid: u32,
}

impl WireGuestIdentityReply {
    fn into_reply(
        self,
        challenge: IdentityChallenge,
        request: &PrepareRequest<'_>,
    ) -> Result<GuestIdentityReply, IdentityChannelError> {
        if self.preparation_id != challenge.preparation_id() || self.challenge != *challenge.nonce()
        {
            return Err(IdentityChannelError::ChallengeMismatch);
        }
        match (self.guest_user, self.login_launcher, self.shell_launcher) {
            (Some(user), None, None) => GuestIdentityReply::new(
                challenge,
                request,
                user.as_str(),
                self.guest_uid,
                self.guest_gid,
            ),
            (None, Some(true), None) if self.guest_uid == 0 => {
                GuestIdentityReply::login_launcher(challenge, request, self.guest_gid)
            }
            (None, None, Some(true)) if self.guest_uid == 0 => {
                GuestIdentityReply::shell_launcher(challenge, request, self.guest_gid)
            }
            _ => Err(IdentityChannelError::UserMismatch),
        }
    }
}

fn bounded_name(name: &str) -> Result<String<MAX_GUEST_USER_NAME_BYTES>, IdentityChannelError> {
    String::try_from(name)
        .map_err(|_| IdentityChannelError::Payload(PayloadCodecError::InvalidRequest))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentityChannelError {
    Payload(PayloadCodecError),
    ChallengeMismatch,
    UserMismatch,
}

fn encode_packet<T: Serialize + ?Sized>(
    value: &T,
    output: &mut [u8],
) -> Result<usize, IdentityChannelError> {
    encode_bounded_json(value, output, MAX_IDENTITY_MESSAGE_BYTES)
        .map_err(IdentityChannelError::Payload)
}

fn decode_packet<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, IdentityChannelError> {
    decode_bounded_json(bytes, MAX_IDENTITY_MESSAGE_BYTES).map_err(IdentityChannelError::Payload)
}

#[cfg(test)]
#[path = "../../tests/identity/channel.rs"]
mod tests;
