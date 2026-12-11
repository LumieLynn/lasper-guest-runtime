use serde::{Deserialize, Serialize};

use super::codec::{invalid_schema, unexpected_schema, FieldPresence};
use super::frame::{
    check_reply, codec_error, encode_frame, validate_session_frame, validate_token,
    SessionFrameError, SessionPayloadError,
};
use crate::json::decode_json_payload;
use crate::{
    BrokerId, ControlFrameHeader, Direction, MessageKind, NegotiatedProtocol, PreparationId,
    PrepareRequestFrame, SchemaId, MAX_PREPARED_LEASE_MS,
};

/// Binds commands after Ready to one broker instance and one preparation
/// on this connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct PreparationControl {
    broker_id: BrokerId,
    preparation_id: PreparationId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePreparationControl {
    broker_id: BrokerId,
    preparation_id: PreparationId,
}

impl PreparationControl {
    pub const fn new(broker_id: BrokerId, preparation_id: PreparationId) -> Self {
        Self {
            broker_id,
            preparation_id,
        }
    }

    pub const fn broker_id(self) -> BrokerId {
        self.broker_id
    }

    pub const fn preparation_id(self) -> PreparationId {
        self.preparation_id
    }

    /// Decodes a control payload only when it belongs to the prepared request
    /// on this connection.
    pub(crate) fn decode_for(
        request: &PrepareRequestFrame<'_>,
        preparation_id: PreparationId,
        bytes: &[u8],
    ) -> Result<Self, SessionPayloadError> {
        let wire: WirePreparationControl =
            decode_json_payload(bytes).map_err(SessionPayloadError::Payload)?;
        validate_token(
            request.broker_id(),
            preparation_id,
            wire.broker_id,
            wire.preparation_id,
        )?;
        Ok(Self::new(wire.broker_id, wire.preparation_id))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreparationControlKind {
    KeepPrepared,
    Recheck,
    Cancel,
    Close,
}

impl PreparationControlKind {
    pub(crate) const fn message_kind(self) -> MessageKind {
        match self {
            Self::KeepPrepared => MessageKind::KeepPrepared,
            Self::Recheck => MessageKind::Recheck,
            Self::Cancel => MessageKind::Cancel,
            Self::Close => MessageKind::Close,
        }
    }

    fn from_message_kind(kind: MessageKind) -> Option<Self> {
        match kind {
            MessageKind::KeepPrepared => Some(Self::KeepPrepared),
            MessageKind::Recheck => Some(Self::Recheck),
            MessageKind::Cancel => Some(Self::Cancel),
            MessageKind::Close => Some(Self::Close),
            _ => None,
        }
    }
}

/// A control operation bound to one prepared worker on this connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreparationControlFrame {
    request_id: u64,
    kind: PreparationControlKind,
    control: PreparationControl,
}

impl PreparationControlFrame {
    pub const fn new(
        request_id: u64,
        kind: PreparationControlKind,
        control: PreparationControl,
    ) -> Self {
        Self {
            request_id,
            kind,
            control,
        }
    }

    pub const fn request_id(&self) -> u64 {
        self.request_id
    }

    pub const fn kind(&self) -> PreparationControlKind {
        self.kind
    }

    pub const fn control(&self) -> PreparationControl {
        self.control
    }

    fn encode_parts_with_version(
        &self,
        version: crate::ProtocolVersion,
        payload: &mut [u8],
    ) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
        encode_frame(
            version,
            self.kind.message_kind(),
            self.request_id,
            &self.control,
            payload,
        )
    }

    /// Decodes a command against the Prepare that owns this control
    /// connection, including its correlation ID and descriptor-free contract.
    fn decode_for(
        expected_request_id: u64,
        request: &PrepareRequestFrame<'_>,
        preparation_id: PreparationId,
        header: ControlFrameHeader,
        payload: &[u8],
        received_descriptors: usize,
    ) -> Result<Self, SessionFrameError> {
        validate_session_frame(expected_request_id, header, payload, received_descriptors)?;
        let kind = PreparationControlKind::from_message_kind(header.kind()).ok_or(
            SessionFrameError::UnexpectedMessageKind {
                actual: header.kind(),
            },
        )?;
        let control = PreparationControl::decode_for(request, preparation_id, payload)
            .map_err(SessionFrameError::Payload)?;
        Ok(Self::new(header.request_id(), kind, control))
    }
}

