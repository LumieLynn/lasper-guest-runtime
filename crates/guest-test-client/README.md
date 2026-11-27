# `lasper-guest-test-client`

`lasper-guest-test-client` is a standalone host CLI built on `lasper-guest-host-transport` and `zbus` for testing and operating a running `lasper-guest-runtime` container. It resolves registered containers through `systemd-machined`, streams piped `exec` output or relays raw terminal PTYs (`shell` and `exec --tty`), and ships with `scripts/collect-diagnostics.sh` for read-only host inspection.

See [Getting Started](../../docs/getting-started.md) for `systemd-nspawn` setup, CLI flags, exit status rules, and diagnostic collection.
