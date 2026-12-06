use super::*;

const MAC: [u8; 6] = [0x42, 0x38, 0x44, 0x7e, 0xca, 0x6d];
const XID: u32 = 0x12345678;
const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 43);
const ROUTER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

fn id() -> ClientId {
    ClientId::new(
        MAC,
        None,
        Some(core::array::from_fn(|index| index as u8 + 1)),
    )
}

fn ack(options: &[(u8, &[u8])]) -> [u8; MAX_PACKET_BYTES] {
    ack_with_defaults(true, true, options)
}

fn ack_with_defaults(
    include_mask: bool,
    include_lifetime: bool,
    options: &[(u8, &[u8])],
) -> [u8; MAX_PACKET_BYTES] {
    ack_with_address(ADDRESS, include_mask, include_lifetime, options)
}

fn ack_with_address(
    address: Ipv4Addr,
    include_mask: bool,
    include_lifetime: bool,
    options: &[(u8, &[u8])],
) -> [u8; MAX_PACKET_BYTES] {
    let mut packet = [0; MAX_PACKET_BYTES];
    packet[..3].copy_from_slice(&[2, 1, 6]);
    packet[4..8].copy_from_slice(&XID.to_be_bytes());
    packet[16..20].copy_from_slice(&address.octets());
    packet[28..34].copy_from_slice(&MAC);
    packet[BOOTP_BYTES..BOOTP_BYTES + 4].copy_from_slice(&COOKIE);
    let mut fields = &mut packet[BOOTP_BYTES + 4..];
    for (code, value) in [(53, &[5][..]), (54, &ROUTER.octets()[..])] {
        put(&mut fields, code, value);
    }
    if include_mask {
        put(&mut fields, 1, &[255, 255, 255, 0]);
    }
    if include_lifetime {
        put(&mut fields, 51, &8u32.to_be_bytes());
    }
    for &(code, value) in options {
        put(&mut fields, code, value);
    }
    fields[0] = 255;
    packet
}

fn lease(packet: &[u8]) -> Lease {
    Reply::parse(packet, id(), XID)
        .unwrap()
        .lease(1_000)
        .unwrap()
}

#[test]
fn request_encodes_the_transaction_seconds_supplied_by_the_client() {
    let request = Request {
        message: Message::Request,
        xid: XID,
        secs: 42,
        address: UNSPECIFIED,
        requested: Some(ADDRESS),
        server: Some(ROUTER),
        broadcast: true,
    };
    let mut packet = [0; MESSAGE_BYTES];
    let length = request.encode(id(), b"guest", &mut packet);
    assert_eq!(u16::from_be_bytes(packet[8..10].try_into().unwrap()), 42);
    assert!(length <= packet.len());
}

#[test]
fn transaction_seconds_follow_elapsed_client_time_with_networkd_floor() {
    assert_eq!(elapsed_secs(100, 100), 1);
    assert_eq!(elapsed_secs(100, 1_999), 1);
    assert_eq!(elapsed_secs(100, 2_100), 2);
    assert_eq!(elapsed_secs(2_000, 1_000), 1);
    assert_eq!(elapsed_secs(0, u64::MAX), u16::MAX);
}

#[test]
fn concatenates_split_options_before_interpreting_their_fields() {
    let identifier = id();
    let client_id = identifier.identifier();
    let packet = ack_with_defaults(
        false,
        false,
        &[
            (1, &[255, 255]),
            (1, &[255, 255]),
            (51, &[0, 0]),
            (51, &[0, 12]),
            (12, b"guest-"),
            (12, b"host"),
            (42, &[192, 0]),
            (42, &[2, 123]),
            (61, &client_id[..7]),
            (61, &client_id[7..]),
            (101, b"Etc/"),
            (101, b"UTC"),
        ],
    );

    let lease = lease(&packet);
    assert_eq!(lease.prefix, 32);
    assert_eq!(lease.expires_at, 13_000);
    assert_eq!(lease.hostname.bytes(), b"guest-host");
    assert_eq!(lease.ntp[0], Ipv4Addr::new(192, 0, 2, 123));
    assert_eq!(lease.timezone.bytes(), b"Etc/UTC");
}

#[test]
fn retains_ntp_servers_beyond_the_previous_fixed_limit() {
    let mut ntp = [0; 12 * 4];
    for (index, address) in ntp.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        address.copy_from_slice(&[192, 0, 2, index as u8 + 1]);
    }
    let packet = ack(&[(42, &ntp[..24]), (42, &ntp[24..])]);

    assert_eq!(lease(&packet).ntp[11], Ipv4Addr::new(192, 0, 2, 12));
}

#[test]
fn matches_networkd_duid_en_fixture_and_has_stable_mac_fallback() {
    assert_eq!(
        &id().identifier()[5..],
        &[0, 2, 0, 0, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2]
    );
    let fallback = ClientId::new(MAC, None, None);
    assert_eq!(&fallback.identifier()[5..9], &[0, 3, 0, 1]);
    assert_eq!(&fallback.identifier()[9..], &MAC);
}

#[test]
fn classless_routes_take_precedence_and_concatenate_overloaded_options() {
    let mut packet = ack(&[
        (3, &[192, 0, 2, 254]),
        (33, &[198, 51, 100, 0, 192, 0, 2, 254]),
        (52, &[3]),
        (12, b"guest"),
        (121, &[0, 192]),
    ]);
    let mut file = &mut packet[108..236];
    put(&mut file, 121, &[0]);
    put(&mut file, 12, b".");
    file[0] = 255;
    let mut sname = &mut packet[44..108];
    put(&mut sname, 12, b"test");
    put(&mut sname, 121, &[2, 1]);
    sname[0] = 255;
    let lease = lease(&packet);
    assert_eq!(
        lease.routes(),
        &[Route {
            destination: UNSPECIFIED,
            prefix: 0,
            gateway: ROUTER
        }]
    );
    assert_eq!(lease.broadcast, Ipv4Addr::new(192, 0, 2, 255));
    assert_eq!(lease.hostname.bytes(), b"guest.test");
}