/// KeepPrepared and Recheck return the remaining lease. Cancel and Close only
/// acknowledge the cleanup request; completion is reported in Exit.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlReplyStatus {
    Prepared { remaining_lease_ms: u32 },
    CleanupRequested,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlReplyFrame {
    command: PreparationControlFrame,
    status: ControlReplyStatus,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WireControlReply {
    broker_id: BrokerId,
    preparation_id: PreparationId,
    status: ControlReplyStatus,
}

impl ControlReplyFrame {
    pub fn new(
        command: PreparationControlFrame,
        status: ControlReplyStatus,
    ) -> Result<Self, SessionPayloadError> {
        match (command.kind(), status) {
            (
                PreparationControlKind::KeepPrepared | PreparationControlKind::Recheck,
                ControlReplyStatus::Prepared {
                    remaining_lease_ms: 1..=MAX_PREPARED_LEASE_MS,
                },
            ) => {}
            (
                PreparationControlKind::Cancel | PreparationControlKind::Close,
                ControlReplyStatus::CleanupRequested,
            ) => {}
            _ => return Err(SessionPayloadError::InvalidResponse),
        }
        Ok(Self { command, status })
    }

    pub const fn command(&self) -> PreparationControlFrame {
        self.command
    }
    pub const fn status(&self) -> ControlReplyStatus {
        self.status
    }

    fn encode_parts_with_version(
        &self,
        version: crate::ProtocolVersion,
        payload: &mut [u8],
    ) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
        let token = self.command.control();
        encode_frame(
            version,
            self.command.kind().message_kind(),
            self.command.request_id(),
            &WireControlReply {
                broker_id: token.broker_id(),
                preparation_id: token.preparation_id(),
                status: self.status,
            },
            payload,
        )
    }

    fn decode_for(
        command: &PreparationControlFrame,
        header: ControlFrameHeader,
        payload: &[u8],
        received_descriptors: usize,
    ) -> Result<Self, SessionFrameError> {
        check_reply(
            command.request_id(),
            command.kind().message_kind(),
            header,
            payload,
            received_descriptors,
        )?;
        let wire: WireControlReply = decode_json_payload(payload).map_err(codec_error)?;
        if wire.status == ControlReplyStatus::CleanupRequested {
            crate::json::require_top_level_strings(payload, &["status"]).map_err(codec_error)?;
        }
        let expected = command.control();
        validate_token(
            expected.broker_id(),
            expected.preparation_id(),
            wire.broker_id,
            wire.preparation_id,
        )
        .map_err(SessionFrameError::Payload)?;
        Self::new(*command, wire.status).map_err(SessionFrameError::Payload)
    }
}

impl FieldPresence for PreparationControlFrame {
    fn field_present(&self, path: &str) -> Option<bool> {
        match path {
            "broker_id" | "preparation_id" => Some(true),
            _ => None,
        }
    }
}

impl FieldPresence for ControlReplyFrame {
    fn field_present(&self, path: &str) -> Option<bool> {
        match path {
            "status" => Some(true),
            _ => self.command.field_present(path),
        }
    }
}

impl NegotiatedProtocol {
    pub fn encode_control_request(
        &self,
        frame: &PreparationControlFrame,
        payload: &mut [u8],
    ) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
        self.encode_session(
            frame.kind().message_kind(),
            Direction::HostToGuest,
            frame,
            |schema| match schema {
                SchemaId::ControlRequestV1 => {
                    frame.encode_parts_with_version(self.profile().version(), payload)
                }
                _ => Err(invalid_schema()),
            },
        )
    }

    pub fn decode_control_request(
        &self,
        request_id: u64,
        request: &PrepareRequestFrame<'_>,
        preparation: PreparationId,
        header: ControlFrameHeader,
        payload: &[u8],
        descriptors: usize,
    ) -> Result<PreparationControlFrame, SessionFrameError> {
        self.decode_session(header, Direction::HostToGuest, |schema| match schema {
            SchemaId::ControlRequestV1 => PreparationControlFrame::decode_for(
                request_id,
                request,
                preparation,
                header,
                payload,
                descriptors,
            ),
            _ => Err(unexpected_schema(header.kind())),
        })
    }

    pub fn encode_control_reply(
        &self,
        frame: &ControlReplyFrame,
        payload: &mut [u8],
    ) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
        self.encode_session(
            frame.command().kind().message_kind(),
            Direction::GuestToHost,
            frame,
            |schema| match schema {
                SchemaId::ControlReplyV1 => {
                    self.validate_reply_lease(frame)?;
                    frame.encode_parts_with_version(self.profile().version(), payload)
                }
                _ => Err(invalid_schema()),
            },
        )
    }

    pub fn decode_control_reply(
        &self,
        command: &PreparationControlFrame,
        header: ControlFrameHeader,
        payload: &[u8],
        descriptors: usize,
    ) -> Result<ControlReplyFrame, SessionFrameError> {
        self.decode_session(header, Direction::GuestToHost, |schema| match schema {
            SchemaId::ControlReplyV1 => {
                let frame = ControlReplyFrame::decode_for(command, header, payload, descriptors)?;
                self.validate_reply_lease(&frame)?;
                Ok(frame)
            }
            _ => Err(unexpected_schema(header.kind())),
        })
    }

    fn validate_reply_lease(&self, frame: &ControlReplyFrame) -> Result<(), SessionFrameError> {
        if let ControlReplyStatus::Prepared { remaining_lease_ms } = frame.status() {
            if remaining_lease_ms == 0
                || remaining_lease_ms > self.profile().capacities().max_prepared_lease_ms
            {
                return Err(SessionFrameError::Payload(
                    SessionPayloadError::InvalidResponse,
                ));
            }
        }
        Ok(())
    }
}
