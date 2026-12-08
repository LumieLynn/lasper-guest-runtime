//! Walks aligned ancillary records while callers decode their native headers.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlHeader {
    /// Native header length, including the ABI-padded header bytes.
    pub length: usize,
    pub level: i32,
    pub kind: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlRecord<'a> {
    pub level: i32,
    pub kind: i32,
    /// Available payload bytes, including the complete prefix of truncated records.
    pub data: &'a [u8],
    /// Payload length declared by the native header.
    pub declared_data_length: usize,
    /// Whether the declared payload extends past the returned control buffer.
    pub truncated: bool,
}

impl ControlRecord<'_> {
    /// Iterates complete native-endian `i32` slots in an FD-bearing payload.
    pub fn fd_slots(&self) -> impl Iterator<Item = i32> + '_ {
        self.data
            .as_chunks::<{ core::mem::size_of::<i32>() }>()
            .0
            .iter()
            .copied()
            .map(i32::from_ne_bytes)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    /// The header size or caller-provided record spacing is invalid.
    InvalidLayout,
    /// The native header declares a length shorter than its padded header.
    InvalidLength,
    /// Advancing to the next record would overflow `usize`.
    LengthOverflow,
}

/// Iterates ancillary records using a caller's native header decoder and spacing rule.
pub struct Records<'a, DecodeHeader, RecordSpace> {
    bytes: &'a [u8],
    length: usize,
    header_length: usize,
    offset: usize,
    decode_header: DecodeHeader,
    record_space: RecordSpace,
    pending_error: Option<ParseError>,
    finished: bool,
}

impl<'a, DecodeHeader, RecordSpace> Records<'a, DecodeHeader, RecordSpace>
where
    DecodeHeader: FnMut(&[u8]) -> ControlHeader,
    RecordSpace: FnMut(usize) -> Option<usize>,
{
    /// Creates an iterator over the available prefix of a recvmsg control buffer.
    ///
    /// `header_length` is the payload offset from the start of each record.
    /// `decode_header` receives exactly that many bytes and returns its native fields.
    /// `record_space` maps the header's declared record length to its padded storage size.
    /// An incomplete trailing header is ignored. A record is yielded before
    /// any error advancing past it, so callers can close its received descriptors.
    pub fn new(
        bytes: &'a [u8],
        reported_length: usize,
        header_length: usize,
        decode_header: DecodeHeader,
        record_space: RecordSpace,
    ) -> Result<Self, ParseError> {
        if header_length == 0 {
            return Err(ParseError::InvalidLayout);
        }

        Ok(Self {
            bytes,
            length: reported_length.min(bytes.len()),
            header_length,
            offset: 0,
            decode_header,
            record_space,
            pending_error: None,
            finished: false,
        })
    }
}

impl<'a, DecodeHeader, RecordSpace> Iterator for Records<'a, DecodeHeader, RecordSpace>
where
    DecodeHeader: FnMut(&[u8]) -> ControlHeader,
    RecordSpace: FnMut(usize) -> Option<usize>,
{
    type Item = Result<ControlRecord<'a>, ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(error) = self.pending_error.take() {
            self.finished = true;
            return Some(Err(error));
        }
        if self.finished {
            return None;
        }

        let remaining = self.length.saturating_sub(self.offset);
        if remaining < self.header_length {
            self.finished = true;
            return None;
        }

        let header_end = self.offset + self.header_length;
        let header = (self.decode_header)(&self.bytes[self.offset..header_end]);
        let Some(declared_data_length) = header.length.checked_sub(self.header_length) else {
            self.finished = true;
            return Some(Err(ParseError::InvalidLength));
        };

        let available_data_length = self.length - header_end;
        let data_length = declared_data_length.min(available_data_length);
        let truncated = declared_data_length > available_data_length;
        let data = &self.bytes[header_end..header_end + data_length];

        if truncated {
            self.finished = true;
        } else {
            match (self.record_space)(header.length) {
                Some(space) if space >= header.length => {
                    if let Some(offset) = self.offset.checked_add(space) {
                        self.offset = offset;
                    } else {
                        self.pending_error = Some(ParseError::LengthOverflow);
                    }
                }
                _ => self.pending_error = Some(ParseError::InvalidLayout),
            }
        }

        Some(Ok(ControlRecord {
            level: header.level,
            kind: header.kind,
            data,
            declared_data_length,
            truncated,
        }))
    }
}
