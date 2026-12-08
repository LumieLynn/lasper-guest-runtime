//! Extracts process identity fields from `/proc/<pid>/stat` records.

use core::num::NonZeroU64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartTimeError {
    MissingCommandTerminator,
    InvalidNumericFields,
    MissingStartTime,
    InvalidStartTime,
    ZeroStartTime,
}

impl StartTimeError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingCommandTerminator => "process stat has no command terminator",
            Self::InvalidNumericFields => "process stat has invalid numeric fields",
            Self::MissingStartTime => "process stat has no start time",
            Self::InvalidStartTime => "process stat has an invalid start time",
            Self::ZeroStartTime => "process start time is zero",
        }
    }
}

/// Returns field 4 (`ppid`), skipping the command name by its closing parenthesis.
pub fn parent_pid(stat: &[u8]) -> Option<i32> {
    let fields = fields_after_command(stat)?;
    let mut fields = fields
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    fields.next()?;
    parse_pid(fields.next()?)
}

/// Returns field 22 (`starttime`) as a nonzero clock tick count.
pub fn start_time(stat: &[u8]) -> Result<NonZeroU64, StartTimeError> {
    let fields = fields_after_command(stat).ok_or(StartTimeError::MissingCommandTerminator)?;
    let fields = core::str::from_utf8(fields).map_err(|_| StartTimeError::InvalidNumericFields)?;
    let value = fields
        .split_ascii_whitespace()
        .nth(19)
        .ok_or(StartTimeError::MissingStartTime)?
        .parse::<u64>()
        .map_err(|_| StartTimeError::InvalidStartTime)?;
    NonZeroU64::new(value).ok_or(StartTimeError::ZeroStartTime)
}

fn fields_after_command(stat: &[u8]) -> Option<&[u8]> {
    // The command name may contain spaces, parentheses, or non-UTF-8 bytes.
    // The last ')' ends the name before the ASCII fields.
    let end = stat.iter().rposition(|byte| *byte == b')')?;
    Some(&stat[end + 1..])
}

fn parse_pid(bytes: &[u8]) -> Option<i32> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0i32, |value, byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        value.checked_mul(10)?.checked_add(i32::from(byte - b'0'))
    })
}
