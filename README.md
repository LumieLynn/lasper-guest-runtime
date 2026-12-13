# Lasper Guest Runtime

Lasper Guest Runtime lets host applications run commands, open interactive shells, and manage process trees inside `systemd-nspawn` containers. It supports guest images such as Alpine, Void, Devuan, Slackware, and Gentoo OpenRC without requiring `systemd` or D-Bus inside the container. The host application stays in its own namespaces.

A single static executable runs inside the guest. It can serve commands directly, run alongside a foreground program, or start the broker before handing PID 1 to the image's `/sbin/init`. All three modes support attached commands, account shells, and detached commands. The [automatic wrapper](docs/runtime.md#starting-modes) also supports interactive login through the guest's `/bin/login`. Optional builds add PAM sessions for a host-selected account, automatic IPv4 configuration on `host0`, or both.

## System requirements

The host must provide `systemd-nspawn` on `x86_64` or `aarch64` Linux with `pidfd_open`, `openat2`, `SO_PEERPIDFD` (Linux 6.5 or newer), and `pidfs` (Linux 6.9 or newer). It also requires access to the system D-Bus and `systemd-machined` reporting a nonzero `LeaderPIDFDId` (systemd 258 or newer). Connecting requires host privileges sufficient to inspect `/proc/<leader>` and open the guest's `0700` runtime directory, which normally means running as host root.

The guest rootfs must match the guest binary's architecture (`x86_64` or `aarch64`) and provide `/proc`, `/dev/null`, `/etc/passwd` (with `/etc/group` optional), and `/dev/ptmx` when PTY sessions are used. The `Boot=yes` init-candidate bind mount (`/lib/systemd/systemd`) must only be used on images without an existing systemd installation so that it never shadows an installed init binary.

## Getting started

This guide covers `v0.1.0-preview.3`. Follow [Getting Started](docs/getting-started.md) to run a command in a disposable container, open a shell, and inspect a detached execution from a second client.

