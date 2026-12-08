use lasper_linux_parse::proc_stat::{parent_pid, start_time, StartTimeError};

fn stat(parent: &str, start: &str) -> Vec<u8> {
    let mut fields = vec!["0"; 20];
    fields[0] = "S";
    fields[1] = parent;
    fields[19] = start;
    format!("42 (a process ) name) {}", fields.join(" ")).into_bytes()
}

#[test]
fn parent_pid_skips_command_names_with_spaces_and_parentheses() {
    let mut bytes = stat("17", "12345");
    bytes[5] = 0xff;

    assert_eq!(parent_pid(&bytes), Some(17));
}

#[test]
fn malformed_or_out_of_range_parent_pid_is_rejected() {
    for bytes in [
        b"".to_vec(),
        b"42 (process)".to_vec(),
        b"42 (process) S".to_vec(),
        b"42 (process) S -1".to_vec(),
        b"42 (process) S 2147483648".to_vec(),
    ] {
        assert_eq!(parent_pid(&bytes), None);
    }
}

#[test]
fn start_time_handles_parentheses_and_non_utf8_command_names() {
    let mut bytes = stat("17", "12345");
    bytes[5] = 0xff;

    assert_eq!(start_time(&bytes).unwrap().get(), 12345);
}

#[test]
fn invalid_start_time_reports_the_failed_field() {
    assert_eq!(
        start_time(b"42 (process)").unwrap_err(),
        StartTimeError::MissingStartTime
    );
    assert_eq!(
        start_time(b"42 (process) \xff").unwrap_err(),
        StartTimeError::InvalidNumericFields
    );
    assert_eq!(
        start_time(&stat("17", "invalid")).unwrap_err(),
        StartTimeError::InvalidStartTime
    );
    assert_eq!(
        start_time(&stat("17", "0")).unwrap_err(),
        StartTimeError::ZeroStartTime
    );
    assert_eq!(
        start_time(b"not a proc stat record").unwrap_err(),
        StartTimeError::MissingCommandTerminator
    );
}
