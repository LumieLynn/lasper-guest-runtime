//! Tracks addresses and routes applied for the DHCP lease and IPv4LL fallback.

use core::{fmt, net::Ipv4Addr};

use crate::linux::uapi::errno::{E2BIG, EADDRNOTAVAIL, EEXIST, ENODEV, ENOENT, ESRCH};

use super::dhcp::{Lease, Route, MAX_NTP_SERVERS, MAX_ROUTES, UNSPECIFIED};
use super::rtnetlink::{Address, RouteSocket};

const MAX_CONFIG_ROUTES: usize = MAX_ROUTES * 2 + MAX_NTP_SERVERS;

#[derive(Default)]
pub(super) struct Configuration {
    address: Option<Address>,
    owns_address: bool,
    address_conflict_reported: bool,
    routes: Routes,
    link_local: Option<Address>,
}

impl Configuration {
    pub(super) fn apply(
        &mut self,
        rtnl: &mut impl ConfigurationNetlink,
        index: i32,
        lease: &Lease,
        now: u64,
        mut event: impl FnMut(fmt::Arguments<'_>),
    ) -> Result<(), i32> {
        let address = Address {
            local: lease.address,
            prefix: lease.prefix,
            broadcast: lease.broadcast,
            link_local: false,
        };
        let lifetime = if lease.expires_at == u64::MAX {
            u32::MAX
        } else {
            lease
                .expires_at
                .saturating_sub(now)
                .div_ceil(1_000)
                .clamp(1, u64::from(u32::MAX - 1)) as u32
        };
        let desired = Routes::from_lease(lease)?;
        let renew = self
            .address
            .is_some_and(|old| (old.local, old.prefix) == (address.local, address.prefix));
        if !renew {
            self.remove_lease(rtnl, index)?;
            self.address_conflict_reported = false;
        }
        let replace = renew && self.owns_address;
        self.address = Some(address);
        if !replace {
            self.owns_address = false;
        }
        let result = rtnl.address(index, address, Some(lifetime), replace);
        self.owns_address = address_is_owned(result, replace)?;
        if !self.owns_address && !self.address_conflict_reported {
            event(format_args!(
                "host0 using pre-existing address {}/{} (left in place on DHCPv4 cleanup)",
                address.local, address.prefix
            ));
            self.address_conflict_reported = true;
        } else if self.owns_address {
            self.address_conflict_reported = false;
        }

        // Delete changed routes before adding their successors. Direct routes
        // to gateways are inserted before routes that depend on them.
        for slot in self.routes.0.iter_mut().rev() {
            if let Some(entry) = *slot {
                if desired.find(entry.route).is_none() {
                    if entry.owned {
                        tolerate_missing(rtnl.route(index, entry.route, address.local, false))?;
                    }
                    *slot = None;
                }
            }
        }
        for route in desired.iter() {
            if self.routes.find(route).is_some_and(|entry| entry.owned) {
                continue;
            }
            if remember_route(
                &mut self.routes,
                route,
                rtnl.route(index, route, address.local, true),
            )? {
                event(format_args!(
                    "host0 could not install DHCPv4 route {}/{} via {} because a route already exists (left untouched on DHCPv4 cleanup)",
                    route.destination, route.prefix, route.gateway
                ));
            }
        }
        self.remove_link_local(rtnl, index)
    }

    pub(super) fn remove_lease(
        &mut self,
        rtnl: &mut impl ConfigurationNetlink,
        index: i32,
    ) -> Result<(), i32> {
        let Some(address) = self.address else {
            return Ok(());
        };
        let mut error = None;
        for slot in self.routes.0.iter_mut().rev() {
            let Some(entry) = *slot else {
                continue;
            };
            if entry.owned {
                if let Err(errno) =
                    tolerate_missing(rtnl.route(index, entry.route, address.local, false))
                {
                    error.get_or_insert(errno);
                    continue;
                }
            }
            *slot = None;
        }
        // Keep the address as the source for any routes still awaiting cleanup.
        // Address removal proceeds even when a route deletion failed.
        if self.owns_address {
            match tolerate_missing(rtnl.address(index, address, None, false)) {
                Ok(()) => self.owns_address = false,
                Err(errno) => {
                    error.get_or_insert(errno);
                }
            }
        }
        if error.is_none() {
            self.address = None;
        }
        error.map_or(Ok(()), Err)
    }

    pub(super) fn add_link_local(
        &mut self,
        rtnl: &mut impl ConfigurationNetlink,
        index: i32,
        local: Ipv4Addr,
    ) -> Result<(), i32> {
        let address = Address {
            local,
            prefix: 16,
            broadcast: Ipv4Addr::new(169, 254, 255, 255),
            link_local: true,
        };
        rtnl.address(index, address, Some(u32::MAX), false)?;
        self.link_local = Some(address);
        Ok(())
    }

    pub(super) fn remove_link_local(
        &mut self,
        rtnl: &mut impl ConfigurationNetlink,
        index: i32,
    ) -> Result<(), i32> {
        if let Some(address) = self.link_local {
            tolerate_missing(rtnl.address(index, address, None, false))?;
            self.link_local = None;
        }
        Ok(())
    }

    pub(super) fn clear(
        &mut self,
        rtnl: &mut impl ConfigurationNetlink,
        index: i32,
    ) -> Result<(), i32> {
        // Attempt both cleanups and preserve any lease cleanup error.
        let lease = self.remove_lease(rtnl, index);
        let link_local = self.remove_link_local(rtnl, index);
        match lease {
            Err(errno) => Err(errno),
            Ok(()) => link_local,
        }
    }

    pub(super) fn forget(&mut self) {
        self.address = None;
        self.owns_address = false;
        self.address_conflict_reported = false;
        self.routes.0.fill(None);
        self.link_local = None;
    }
}

pub(super) trait ConfigurationNetlink {
    fn address(
        &mut self,
        index: i32,
        address: Address,
        lifetime: Option<u32>,
        replace: bool,
    ) -> Result<(), i32>;

