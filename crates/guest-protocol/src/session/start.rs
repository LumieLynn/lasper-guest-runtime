use serde::{Deserialize, Serialize};

use super::codec::{invalid_schema, unexpected_schema, FieldPresence};
use super::control::PreparationControl;
use super::frame::{
    check_reply, codec_error, encode_frame, validate_token, SessionFrameError, SessionPayloadError,
};
use crate::json::{decode_json_payload, encode_json_payload};
use crate::{
    BrokerId, ControlFrameHeader, Direction, FeatureSet, MessageKind, MessageSchema,
    NegotiatedProtocol, PayloadCodecError, PreparationId, PrepareRequestFrame, ProtocolProfile,
    SchemaId, TerminalSize,
};

/// Build ceiling for explicit execution budgets. The selected profile supplies
/// the connection's timeout limit, which may be lower.
pub const MAX_EXECUTION_TIMEOUT_MS: u64 = crate::BUILD_CAPACITIES.max_execution_timeout_ms;

/// Final terminal dimensions and the execution budget for one prepared worker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StartRequest {
    broker_id: BrokerId,
    preparation_id: PreparationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_size: Option<TerminalSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireStartRequest {
    broker_id: BrokerId,
    preparation_id: PreparationId,
    #[serde(default, deserialize_with = "present")]
    terminal_size: Option<TerminalSize>,
    #[serde(default, deserialize_with = "present")]
    execution_timeout_ms: Option<u64>,
}

// Missing fields use None; a present field must contain a value, never null.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl StartRequest {
    pub fn new(
        request: &PrepareRequestFrame<'_>,
        preparation_id: PreparationId,
        terminal_size: Option<TerminalSize>,
        execution_timeout_ms: Option<u64>,
    ) -> Result<Self, SessionPayloadError> {
        let start = Self {
            broker_id: request.broker_id(),
            preparation_id,
            terminal_size,
            execution_timeout_ms,
        };
        start.validate_for(request)?;
        Ok(start)
    }

    pub const fn broker_id(&self) -> BrokerId {
        self.broker_id
    }

    pub const fn preparation_id(&self) -> PreparationId {
        self.preparation_id
    }

    pub const fn terminal_size(&self) -> Option<TerminalSize> {
        self.terminal_size
    }

    /// Milliseconds from acceptance of Start, measured by the guest's monotonic
    /// clock. `None` leaves execution unlimited. A supplied budget requires the
    /// negotiated timeout feature and must fit the selected profile's limit.
    pub const fn execution_timeout_ms(&self) -> Option<u64> {
        self.execution_timeout_ms
    }

    /// Checks an explicit timeout against the build ceiling before a session
    /// exists. A negotiated profile may impose a lower limit.
    pub fn validate_execution_timeout_ms(timeout: u64) -> Result<(), SessionPayloadError> {
        validate_timeout(timeout, MAX_EXECUTION_TIMEOUT_MS)
    }

    /// Checks whether Start can set terminal dimensions for this execution kind.
    pub fn validate_terminal_size(
        execution: crate::ExecutionKind,
        size: Option<TerminalSize>,
    ) -> Result<(), SessionPayloadError> {
        match (execution, size) {
            (crate::ExecutionKind::Terminal, _)
            | (crate::ExecutionKind::Piped | crate::ExecutionKind::Detached, None) => Ok(()),
            _ => Err(SessionPayloadError::InvalidTerminalSize),
        }
    }

    /// Decodes a Start and checks its token and I/O options against the Prepare
    /// request that created the worker.
    fn decode_for(
        request: &PrepareRequestFrame<'_>,
        preparation_id: PreparationId,
        bytes: &[u8],
    ) -> Result<Self, SessionPayloadError> {
        let wire: WireStartRequest =
            decode_json_payload(bytes).map_err(SessionPayloadError::Payload)?;
        validate_token(
            request.broker_id(),
            preparation_id,
            wire.broker_id,
            wire.preparation_id,
        )?;
        let start = Self {
            broker_id: wire.broker_id,
            preparation_id: wire.preparation_id,
            terminal_size: wire.terminal_size,
            execution_timeout_ms: wire.execution_timeout_ms,
        };
        start.validate_for(request)?;
        Ok(start)
    }

    fn validate_for(&self, request: &PrepareRequestFrame<'_>) -> Result<(), SessionPayloadError> {
        self.validate_timeout_within(MAX_EXECUTION_TIMEOUT_MS)?;
        Self::validate_terminal_size(request.request().execution(), self.terminal_size)
    }

    fn validate_timeout_within(&self, maximum: u64) -> Result<(), SessionPayloadError> {
        match self.execution_timeout_ms {
            Some(timeout) => validate_timeout(timeout, maximum),
            None => Ok(()),
        }
    }
}

