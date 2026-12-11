//! Profile bounds and correlation checks for session frames.

use serde::Serialize;

use crate::json::encode_json_payload;
use crate::{
    BrokerId, ControlFrameError, ControlFrameHeader, ControlFrameHeaderError, MessageKind,
    PayloadCodecError, PreparationId, ProtocolProfile,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPayloadError {
    Payload(PayloadCodecError),
    BrokerMismatch,
    PreparationMismatch,
    FeatureNotNegotiated,
    InvalidTerminalSize,
    InvalidExecutionTimeout,
    InvalidResponse,
}

/// A malformed or mismatched frame, distinct from a valid guest rejection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionFrameError {
    Frame(ControlFrameError),
    Header(ControlFrameHeaderError),
    ProtocolVersion(crate::ProtocolVersionMismatch),
    Limit(crate::ControlLimitError),
    Payload(SessionPayloadError),
    UnexpectedMessageKind { actual: MessageKind },
    MismatchedRequestId { expected: u64, actual: u64 },
    UnexpectedDescriptors { declared: u16, received: usize },
}

impl ProtocolProfile {
    pub(crate) fn validate_session_header(
        &self,
        header: ControlFrameHeader,
    ) -> Result<(), SessionFrameError> {
        header
            .validate_version(self.version())
            .map_err(SessionFrameError::ProtocolVersion)?;
        self.capacities()
            .control_limits()
            .validate_header(header)
            .map_err(SessionFrameError::Limit)
    }
}

pub(super) fn validate_session_frame(
    expected_request_id: u64,
    header: ControlFrameHeader,
    payload: &[u8],
    received_descriptors: usize,
) -> Result<(), SessionFrameError> {
    if header.request_id() != expected_request_id {
        return Err(SessionFrameError::MismatchedRequestId {
            expected: expected_request_id,
            actual: header.request_id(),
        });
    }
    if received_descriptors != 0 || header.descriptor_count() != 0 {
        return Err(SessionFrameError::UnexpectedDescriptors {
            declared: header.descriptor_count(),
            received: received_descriptors,
        });
    }
    header
        .validate_shape(payload.len(), received_descriptors)
        .map_err(SessionFrameError::Frame)
}

pub(super) fn validate_token(
    expected_broker_id: BrokerId,
    expected_preparation_id: PreparationId,
    broker_id: BrokerId,
    preparation_id: PreparationId,
) -> Result<(), SessionPayloadError> {
    if broker_id != expected_broker_id {
        return Err(SessionPayloadError::BrokerMismatch);
    }
    if preparation_id != expected_preparation_id {
        return Err(SessionPayloadError::PreparationMismatch);
    }
    Ok(())
}

pub(super) fn check_reply(
    request_id: u64,
    kind: MessageKind,
    header: ControlFrameHeader,
    payload: &[u8],
    received_descriptors: usize,
) -> Result<(), SessionFrameError> {
    validate_session_frame(request_id, header, payload, received_descriptors)?;
    if header.kind() != kind {
        return Err(SessionFrameError::UnexpectedMessageKind {
            actual: header.kind(),
        });
    }
    Ok(())
}

pub(super) fn encode_frame(
    version: crate::ProtocolVersion,
    kind: MessageKind,
    request_id: u64,
    value: &impl Serialize,
    payload: &mut [u8],
) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
    let length = encode_json_payload(value, payload).map_err(codec_error)?;
    let header = ControlFrameHeader::new_with_version(version, kind, request_id, length as u32, 0)
        .map_err(SessionFrameError::Header)?;
    Ok((header, length))
}

pub(super) fn codec_error(error: crate::PayloadCodecError) -> SessionFrameError {
    SessionFrameError::Payload(SessionPayloadError::Payload(error))
}
