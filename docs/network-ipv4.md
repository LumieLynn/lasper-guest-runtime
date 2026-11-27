# IPv4 on `host0`

When `lasper-guest-runtime` is compiled with the `network-ipv4` feature, its broker can supervise a built-in `no_std` DHCPv4 client child process that configures `systemd-nspawn`'s `host0` interface automatically inside non-systemd containers.

## Why a built-in DHCPv4 client exists

Launching `systemd-nspawn` with `VirtualEthernet=yes` (or `-n`) creates a virtual Ethernet pair linking `ve-<machine>` on the host to `host0` inside the container's private network namespace. On a systemd host, host-side `systemd-networkd` configures `ve-*` out of the box and runs a DHCPv4 server on that link. Inside a systemd container, guest-side `systemd-networkd` brings `host0` up and acquires a lease from that server automatically.

Non-systemd containers lack `systemd-networkd`. Minimal rootfs images frequently ship without any DHCP client installed, while traditional distribution init scripts often expect `eth0` rather than `host0` or differ across OpenRC, runit, and SysVinit. Building a small `rtnetlink` and DHCPv4 client directly into `lasper-guest-runtime` replaces `systemd-networkd`'s guest-side role on `host0` without requiring any networking packages inside the guest image.

The built-in client manages only an unbridged `veth` interface named `host0` inside a verified private network namespace, so any guest network manager must leave `host0` unmanaged when this feature is enabled. Host-side DHCPv4 serving and IP forwarding, guest DNS setup (`ResolvConf=`), and IPv6 configuration remain the responsibility of `systemd-nspawn` and the surrounding host or guest environment.

## Building and enabling `network-ipv4`

Prebuilt release archives ship the standard runtime binary without `network-ipv4`. To include the DHCPv4 client, build `lasper-guest-runtime` from source using the `-network-ipv4` Cargo alias for your guest architecture.

| Guest architecture | Rust target | Build command |
| --- | --- | --- |
| `x86_64` | `x86_64-unknown-linux-musl` | `cargo build-guest-runtime-x86-64-network-ipv4` |
| `aarch64` | `aarch64-unknown-linux-musl` | `cargo build-guest-runtime-aarch64-network-ipv4` |

```sh
rustup target add x86_64-unknown-linux-musl
cargo build-guest-runtime-x86-64-network-ipv4
```

Both standard and `-network-ipv4` builds write to `target/<target>/guest-runtime/lasper-guest-runtime`, overwriting any previous variant at that path.

At runtime, the client runs only when `systemd-nspawn` sets `container=systemd-nspawn` in the environment. In `Boot=yes` init-wrapper mode, a `network-ipv4` build enables the client automatically unless you set `Environment=LASPER_GUEST_NETWORK_IPV4=0` under `[Exec]`. In `Boot=no` modes (`--broker` and `wrap`), the client stays off unless you pass `--network-ipv4` on the command line, which overrides `LASPER_GUEST_NETWORK_IPV4=0` while still requiring `container=systemd-nspawn`.

```ini
# Boot=no direct broker
Parameters=/opt/lasper/guest-runtime --broker /var/opt/lasper --network-ipv4

# Boot=no explicit wrapper
Parameters=/opt/lasper/guest-runtime wrap --network-ipv4 -- /absolute/guest/program arg1 arg2
```

## Configuring `systemd-nspawn`

