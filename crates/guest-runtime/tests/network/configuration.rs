extern crate std;

use super::*;

use super::super::dhcp::{ClientId, Reply, MAX_PACKET_BYTES};
use crate::linux::uapi::errno::{E2BIG, EEXIST, ETIMEDOUT};
use std::{string::ToString, vec::Vec};

const MAC: [u8; 6] = [0x42, 0x38, 0x44, 0x7e, 0xca, 0x6d];
const XID: u32 = 0x12345678;
const BOOTP_BYTES: usize = 236;
const COOKIE: [u8; 4] = [99, 130, 83, 99];
const LINK_INDEX: i32 = 7;
const LEASED_ADDRESS: Address = Address {
    local: Ipv4Addr::new(192, 0, 2, 43),
    prefix: 24,
    broadcast: Ipv4Addr::new(192, 0, 2, 255),
    link_local: false,
};
const SERVER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const GATEWAY_ROUTE: Route = Route {
    destination: SERVER,
    prefix: 32,
    gateway: UNSPECIFIED,
};
const DEFAULT_ROUTE: Route = Route {
    destination: UNSPECIFIED,
    prefix: 0,
    gateway: SERVER,
};

fn lease(options: &[(u8, &[u8])]) -> Lease {
    let mut packet = [0; MAX_PACKET_BYTES];
    packet[..3].copy_from_slice(&[2, 1, 6]);
    packet[4..8].copy_from_slice(&XID.to_be_bytes());
    packet[16..20].copy_from_slice(&LEASED_ADDRESS.local.octets());
    packet[28..34].copy_from_slice(&MAC);
    packet[BOOTP_BYTES..BOOTP_BYTES + 4].copy_from_slice(&COOKIE);

    let mut fields = &mut packet[BOOTP_BYTES + 4..];
    put(&mut fields, 53, &[5]);
    put(&mut fields, 54, &SERVER.octets());
    put(&mut fields, 1, &[255, 255, 255, 0]);
    put(&mut fields, 51, &60u32.to_be_bytes());

    for &(code, value) in options {
        put(&mut fields, code, value);
    }
    fields[0] = 255;

    Reply::parse(&packet, ClientId::new(MAC, None, None), XID)
        .unwrap()
        .lease(1_000)
        .unwrap()
}

fn put(output: &mut &mut [u8], code: u8, value: &[u8]) {
    let (option, rest) = core::mem::take(output).split_at_mut(value.len() + 2);
    option[0] = code;
    option[1] = value.len() as u8;
    option[2..].copy_from_slice(value);
    *output = rest;
}

#[test]
fn expands_each_route_gateway_within_the_bounded_capacity() {
    let mut route_bytes = [0; 40 * 9];
    for (index, route) in route_bytes.as_chunks_mut::<9>().0.iter_mut().enumerate() {
        let host = index as u8 + 1;
        route.copy_from_slice(&[32, 198, 51, 100, host, 10, 0, 0, host]);
    }
    let lease = lease(&[(121, &route_bytes[..240]), (121, &route_bytes[240..])]);
    let routes = Routes::from_lease(&lease).unwrap();

    assert_eq!(routes.iter().count(), 80);
}

#[test]
fn a_preexisting_kernel_route_is_not_owned_or_removed() {
    let route = Route {
        destination: Ipv4Addr::UNSPECIFIED,
        prefix: 0,
        gateway: Ipv4Addr::new(192, 0, 2, 1),
    };
    let mut routes = Routes::default();
    routes.insert(route, false).unwrap();

    assert_eq!(remember_route(&mut routes, route, Err(EEXIST)), Ok(true));
    assert!(!routes.find(route).unwrap().owned);
    assert!(routes.find(route).unwrap().conflict_reported);
    assert_eq!(remember_route(&mut routes, route, Err(EEXIST)), Ok(false));
    assert_eq!(remember_route(&mut routes, route, Ok(())), Ok(false));
    assert!(routes.find(route).unwrap().owned);
}

#[test]
fn only_successfully_added_routes_are_owned_for_cleanup() {
    let route = Route {
        destination: Ipv4Addr::UNSPECIFIED,
        prefix: 0,
        gateway: Ipv4Addr::new(192, 0, 2, 1),
    };
    let mut routes = Routes::default();
    routes.insert(route, false).unwrap();

    assert_eq!(remember_route(&mut routes, route, Ok(())), Ok(false));
    assert!(routes.find(route).unwrap().owned);
    assert_eq!(remember_route(&mut routes, route, Err(E2BIG)), Err(E2BIG));
}

#[test]
fn a_preexisting_address_is_usable_without_becoming_owned() {
    assert_eq!(address_is_owned(Err(EEXIST), false), Ok(false));
    assert_eq!(address_is_owned(Ok(()), false), Ok(true));
    assert_eq!(address_is_owned(Err(EEXIST), true), Err(EEXIST));
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    CreateAddress(u32),
    ReplaceAddress(u32),
    DeleteAddress,
    AddRoute(Route),
    DeleteRoute(Route),
}

use Change::*;

struct Netlink<'a>(&'a [(Change, Result<(), i32>)]);

impl Netlink<'_> {
    fn expect(&mut self, change: Change) -> Result<(), i32> {
        let ((expected, result), rest) = self
            .0
            .split_first()
            .unwrap_or_else(|| panic!("unexpected netlink change: {change:?}"));
        assert_eq!(&change, expected);
        self.0 = rest;
        *result
    }
}

