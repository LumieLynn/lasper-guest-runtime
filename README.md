# Lasper Guest Runtime

Lasper Guest Runtime provides command execution and interactive shells for `systemd-nspawn` containers whose root filesystems do not use `systemd`, such as Alpine, Void, Devuan, Slackware, Gentoo OpenRC, and BusyBox images. Standard tools like `machinectl shell` and `systemd-run -M` require `systemd` and D-Bus inside the container, while calling `setns()` from a host service weakens namespace isolation and is unsafe in multithreaded processes.

Lasper Guest Runtime avoids both tradeoffs by splitting execution across a minimal guest runtime and a host-side transport library. Inside the container, `lasper-guest-runtime` is a freestanding `no_std` static Linux PIE with no dependency on libc, a dynamic loader, D-Bus, or systemd. It can run directly as a session broker, wrap an explicit foreground command, or interpose on `Boot=yes` startup so the image's original `/sbin/init` continues as PID 1. When compiled with the optional `network-ipv4` feature, the broker also supervises a built-in DHCPv4 client on `host0` to replace the role `systemd-networkd` normally plays inside systemd guests.

On the host, `lasper-guest-host-transport` stays in the host's own namespaces throughout every connection. It queries `systemd-machined` over D-Bus to pin the registered container leader by `pidfd` and verify its hosting unit cgroup, resolves the guest socket safely inside the container root via `openat2` (`RESOLVE_IN_ROOT`), and verifies both the broker and each prepared worker against kernel socket credentials and `pidfd`s.

## Architecture

```mermaid
flowchart LR
    subgraph Host["Linux Host (stays in host namespaces)"]
        App["Host caller / lasper-guest-test-client"]
        Transport["lasper-guest-host-transport"]
        Machined["systemd-machined & systemd (D-Bus)"]
        App --> Transport
        Transport -. "verify LeaderPIDFDId & unit cgroup" .-> Machined
    end

    subgraph Guest["systemd-nspawn Container (non-systemd rootfs)"]
        Init["/sbin/init or wrapped payload (PID 1)"]
        Broker["lasper-guest-runtime broker"]
        Guardian["guardian (1 per session)"]
        Worker["worker -> target command / login shell"]
        Net["host0 DHCPv4 client (optional)"]

        Init -. "forked before execve" .- Broker
        Broker --> Guardian
        Guardian --> Worker
        Broker -. "network-ipv4 feature" .-> Net
    end

    Transport == "AF_UNIX control + SCM_RIGHTS (PTY/pipes, worker pidfd, identity socket)" ==> Guardian
```

## System requirements

The host must run `x86_64` or `aarch64` Linux with support for `pidfd_open`, `openat2` (`RESOLVE_IN_ROOT`), and `SO_PEERPIDFD` (Linux 6.5 or newer), alongside `systemd`, `systemd-machined` reporting a nonzero `LeaderPIDFDId`, and access to the system D-Bus. Connecting requires host privileges sufficient to inspect `/proc/<leader>` and open the guest's `0700` runtime directory, which normally means running as host root.

The guest rootfs must match the guest binary's architecture (`x86_64` or `aarch64`) and provide `/proc`, `/dev/null`, `/etc/passwd` (with `/etc/group` optional), and `/dev/ptmx` when PTY sessions are used. The `Boot=yes` init-candidate bind mount (`/lib/systemd/systemd`) must only be used on images without an existing systemd installation so that it never shadows an installed init binary.

## Workspace crates

| Crate | Package | Role |
| --- | --- | --- |
| [`crates/guest-runtime`](crates/guest-runtime/README.md) | `lasper-guest-runtime` | Freestanding `no_std` guest executable providing the wrapper, session broker, per-connection guardian, worker setup, and optional `host0` DHCPv4 client. |
| [`crates/guest-host-transport`](crates/guest-host-transport/README.md) | `lasper-guest-host-transport` | Tokio-based host API (`GuestClient`, `Session`, `MachineTarget`) for preparing, starting, streaming, and cleaning up guest executions. |
| [`crates/guest-protocol`](crates/guest-protocol/README.md) | `lasper-guest-protocol` | Shared `no_std`, allocator-free framing, JSON codecs, Hello negotiation, bounded decode workspaces, and wire session state machine. |
| [`crates/guest-test-client`](crates/guest-test-client/README.md) | `lasper-guest-test-client` | Standalone host CLI (`exec` and `shell`) and read-only diagnostic script for exercising a running container. |
| [`crates/local-accounts`](crates/local-accounts/README.md) | `lasper-local-accounts` | `no_std` parser for `/etc/passwd` and `/etc/group` records without NSS or libc. |
| [`crates/rootfs-path`](crates/rootfs-path/README.md) | `lasper-rootfs-path` | Guest-root path resolution built on `openat2` with `RESOLVE_IN_ROOT` and `RESOLVE_NO_MAGICLINKS`. |