#[test]
fn malformed_classless_routes_fall_back_to_private_classless_routes() {
    let packet = ack(&[
        (3, &[192, 0, 2, 254]),
        (121, &[33]),
        (249, &[24, 203, 0, 113, 192, 0, 2, 2]),
    ]);

    assert_eq!(
        lease(&packet).routes(),
        &[Route {
            destination: Ipv4Addr::new(203, 0, 113, 0),
            prefix: 24,
            gateway: Ipv4Addr::new(192, 0, 2, 2),
        }]
    );
}

#[test]
fn malformed_classless_routes_fall_back_to_legacy_routes_and_router() {
    let packet = ack(&[
        (3, &[192, 0, 2, 254]),
        (33, &[198, 51, 100, 0, 192, 0, 2, 2]),
        (121, &[33]),
    ]);

    assert_eq!(
        lease(&packet).routes(),
        &[
            Route {
                destination: Ipv4Addr::new(198, 51, 100, 0),
                prefix: 24,
                gateway: Ipv4Addr::new(192, 0, 2, 2),
            },
            Route {
                destination: UNSPECIFIED,
                prefix: 0,
                gateway: Ipv4Addr::new(192, 0, 2, 254),
            },
        ]
    );
}

#[test]
fn legacy_static_routes_can_coexist_with_a_router() {
    let packet = ack(&[
        (3, &[0, 0, 0, 0, 192, 0, 2, 1]),
        (33, &[198, 51, 100, 12, 192, 0, 2, 2]),
    ]);
    let lease = lease(&packet);
    assert_eq!(
        lease.routes(),
        &[
            Route {
                destination: Ipv4Addr::new(198, 51, 100, 0),
                prefix: 24,
                gateway: Ipv4Addr::new(192, 0, 2, 2)
            },
            Route {
                destination: UNSPECIFIED,
                prefix: 0,
                gateway: ROUTER
            },
        ]
    );
}

#[test]
fn accepts_classless_route_options_larger_than_the_old_fixed_limit() {
    let mut routes = [0; 40 * 9];
    for (host, route) in routes.as_chunks_mut::<9>().0.iter_mut().enumerate() {
        route.copy_from_slice(&[32, 198, 51, 100, host as u8 + 1, 10, 0, 0, host as u8 + 1]);
    }
    let options = [(121, &routes[..240]), (121, &routes[240..])];
    let packet = ack(&options);
    let lease = lease(&packet);

    assert_eq!(lease.routes().len(), 40);
}

#[test]
fn invalid_lease_timers_fall_back_and_metadata_cannot_inject_lines() {
    let packet = ack(&[
        (58, &7u32.to_be_bytes()),
        (59, &5u32.to_be_bytes()),
        (12, b"host\nFAKE=1"),
        (101, b"America/Phoenix"),
    ]);
    let lease = lease(&packet);
    assert_eq!(
        (lease.renew_at, lease.rebind_at, lease.expires_at),
        (5_000, 6_000, 9_000)
    );
    assert!(lease.hostname.bytes().is_empty());
    assert_eq!(lease.timezone.bytes(), b"America/Phoenix");
}

#[test]
fn malformed_optional_timer_lengths_use_the_default_schedule() {
    let packet = ack(&[(58, &[0, 2]), (59, &[0, 0, 0, 4, 5])]);
    let lease = lease(&packet);
    assert_eq!(
        (lease.renew_at, lease.rebind_at, lease.expires_at),
        (5_000, 8_000, 9_000)
    );
}

#[test]
fn timer_ordering_follows_networkd_fallback_sequence() {
    let packet = ack(&[(58, &7u32.to_be_bytes()), (59, &6u32.to_be_bytes())]);
    let lease = lease(&packet);

    assert_eq!((lease.renew_at, lease.rebind_at), (5_000, 7_000));
}

#[test]
fn missing_or_malformed_subnet_mask_uses_the_classful_default() {
    for (address, expected_prefix) in [
        (Ipv4Addr::new(10, 0, 0, 2), 8),
        (Ipv4Addr::new(172, 16, 2, 4), 16),
        (ADDRESS, 24),
    ] {
        let packet = ack_with_address(address, false, true, &[]);
        assert_eq!(lease(&packet).prefix, expected_prefix);

        let packet = ack_with_address(address, false, true, &[(1, &[255, 255, 0])]);
        assert_eq!(lease(&packet).prefix, expected_prefix);
    }
}

#[test]
fn rejects_truncated_and_mismatched_replies_and_invalid_route_prefix() {
    let packet = ack(&[(121, &[33, 0, 0, 0, 0, 0, 0, 0, 0])]);
    for length in 0..BOOTP_BYTES + 4 {
        assert!(Reply::parse(&packet[..length], id(), XID).is_none());
    }
    assert!(Reply::parse(&packet, id(), XID + 1).is_none());
    assert!(Reply::parse(&packet, ClientId::new([1; 6], None, None), XID).is_none());
    assert!(Reply::parse(&packet, id(), XID)
        .unwrap()
        .lease(0)
        .unwrap()
        .routes()
        .is_empty());
}
