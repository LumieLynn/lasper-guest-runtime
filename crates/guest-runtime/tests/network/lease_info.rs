extern crate std;

use super::*;

use crate::linux::uapi::errno::EACCES;
use std::cell::Cell;

#[test]
fn retries_a_timezone_after_application_fails() {
    let timezone = Text::<128>::new(b"Etc/UTC", |_| true);
    let mut applied = None;
    let attempts = Cell::new(0);

    assert_eq!(
        update_timezone(&mut applied, Some(timezone), |_| {
            attempts.set(attempts.get() + 1);
            Err(EACCES)
        }),
        Err(EACCES)
    );
    assert_eq!(applied, None);

    update_timezone(&mut applied, Some(timezone), |_| {
        attempts.set(attempts.get() + 1);
        Ok(())
    })
    .unwrap();
    assert_eq!(applied, Some(timezone));
    assert_eq!(attempts.get(), 2);

    update_timezone(&mut applied, Some(timezone), |_| {
        panic!("unchanged timezone reapplied")
    })
    .unwrap();
    assert_eq!(attempts.get(), 2);
}

#[test]
fn clearing_a_lease_forgets_the_applied_timezone() {
    let timezone = Text::<128>::new(b"Etc/UTC", |_| true);
    let mut applied = Some(timezone);

    update_timezone(&mut applied, None, |_| {
        panic!("timezone reset unexpectedly applied")
    })
    .unwrap();

    assert_eq!(applied, None);
}