## Documentation

| Document | Contents |
| --- | --- |
| [Getting Started](docs/getting-started.md) | End-to-end walkthrough covering `systemd-nspawn` setup, command execution, interactive shells, and diagnostics. |
| [Guest Runtime Reference](docs/runtime.md) | Runtime CLI, startup modes (`--broker`, `wrap`, `Boot=yes`), `/var/opt/lasper` layout, account setup, timeouts, and exit codes. |
| [IPv4 on `host0`](docs/network-ipv4.md) | Motivation, build and `.nspawn` setup, DHCPv4/IPv4LL/LLDP behavior, and `host0.lease`, `host0.status`, and `host0.log` formats. |
| [Host Client API Guide](docs/client-api.md) | Using `lasper-guest-host-transport` in Rust applications, including target resolution, session states, I/O ownership, and error handling. |
| [Wire Protocol Specification](docs/wire-protocol.md) | Control framing, `SCM_RIGHTS` descriptor transfer, JSON message schemas, `IdentityV1` verification, and wire state transitions. |
| [Version & Capability Compatibility](docs/compatibility.md) | Protocol profiles, Hello version and feature negotiation, `--identify` artifact metadata, and schema evolution rules. |
| [Memory & Stack Budgets](docs/memory-layout.md) | Fixed `no_std` decode scratch, metadata workspace layout, and guardian/worker memory mappings. |
| [Development & Testing](docs/development.md) | Building static binaries, running unit, namespace, root, and DHCPv4 test suites, and verifying ELF layout. |
| [Repository History](MIGRATION.md) | Standalone repository extraction reference from `LumieLynn/Lasper`. |

## Download

Prebuilt Linux archives for `x86_64` and `aarch64` are published on [GitHub Releases](https://github.com/LumieLynn/lasper-guest-runtime/releases) and attached as workflow artifacts on successful [`main` CI runs](https://github.com/LumieLynn/lasper-guest-runtime/actions/workflows/ci.yml?query=branch%3Amain). Each archive includes the standard static `lasper-guest-runtime` binary, the static `lasper-guest-test-client` CLI, `collect-diagnostics.sh`, and offline copies of the user guides under `docs/`. Build from source if you need the optional `network-ipv4` DHCPv4 client.

Verify the checksum and extract the archive from your download directory. The commands below use `x86_64`.

```sh
sha256sum -c lasper-guest-runtime-linux-x86_64.tar.gz.sha256
tar -xzf lasper-guest-runtime-linux-x86_64.tar.gz
cd lasper-guest-runtime-linux-x86_64
```

Continue with `docs/getting-started.md` inside the extracted directory, or read [Getting Started](docs/getting-started.md) directly in this repository.

## Build and test

From the repository root, install the musl target for your guest architecture and build the test client and guest runtime. The example below builds for `x86_64`.

```sh
rustup target add x86_64-unknown-linux-musl
cargo build -p lasper-guest-test-client --locked
cargo build-guest-runtime-x86-64
```

For `aarch64`, add `aarch64-unknown-linux-musl` and run `cargo build-guest-runtime-aarch64`. Append `-network-ipv4` to either Cargo alias (for example, `cargo build-guest-runtime-x86-64-network-ipv4`) to compile in the `host0` DHCPv4 client. All aliases and static-PIE linker flags are defined in [`.cargo/config.toml`](.cargo/config.toml).

Run formatting checks and the unprivileged workspace test suite from the repository root.

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
```

See [Development & Testing](docs/development.md) for the test suites that exercise Linux namespaces, root credential switching, PID 1 init handoff, and `host0` DHCPv4 networking.

## License

Licensed under [GPL-3.0-or-later](LICENSE).
