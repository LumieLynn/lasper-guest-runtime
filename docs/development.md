# Development & Testing

This guide covers workspace structure, static binary builds, local lint and test suites, and artifact verification for contributors working on Lasper Guest Runtime. All commands below run from the repository root.

## Workspace overview

| Crate | Key modules | Responsibility |
| --- | --- | --- |
| `lasper-guest-protocol` (`crates/guest-protocol`) | `control`, `messages`, `prepare`, `profile`, `session`, `identity`, `identity_channel` | `no_std`, `forbid(unsafe_code)` framing, JSON codecs, `Hello` negotiation, `PrepareDecodeStorage`, and `WireSessionState`. |
| `lasper-guest-host-transport` (`crates/guest-host-transport`) | `target`, `connection`, `stream`, `readiness`, `preparation`, `identity`, `session`, `client`, `io`, `raw` | Async Tokio host SDK verifying container leaders, broker `SO_PEERPIDFD`, worker `pidfd`s, `SCM_CREDENTIALS`, leases, and PTY/pipe I/O. |
| `lasper-guest-runtime` (`crates/guest-runtime`) | `main`, `entry_*`, `wrapper`, `broker`, `session`, `transport`, `linux`, `policy`, `network` | Freestanding `no_std` static Linux PIE implementing PID 1 / `wrap` handoff, the 32-slot broker, session guardians, account workers, and optional `host0` DHCPv4. |
| `lasper-guest-test-client` (`crates/guest-test-client`) | `args`, `target`, `session`, `terminal`, `output`, `outcome` | Host CLI (`exec` and `shell`) using `zbus` to query `systemd-machined` and `systemd`. |
| `lasper-local-accounts` (`crates/local-accounts`) | `passwd`, `group` | `no_std` line parser for `/etc/passwd` and `/etc/group` records. |
| `lasper-rootfs-path` (`crates/rootfs-path`) | `RootfsAccess` | `openat2` (`RESOLVE_IN_ROOT \| RESOLVE_NO_MAGICLINKS`) path lookup relative to a pinned guest root directory FD. |

## Building the binaries

### Guest runtime static PIE

 Cargo aliases in [`.cargo/config.toml`](../.cargo/config.toml) build `lasper-guest-runtime` with the `guest-runtime` Cargo profile (`panic = "abort"`, `strip = "symbols"`, `opt-level = "z"`, fat LTO), enable the `runtime-bin` feature, and pass `-C linker=rust-lld -C relocation-model=pic -C link-arg=-pie -C link-arg=--no-dynamic-linker`. On `aarch64`, the aliases also set `-zmax-page-size=65536` and `-zcommon-page-size=65536` so `GNU_RELRO` remains page-aligned on `16 KiB` and `64 KiB` page-size hosts.

| Guest architecture | Rust target | Standard build | Build with `host0` DHCPv4 |
| --- | --- | --- | --- |
| `x86_64` | `x86_64-unknown-linux-musl` | `cargo build-guest-runtime-x86-64` | `cargo build-guest-runtime-x86-64-network-ipv4` |
| `aarch64` | `aarch64-unknown-linux-musl` | `cargo build-guest-runtime-aarch64` | `cargo build-guest-runtime-aarch64-network-ipv4` |

Install the matching musl target first with `rustup`, then run the desired alias.

```sh
rustup target add x86_64-unknown-linux-musl
cargo build-guest-runtime-x86-64
```

Both the standard and `-network-ipv4` aliases for a given architecture write to `target/<target>/guest-runtime/lasper-guest-runtime`, so rebuild the variant you want before running binary-level tests or packaging.

### Host test client

For local development, `cargo build -p lasper-guest-test-client --locked` produces `target/debug/lasper-guest-test-client`. To build the static musl release client used in release bundles, set the musl linker to `rust-lld` and build against the musl target.

```sh
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo build -p lasper-guest-test-client --release --locked --target x86_64-unknown-linux-musl
```

## Running lints and tests

### Fast unprivileged checks

Format checks, Clippy lints (including feature-gated targets), unit/integration suites, and doctests all run without elevated privileges.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p lasper-guest-runtime --all-targets --features network-ipv4 --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --features lasper-guest-runtime/network-ipv4 --locked
```

You can also lint the freestanding static binary target directly with Clippy.

```sh
cargo clippy --package lasper-guest-runtime --profile guest-runtime \
    --target x86_64-unknown-linux-musl --bin lasper-guest-runtime \
    --features "runtime-bin network-ipv4" --locked -- -D warnings
