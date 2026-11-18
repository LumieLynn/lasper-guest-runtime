# Lasper Guest Runtime

Lasper Guest Runtime provides command execution and interactive shells for `systemd-nspawn` root filesystems that use a non-systemd init; its `Boot=yes` startup is only safe when the systemd init-candidate path it uses is absent. In this mode, the runtime replaces itself with the image's original `/sbin/init`, which remains PID 1.

The host stays in its own namespaces throughout the connection. `guest-host-transport` uses `systemd-machined` to verify the registered leader and unit cgroup, then finds the guest socket through a pinned handle to the guest root. This binds each connection to the registered machine without calling `setns()`. The host therefore needs `systemd-machined` and access to a system bus, while the guest needs neither systemd nor D-Bus.

The two sides share the contract defined by `guest-protocol`: `guest-runtime` implements guest-side execution, and `guest-host-transport` provides the host API. The [`guest-test-client` guide](crates/guest-test-client/README.md) is the practical starting point. It walks through nspawn configuration and both init startup modes, then shows how to run a command or open an interactive shell. The `local-accounts` and `rootfs-path` crates provide supporting account parsing and guest-root path resolution.

The guest executable is a Linux static PIE with a custom `no_std` entry point, so it does not require a guest libc or dynamic loader.

## Download

[GitHub Releases](https://github.com/LumieLynn/lasper-guest-runtime/releases) provides Linux bundles for x86_64 and aarch64. Each archive contains the static guest runtime, the static host client, and the setup guide. Successful [main CI runs](https://github.com/LumieLynn/lasper-guest-runtime/actions/workflows/ci.yml?query=branch%3Amain) also provide bundles under **Artifacts**.

Download the `.tar.gz` and matching `.sha256` for your architecture. Check and extract the archive from the download directory. This example uses x86_64.

```sh
sha256sum -c lasper-guest-runtime-linux-x86_64.tar.gz.sha256
tar -xzf lasper-guest-runtime-linux-x86_64.tar.gz
cd lasper-guest-runtime-linux-x86_64
```

Follow the [guest-test-client guide](crates/guest-test-client/README.md) from that directory.

## Build and test

From the repository root, build the test client and x86_64 guest executable with:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build -p lasper-guest-test-client --locked
cargo build-guest-runtime-x86-64
```

`cargo build-guest-runtime-x86-64` is a Cargo alias defined in [`.cargo/config.toml`](.cargo/config.toml). It selects the `guest-runtime` profile and x86_64 musl compilation target, then uses `rust-lld` to produce a static PIE without a dynamic linker. The aarch64 alias sets 64 KiB page-size values so RELRO remains protected on hosts with larger pages.

For aarch64, install the Rust target with `rustup target add aarch64-unknown-linux-musl`, then run `cargo build-guest-runtime-aarch64`. The guest executable must match the guest's architecture.

Run formatting and the regular workspace tests with:

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
```

CI also runs the runtime scenarios that require user namespaces or root privileges on both x86_64 and aarch64 Linux.