For a standard `nspawn`-created `veth` link, add `PrivateUsers=yes`, `ResolvConf=`, and `VirtualEthernet=yes` to the `.nspawn` startup configuration from [Guest Runtime Reference](runtime.md#starting-modes).

```ini
[Exec]
PrivateUsers=yes
ResolvConf=bind-uplink

[Network]
VirtualEthernet=yes
```

Choose `ResolvConf=bind-uplink` when the host runs `systemd-resolved`, because `/etc/resolv.conf` on such hosts points to the `127.0.0.53` loopback stub, which is unreachable from the guest's private network namespace; `bind-uplink` mounts `/run/systemd/resolve/resolv.conf` so the guest queries upstream nameservers directly. If the host's `/etc/resolv.conf` already lists non-loopback nameservers reachable from the container, `ResolvConf=bind-host` works as well.

### Network namespace verification (`PrivateUsers=no` and `NamespacePath=`)

Before touching `host0`, the network child verifies that the container is not sharing the host's network namespace and holds `CAP_NET_ADMIN` and `CAP_NET_RAW` in the user namespace that owns its network namespace. When `PrivateUsers=yes` and `VirtualEthernet=yes` are enabled together, `nspawn` creates a mapped guest user namespace that owns the container's network namespace (`NS_GET_USERNS`), satisfying this check automatically.

If `PrivateUsers=no` leaves the container in the initial user namespace, or if the container joins an external network namespace (`NamespacePath=` / `--network-namespace-path=`) owned by a different user namespace, user-namespace ownership alone cannot prove isolation from the host. In those setups, query the launch network namespace inode on the host with `stat -Lc %i /proc/self/ns/net` and pass that decimal value in `Environment=LASPER_GUEST_HOST_NETNS=<INODE>` under `[Exec]` so the client can verify that the guest `/proc/self/ns/net` inode differs. When an external network manager already configures the namespace supplied to `NamespacePath=`, leave the built-in client disabled; if a namespace check fails (`EACCES`), the network child exits with `STATE=skipped` and leaves the session broker running normally.

## How the client manages `host0`

The broker spawns the network child right after binding its control socket (or after confirming wrapper `execve` handoff). Command and shell sessions do not wait for network setup and can run while `host0` is still acquiring a lease.

The child subscribes to `rtnetlink` link notifications, brings an unbridged `veth` `host0` interface up, and waits for carrier (`IFF_LOWER_UP`). If the kernel does not expose a peer namespace ID (`IFLA_LINK_NETNSID`) on the `veth` device, the client logs that fact once and tracks `host0` by its local interface index and hardware identity. Once carrier is present, it sends DHCPv4 requests using a `systemd-networkd`-compatible client identifier (`IAID` plus `DUID-EN` derived from `/etc/machine-id` or `/var/lib/dbus/machine-id`, falling back to `DUID-LL` from the MAC address) and requests subnet mask, router, hostname, broadcast, static routes, NTP servers, timezone, classless static routes, and Rapid Commit.

When a lease is bound or renewed, the client installs the IPv4 address with a kernel lifetime matching the lease expiration, announces new addresses via ARP, and installs routes in the main table (`RTPROT_DHCP`, metric `1024`), giving valid RFC 3442 classless static routes precedence over legacy static routes and default router options. If DHCPv4 remains in `Selecting` after three attempts, the client starts RFC 3927 ARP probing and defense for an IPv4 link-local address in `169.254.0.0/16` (route metric `2048`) while continuing DHCPv4 discovery, removing the link-local address once a DHCPv4 lease succeeds. While active, the client also transmits customer-bridge LLDP frames on `host0` every 30 seconds (120 s TTL) and tracks up to 16 neighbors.

DHCP-supplied hostname and timezone options are applied conservatively. A leased hostname is set via `sethostname` only when the guest runs in a mapped user namespace that owns its UTS namespace, `/etc/hostname` contains no static hostname, and nothing else in the guest has modified the hostname since startup. A leased timezone updates `/etc/localtime` via an atomic symlink rename to `/usr/share/zoneinfo/<tz>` when that zoneinfo file exists and `/etc` is writable, leaving read-only or bind-mounted `/etc/localtime` files intact. Leased NTP servers are recorded in `host0.lease` for guest software to read.

Throughout its lifetime, the client tracks which kernel addresses and routes it installed itself. Any address or route that was already present when DHCPv4 tried to add it (`EEXIST`) is left untouched during lease loss or shutdown. On orderly broker stop (`SIGTERM` with a 2-second grace window before `SIGKILL`), the child sends `DHCPRELEASE` and a zero-TTL LLDP shutdown frame if `host0` still has carrier, removes its owned addresses and routes, and deletes `host0.lease`.

## Runtime files and diagnostics

When enabled, the network child writes `0600` status and log files into `/var/opt/lasper` alongside `stderr` messages prefixed with `lasper guest network:`. All timestamps in these files use `CLOCK_BOOTTIME` milliseconds.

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

`EXPIRES_BOOTTIME_MS` is `u64::MAX` for infinite leases. `HOSTNAME` and `TIMEZONE` are included when valid UTF-8 values were accepted from the server, and `NTP=` lists space-separated IPv4 addresses (or an empty value when none were provided).

### `host0.status`

Atomically replaced on every state change and refreshed roughly every 30 seconds while the network child runs.

```ini
PID=4
STATE=bound
UPDATED_BOOTTIME_MS=14250
IPV4LL=off
```

While the child is running, `STATE` is one of `starting`, `waiting-for-host0`, `unmanaged`, `waiting-for-carrier`, `retrying`, `selecting`, `requesting`, `bound`, `renewing`, `rebinding`, `skipped`, or `failed` (or `start-failed` if forking the child failed), and `IPV4LL` is `off`, `probing`, or `<addr>/16`. After any error, `LAST_OPERATION`, `LAST_ERRNO`, `LAST_ERROR_BOOTTIME_MS`, and `ERROR_OCCURRENCES` are appended as well.

Once the broker reaps the network child, it removes `host0.lease` and rewrites `host0.status` with the exit summary (`STATE` set to `stopped`, `skipped`, or `exited`, plus `EXITED_BOOTTIME_MS`, `BROKER_STOP_REQUESTED`, and `EXIT_CODE` or `EXIT_SIGNAL`) followed by the child's final status lines prefixed with `LAST_`.

### `host0.log` and `host0.log.1`

`host0.log` appends timestamped link, lease, cleanup, and error events (logging repeated identical errors at power-of-two counts `1, 2, 4, 8, ...`) and rotates to `host0.log.1` at 16 KiB.

```text
1205ms start host0 IPv4 client (pid 4)
1218ms host0 state=selecting ipv4ll=off
1640ms host0 acquired 10.0.0.2/28 via 10.0.0.1
1640ms host0 state=bound ipv4ll=off
```

You can inspect all three files and the kernel interface state from the host with `lasper-guest-test-client`.

```sh
sudo "$CLIENT" exec --machine lasper-test -- \
    /bin/sh -c 'cat /var/opt/lasper/host0.status; echo ---; cat /var/opt/lasper/host0.lease; echo ---; ip addr show dev host0; ip route show'
```