All builds include detached commands and interactive login. [Choose a release archive](docs/getting-started.md#from-a-release-archive) with managed PAM shells, automatic IPv4 configuration on `host0`, both features or neither. To build from source, see [Building the binaries](docs/development.md#building-the-binaries).

### Download

Prebuilt Linux archives for `x86_64` and `aarch64` are published on [GitHub Releases](https://github.com/LumieLynn/lasper-guest-runtime/releases) and attached as workflow artifacts on successful [`main` CI runs](https://github.com/LumieLynn/lasper-guest-runtime/actions/workflows/ci.yml?query=branch%3Amain). Each archive includes the selected guest runtime, the host test client, `collect-diagnostics.sh` and the offline guides.

`v0.1.0-preview.1` and `v0.1.0-preview.2` lack detached execution, managed login, PAM shell sessions, and the `session` command. See [Release compatibility](docs/compatibility.md#release-compatibility) when upgrading the client and runtime separately.

Download the archive and its `.sha256` file. The commands below verify and extract the standard `x86_64` build.

```sh
sha256sum -c lasper-guest-runtime-linux-x86_64.tar.gz.sha256
tar -xzf lasper-guest-runtime-linux-x86_64.tar.gz
cd lasper-guest-runtime-linux-x86_64
```

## Architecture

The [test client](crates/guest-test-client/README.md) queries `systemd-machined` and the host service manager over D-Bus. It supplies the registered machine leader and hosting unit to `lasper-guest-host-transport`, which pins the leader by `pidfd`, resolves the broker socket inside the guest root with `openat2`, and verifies the broker and worker against the target container.

```mermaid
flowchart LR
    subgraph Host["Linux Host (stays in host namespaces)"]
        App["Host caller / lasper-guest-test-client"]
        Transport["lasper-guest-host-transport"]
        Machined["systemd-machined & systemd (D-Bus)"]
        App --> Transport
        App -. "query registration and unit cgroup" .-> Machined
    end

    subgraph Guest["systemd-nspawn Container (non-systemd rootfs)"]
        Init["/sbin/init (PID 1) or explicitly wrapped payload"]
        Broker["lasper-guest-runtime broker"]
        Guardian["guardian (1 per session)"]
        Worker["worker -> command, login or PAM executor"]
        Net["host0 DHCPv4 client (optional)"]

        Init -. "forked before execve" .- Broker
        Broker --> Guardian
        Guardian --> Worker
        Broker -. "network-ipv4 feature" .-> Net
    end

    Transport -. "list / inspect / stop" .-> Broker
    Transport == "AF_UNIX control + SCM_RIGHTS (PTY/pipes, worker pidfd, identity socket)" ==> Guardian
```

The broker starts a guardian for each execution connection. The guardian prepares a worker, passes the I/O descriptors to the host, and reaps descendants. For a managed execution the broker also accepts queries and stop requests over a separate socket. See [Execution Lifecycle](docs/execution-lifecycle.md) for what happens when the client disconnects or the primary process exits.

## Documentation

| Document | Contents |
| --- | --- |
| [Getting Started](docs/getting-started.md) | End-to-end walkthrough covering `systemd-nspawn` setup, command execution, interactive shells, and diagnostics. |
| [Development & Testing](docs/development.md) | Building both binaries, choosing optional features, running the test suites, and verifying ELF layout. |
| [Execution Lifecycle](docs/execution-lifecycle.md) | Choosing a lifetime, interpreting launch and exit status, disconnecting terminals and tracking descendants by ID. |
| [Guest Runtime Reference](docs/runtime.md) | Runtime CLI, startup modes (`--broker`, `wrap`, automatic wrapper), `/var/opt/lasper` layout, account setup, timeouts, and exit codes. |
| [Managed Login](docs/login.md) | Guest authentication, PTY handoff, disconnect and process tree lifetime. |
| [PAM Shell Sessions](docs/pam-shell.md) | Embedded glibc and musl executors, loader selection, guest PAM policy and launch diagnostics. |
| [IPv4 on `host0`](docs/network-ipv4.md) | Motivation, build and `.nspawn` setup, DHCPv4/IPv4LL/LLDP behavior, and `host0.lease`, `host0.status`, and `host0.log` formats. |
| [Host Client API Guide](docs/client-api.md) | Using `lasper-guest-host-transport` in Rust applications, including target resolution, session states, I/O ownership, and error handling. |
| [Wire Protocol Specification](docs/wire-protocol.md) | Control framing, `SCM_RIGHTS` descriptor transfer, JSON message schemas, `IdentityV1` verification, and wire state transitions. |
| [Version & Capability Compatibility](docs/compatibility.md) | Protocol profiles, Hello version and feature negotiation, `--identify` artifact metadata, and schema evolution rules. |
| [Protocol Extensions](docs/protocol-extensions.md) | Login and shell negotiation, dependencies and request validation. |
| [Memory & Stack Budgets](docs/memory-layout.md) | Fixed `no_std` decode scratch, metadata workspace layout, and guardian/worker memory mappings. |
| [Repository History](MIGRATION.md) | Standalone repository extraction reference from `LumieLynn/Lasper`. |

## Workspace crates

| Crate | Package | Role |
| --- | --- | --- |
| [`crates/guest-runtime`](crates/guest-runtime/README.md) | `lasper-guest-runtime` | Freestanding `no_std` guest executable providing the wrapper, session broker, per-connection guardian, worker setup, optional PAM shell executors, and `host0` DHCPv4 client. |
| [`crates/guest-host-transport`](crates/guest-host-transport/README.md) | `lasper-guest-host-transport` | Tokio-based host API (`GuestClient`, `Session`, `MachineTarget`) for preparing, starting, streaming, and cleaning up guest executions. |
| [`crates/guest-protocol`](crates/guest-protocol/README.md) | `lasper-guest-protocol` | Shared `no_std`, allocator-free framing, JSON codecs, Hello negotiation, bounded decode workspaces, and wire session state machine. |
| [`crates/guest-test-client`](crates/guest-test-client/README.md) | `lasper-guest-test-client` | Standalone host CLI (`exec`, `shell`, `shell-attached`, `login`, and `session`) and read-only diagnostic script for exercising a running container. |
| [`crates/linux-parse`](crates/linux-parse/src/lib.rs) | `lasper-linux-parse` | Shared `no_std` parsers for ancillary data and `/proc/<pid>/stat`. |
| [`crates/local-accounts`](crates/local-accounts/README.md) | `lasper-local-accounts` | `no_std` parser for `/etc/passwd` and `/etc/group` records without NSS or libc. |
| [`crates/rootfs-path`](crates/rootfs-path/README.md) | `lasper-rootfs-path` | Guest-root path resolution built on `openat2` with `RESOLVE_IN_ROOT` and `RESOLVE_NO_MAGICLINKS`. |

## License

Licensed under [GPL-3.0-or-later](LICENSE).