/// Correlates a Start request with its connection-local request ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartFrame {
    request_id: u64,
    request: StartRequest,
}

impl StartFrame {
    pub const fn new(request_id: u64, request: StartRequest) -> Self {
        Self {
            request_id,
            request,
        }
    }

    pub const fn request_id(&self) -> u64 {
        self.request_id
    }

    pub const fn request(&self) -> &StartRequest {
        &self.request
    }

    pub fn into_request(self) -> StartRequest {
        self.request
    }
}

/// Acknowledges the guardian's acceptance of Start. The exec result is reported
/// in Exit; this acknowledgement does not confirm that the program is running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StartAcceptedFrame {
    request_id: u64,
    control: PreparationControl,
}

impl StartAcceptedFrame {
    pub const fn new(request_id: u64, control: PreparationControl) -> Self {
        Self {
            request_id,
            control,
        }
    }

    pub const fn request_id(&self) -> u64 {
        self.request_id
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
            MessageKind::Start,
            self.request_id,
            &self.control,
            payload,
        )
    }

    fn decode_for(
        expected_request_id: u64,
        request: &PrepareRequestFrame<'_>,
        preparation_id: PreparationId,
        header: ControlFrameHeader,
        payload: &[u8],
        received_descriptors: usize,
    ) -> Result<Self, SessionFrameError> {
        check_reply(
            expected_request_id,
            MessageKind::Start,
            header,
            payload,
            received_descriptors,
        )?;
        let control = PreparationControl::decode_for(request, preparation_id, payload)
            .map_err(SessionFrameError::Payload)?;
        Ok(Self::new(header.request_id(), control))
    }
}

impl FieldPresence for StartRequest {
    fn field_present(&self, path: &str) -> Option<bool> {
        match path {
            "broker_id" | "preparation_id" => Some(true),
            "terminal_size" => Some(self.terminal_size.is_some()),
            "execution_timeout_ms" => Some(self.execution_timeout_ms.is_some()),
            _ => None,
        }
    }
}

impl FieldPresence for StartAcceptedFrame {
    fn field_present(&self, path: &str) -> Option<bool> {
        match path {
            "broker_id" | "preparation_id" => Some(true),
            _ => None,
        }
    }
}

impl NegotiatedProtocol {
    pub fn validate_start(&self, start: &StartRequest) -> Result<(), SessionPayloadError> {
        let schema = self
            .profile()
            .start_schema()
            .ok_or(SessionPayloadError::InvalidResponse)?;
        self.validate_start_fields(schema, start)
    }

    fn validate_start_fields(
        &self,
        schema: &MessageSchema,
        start: &StartRequest,
    ) -> Result<(), SessionPayloadError> {
        self.validate_schema_fields(schema, start)?;
        start.validate_timeout_within(self.profile().capacities().max_execution_timeout_ms)
    }

    pub fn encode_start_payload(
        &self,
        start: &StartRequest,
        output: &mut [u8],
    ) -> Result<usize, PayloadCodecError> {
        let schema = self
            .start_schema_for(start)
            .map_err(|_| PayloadCodecError::InvalidRequest)?;
        let length = schema.encode(start, output)?;
        self.validate_payload_size(length)?;
        Ok(length)
    }

    pub fn decode_start(
        &self,
        request: &PrepareRequestFrame<'_>,
        preparation: PreparationId,
        payload: &[u8],
    ) -> Result<StartRequest, SessionPayloadError> {
        self.validate_payload_size(payload.len())
            .map_err(SessionPayloadError::Payload)?;
        let schema = self
            .profile()
            .start_schema()
            .ok_or(SessionPayloadError::InvalidResponse)?;
        let codec =
            StartSchema::from_id(schema.codec).ok_or(SessionPayloadError::InvalidResponse)?;
        self.decode_start_request(schema, codec, request, preparation, payload)
    }

