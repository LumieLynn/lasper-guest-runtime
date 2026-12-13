# `lasper-guest-test-client`

`lasper-guest-test-client` is a standalone host CLI built on `lasper-guest-host-transport` and `zbus`. It resolves registered containers through `systemd-machined`. Use `exec` to run a command, `shell --user USER` to try a managed PAM shell with attached fallback, `shell-attached` to request attached lifetime directly, and `login` to open the guest's interactive login on a PTY. Use `session list`, `session inspect` and `session stop` for managed terminals and detached commands. The client also ships with `scripts/collect-diagnostics.sh` for read-only host inspection.

See [Getting Started](../../docs/getting-started.md) for `systemd-nspawn` setup, CLI flags, exit status rules, and diagnostic collection.
