use super::*;

#[test]
fn execution_timeout_conversion_rounds_up_without_wrapping() {
    let max = crate::StartOptions::MAX_EXECUTION_TIMEOUT;
    for (duration, expected) in [
        (Duration::from_nanos(1), 1),
        (Duration::from_millis(1), 1),
        (Duration::from_nanos(1_000_001), 2),
        (Duration::from_secs(120), 120_000),
        (max, max.as_millis() as u64),
    ] {
        assert_eq!(execution_timeout_ms(duration).unwrap(), expected);
    }
    for duration in [Duration::ZERO, max + Duration::from_nanos(1), Duration::MAX] {
        assert_eq!(
            execution_timeout_ms(duration),
            Err(SessionPayloadError::InvalidExecutionTimeout)
        );
    }
}
