extern crate std;

use super::test_fixture::{wire, ForkedGuardian};
use super::*;
use lasper_guest_protocol::extension::{login, ExtensionUnavailable, Selection};
use std::os::fd::AsRawFd;

#[test]
fn unavailable_extensions_are_replied_to_before_worker_assignment() {
    fn entry(context: GuardianContext) -> i32 {
        run_with_worker(&context, |_| linux::exit(1)).map_or(2, |()| 0)
    }

    let mut guardian = ForkedGuardian::spawn(entry);
    let request = login::DEFINITION
        .offer(
            login::FeatureSet::MANAGED_LIFETIME.capabilities(),
            login::FeatureSet::EMPTY.into_wire(),
        )
        .unwrap()
        .request(2);
    let (header, payload) = request.encode(guardian.protocol).unwrap();
    let fd = guardian.control.as_raw_fd();
    wire::send(fd, header, &payload, &[]).unwrap();
    let response = wire::receive(fd).unwrap();
    assert!(response.descriptors.is_empty());
    assert_eq!(
        request.decode_selection(guardian.protocol, response.header, &response.payload),
        Ok(Selection::Unavailable(ExtensionUnavailable::Disabled))
    );
    assert!(wire::receive(fd).is_err());
    guardian.wait();
}
