use lasper_guest_protocol::extension::{
    login, ExtensionId, ExtensionRequest, Selection, REQUEST_BYTES,
};
use lasper_guest_protocol::{ControlFrameHeader, WireSessionState};

use super::prepare::drive;
use crate::linux::uapi::poll::{POLLIN, POLLOUT};
use crate::session::{GuardianContext, GuardianError};
use crate::transport::FrameReceiver;

const LOGIN_FEATURES: login::FeatureSet =
    login::FeatureSet::MANAGED_LIFETIME.union(login::FeatureSet::TERMINAL_ENVIRONMENT);

#[cfg(feature = "pam-shell")]
const SHELL_FEATURES: lasper_guest_protocol::extension::shell::FeatureSet = {
    use lasper_guest_protocol::extension::shell::FeatureSet;
    FeatureSet::MANAGED_LIFETIME
        .union(FeatureSet::COMMAND)
        .union(FeatureSet::ENVIRONMENT)
};

pub(super) fn exchange(
    context: &GuardianContext,
    wire: &mut WireSessionState,
    reader: FrameReceiver<'_>,
    header: ControlFrameHeader,
    deadline: u64,
) -> Result<(), GuardianError> {
    if header.descriptor_count() != 0 || header.payload_bytes() != REQUEST_BYTES as u32 {
        return Err(GuardianError::InvalidStatus);
    }
    let mut reader = reader
        .into_payload([0u8; REQUEST_BYTES])
        .map_err(GuardianError::Control)?;
    drive(
        context,
        deadline,
        GuardianError::PrepareExpired,
        POLLIN,
        || reader.advance(),
    )?;
    let frame = reader.finish().map_err(GuardianError::Control)?;
    let protocol = context.negotiated_protocol();
    let request =
        ExtensionRequest::decode(protocol, header, frame.payload(), wire.last_request_id())
            .map_err(|_| GuardianError::InvalidStatus)?;
    let offered = match request.id() {
        ExtensionId::LOGIN_SESSION if context.booted() => Some(LOGIN_FEATURES.capabilities()),
        #[cfg(feature = "pam-shell")]
        ExtensionId::SHELL_SESSION if context.booted() && super::super::shell::available() => {
            Some(SHELL_FEATURES.capabilities())
        }
        _ => None,
    };
    let (selection, header, payload) = request
        .encode_selection(protocol, offered)
        .map_err(|_| GuardianError::ReplyEncoding)?;
    let mut writer = context
        .connection()
        .begin_send(header, &payload, &[])
        .map_err(GuardianError::Control)?;
    drive(
        context,
        deadline,
        GuardianError::PrepareExpired,
        POLLOUT,
        || writer.advance(),
    )?;
    if let Selection::Selected(extension) = selection {
        wire.select_extension(request.request_id(), extension)
            .map_err(|_| GuardianError::InvalidStatus)?;
    }
    Ok(())
}
