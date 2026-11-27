# `lasper-guest-host-transport`

`lasper-guest-host-transport` is the Tokio-based host library for running commands and interactive login shells inside a `systemd-nspawn` container running `lasper-guest-runtime`. It keeps the host process in its own namespaces, pins the registered container leader and hosting unit cgroup via `MachineTarget`, connects through a pinned guest-root handle, and returns a `Session` control owner paired with `PtyMaster` or `PipeReader` I/O handles.

See [Host Client API Guide](../../docs/client-api.md) for target resolution, `GuestClient` configuration, `open_shell`, session states, I/O ownership rules, and error handling, and [Wire Protocol Specification](../../docs/wire-protocol.md) for the underlying wire contract.
