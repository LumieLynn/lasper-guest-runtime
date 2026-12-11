use super::super::codec::FieldPresence;
use super::{
    encode_frame_payload, PrepareDecodeStorage, PrepareFrameError, PrepareReadyFrame,
    PrepareRequest, PrepareRequestFrame,
};
use crate::json::encode_json_payload;
use crate::{
    BrokerId, ControlFrameHeader, Direction, MessageKind, NegotiatedProtocol, PayloadCodecError,
    ProtocolProfile, SchemaId, SessionFrameError, CONTROL_FRAME_HEADER_BYTES,
};

impl FieldPresence for PrepareRequest<'_> {
    fn field_present(&self, path: &str) -> Option<bool> {
        match path {
            "execution" | "process" | "environment" => Some(true),
            "user" => Some(self.user().is_some()),
            "initial_size" => Some(self.initial_size().is_some()),
            _ => None,
        }
    }
}

impl FieldPresence for PrepareReadyFrame {
    fn field_present(&self, path: &str) -> Option<bool> {
        match path {
            "broker_id" | "preparation_id" | "remaining_lease_ms" => Some(true),
            _ => None,
        }
    }
}

impl NegotiatedProtocol {
    /// Encodes a Prepare payload within the negotiated frame budget.
    pub fn encode_prepare(
        &self,
        request: &PrepareRequest<'_>,
        output: &mut [u8],
    ) -> Result<usize, PayloadCodecError> {
        self.validate_prepare_request(request)?;
        let length = self.profile().encode_prepare(request, output)?;
        self.validate_payload_size(length)?;
        Ok(length)
    }

    /// Decodes a payload whose strings borrow the input. Use `decode_prepare_into`
    /// when receiving frames in the guest so the caller can supply the workspace.
    pub fn decode_prepare<'a>(
        &self,
        payload: &'a [u8],
        scratch: &mut [u8],
    ) -> Result<PrepareRequest<'a>, PayloadCodecError> {
        self.validate_payload_size(payload.len())?;
        let request = self.profile().decode_prepare(payload, scratch)?;
        self.validate_prepare_request(&request)?;
        Ok(request)
    }

    pub fn encode_prepare_frame(
        &self,
        frame: &PrepareRequestFrame<'_>,
        output: &mut [u8],
    ) -> Result<usize, PrepareFrameError> {
        self.validate_prepare_request(frame.request())
            .map_err(PrepareFrameError::Payload)?;
        let length = self.profile().encode_prepare_frame(frame, output)?;
        self.validate_prepare_header(encoded_header(output)?, Direction::HostToGuest)?;
        Ok(length)
    }

    /// Uses caller-owned metadata to avoid a large stack temporary. Any failure
    /// invalidates the preceding frame. Decoded strings borrow the payload.
    pub fn decode_prepare_into<'a, 's>(
        &self,
        storage: &'s mut PrepareDecodeStorage<'a>,
        header: ControlFrameHeader,
        payload: &'a [u8],
        descriptors: usize,
        broker: BrokerId,
        scratch: &mut [u8],
    ) -> Result<&'s PrepareRequestFrame<'a>, PrepareFrameError> {
        storage.invalidate();
        self.validate_prepare_header(header, Direction::HostToGuest)?;
        let frame = self.profile().decode_prepare_into(
            storage,
            header,
            payload,
            descriptors,
            broker,
            scratch,
        )?;
        if let Err(error) = self.validate_prepare_request(frame.request()) {
            storage.invalidate();
            return Err(PrepareFrameError::Payload(error));
        }
        Ok(storage.request().expect("validated Prepare frame"))
    }

    pub fn decode_prepare_frame<'a>(
        &self,
        header: ControlFrameHeader,
        payload: &'a [u8],
        descriptors: usize,
        broker: BrokerId,
        scratch: &mut [u8],
    ) -> Result<PrepareRequestFrame<'a>, PrepareFrameError> {
        let mut storage = PrepareDecodeStorage::new();
        self.decode_prepare_into(&mut storage, header, payload, descriptors, broker, scratch)?;
        Ok(storage.into_frame())
    }

    pub fn encode_ready(
        &self,
        frame: PrepareReadyFrame,
        output: &mut [u8],
    ) -> Result<usize, PrepareFrameError> {
        self.validate_ready_fields(&frame)?;
        let length = self.profile().encode_ready(frame, output)?;
        self.validate_prepare_header(encoded_header(output)?, Direction::GuestToHost)?;
        Ok(length)
    }

    pub fn decode_ready(
        &self,
        request: &PrepareRequestFrame<'_>,
        header: ControlFrameHeader,
        payload: &[u8],
        descriptors: usize,
    ) -> Result<PrepareReadyFrame, PrepareFrameError> {
        self.validate_prepare_header(header, Direction::GuestToHost)?;
        let frame = self
            .profile()
            .decode_ready(request, header, payload, descriptors)?;
        self.validate_ready_fields(&frame)?;
        Ok(frame)
    }

    fn validate_prepare_request(
        &self,
        request: &PrepareRequest<'_>,
    ) -> Result<(), PayloadCodecError> {
        self.validate_fields(MessageKind::PrepareRequest, Direction::HostToGuest, request)
            .map_err(|_| PayloadCodecError::InvalidRequest)?;
        if !request
            .required_base_features()
            .is_some_and(|required| self.features().contains(required))
        {
            return Err(PayloadCodecError::InvalidRequest);
        }
        Ok(())
    }

    fn validate_ready_fields(&self, frame: &PrepareReadyFrame) -> Result<(), PrepareFrameError> {
        self.validate_fields(MessageKind::PrepareReady, Direction::GuestToHost, frame)
            .map_err(|_| PrepareFrameError::Payload(PayloadCodecError::InvalidRequest))
    }

    fn validate_prepare_header(
        &self,
        header: ControlFrameHeader,
        direction: Direction,
    ) -> Result<(), PrepareFrameError> {
        self.validate_session_header(header, direction)
            .map(|_| ())
            .map_err(prepare_header_error)
    }
}

