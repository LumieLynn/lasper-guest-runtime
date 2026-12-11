//! Wire exchange that selects an extension between Hello and Prepare.

use super::{
    ExtensionCapabilities, ExtensionFeatures, ExtensionId, ExtensionOffer, ExtensionUnavailable,
    Selection,
};
use crate::{ControlFrameHeader, Direction, MessageKind, NegotiatedProtocol};

pub const REQUEST_BYTES: usize = 18;
pub const RESPONSE_BYTES: usize = 19;

pub(crate) const fn direction(kind: MessageKind) -> Option<Direction> {
    match kind {
        MessageKind::SelectExtension => Some(Direction::HostToGuest),
        MessageKind::ExtensionSelection => Some(Direction::GuestToHost),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionFrameError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionRequest {
    request_id: u64,
    offer: ExtensionOffer,
}

impl ExtensionRequest {
    pub(super) const fn new(request_id: u64, offer: ExtensionOffer) -> Self {
        Self { request_id, offer }
    }

    pub const fn id(self) -> ExtensionId {
        self.offer.id
    }

    pub const fn request_id(self) -> u64 {
        self.request_id
    }

    pub const fn offer(self) -> ExtensionOffer {
        self.offer
    }

    pub fn encode(
        self,
        protocol: NegotiatedProtocol,
    ) -> Result<(ControlFrameHeader, [u8; REQUEST_BYTES]), ExtensionFrameError> {
        let header = header(
            protocol,
            MessageKind::SelectExtension,
            self.request_id,
            REQUEST_BYTES,
        )?;
        let mut bytes = [0; REQUEST_BYTES];
        bytes[..2].copy_from_slice(&self.id().0.to_le_bytes());
        bytes[2..10].copy_from_slice(&self.offer.supported.bits().to_le_bytes());
        bytes[10..].copy_from_slice(&self.offer.required.bits().to_le_bytes());
        Ok((header, bytes))
    }

    pub fn decode(
        protocol: NegotiatedProtocol,
        frame: ControlFrameHeader,
        payload: &[u8],
        previous_request_id: u64,
    ) -> Result<Self, ExtensionFrameError> {
        let request_id = frame.request_id();
        if request_id <= previous_request_id
            || payload.len() != REQUEST_BYTES
            || frame
                != header(
                    protocol,
                    MessageKind::SelectExtension,
                    request_id,
                    REQUEST_BYTES,
                )?
        {
            return Err(ExtensionFrameError);
        }
        let supported = read_features(&payload[2..10])?;
        let required = read_features(&payload[10..])?;
        if !supported.contains(required) {
            return Err(ExtensionFrameError);
        }
        Ok(Self::new(
            request_id,
            ExtensionOffer {
                id: ExtensionId(u16::from_le_bytes([payload[0], payload[1]])),
                supported,
                required,
            },
        ))
    }

    pub fn encode_selection(
        self,
        protocol: NegotiatedProtocol,
        guest: Option<ExtensionCapabilities>,
    ) -> Result<(Selection, ControlFrameHeader, [u8; RESPONSE_BYTES]), ExtensionFrameError> {
        if guest.is_some_and(|offer| offer.id != self.id()) {
            return Err(ExtensionFrameError);
        }
        let guest = guest.map(|offer| offer.features);
        let header = header(
            protocol,
            MessageKind::ExtensionSelection,
            self.request_id,
            RESPONSE_BYTES,
        )?;
        let selection = self.offer.select(protocol.features(), guest);
        let mut bytes = [0; RESPONSE_BYTES];
        bytes[..2].copy_from_slice(&self.id().0.to_le_bytes());
        let offered = match selection {
            Selection::Unavailable(ExtensionUnavailable::Unsupported) => ExtensionFeatures::EMPTY,
            _ => guest.unwrap_or(ExtensionFeatures::EMPTY),
        };
        let (status, selected) = reply_fields(selection);
        bytes[2] = status;
        bytes[3..11].copy_from_slice(&offered.bits().to_le_bytes());
        bytes[11..].copy_from_slice(&selected.bits().to_le_bytes());
        Ok((selection, header, bytes))
    }

    pub fn decode_selection(
        self,
        protocol: NegotiatedProtocol,
        frame: ControlFrameHeader,
        payload: &[u8],
    ) -> Result<Selection, ExtensionFrameError> {
        if payload.len() != RESPONSE_BYTES
            || frame
                != header(
                    protocol,
                    MessageKind::ExtensionSelection,
                    self.request_id,
                    RESPONSE_BYTES,
                )?
            || payload[..2] != self.id().0.to_le_bytes()
        {
            return Err(ExtensionFrameError);
        }
        let guest = read_features(&payload[3..11])?;
        let selected = read_features(&payload[11..])?;
        // The remote may not recognize an ID that this build knows.
        use ExtensionUnavailable as Unavailable;
        let status = payload[2];
        let selection = if status == Unavailable::Unsupported as u8 {
            if guest != ExtensionFeatures::EMPTY {
                return Err(ExtensionFrameError);
            }
            Selection::Unavailable(Unavailable::Unsupported)
        } else if status == Unavailable::Disabled as u8 {
            if guest != ExtensionFeatures::EMPTY {
                return Err(ExtensionFrameError);
            }
            self.offer.select(protocol.features(), None)
        } else {
            self.offer.select(protocol.features(), Some(guest))
        };
        if reply_fields(selection) != (status, selected) {
            return Err(ExtensionFrameError);
        }
        Ok(selection)
    }
}

fn reply_fields(selection: Selection) -> (u8, ExtensionFeatures) {
    match selection {
        Selection::Selected(extension) => (0, extension.features()),
        Selection::Unavailable(reason) => (reason as u8, ExtensionFeatures::EMPTY),
    }
}

fn read_features(bytes: &[u8]) -> Result<ExtensionFeatures, ExtensionFrameError> {
    let bytes = bytes.try_into().map_err(|_| ExtensionFrameError)?;
    Ok(ExtensionFeatures::from_bits(u64::from_le_bytes(bytes)))
}

fn header(
    protocol: NegotiatedProtocol,
    kind: MessageKind,
    request_id: u64,
    bytes: usize,
) -> Result<ControlFrameHeader, ExtensionFrameError> {
    if !protocol.supports_extension_negotiation() || request_id == 0 || request_id == u64::MAX {
        return Err(ExtensionFrameError);
    }
    ControlFrameHeader::new_with_version(
        protocol.profile().version(),
        kind,
        request_id,
        bytes as u32,
        0,
    )
    .map_err(|_| ExtensionFrameError)
}
