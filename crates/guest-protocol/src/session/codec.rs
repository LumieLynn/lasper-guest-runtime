//! Shared envelope and capability checks for session codecs.

use crate::{
    ControlFrameHeader, Direction, FeatureSet, MessageKind, MessageSchema, NegotiatedProtocol,
    PayloadCodecError, SchemaId, SessionFrameError, SessionPayloadError,
};

// An unknown path is a manifest/codec mismatch, not an absent optional field.
pub(super) trait FieldPresence {
    fn field_present(&self, path: &str) -> Option<bool>;
}

impl NegotiatedProtocol {
    pub(super) fn encode_session<T: FieldPresence>(
        &self,
        kind: MessageKind,
        direction: Direction,
        frame: &T,
        encode: impl FnOnce(SchemaId) -> Result<(ControlFrameHeader, usize), SessionFrameError>,
    ) -> Result<(ControlFrameHeader, usize), SessionFrameError> {
        let schema = self
            .profile()
            .schema(kind, direction)
            .ok_or_else(invalid_schema)?;
        let encoded = encode(schema.codec)?;
        self.validate_header(encoded.0)?;
        self.validate_schema_fields(schema, frame)
            .map_err(SessionFrameError::Payload)?;
        Ok(encoded)
    }

    pub(super) fn decode_session<T: FieldPresence>(
        &self,
        header: ControlFrameHeader,
        direction: Direction,
        decode: impl FnOnce(SchemaId) -> Result<T, SessionFrameError>,
    ) -> Result<T, SessionFrameError> {
        let schema = self.validate_session_header(header, direction)?;
        let frame = decode(schema.codec)?;
        self.validate_schema_fields(schema, &frame)
            .map_err(SessionFrameError::Payload)?;
        Ok(frame)
    }

    pub(super) fn validate_header(
        &self,
        header: ControlFrameHeader,
    ) -> Result<(), SessionFrameError> {
        self.profile().validate_session_header(header)?;
        self.limits()
            .get()
            .validate_header(header)
            .map_err(SessionFrameError::Limit)
    }
}

pub(super) fn unexpected_schema(kind: MessageKind) -> SessionFrameError {
    SessionFrameError::UnexpectedMessageKind { actual: kind }
}

pub(super) fn invalid_schema() -> SessionFrameError {
    SessionFrameError::Payload(SessionPayloadError::InvalidResponse)
}

impl MessageSchema {
    pub(super) fn required_features_for(
        &self,
        frame: &impl FieldPresence,
    ) -> Result<FeatureSet, SessionPayloadError> {
        let mut features = self.required_features;
        for field in self.gated_fields {
            #[cfg(test)]
            if field.path == "test_marker"
                && matches!(
                    self.codec,
                    SchemaId::TestPrepare | SchemaId::TestStart | SchemaId::TestExit
                )
            {
                features = features.union(field.requires);
                continue;
            }
            if frame
                .field_present(field.path)
                .ok_or(SessionPayloadError::InvalidResponse)?
            {
                features = features.union(field.requires);
            }
        }
        Ok(features)
    }
}

impl NegotiatedProtocol {
    pub(super) fn validate_payload_size(&self, length: usize) -> Result<(), PayloadCodecError> {
        let maximum =
            self.limits()
                .get()
                .max_control_frame_bytes()
                .min(self.profile().capacities().max_control_frame_bytes) as usize;
        if length > maximum.saturating_sub(crate::CONTROL_FRAME_HEADER_BYTES) {
            return Err(PayloadCodecError::PayloadTooLarge);
        }
        Ok(())
    }

    pub(super) fn validate_session_header(
        &self,
        header: ControlFrameHeader,
        direction: Direction,
    ) -> Result<&'static MessageSchema, SessionFrameError> {
        self.validate_header(header)?;
        let schema = self.profile().schema(header.kind(), direction).ok_or(
            SessionFrameError::UnexpectedMessageKind {
                actual: header.kind(),
            },
        )?;
        if !self.features().contains(schema.required_features) {
            return Err(SessionFrameError::Payload(
                SessionPayloadError::FeatureNotNegotiated,
            ));
        }
        Ok(schema)
    }

    pub(super) fn validate_fields(
        &self,
        kind: MessageKind,
        direction: Direction,
        frame: &impl FieldPresence,
    ) -> Result<(), SessionPayloadError> {
        let schema = self
            .profile()
            .schema(kind, direction)
            .ok_or(SessionPayloadError::InvalidResponse)?;
        self.validate_schema_fields(schema, frame)
    }

    pub(super) fn validate_schema_fields(
        &self,
        schema: &MessageSchema,
        frame: &impl FieldPresence,
    ) -> Result<(), SessionPayloadError> {
        if !self
            .features()
            .contains(schema.required_features_for(frame)?)
        {
            return Err(SessionPayloadError::FeatureNotNegotiated);
        }
        Ok(())
    }
}
