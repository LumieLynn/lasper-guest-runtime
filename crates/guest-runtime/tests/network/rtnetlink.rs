use super::*;

const LINK_INDEX: i32 = 7;
const PEER_INDEX: i32 = 27;
const PEER_NAMESPACE: i32 = 0;
const MAC: [u8; 6] = [0x42, 0x38, 0x44, 0x7e, 0xca, 0x6d];

fn link_message(peer_namespace: Option<i32>) -> ([u8; 96], usize) {
    let mut message = [0; 96];
    message[4..8].copy_from_slice(&LINK_INDEX.to_ne_bytes());
    let mut length = 16;
    attribute(&mut message, &mut length, IFLA_ADDRESS, &MAC);
    attribute(
        &mut message,
        &mut length,
        IFLA_LINK,
        &PEER_INDEX.to_ne_bytes(),
    );
    if let Some(namespace) = peer_namespace {
        attribute(
            &mut message,
            &mut length,
            IFLA_LINK_NETNSID,
            &namespace.to_ne_bytes(),
        );
    }

    let mut info = [0; 16];
    let mut info_length = 0;
    attribute(&mut info, &mut info_length, IFLA_INFO_KIND, b"veth\0");
    attribute(
        &mut message,
        &mut length,
        IFLA_LINKINFO,
        &info[..info_length],
    );
    (message, length)
}

fn attribute(output: &mut [u8], offset: &mut usize, kind: u16, value: &[u8]) {
    let length = value.len() + 4;
    output[*offset..*offset + 2].copy_from_slice(&(length as u16).to_ne_bytes());
    output[*offset + 2..*offset + 4].copy_from_slice(&kind.to_ne_bytes());
    output[*offset + 4..*offset + length].copy_from_slice(value);
    *offset += length.next_multiple_of(4);
}

#[test]
fn missing_peer_namespace_id_does_not_hide_the_veth_identity() {
    let (message, length) = link_message(None);
    let link = Link::parse(&message[..length]).unwrap();

    assert_eq!(link.peer_namespace, None);
    assert_eq!(link.peer, PEER_INDEX);
    assert!(!link.bridged);
}

#[test]
fn cleanup_identity_does_not_depend_on_the_peer_namespace_id() {
    let (known_message, known_length) = link_message(Some(PEER_NAMESPACE));
    let (unknown_message, unknown_length) = link_message(None);
    let known = Link::parse(&known_message[..known_length]).unwrap();
    let unknown = Link::parse(&unknown_message[..unknown_length]).unwrap();

    assert!(known.same_device(unknown));
    assert!(unknown.same_device(known));

    let (different_message, different_length) = link_message(Some(1));
    let different = Link::parse(&different_message[..different_length]).unwrap();
    assert!(known.same_device(different));

    let mut replacement = known;
    replacement.peer += 1;
    assert!(!known.same_device(replacement));
}
