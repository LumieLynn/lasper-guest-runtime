//! Retains the exact Prepare bytes checked before the connection reaches the driver.

use crate::BrokerConnection;
use lasper_guest_protocol::{
    ControlFrameHeader, PayloadCodecError, PrepareFrameError, PrepareRequest,
    CONTROL_FRAME_HEADER_BYTES,
};

pub(crate) struct EncodedPrepare {
    pub(super) header: ControlFrameHeader,
    pub(super) payload: Box<[u8]>,
}

impl EncodedPrepare {
    fn from_frame(mut bytes: Vec<u8>, length: usize) -> Self {
        bytes.truncate(length);
        let header = ControlFrameHeader::decode(&bytes[..CONTROL_FRAME_HEADER_BYTES])
            .expect("Prepare codec encoded the header");
        let payload = bytes
            .split_off(CONTROL_FRAME_HEADER_BYTES)
            .into_boxed_slice();
        Self { header, payload }
    }

    pub(crate) fn encode(
        connection: &BrokerConnection,
        request: PrepareRequest<'_>,
    ) -> Result<Self, PrepareFrameError> {
        if !connection.session_state().allows_prepare(&request) {
            return Err(PrepareFrameError::Payload(
                PayloadCodecError::InvalidRequest,
            ));
        }
        let hello = connection.hello();
        let request_id = connection
            .session_state()
            .last_request_id()
            .checked_add(1)
            .ok_or(PrepareFrameError::Payload(
                PayloadCodecError::InvalidRequest,
            ))?;
        let frame = connection.readiness().request_frame(request_id, request);
        let maximum = hello.profile().capacities().max_control_frame_bytes as usize;
        let negotiated_max = hello.limits().get().max_control_frame_bytes() as usize;
        // Grow on demand so negotiated validation can report the exact frame size.
        let mut bytes = vec![0; 4096.min(maximum).min(negotiated_max)];
        let length = loop {
            match hello.protocol().encode_prepare_frame(&frame, &mut bytes) {
                Ok(length) => break length,
                Err(PrepareFrameError::Payload(PayloadCodecError::OutputTooSmall))
                    if bytes.len() < maximum =>
                {
                    let capacity = bytes.len().saturating_mul(2).min(maximum);
                    bytes.resize(capacity, 0);
                }
                Err(error) => return Err(error),
            }
        };
        connection
            .readiness()
            .validate_ready_descriptors(frame.request().execution())?;
        Ok(Self::from_frame(bytes, length))
    }
}
