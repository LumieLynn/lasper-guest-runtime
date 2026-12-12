extern crate std;

use super::*;
use lasper_guest_protocol::managed::{
    self, CommandPreview, ExecutionTimeout, Inspection, InspectionDetails, Launch, Tree,
};
use std::{
    io::{Read, Write},
    os::{fd::IntoRawFd, unix::net::UnixStream},
};

#[test]
fn management_accepts_one_kind_advertisement_before_the_request() {
    let broker = BrokerId::new([1; 16]);
    let mut registry = Registry::new();
    let offer = Request::AdvertiseKinds(ManagedKinds::SUPPORTED);
    for next in [Request::List, offer] {
        let (socket, mut client) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let socket = Descriptor::adopt(socket.into_raw_fd() as isize).unwrap();
        let mut connection = Connection::new(socket, 0);
        client.write_all(&offer.encode()).unwrap();
        assert!(connection.advance(broker, &mut registry));
        let mut ack = [0];
        client.read_exact(&mut ack).unwrap();
        assert_eq!(ack, [KINDS_ACCEPTED]);
        client.write_all(&next.encode()).unwrap();
        assert!(!connection.advance(broker, &mut registry));
        drop(connection);
        let mut header = [0; RESPONSE_HEADER_BYTES];
        if next == Request::List {
            client.read_exact(&mut header).unwrap();
            assert_eq!(managed::decode_response_header(header), Some((broker, 0)));
        } else {
            assert_eq!(client.read(&mut header).unwrap(), 0);
        }
    }
}

#[test]
fn fragmented_request_is_read_before_sending_the_response() {
    let (socket, mut client) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    client.set_nonblocking(true).unwrap();
    let socket = Descriptor::adopt(socket.into_raw_fd() as isize).unwrap();
    let mut connection = Connection::new(socket, 0);
    let mut registry = Registry::new();
    let broker = BrokerId::new([1; 16]);
    let request = Request::List.encode();
    let (first, rest) = request.split_at(5);

    client.write_all(first).unwrap();
    assert!(connection.advance(broker, &mut registry));
    let mut header = [0; RESPONSE_HEADER_BYTES];
    assert_eq!(
        client.read(&mut header).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    client.write_all(rest).unwrap();
    assert!(!connection.advance(broker, &mut registry));
    client.read_exact(&mut header).unwrap();
    assert_eq!(managed::decode_response_header(header), Some((broker, 0)));
}

#[test]
fn inspect_response_includes_timeout_after_command_preview() {
    let broker = BrokerId::new([1; 16]);
    let preparation = lasper_guest_protocol::PreparationId::new([2; 16]);
    let argv = lasper_guest_protocol::CommandArgv::new(&["/bin/sleep", "120"]).unwrap();
    let command = CommandPreview::from_argv(&argv).unwrap();

    for (execution_timeout, launch, tree, primary, reason) in [
        (
            ExecutionTimeout::NotStarted,
            Launch::Preparing,
            Tree::Active,
            None,
            None,
        ),
        (
            ExecutionTimeout::Unbounded,
            Launch::Started,
            Tree::Stopping,
            Some(lasper_guest_protocol::ExitStatus::Exited(0)),
            Some(lasper_guest_protocol::ExitReason::WorkerExited),
        ),
        (
            ExecutionTimeout::AfterMillis(180_500),
            Launch::Started,
            Tree::Stopping,
            None,
            Some(lasper_guest_protocol::ExitReason::ExecutionTimedOut),
        ),
    ] {
        let status = Status {
            preparation,
            kind: lasper_guest_protocol::managed::ManagedKind::DetachedCommand,
            launch,
            primary,
            tree,
            reason,
        };
        let inspection = Inspection {
            status,
            details: InspectionDetails::DetachedCommand {
                command: Some(command),
                execution_timeout,
            },
        };
        let response = Response::inspection(broker, Some(inspection)).unwrap();
        let (header, records) = response.bytes().split_at(RESPONSE_HEADER_BYTES);
        assert_eq!(
            managed::decode_response_header(header.try_into().unwrap()),
            Some((broker, 1))
        );
        assert_eq!(Inspection::decode(records), Some(inspection));
    }
}

#[test]
fn list_response_contains_only_status_records() {
    let broker = BrokerId::new([1; 16]);
    let response = Response::list(broker, &Registry::new(), ManagedKinds::SUPPORTED).unwrap();

    assert_eq!(response.bytes().len(), RESPONSE_HEADER_BYTES);
    assert_eq!(
        managed::decode_response_header(response.bytes().try_into().unwrap()),
        Some((broker, 0))
    );
}