impl ProtocolProfile {
    fn prepare_schema(&self) -> Option<SchemaId> {
        self.schema(MessageKind::PrepareRequest, Direction::HostToGuest)
            .map(|schema| schema.codec)
    }

    pub(crate) fn encode_prepare(
        &self,
        request: &PrepareRequest<'_>,
        output: &mut [u8],
    ) -> Result<usize, PayloadCodecError> {
        request.validate_with(self.capacities())?;
        self.encode_prepare_payload(request, output)
    }

    fn encode_prepare_payload(
        &self,
        request: &PrepareRequest<'_>,
        output: &mut [u8],
    ) -> Result<usize, PayloadCodecError> {
        match self.prepare_schema() {
            Some(SchemaId::PrepareV1) => encode_json_payload(request, output),
            #[cfg(test)]
            Some(SchemaId::TestPrepare) => {
                crate::profile::schema_fixture::encode_prepare(request, output)
            }
            _ => Err(PayloadCodecError::InvalidRequest),
        }
    }

    pub(crate) fn decode_prepare<'a>(
        &self,
        payload: &'a [u8],
        scratch: &mut [u8],
    ) -> Result<PrepareRequest<'a>, PayloadCodecError> {
        match self.prepare_schema() {
            #[cfg(test)]
            Some(SchemaId::TestPrepare) => {
                crate::profile::schema_fixture::decode_prepare(self, payload, scratch)
            }
            Some(SchemaId::PrepareV1) => {
                let mut storage = PrepareDecodeStorage::new();
                storage.decode(payload, scratch, self.capacities())?;
                Ok(storage.into_request())
            }
            _ => Err(PayloadCodecError::InvalidRequest),
        }
    }

    pub(crate) fn encode_prepare_frame(
        &self,
        frame: &PrepareRequestFrame<'_>,
        output: &mut [u8],
    ) -> Result<usize, PrepareFrameError> {
        frame
            .request()
            .validate_fields(self.capacities())
            .map_err(PrepareFrameError::InvalidRequestField)?;
        let length = encode_frame_payload(
            self.version(),
            MessageKind::PrepareRequest,
            frame.request_id(),
            0,
            output,
            |payload| self.encode_prepare_payload(frame.request(), payload),
        )?;
        self.validate_prepare_header(encoded_header(output)?)?;
        Ok(length)
    }

    pub(crate) fn decode_prepare_into<'a, 's>(
        &self,
        storage: &'s mut PrepareDecodeStorage<'a>,
        header: ControlFrameHeader,
        payload: &'a [u8],
        descriptors: usize,
        broker: BrokerId,
        scratch: &mut [u8],
    ) -> Result<&'s PrepareRequestFrame<'a>, PrepareFrameError> {
        storage.invalidate();
        self.validate_prepare_header(header)?;
        match self.prepare_schema() {
            #[cfg(test)]
            Some(SchemaId::TestPrepare) => crate::profile::schema_fixture::decode_prepare_into(
                self,
                storage,
                header,
                payload,
                descriptors,
                broker,
                scratch,
            ),
            Some(SchemaId::PrepareV1) => storage.decode_frame(
                header,
                payload,
                descriptors,
                broker,
                scratch,
                self.capacities(),
            ),
            _ => Err(PrepareFrameError::Payload(
                PayloadCodecError::InvalidRequest,
            )),
        }
    }

    pub(crate) fn encode_ready(
        &self,
        frame: PrepareReadyFrame,
        output: &mut [u8],
    ) -> Result<usize, PrepareFrameError> {
        self.require_ready_schema()?;
        self.validate_ready_lease(frame)?;
        let length = frame.encode_into_with_version(self.version(), output)?;
        self.validate_prepare_header(encoded_header(output)?)?;
        Ok(length)
    }

    pub(crate) fn decode_ready(
        &self,
        request: &PrepareRequestFrame<'_>,
        header: ControlFrameHeader,
        payload: &[u8],
        descriptors: usize,
    ) -> Result<PrepareReadyFrame, PrepareFrameError> {
        self.validate_prepare_header(header)?;
        self.require_ready_schema()?;
        let frame = request.decode_ready_parts(header, payload, descriptors)?;
        self.validate_ready_lease(frame)?;
        Ok(frame)
    }

    fn require_ready_schema(&self) -> Result<(), PrepareFrameError> {
        let schema = self.schema(MessageKind::PrepareReady, Direction::GuestToHost);
        if !schema.is_some_and(|schema| schema.codec == SchemaId::ReadyV1) {
            return Err(PrepareFrameError::Payload(
                PayloadCodecError::InvalidRequest,
            ));
        }
        Ok(())
    }

    fn validate_ready_lease(&self, frame: PrepareReadyFrame) -> Result<(), PrepareFrameError> {
        let lease_ms = frame.response().remaining_lease_ms();
        if lease_ms == 0 || lease_ms > self.capacities().max_prepared_lease_ms {
            return Err(PrepareFrameError::Payload(
                PayloadCodecError::InvalidRequest,
            ));
        }
        Ok(())
    }

    fn validate_prepare_header(&self, header: ControlFrameHeader) -> Result<(), PrepareFrameError> {
        self.validate_session_header(header)
            .map_err(prepare_header_error)
    }
}

fn prepare_header_error(error: SessionFrameError) -> PrepareFrameError {
    match error {
        SessionFrameError::ProtocolVersion(error) => PrepareFrameError::ProtocolVersion(error),
        SessionFrameError::Limit(error) => PrepareFrameError::Limit(error),
        _ => PrepareFrameError::Payload(PayloadCodecError::InvalidRequest),
    }
}

fn encoded_header(frame: &[u8]) -> Result<ControlFrameHeader, PrepareFrameError> {
    ControlFrameHeader::decode(&frame[..CONTROL_FRAME_HEADER_BYTES])
        .map_err(PrepareFrameError::Header)
}
