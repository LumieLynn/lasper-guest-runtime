use lasper_guest_protocol::extension::{ExtensionOffer, Selection};
use lasper_guest_protocol::managed::{
    self, ExecutionId, Inspection, InspectionDetails, Request, Status,
};
use lasper_guest_protocol::{
    BrokerId, ControlLimits, FeatureSet, GuestIdentityReply, HelloOffer, HelloRequest,
    NegotiatedProtocol, PrepareReadyFrame, PrepareRequest, MAX_IDENTITY_MESSAGE_BYTES,
};
use std::{
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixDatagram, UnixStream},
    },
    path::Path,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(4);

pub(super) fn select_extension(
    root: &Path,
    offer: ExtensionOffer,
) -> (UnixStream, BrokerId, NegotiatedProtocol, Selection) {
    let mut stream = connect(root, "guest-exec.sock");
    let request = HelloRequest::from_offer(
        HelloOffer::local(ControlLimits::CURRENT).with_extension_negotiation(),
        FeatureSet::WORKER_PIDFD,
    )
    .unwrap();
    let (broker, protocol) = super::client::exchange_hello(&mut stream, request);
    let request = offer.request(2);
    let (header, payload) = request.encode(protocol).unwrap();
    super::wire::send(stream.as_raw_fd(), header, &payload, &[]).unwrap();
    let frame = super::wire::receive(stream.as_raw_fd()).unwrap();
    assert!(frame.descriptors.is_empty());
    let selection = request
        .decode_selection(protocol, frame.header, &frame.payload)
        .unwrap();
    (stream, broker, protocol, selection)
}

pub(super) fn exchange_identity(
    identity: &UnixDatagram,
    protocol: NegotiatedProtocol,
    ready: &PrepareReadyFrame,
    request: &PrepareRequest<'_>,
) -> GuestIdentityReply {
    identity.set_read_timeout(Some(TIMEOUT)).unwrap();
    let challenge = ready.identity_challenge([7; 32]);
    let profile = protocol.profile();
    let mut packet = [0; MAX_IDENTITY_MESSAGE_BYTES];
    let length = profile
        .encode_identity_challenge(challenge, &mut packet)
        .unwrap();
    identity.send(&packet[..length]).unwrap();
    let length = identity.recv(&mut packet).unwrap();
    profile
        .decode_identity_reply(&packet[..length], challenge, request)
        .unwrap()
}

pub(super) fn list(root: &Path, id: ExecutionId) -> Status {
    let (mut stream, count) = manage(root, id.broker, Request::List);
    (0..count)
        .map(|_| read_status(&mut stream))
        .find(|status| status.preparation == id.preparation)
        .unwrap()
}

pub(super) fn inspect(root: &Path, id: ExecutionId, details: InspectionDetails) -> Status {
    let (mut stream, count) = manage(root, id.broker, Request::Inspect(id));
    assert_eq!(count, 1);
    let mut bytes = [0; managed::STATUS_BYTES];
    stream.read_exact(&mut bytes).unwrap();
    let inspection = Inspection::decode(&bytes).unwrap();
    assert_eq!(inspection.status.preparation, id.preparation);
    assert_eq!(inspection.details, details);
    inspection.status
}

pub(super) fn wait_for(message: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "{message}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn manage(root: &Path, broker: BrokerId, request: Request) -> (UnixStream, usize) {
    let mut stream = connect(
        root,
        lasper_guest_protocol::endpoint::MANAGEMENT_SOCKET_NAME_STR,
    );
    let offer = Request::AdvertiseKinds(managed::ManagedKinds::SUPPORTED);
    stream.write_all(&offer.encode()).unwrap();
    let mut ack = [0];
    stream.read_exact(&mut ack).unwrap();
    assert_eq!(ack, [managed::KINDS_ACCEPTED]);
    stream.write_all(&request.encode()).unwrap();
    let mut bytes = [0; managed::RESPONSE_HEADER_BYTES];
    stream.read_exact(&mut bytes).unwrap();
    let (actual_broker, count) = managed::decode_response_header(bytes).unwrap();
    assert_eq!(broker, actual_broker);
    (stream, count)
}

pub(super) fn read_status(stream: &mut UnixStream) -> Status {
    let mut bytes = [0; managed::STATUS_BYTES];
    stream.read_exact(&mut bytes).unwrap();
    Status::decode(bytes).unwrap()
}

fn connect(root: &Path, socket: &str) -> UnixStream {
    let stream = UnixStream::connect(root.join("var/opt/lasper").join(socket)).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    stream
}