```

### Namespace and root-privileged session suites

Several integration harnesses in `lasper-guest-host-transport` and `lasper-guest-runtime` (`harness = false`) exercise real Linux user/mount/PID namespaces (`--ignored`) or real host root credential switching (`--sudo`). On Ubuntu 24.04 and similar kernels where AppArmor blocks unprivileged user namespaces by default, relax `kernel.apparmor_restrict_unprivileged_userns` before running `--ignored` suites.

```sh
# Optional on hosts that restrict unprivileged user namespaces
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0

cargo test -p lasper-guest-host-transport --lib --locked \
    child_user_namespace_maps_packet_and_proc_credentials -- --ignored
cargo test -p lasper-guest-host-transport --test broker --locked -- --ignored

cargo test -p lasper-guest-runtime --test session --locked -- --ignored
cargo test -p lasper-guest-runtime --test session --locked -- --sudo
cargo test -p lasper-guest-runtime --test control --locked -- --ignored
cargo test -p lasper-guest-runtime --test control --locked -- --sudo
cargo test -p lasper-guest-runtime --test broker --locked -- --sudo
```

### Standalone ELF entry, wrapper, and PID 1 suites

The `entry`, `wrapper`, and standalone `broker` harnesses execute the compiled static PIE directly via `--binary`. Build the guest runtime first, then run the unprivileged and `--sudo` (`--pid1`) scenarios.

```sh
cargo build-guest-runtime-x86-64
RUNTIME_BIN=target/x86_64-unknown-linux-musl/guest-runtime/lasper-guest-runtime

cargo test -p lasper-guest-runtime --test entry --locked -- --binary "$RUNTIME_BIN"
cargo test -p lasper-guest-runtime --test entry --locked -- --sudo --binary "$RUNTIME_BIN"
cargo test -p lasper-guest-runtime --test broker --locked -- --ignored --binary "$RUNTIME_BIN"
cargo test -p lasper-guest-runtime --test wrapper --locked -- --binary "$RUNTIME_BIN"
cargo test -p lasper-guest-runtime --test wrapper --locked -- --sudo --pid1 --binary "$RUNTIME_BIN"
```

### `host0` DHCPv4 integration suite

The `network-ipv4` integration suite creates isolated network and mount namespaces, `veth` pairs, and a Python test DHCPv4 server. It requires `python3`, `ip` (`iproute2`), `unshare` and `nsenter` (`util-linux`), `mount`, `ping` (`iputils-ping`), and `ldd`, and runs against the `-network-ipv4` binary with `--sudo`.

```sh
cargo build-guest-runtime-x86-64-network-ipv4
cargo test -p lasper-guest-runtime --features network-ipv4 --test network-ipv4 --locked -- \
    --sudo --binary target/x86_64-unknown-linux-musl/guest-runtime/lasper-guest-runtime
```

The full cross-architecture test matrix (`x86_64` and `aarch64`, both `standard` and `network-ipv4` variants) is defined in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml).

## Verifying ELF layout and packaging releases

[`.github/scripts/verify-guest-runtime.sh`](../.github/scripts/verify-guest-runtime.sh) inspects the built ELF headers with `readelf` to confirm that the binary is `ET_DYN` (PIE), has no `PT_INTERP` program interpreter or `DT_NEEDED` shared libraries, aligns all `LOAD` and `GNU_RELRO` segments to the architecture's maximum page size (`4 KiB` on `x86_64`, `64 KiB` on `aarch64`), and leaves no writable data sharing the first RELRO page. Passing `--run` on a native host also verifies `--identify` output against `lasper-guest-protocol`'s `verify_identity` example, checks `--help`, and confirms unknown flags exit with `64`.

```sh
.github/scripts/verify-guest-runtime.sh x86_64-unknown-linux-musl --run
```

To assemble a release `.tar.gz` and `.sha256` locally after building both the standard static guest runtime and the musl release `lasper-guest-test-client`, invoke [`.github/scripts/package-release.sh`](../.github/scripts/package-release.sh).

```sh
bash .github/scripts/package-release.sh x86_64-unknown-linux-musl "$(git rev-parse HEAD)" target/dist
```

## Runtime design constraints

`lasper-guest-runtime` compiles with `#![no_std]` and `#![no_main]`. Its assembly `_start` stub relocates the static PIE (`entry_relocation`), applies `mprotect` to `GNU_RELRO`, parses `LASPER_GUEST_*` environment policy on the initial kernel stack, and switches broker and wrapper executions onto an explicitly mapped stack (`entry_stack`) before any `fork` or `clone`.

Because the runtime has no heap allocator, large buffers must never be placed on the stack; use explicit anonymous mappings sized from protocol capacities and keep compile-time layout assertions in sync when changing request or worker structures (see [Memory & Stack Budgets](memory-layout.md)). Preserve all `unsafe` preconditions documented on process-forking, signal-masking, and descriptor-closing functions in `crates/guest-runtime/src/`.