    fn route(&mut self, index: i32, route: Route, source: Ipv4Addr, add: bool) -> Result<(), i32>;
}

impl ConfigurationNetlink for RouteSocket {
    fn address(
        &mut self,
        index: i32,
        address: Address,
        lifetime: Option<u32>,
        replace: bool,
    ) -> Result<(), i32> {
        RouteSocket::address(self, index, address, lifetime, replace)
    }

    fn route(&mut self, index: i32, route: Route, source: Ipv4Addr, add: bool) -> Result<(), i32> {
        RouteSocket::route(self, index, route, source, add)
    }
}

#[derive(Clone, Copy)]
struct RouteEntry {
    route: Route,
    owned: bool,
    conflict_reported: bool,
}

struct Routes([Option<RouteEntry>; MAX_CONFIG_ROUTES]);

impl Default for Routes {
    fn default() -> Self {
        Self([None; MAX_CONFIG_ROUTES])
    }
}

impl Routes {
    fn from_lease(lease: &Lease) -> Result<Self, i32> {
        let mut routes = Self::default();
        for route in lease.routes() {
            if route.gateway != UNSPECIFIED && route.gateway != lease.address {
                routes.insert(
                    Route {
                        destination: route.gateway,
                        prefix: 32,
                        gateway: UNSPECIFIED,
                    },
                    false,
                )?;
            }
        }
        for route in lease.routes() {
            if route.gateway == UNSPECIFIED
                && route.prefix == lease.prefix
                && prefix_contains(lease.address, lease.prefix, route.destination)
            {
                // RTM_NEWADDR already installed this connected prefix route.
                continue;
            }
            routes.insert(
                Route {
                    gateway: if route.gateway == lease.address {
                        UNSPECIFIED
                    } else {
                        route.gateway
                    },
                    ..*route
                },
                false,
            )?;
        }
        for server in lease
            .ntp
            .iter()
            .copied()
            .filter(|address| !address.is_unspecified())
        {
            if let Some(gateway) = gateway_for(lease, server) {
                if routes
                    .iter()
                    .any(|route| route.destination == server && route.prefix == 32)
                {
                    continue;
                }
                routes.insert(
                    Route {
                        destination: server,
                        prefix: 32,
                        gateway,
                    },
                    false,
                )?;
            }
        }
        Ok(routes)
    }

    fn iter(&self) -> impl Iterator<Item = Route> + '_ {
        self.0.iter().flatten().map(|entry| entry.route)
    }

    fn find(&self, route: Route) -> Option<&RouteEntry> {
        self.0.iter().flatten().find(|entry| entry.route == route)
    }

    fn insert(&mut self, route: Route, owned: bool) -> Result<(), i32> {
        if let Some(entry) = self
            .0
            .iter_mut()
            .flatten()
            .find(|entry| entry.route == route)
        {
            entry.owned |= owned;
            return Ok(());
        }
        *self.0.iter_mut().find(|slot| slot.is_none()).ok_or(E2BIG)? = Some(RouteEntry {
            route,
            owned,
            conflict_reported: false,
        });
        Ok(())
    }
}

fn gateway_for(lease: &Lease, address: Ipv4Addr) -> Option<Ipv4Addr> {
    let route = lease
        .routes()
        .iter()
        .filter(|route| prefix_contains(route.destination, route.prefix, address))
        .max_by_key(|route| route.prefix);
    if prefix_contains(lease.address, lease.prefix, address)
        && route.is_none_or(|route| route.prefix <= lease.prefix)
    {
        return Some(UNSPECIFIED);
    }
    route.map(|route| {
        if route.gateway == address || route.gateway == lease.address {
            UNSPECIFIED
        } else {
            route.gateway
        }
    })
}

fn prefix_contains(network: Ipv4Addr, prefix: u8, address: Ipv4Addr) -> bool {
    let mask = u32::MAX.checked_shl(u32::from(32 - prefix)).unwrap_or(0);
    (network.to_bits() ^ address.to_bits()) & mask == 0
}

fn tolerate_missing(result: Result<(), i32>) -> Result<(), i32> {
    match result {
        Err(EADDRNOTAVAIL | ENODEV | ENOENT | ESRCH) => Ok(()),
        result => result,
    }
}

// Report each route conflict once while allowing later renewals to retry it.
fn remember_route(routes: &mut Routes, route: Route, result: Result<(), i32>) -> Result<bool, i32> {
    match result {
        Ok(()) => {
            routes.insert(route, true)?;
            Ok(false)
        }
        // Remember the conflict for diagnostics while leaving it out of cleanup.
        Err(EEXIST) => {
            routes.insert(route, false)?;
            let entry = routes
                .0
                .iter_mut()
                .flatten()
                .find(|entry| entry.route == route)
                .expect("route was just inserted or already present");
            let report = !entry.conflict_reported;
            entry.conflict_reported = true;
            Ok(report)
        }
        Err(errno) => Err(errno),
    }
}

fn address_is_owned(result: Result<(), i32>, replace: bool) -> Result<bool, i32> {
    match result {
        Ok(()) => Ok(true),
        // Use an existing address for this lease while leaving its cleanup to
        // whichever guest network manager installed it.
        Err(EEXIST) if !replace => Ok(false),
        Err(errno) => Err(errno),
    }
}

#[cfg(test)]
#[path = "../../tests/network/configuration.rs"]
mod tests;
