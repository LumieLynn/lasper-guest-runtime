# IPv4 on `host0`

With `VirtualEthernet=yes` (or `-n`), `systemd-nspawn` creates a virtual Ethernet pair. One end normally appears as `ve-<machine>` on the host and the other as `host0` in the guest. Creating the pair gives the guest a link. It still needs an address and routes before it can reach other networks.

## How systemd containers configure the link

When `systemd-networkd` runs on both ends and its supplied network files match, the two instances cooperate. The following examples use the files shipped with systemd 259.

| Where | Matching network file | What happens |
| --- | --- | --- |
| Host | [80-container-ve.network](https://github.com/systemd/systemd/blob/v259/network/80-container-ve.network) | `networkd` assigns the host end an address from a free `/28` subnet, serves DHCPv4 on the link and enables IP masquerading. |
| Guest | [80-container-host0.network](https://github.com/systemd/systemd/blob/v259/network/80-container-host0.network) | `networkd` brings up `host0`, requests a lease and configures the guest address and routes. |

A minimal guest may have no DHCP client, or its init scripts may look for `eth0`. In either case the host can be ready to offer a lease while nothing inside the container requests one.

The optional `network-ipv4` build fills in the guest side of this setup. Its broker starts a separate process modeled on the IPv4 setup in `80-container-host0.network`. That file also explains why the client does more than acquire an address.

```ini
[Match]
Kind=veth
Name=host0
Virtualization=container

[Network]
DHCP=yes
LinkLocalAddressing=yes
LLDP=yes
EmitLLDP=customer-bridge

[DHCP]
UseTimezone=yes
```

The client implements DHCPv4, IPv4 link-local fallback, LLDP neighbor discovery and the DHCP timezone option directly. It does not read `.network` files, configure IPv6 or manage other interfaces. The host configuration still determines which addresses, routes and other options the DHCP server offers.

If the guest already manages `host0`, leave the built-in client disabled or exclude `host0` from the guest manager. Two clients can acquire different leases and install competing routes on the same link.

## Building and enabling `network-ipv4`

Choose the [release archive](getting-started.md#from-a-release-archive) ending in `-network-ipv4.tar.gz` for your architecture. If you also need managed PAM shells, choose `-pam-shell-network-ipv4.tar.gz`. For a source build, see [Building the binaries](development.md#building-the-binaries).

The broker starts its IPv4 client only when the build includes `network-ipv4` and the environment contains `container=systemd-nspawn`. The [runtime entry](runtime.md#starting-modes) determines how to enable the client.

- The automatic wrapper enables IPv4 by default. Set `Environment=LASPER_GUEST_NETWORK_IPV4=0` under `[Exec]` to disable it. If set, only the value `1` enables it.
- Direct `--broker` and explicit `wrap` require the `--network-ipv4` flag, including when wrapping `/sbin/init`. The flag overrides `LASPER_GUEST_NETWORK_IPV4=0`.

```ini
# Boot=no direct broker
Parameters=/opt/lasper/guest-runtime --broker /var/opt/lasper --network-ipv4

# Boot=no explicit wrapper
Parameters=/opt/lasper/guest-runtime wrap --network-ipv4 -- /absolute/guest/program arg1 arg2
```

Use only the `Parameters=` line for your startup mode under `[Exec]`. With the automatic wrapper, `Parameters=` goes to the guest's `/sbin/init`.

## Configuring `systemd-nspawn`

Add the following settings to the [runtime configuration](runtime.md#starting-modes) for a private `veth` pair and a host running `systemd-resolved`.

```ini
[Exec]
PrivateUsers=yes
ResolvConf=bind-uplink

[Network]
VirtualEthernet=yes
```

### Check the host end

After starting the container, check which configuration applies to the host interface. For a machine named `lasper-test` using the default interface name, run this on the host.

```sh
networkctl status ve-lasper-test
```

If the host runs `systemd-networkd`, check the `Network File` and the IPv4 address. An earlier matching file can override `80-container-ve.network`. If another manager controls the link, arrange for a DHCPv4 server on that link and configure forwarding and any necessary masquerading on the host. The guest client cannot supply these services.

### Give the guest a reachable DNS server

The client leaves `/etc/resolv.conf` to `systemd-nspawn` or the guest. If the host uses the `systemd-resolved` stub at `127.0.0.53`, copying that address into the guest would send queries to the guest's own loopback interface. `ResolvConf=bind-uplink` mounts `/run/systemd/resolve/resolv.conf` so the guest can query upstream servers directly. Use `ResolvConf=bind-host` if the host's `/etc/resolv.conf` already lists servers reachable from the guest.

### Network namespace verification (`PrivateUsers=no` and `NamespacePath=`)

Changing addresses and routes affects every process sharing a network namespace. Before bringing up `host0`, the child checks that the guest has a separate network namespace. With `PrivateUsers=yes` and `VirtualEthernet=yes`, the guest's mapped user namespace normally owns its network namespace. The child verifies this with `NS_GET_USERNS`.

With `PrivateUsers=no` or an externally supplied `NamespacePath=`, the ownership check may be insufficient. Run the following in the host network namespace from which you launch the container.

```sh
stat -Lc %i /proc/self/ns/net
```

Set `Environment=LASPER_GUEST_HOST_NETNS=<INODE>` under `[Exec]`, replacing `<INODE>` with that decimal value. The child compares it with the guest's network namespace inode. Equal values cause it to skip configuration. Different values establish separation from the launch namespace, but other containers may still share the external namespace. Leave the client disabled if another manager already configures it.

The namespace check grants no privileges. The child needs `CAP_NET_ADMIN` to change the link, addresses and routes, and `CAP_NET_RAW` to open packet sockets. A namespace refusal (`EACCES`) produces `STATE=skipped`. Permission errors during link or socket setup appear separately in the [diagnostics](#runtime-files-and-diagnostics).

## How the client manages `host0`

The broker starts the network child after binding its socket and, for a wrapper, confirming the `execve` handoff. Host commands use a Unix socket, so a successful `exec` tells you the broker is ready even while the guest is still waiting for a lease.

### Link detection and neighbor discovery

The child subscribes to `rtnetlink` notifications and rechecks the link every two seconds in case it misses an event. It brings up a `veth` named `host0` only if the guest interface has no master, such as a bridge. If the kernel omits `IFLA_LINK_NETNSID`, the child logs the missing peer namespace ID and tracks the device by its local interface index and hardware identity.

Once the link has carrier (`IFF_LOWER_UP`), DHCPv4 and LLDP can run independently. LLDP lets the host discover its peer before the guest has an IPv4 address. Following `EmitLLDP=customer-bridge`, the client sends customer-bridge announcements in a short initial burst and then every 30 seconds with a 120-second TTL. It tracks up to 16 neighbors.

### Requesting and renewing a lease

A DHCP server can use the client identifier to recognize a returning guest. The client follows `networkd`'s identifier format for `veth`. It derives the IAID from a persistent interface name when available, otherwise from the MAC address. It pairs this with a DUID-EN derived from `/etc/machine-id` or `/var/lib/dbus/machine-id`. Without a usable machine ID it falls back to a MAC-based DUID-LL.

1. In `selecting`, the client broadcasts DHCPDISCOVER with Rapid Commit. A server that supports it can acknowledge the lease immediately. On receiving an offer, the client enters `requesting` and asks for the offered address. A packet socket lets it receive replies addressed directly to its MAC before the IPv4 address is installed.
2. Before entering `bound`, the client applies the lease. It gives newly installed addresses a kernel lifetime matching the lease and adds routes in the main table (`RTPROT_DHCP`, metric `1024`). It then sends a best-effort ARP announcement if the address changed. An existing address or conflicting route can remain in place, so check the kernel routing table if a bound guest has no connectivity.
3. For a finite lease, the client contacts the server directly at T1 (`renewing`). If renewal has not succeeded by T2, it broadcasts the request (`rebinding`). The default timers are one half and seven eighths of the lease lifetime. The transaction ID stays the same and the `secs` field keeps counting from the start of discovery. A renewal acknowledgment can supply a different server identifier. On expiry the client removes its lease configuration and resumes discovery.

The client prefers valid classless routes from option 121, then option 249. It uses the legacy static route and router options only when neither supplies a valid classless route list. If the guest needs a default route, include it in the classless list.

### When DHCP takes longer than expected

After three attempts in `selecting`, the client starts RFC 3927 ARP probing for a free address in `169.254.0.0/16`. It defends the address against conflicts and uses route metric `2048`. This allows communication with a link-local peer on the same link without providing a default gateway.

DHCP discovery continues. That is why `host0.status` can show both `STATE=selecting` and an `IPV4LL` address. Once DHCP succeeds, the client removes the link-local configuration.

### What else a lease can change

The client requests the subnet mask, router, broadcast address, static and classless routes, hostname, NTP servers and timezone. The last three can appear in `host0.lease` even when the corresponding guest settings remain unchanged.

- **Hostname** — The child uses `sethostname` only if the mapped user namespace owns the UTS namespace and it found no static hostname in `/etc/hostname`. On lease loss it attempts to restore the original hostname. If it detects an intervening hostname change, it stops managing the name.
- **Timezone** — Following `UseTimezone=yes`, the child atomically replaces `/etc/localtime` with a symlink to `/usr/share/zoneinfo/<tz>` when the zone exists and replacement is permitted. A read-only filesystem or a bind mount on `/etc/localtime` prevents replacement. A successful change persists after lease loss.
- **NTP servers** — The child records the addresses and can install a `/32` route for each server reachable through the lease. Clock synchronization requires a separate client.

### Link loss and shutdown

The child records which addresses and routes it installed. When carrier disappears or the link changes, it checks the device identity before cleanup so a replacement interface can reuse the name `host0`. Entries that were already present (`EEXIST`) stay in place. The child watches for the link to return and starts discovery again.

On orderly shutdown the broker sends `SIGTERM` and allows two seconds before `SIGKILL`. If the original link still has carrier and no master, the child attempts to release its lease with DHCPRELEASE and sends a zero-TTL LLDP announcement so neighbors can forget it immediately. It then removes its addresses, routes and lease file.

## Runtime files and diagnostics

The child writes files with mode `0600` in the broker directory (normally `/var/opt/lasper`). It also writes messages prefixed with `lasper guest network:` to stderr. Timestamps use `CLOCK_BOOTTIME` milliseconds.

Set `CLIENT` as in [Getting Started](getting-started.md). From the host, check the status first. The guest only needs a shell and `cat` for this example.

```sh
sudo "$CLIENT" exec --machine lasper-test -- /bin/sh -ec '
    cd /var/opt/lasper
    cat host0.status
    if test -f host0.lease; then cat host0.lease; fi
    if test -f host0.log; then cat host0.log; fi
'
```

If the guest has `ip`, compare the recorded lease with the kernel configuration.

```sh
sudo "$CLIENT" exec --machine lasper-test -- /bin/sh -c 'ip -4 addr show dev host0 && ip -4 route show'
```

| Observation | What to check |
| --- | --- |
| No `host0.status` | Check the broker directory, runtime build, startup mode and `container=systemd-nspawn`. |
| `skipped` | Check [namespace ownership and the host inode](#network-namespace-verification-privateusersno-and-namespacepath). |
| `waiting-for-host0` or `unmanaged` | Check that the guest has a `veth` named `host0` with no master. |
| `waiting-for-carrier` | Check that the host end of the pair is up. |
| Persistent `selecting` or `requesting` | Check the DHCP server on the host link. A link-local address alone does not indicate a lease. |
| `bound` but no external connectivity | Check the guest route table, host forwarding and masquerading. If only name lookups fail, check [DNS](#give-the-guest-a-reachable-dns-server). |
| `retrying`, `start-failed` or unexpected `exited` | Read `LAST_OPERATION`, `LAST_ERRNO` and the event log. Network child failure leaves the session broker available. |

### `host0.lease`

Atomically replaced whenever a DHCPv4 lease is acquired or renewed, and removed on lease loss or child exit.

```ini
ADDRESS=10.0.0.2/28
SERVER=10.0.0.1
EXPIRES_BOOTTIME_MS=3612450
HOSTNAME=lasper-test
TIMEZONE=UTC
NTP=10.0.0.1 192.0.2.10
```

`EXPIRES_BOOTTIME_MS` is `u64::MAX` for infinite leases. `HOSTNAME=` and `TIMEZONE=` can be empty when the server omits an option or the client rejects its value. A nonempty field records the lease value even if the guest could not apply it. `NTP=` lists space-separated IPv4 addresses and can also be empty.

### `host0.status`

Atomically replaced on every state change and refreshed roughly every 30 seconds while the network child runs.

```ini
PID=4
STATE=bound
UPDATED_BOOTTIME_MS=14250
IPV4LL=off
```

The child starts in `starting`. During acquisition and renewal, `STATE` follows the link and DHCP phases described above. `IPV4LL` independently reports `off`, `probing` or `<addr>/16`. Errors add `LAST_OPERATION`, `LAST_ERRNO`, `LAST_ERROR_BOOTTIME_MS` and `ERROR_OCCURRENCES`. These describe the last error even after the client recovers.

If the broker cannot start the child it records `start-failed`. A child that refuses the namespace check or encounters a fatal error records `skipped` or `failed` before exiting.

Once the broker reaps the network child, it removes `host0.lease` and rewrites `host0.status` with the exit summary (`STATE` set to `stopped`, `skipped`, or `exited`, plus `EXITED_BOOTTIME_MS`, `BROKER_STOP_REQUESTED`, and `EXIT_CODE` or `EXIT_SIGNAL`) followed by the child's final status lines prefixed with `LAST_`.

### `host0.log` and `host0.log.1`

`host0.log` appends timestamped link, lease, cleanup, and error events (logging repeated identical errors at power-of-two counts `1, 2, 4, 8, ...`) and rotates to `host0.log.1` at 16 KiB.

```text
1205ms start host0 IPv4 client (pid 4)
1218ms host0 state=selecting ipv4ll=off
1640ms host0 acquired 10.0.0.2/28 via 10.0.0.1
1640ms host0 state=bound ipv4ll=off
```
