extern crate std;

use super::*;
use lasper_guest_protocol::managed::{
    self, CommandPreview, ExecutionTimeout, Launch, Tree, COMMAND_PREVIEW_HEADER_BYTES,
};
use std::{
    io::{Read, Write},
    os::{fd::IntoRawFd, unix::net::UnixStream},
};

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

    for (execution_timeout, launch) in [
        (ExecutionTimeout::NotStarted, Launch::Preparing),
        (ExecutionTimeout::Unbounded, Launch::Started),
        (ExecutionTimeout::AfterMillis(180_500), Launch::Started),
    ] {
        let status = Status {
            preparation,
            launch,
            primary: None,
            tree: Tree::Active,
        };
        let response = Response::inspection(
            broker,
            Some(Inspection {
                status,
                command: Some(command),
                execution_timeout,
            }),
        )
        .unwrap();
        let (header, records) = response.bytes().split_at(RESPONSE_HEADER_BYTES);
        assert_eq!(
            managed::decode_response_header(header.try_into().unwrap()),
            Some((broker, 1))
        );
        let (encoded_status, details) = records.split_at(STATUS_BYTES);
        assert_eq!(
            Status::decode(encoded_status.try_into().unwrap()),
            Some(status)
        );
        let command_length = COMMAND_PREVIEW_HEADER_BYTES + command.as_bytes().len();
        let (encoded_command, encoded_timeout) = details.split_at(command_length);
        assert_eq!(CommandPreview::decode(encoded_command), Some(command));
        assert_eq!(
            ExecutionTimeout::decode(encoded_timeout.try_into().unwrap()),
            Some(execution_timeout)
        );
    }
}

#[test]
fn list_response_contains_only_status_records() {
    let broker = BrokerId::new([1; 16]);
    let response = Response::list(broker, &Registry::new()).unwrap();

    assert_eq!(response.bytes().len(), RESPONSE_HEADER_BYTES);
    assert_eq!(
        managed::decode_response_header(response.bytes().try_into().unwrap()),
        Some((broker, 0))
    );
}
