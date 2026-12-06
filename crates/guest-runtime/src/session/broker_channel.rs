//! Messages on the broker and guardian's SOCK_SEQPACKET channel.

use lasper_guest_protocol::managed::{
    ExecutionTimeout, Status, COMMAND_PREVIEW_BYTES, COMMAND_PREVIEW_HEADER_BYTES,
    EXECUTION_TIMEOUT_BYTES, STATUS_BYTES,
};

pub const GUARDIAN_START_BYTE: u8 = 1;
pub(crate) const STOP: u8 = 2;
pub(crate) const REGISTERED: u8 = 3;
pub(crate) const COMMAND: u8 = 4;
pub(crate) const STATUS: u8 = 5;

pub(crate) const COMMAND_PACKET_BYTES: usize =
    1 + COMMAND_PREVIEW_HEADER_BYTES + COMMAND_PREVIEW_BYTES;
pub(crate) const STATUS_PACKET_BYTES: usize = 1 + STATUS_BYTES + EXECUTION_TIMEOUT_BYTES;

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct ManagedStatus {
    pub status: Status,
    pub timeout: ExecutionTimeout,
}

impl ManagedStatus {
    pub(crate) fn encode(self) -> [u8; STATUS_PACKET_BYTES] {
        let mut packet = [0; STATUS_PACKET_BYTES];
        packet[0] = STATUS;
        let (status, timeout) = packet[1..].split_at_mut(STATUS_BYTES);
        status.copy_from_slice(&self.status.encode());
        timeout.copy_from_slice(&self.timeout.encode());
        packet
    }

    pub(crate) fn decode(payload: &[u8]) -> Option<Self> {
        let (status, timeout) = payload.split_first_chunk::<STATUS_BYTES>()?;
        Some(Self {
            status: Status::decode(*status)?,
            timeout: ExecutionTimeout::decode(timeout.try_into().ok()?)?,
        })
    }
}
