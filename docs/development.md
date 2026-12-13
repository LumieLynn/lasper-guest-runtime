# Development & Testing

Run the following commands from the repository root on Linux. The workspace uses the Rust toolchain pinned in [`rust-toolchain.toml`](../rust-toolchain.toml). With `rustup` installed, `rustup show` in the checkout selects that toolchain and installs the configured components.

## Building the binaries

For the [Getting Started](getting-started.md#getting-the-binaries) walkthrough, build the host test client and **one** guest runtime variant. The following commands build the standard pair on an `x86_64` host.

```sh
rustup target add x86_64-unknown-linux-musl
cargo build -p lasper-guest-test-client --locked
cargo build-guest-runtime-x86-64
```

On `aarch64`, use `rustup target add aarch64-unknown-linux-musl` and `cargo build-guest-runtime-aarch64`. The test client builds for the host in either case.

| Runtime features | x86_64 Cargo alias | aarch64 Cargo alias |
| --- | --- | --- |
| Standard | `cargo build-guest-runtime-x86-64` | `cargo build-guest-runtime-aarch64` |
| [IPv4 on host0](network-ipv4.md) | `cargo build-guest-runtime-x86-64-network-ipv4` | `cargo build-guest-runtime-aarch64-network-ipv4` |
| [PAM shell](#guest-runtime-with-pam-shell-sessions) | `cargo build-guest-runtime-x86-64-pam-shell` | `cargo build-guest-runtime-aarch64-pam-shell` |
| PAM shell and IPv4 | `cargo build-guest-runtime-x86-64-pam-shell-network-ipv4` | `cargo build-guest-runtime-aarch64-pam-shell-network-ipv4` |

All four aliases for one architecture write to the same path. Building another variant replaces the previous binary. The standard build supports interactive `login` through the automatic wrapper. Choose a PAM variant for managed `shell --user USER`.

| Binary | Output path |
| --- | --- |
| Host test client | `target/debug/lasper-guest-test-client` |
| x86_64 guest runtime | `target/x86_64-unknown-linux-musl/guest-runtime/lasper-guest-runtime` |
| aarch64 guest runtime | `target/aarch64-unknown-linux-musl/guest-runtime/lasper-guest-runtime` |

### Guest runtime with PAM shell sessions

Use **[Zig](https://ziglang.org/download/) 0.15.2 or newer** for either PAM variant. CI pins Zig 0.15.2 on both architectures. The [build script](../crates/guest-runtime/build/shell.rs) checks the generated ELF files directly. Zig 0.14 can produce a static musl PIE even with `-dynamic`. Such an executor cannot load the guest's PAM library and fails the build check. The standard and IPv4-only builds require no Zig installation.

Install Linux-PAM development headers and GNU `readelf` on the build host. On Debian or Ubuntu, install `libpam0g-dev` and `binutils`. Set `ZIG` to the executable if the desired version is outside `PATH`. Set `LASPER_PAM_HEADERS` to the directory **containing** `security/pam_appl.h` if the headers are outside `/usr/include`.

For example, if the distribution's `zig` is older, run `export ZIG=/absolute/path/to/zig-0.15.2/zig` in the build shell. Check that the first command below reports version `0.15.2` or newer before building.

```sh
"${ZIG:-zig}" version
test -r "${LASPER_PAM_HEADERS:-/usr/include}/security/pam_appl.h"
readelf --version
cargo build-guest-runtime-x86-64-pam-shell
```

Each PAM build compiles both the glibc and musl executors for the selected architecture. The outer runtime remains a static PIE. The guest supplies its own loader, libc, `libpam.so.0`, and PAM service configuration. See [PAM Shell Sessions](pam-shell.md) for loader selection and launch diagnostics.

### Guest runtime static PIE

Cargo aliases in [`.cargo/config.toml`](../.cargo/config.toml) build `lasper-guest-runtime` with the `guest-runtime` Cargo profile (`panic = "abort"`, `strip = "symbols"`, `opt-level = "z"`, fat LTO), enable the `runtime-bin` feature, and pass `-C linker=rust-lld -C relocation-model=pic -C link-arg=-pie -C link-arg=--no-dynamic-linker`. On `aarch64`, the aliases also set `-zmax-page-size=65536` and `-zcommon-page-size=65536` so `GNU_RELRO` remains page-aligned on `16 KiB` and `64 KiB` page-size hosts.

### Host test client

For local development, `cargo build -p lasper-guest-test-client --locked` produces `target/debug/lasper-guest-test-client`. To build the static musl release client used in release bundles, set the musl linker to `rust-lld` and build against the musl target.

```sh
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo build -p lasper-guest-test-client --release --locked --target x86_64-unknown-linux-musl
```

## Workspace overview

| Crate | Key modules | Responsibility |
| --- | --- | --- |
| `lasper-guest-protocol` (`crates/guest-protocol`) | `connection`, `extension`, `identity`, `managed`, `profile`, `session` | `no_std`, `forbid(unsafe_code)` framing, capability negotiation, and message codecs. |
| `lasper-guest-host-transport` (`crates/guest-host-transport`) | `target`, `connection`, `stream`, `readiness`, `preparation`, `identity`, `session`, `client`, `io`, `raw` | Async Tokio host SDK verifying container leaders, broker `SO_PEERPIDFD`, worker `pidfd`s, `SCM_CREDENTIALS`, leases, and PTY/pipe I/O. |
| `lasper-guest-runtime` (`crates/guest-runtime`) | `main`, `entry_*`, `wrapper`, `broker`, `session`, `transport`, `linux`, `policy`, `network` | Freestanding `no_std` static Linux PIE implementing PID 1 / `wrap` handoff, the broker and session guardians, optional PAM shell executors, and `host0` DHCPv4. |
| `lasper-guest-test-client` (`crates/guest-test-client`) | `args`, `target`, `session`, `terminal`, `output`, `outcome` | Host CLI (`exec`, `shell`, `shell-attached`, `login`, and `session`) using `zbus` to query `systemd-machined` and `systemd`. |
| `lasper-linux-parse` (`crates/linux-parse`) | `ancillary`, `proc_stat` | Shared `no_std` parsers for control messages and `/proc/<pid>/stat`. |
| `lasper-local-accounts` (`crates/local-accounts`) | `passwd`, `group` | `no_std` line parser for `/etc/passwd` and `/etc/group` records. |
| `lasper-rootfs-path` (`crates/rootfs-path`) | `RootfsAccess` | `openat2` (`RESOLVE_IN_ROOT \| RESOLVE_NO_MAGICLINKS`) path lookup relative to a pinned guest root directory FD. |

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

### PAM wrapper suite and CI coverage

On a native x86_64 Ubuntu runner, install `libpam0g-dev`, `libpam-modules`, binutils and Zig 0.15.2 or newer. Build the matching variant immediately before the test.

```sh
cargo build-guest-runtime-x86-64-pam-shell
RUNTIME_BINARY=target/x86_64-unknown-linux-musl/guest-runtime/lasper-guest-runtime
cargo test -p lasper-guest-runtime --test wrapper --features pam-shell --locked -- \
    --sudo --pam-shell --binary "$RUNTIME_BINARY"
```

[CI](../.github/workflows/ci.yml) runs each row on both x86_64 and aarch64.

| Variant | Common runtime suites | PAM wrapper | IPv4 suite |
| --- | --- | --- | --- |
| Standard | Yes | — | — |
| `network-ipv4` | Yes | — | Yes |
| `pam-shell` | Yes | Yes | — |
| `pam-shell-network-ipv4` | Yes | Yes | Yes |

Both PAM variants check the two embedded ELFs at build time. The wrapper fixture exercises the runner's glibc and Linux-PAM. Testing the musl path end to end requires a musl guest with PAM. CI packages all four variants on both architectures and checks local file links in the bundled guides. Only pushes to `main` upload the eight archives and their checksums as workflow artifacts. GitHub Releases are published manually.

## Verifying ELF layout and packaging releases

[`.github/scripts/verify-guest-runtime.sh`](../.github/scripts/verify-guest-runtime.sh) inspects the built ELF headers with `readelf` to confirm that the binary is `ET_DYN` (PIE), has no `PT_INTERP` program interpreter or `DT_NEEDED` shared libraries, aligns all `LOAD` and `GNU_RELRO` segments to the architecture's maximum page size (`4 KiB` on `x86_64`, `64 KiB` on `aarch64`), and leaves no writable data sharing the first RELRO page. Passing `--run` on a native host also verifies `--identify` output against `lasper-guest-protocol`'s `verify_identity` example, checks `--help`, and confirms unknown flags exit with `64`.

```sh
.github/scripts/verify-guest-runtime.sh x86_64-unknown-linux-musl --run
```

To assemble a release `.tar.gz` and `.sha256` locally, build the musl release client and package each runtime immediately after building it. All variants share the same binary path. The final argument to [`.github/scripts/package-release.sh`](../.github/scripts/package-release.sh) labels the current binary and defaults to `standard`.

```sh
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
cargo build -p lasper-guest-test-client --release --locked --target x86_64-unknown-linux-musl
cargo build-guest-runtime-x86-64
bash .github/scripts/package-release.sh x86_64-unknown-linux-musl "$(git rev-parse HEAD)" target/dist
cargo build-guest-runtime-x86-64-network-ipv4
bash .github/scripts/package-release.sh x86_64-unknown-linux-musl "$(git rev-parse HEAD)" target/dist network-ipv4
```

## Runtime design constraints

`lasper-guest-runtime` compiles with `#![no_std]` and `#![no_main]`. Its assembly `_start` stub relocates the static PIE (`entry_relocation`), applies `mprotect` to `GNU_RELRO`, parses `LASPER_GUEST_*` environment policy on the initial kernel stack, and switches broker and wrapper executions onto an explicitly mapped stack (`entry_stack`) before any `fork` or `clone`.

Because the runtime has no heap allocator, large buffers must never be placed on the stack; use explicit anonymous mappings sized from protocol capacities and keep compile-time layout assertions in sync when changing request or worker structures (see [Memory & Stack Budgets](memory-layout.md)). Preserve all `unsafe` preconditions documented on process-forking, signal-masking, and descriptor-closing functions in `crates/guest-runtime/src/`.