    pub fn encode_start_frame(
        &self,
        frame: &StartFrame,
        output: &mut [u8],
    ) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
        let schema = self
            .start_schema_for(frame.request())
            .map_err(SessionFrameError::Payload)?;
        let length = schema
            .encode(frame.request(), output)
            .map_err(codec_error)?;
        let header = ControlFrameHeader::new_with_version(
            self.profile().version(),
            MessageKind::Start,
            frame.request_id(),
            length as u32,
            0,
        )
        .map_err(SessionFrameError::Header)?;
        self.validate_header(header)?;
        Ok((header, length))
    }

    pub fn decode_start_frame(
        &self,
        request_id: u64,
        request: &PrepareRequestFrame<'_>,
        preparation: PreparationId,
        header: ControlFrameHeader,
        payload: &[u8],
        descriptors: usize,
    ) -> Result<StartFrame, SessionFrameError> {
        let schema = self.validate_session_header(header, Direction::HostToGuest)?;
        let codec =
            StartSchema::from_id(schema.codec).ok_or_else(|| unexpected_schema(header.kind()))?;
        check_reply(request_id, MessageKind::Start, header, payload, descriptors)?;
        let start = self
            .decode_start_request(schema, codec, request, preparation, payload)
            .map_err(SessionFrameError::Payload)?;
        Ok(StartFrame::new(header.request_id(), start))
    }

    fn start_schema_for(&self, start: &StartRequest) -> Result<StartSchema, SessionPayloadError> {
        let schema = self
            .profile()
            .start_schema()
            .ok_or(SessionPayloadError::InvalidResponse)?;
        self.validate_start_fields(schema, start)?;
        StartSchema::from_id(schema.codec).ok_or(SessionPayloadError::InvalidResponse)
    }

    fn decode_start_request(
        &self,
        schema: &MessageSchema,
        codec: StartSchema,
        request: &PrepareRequestFrame<'_>,
        preparation: PreparationId,
        payload: &[u8],
    ) -> Result<StartRequest, SessionPayloadError> {
        let start = codec.decode(request, preparation, payload)?;
        start.validate_timeout_within(self.profile().capacities().max_execution_timeout_ms)?;
        self.validate_schema_fields(schema, &start)?;
        Ok(start)
    }

    pub fn encode_start_accepted(
        &self,
        frame: &StartAcceptedFrame,
        output: &mut [u8],
    ) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
        self.encode_session(
            MessageKind::Start,
            Direction::GuestToHost,
            frame,
            |schema| match schema {
                SchemaId::StartAcceptedV1 => {
                    frame.encode_parts_with_version(self.profile().version(), output)
                }
                _ => Err(invalid_schema()),
            },
        )
    }

    pub fn decode_start_accepted(
        &self,
        request_id: u64,
        request: &PrepareRequestFrame<'_>,
        preparation: PreparationId,
        header: ControlFrameHeader,
        payload: &[u8],
        descriptors: usize,
    ) -> Result<StartAcceptedFrame, SessionFrameError> {
        self.decode_session(header, Direction::GuestToHost, |schema| match schema {
            SchemaId::StartAcceptedV1 => StartAcceptedFrame::decode_for(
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
}

impl ProtocolProfile {
    fn start_schema(&self) -> Option<&'static MessageSchema> {
        self.schema(MessageKind::Start, Direction::HostToGuest)
    }

    pub fn start_required_features(
        &self,
        start: &StartRequest,
    ) -> Result<FeatureSet, SessionPayloadError> {
        self.start_schema()
            .ok_or(SessionPayloadError::InvalidResponse)?
            .required_features_for(start)
    }
}

enum StartSchema {
    V1,
    #[cfg(test)]
    Fixture,
}

impl StartSchema {
    fn from_id(id: SchemaId) -> Option<Self> {
        match id {
            SchemaId::StartV1 => Some(Self::V1),
            #[cfg(test)]
            SchemaId::TestStart => Some(Self::Fixture),
            _ => None,
        }
    }

    fn encode(self, start: &StartRequest, output: &mut [u8]) -> Result<usize, PayloadCodecError> {
        match self {
            Self::V1 => encode_json_payload(start, output),
            #[cfg(test)]
            Self::Fixture => crate::profile::schema_fixture::encode_start_payload(start, output),
        }
    }

    fn decode(
        self,
        request: &PrepareRequestFrame<'_>,
        preparation: PreparationId,
        payload: &[u8],
    ) -> Result<StartRequest, SessionPayloadError> {
        match self {
            Self::V1 => StartRequest::decode_for(request, preparation, payload),
            #[cfg(test)]
            Self::Fixture => {
                crate::profile::schema_fixture::decode_start_payload(request, preparation, payload)
            }
        }
    }
}

fn validate_timeout(timeout: u64, maximum: u64) -> Result<(), SessionPayloadError> {
    if (1..=maximum).contains(&timeout) {
        Ok(())
    } else {
        Err(SessionPayloadError::InvalidExecutionTimeout)
    }
}
