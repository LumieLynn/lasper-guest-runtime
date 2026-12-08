use lasper_linux_parse::ancillary::{ControlHeader, ControlRecord, ParseError, Records};

const HEADER_LENGTH: usize = 8;

fn parse_records(
    bytes: &[u8],
    reported_length: usize,
) -> impl Iterator<Item = Result<ControlRecord<'_>, ParseError>> + '_ {
    Records::new(
        bytes,
        reported_length,
        HEADER_LENGTH,
        |header| ControlHeader {
            length: u32::from_ne_bytes(header[..4].try_into().unwrap()) as usize,
            level: i16::from_ne_bytes(header[4..6].try_into().unwrap()) as i32,
            kind: i16::from_ne_bytes(header[6..8].try_into().unwrap()) as i32,
        },
        |length| length.checked_add(3).map(|length| length & !3),
    )
    .unwrap()
}

fn write_header(bytes: &mut [u8], offset: usize, length: usize, level: i16, kind: i16) {
    bytes[offset..offset + 4].copy_from_slice(&(length as u32).to_ne_bytes());
    bytes[offset + 4..offset + 6].copy_from_slice(&level.to_ne_bytes());
    bytes[offset + 6..offset + 8].copy_from_slice(&kind.to_ne_bytes());
}

#[test]
fn records_follow_the_callers_native_spacing_rule() {
    let mut bytes = [0; 22];
    write_header(&mut bytes, 0, HEADER_LENGTH + 3, 1, 2);
    bytes[8..11].copy_from_slice(b"abc");
    write_header(&mut bytes, 12, HEADER_LENGTH + 2, 3, 4);
    bytes[20..22].copy_from_slice(b"de");

    let mut records = parse_records(&bytes, bytes.len());
    let first = records.next().unwrap().unwrap();
    assert_eq!((first.level, first.kind), (1, 2));
    assert_eq!(first.data, b"abc");
    assert_eq!(first.declared_data_length, 3);
    assert!(!first.truncated);

    let second = records.next().unwrap().unwrap();
    assert_eq!((second.level, second.kind), (3, 4));
    assert_eq!(second.data, b"de");
    assert!(!second.truncated);
    assert!(records.next().is_none());
}

#[test]
fn truncated_record_exposes_only_its_complete_buffer_prefix() {
    let mut bytes = [0; 12];
    write_header(&mut bytes, 0, HEADER_LENGTH + 8, 1, 2);
    bytes[8..].copy_from_slice(b"abcd");

    let mut records = parse_records(&bytes, bytes.len());
    let record = records.next().unwrap().unwrap();
    assert_eq!(record.data, b"abcd");
    assert_eq!(record.declared_data_length, 8);
    assert!(record.truncated);
    assert!(records.next().is_none());
}

#[test]
fn incomplete_tail_is_ignored_and_reported_length_is_clamped() {
    let mut bytes = [0; 10];
    write_header(&mut bytes, 0, HEADER_LENGTH + 2, 1, 2);
    bytes[8..].copy_from_slice(b"ok");

    let mut records = parse_records(&bytes, bytes.len() + 5);
    assert_eq!(records.next().unwrap().unwrap().data, b"ok");
    assert!(records.next().is_none());

    let mut tail = [0; 11];
    write_header(&mut tail, 0, HEADER_LENGTH, 1, 2);
    tail[8..].fill(0xff);
    let mut records = parse_records(&tail, tail.len());
    assert!(records.next().unwrap().unwrap().data.is_empty());
    assert!(records.next().is_none());
}

#[test]
fn malformed_header_length_is_reported_after_previous_records() {
    let mut bytes = [0; 20];
    write_header(&mut bytes, 0, HEADER_LENGTH, 1, 2);
    write_header(&mut bytes, 8, HEADER_LENGTH - 1, 3, 4);

    let mut records = parse_records(&bytes, bytes.len());
    assert_eq!(records.next().unwrap().unwrap().kind, 2);
    assert_eq!(records.next().unwrap(), Err(ParseError::InvalidLength));
    assert!(records.next().is_none());
}

#[test]
fn fd_slots_expose_complete_native_endian_integers_only() {
    let mut data = 42i32.to_ne_bytes().to_vec();
    data.extend_from_slice(&(-7i32).to_ne_bytes());
    data.push(0xff);
    let record = ControlRecord {
        level: 0,
        kind: 0,
        data: &data,
        declared_data_length: data.len(),
        truncated: false,
    };

    assert_eq!(record.fd_slots().collect::<Vec<_>>(), [42, -7]);
}

#[test]
fn invalid_spacing_is_reported_after_the_current_record() {
    let bytes = [0; HEADER_LENGTH];
    let mut records = Records::new(
        &bytes,
        bytes.len(),
        HEADER_LENGTH,
        |_| ControlHeader {
            length: HEADER_LENGTH,
            level: 0,
            kind: 0,
        },
        |_| Some(HEADER_LENGTH - 1),
    )
    .unwrap();

    assert!(records.next().unwrap().is_ok());
    assert_eq!(records.next().unwrap(), Err(ParseError::InvalidLayout));
    assert!(records.next().is_none());
}

#[test]
fn spacing_overflow_is_reported_after_the_current_record() {
    let bytes = [0; HEADER_LENGTH * 2];
    let mut calls = 0;
    let mut records = Records::new(
        &bytes,
        bytes.len(),
        HEADER_LENGTH,
        |_| ControlHeader {
            length: HEADER_LENGTH,
            level: 0,
            kind: 0,
        },
        |_| {
            calls += 1;
            if calls == 1 {
                Some(HEADER_LENGTH)
            } else {
                Some(usize::MAX)
            }
        },
    )
    .unwrap();

    assert!(records.next().unwrap().is_ok());
    assert!(records.next().unwrap().is_ok());
    assert_eq!(records.next().unwrap(), Err(ParseError::LengthOverflow));
    assert!(records.next().is_none());
}