impl ConfigurationNetlink for Netlink<'_> {
    fn address(
        &mut self,
        index: i32,
        address: Address,
        lifetime: Option<u32>,
        replace: bool,
    ) -> Result<(), i32> {
        assert_eq!((index, address), (LINK_INDEX, LEASED_ADDRESS));
        let change = match (lifetime, replace) {
            (Some(seconds), false) => CreateAddress(seconds),
            (Some(seconds), true) => ReplaceAddress(seconds),
            (None, false) => DeleteAddress,
            (None, true) => panic!("address deletion requested with replace"),
        };
        self.expect(change)
    }

    fn route(&mut self, index: i32, route: Route, source: Ipv4Addr, add: bool) -> Result<(), i32> {
        assert_eq!((index, source), (LINK_INDEX, LEASED_ADDRESS.local));
        self.expect(if add {
            AddRoute(route)
        } else {
            DeleteRoute(route)
        })
    }
}

#[test]
fn renews_and_removes_an_address_created_for_the_lease() {
    let lease = lease(&[(3, &SERVER.octets())]);
    let mut rtnl = Netlink(&[
        (CreateAddress(60), Ok(())),
        (AddRoute(GATEWAY_ROUTE), Ok(())),
        (AddRoute(DEFAULT_ROUTE), Ok(())),
        (ReplaceAddress(59), Ok(())),
        (DeleteRoute(DEFAULT_ROUTE), Ok(())),
        (DeleteRoute(GATEWAY_ROUTE), Ok(())),
        (DeleteAddress, Ok(())),
    ]);
    let mut config = Configuration::default();

    config
        .apply(&mut rtnl, LINK_INDEX, &lease, 1_000, |_| {})
        .unwrap();
    config
        .apply(&mut rtnl, LINK_INDEX, &lease, 2_000, |_| {})
        .unwrap();
    config.clear(&mut rtnl, LINK_INDEX).unwrap();
    config.clear(&mut rtnl, LINK_INDEX).unwrap();
    assert_eq!(rtnl.0, &[]);
}

#[test]
fn renews_the_lease_without_replacing_or_deleting_a_preexisting_address() {
    let lease = lease(&[(3, &SERVER.octets())]);
    let mut rtnl = Netlink(&[
        (CreateAddress(60), Err(EEXIST)),
        (AddRoute(GATEWAY_ROUTE), Err(EEXIST)),
        (AddRoute(DEFAULT_ROUTE), Err(EEXIST)),
        (CreateAddress(59), Err(EEXIST)),
        (AddRoute(GATEWAY_ROUTE), Err(EEXIST)),
        (AddRoute(DEFAULT_ROUTE), Err(EEXIST)),
    ]);
    let mut config = Configuration::default();
    let mut events = Vec::new();

    config
        .apply(&mut rtnl, LINK_INDEX, &lease, 1_000, |message| {
            events.push(message.to_string())
        })
        .unwrap();
    config
        .apply(&mut rtnl, LINK_INDEX, &lease, 2_000, |message| {
            events.push(message.to_string())
        })
        .unwrap();
    config.clear(&mut rtnl, LINK_INDEX).unwrap();
    assert_eq!(
        events,
        [
            "host0 using pre-existing address 192.0.2.43/24 (left in place on DHCPv4 cleanup)",
            "host0 could not install DHCPv4 route 192.0.2.1/32 via 0.0.0.0 because a route already exists (left untouched on DHCPv4 cleanup)",
            "host0 could not install DHCPv4 route 0.0.0.0/0 via 192.0.2.1 because a route already exists (left untouched on DHCPv4 cleanup)",
        ]
    );
    assert_eq!(rtnl.0, &[]);
}

#[test]
fn retries_a_failed_route_deletion_without_deleting_the_address_twice() {
    let lease = lease(&[(3, &SERVER.octets())]);
    let mut rtnl = Netlink(&[
        (CreateAddress(60), Ok(())),
        (AddRoute(GATEWAY_ROUTE), Ok(())),
        (AddRoute(DEFAULT_ROUTE), Ok(())),
        (DeleteRoute(DEFAULT_ROUTE), Err(ETIMEDOUT)),
        (DeleteRoute(GATEWAY_ROUTE), Ok(())),
        (DeleteAddress, Ok(())),
        (DeleteRoute(DEFAULT_ROUTE), Ok(())),
    ]);
    let mut config = Configuration::default();

    config
        .apply(&mut rtnl, LINK_INDEX, &lease, 1_000, |_| {})
        .unwrap();
    assert_eq!(config.clear(&mut rtnl, LINK_INDEX), Err(ETIMEDOUT));
    config.clear(&mut rtnl, LINK_INDEX).unwrap();
    assert_eq!(rtnl.0, &[]);
}

#[test]
fn retries_a_failed_address_deletion_after_routes_are_gone() {
    let lease = lease(&[(3, &SERVER.octets())]);
    let mut rtnl = Netlink(&[
        (CreateAddress(60), Ok(())),
        (AddRoute(GATEWAY_ROUTE), Ok(())),
        (AddRoute(DEFAULT_ROUTE), Ok(())),
        (DeleteRoute(DEFAULT_ROUTE), Ok(())),
        (DeleteRoute(GATEWAY_ROUTE), Ok(())),
        (DeleteAddress, Err(ETIMEDOUT)),
        (DeleteAddress, Err(EADDRNOTAVAIL)),
    ]);
    let mut config = Configuration::default();

    config
        .apply(&mut rtnl, LINK_INDEX, &lease, 1_000, |_| {})
        .unwrap();
    assert_eq!(config.clear(&mut rtnl, LINK_INDEX), Err(ETIMEDOUT));
    config.clear(&mut rtnl, LINK_INDEX).unwrap();
    config.clear(&mut rtnl, LINK_INDEX).unwrap();
    assert_eq!(rtnl.0, &[]);
}
