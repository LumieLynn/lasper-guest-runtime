# `lasper-guest-host-transport`

`lasper-guest-host-transport` is the Tokio-based host library for running commands and interactive login shells inside a `systemd-nspawn` container running `lasper-guest-runtime`. It keeps the host process in its own namespaces, pins the registered container leader and hosting unit cgroup via `MachineTarget`, connects through a pinned guest-root handle. Attached operations return a `Session` with PTY or pipe handles. `prepare_login` and `prepare_shell` share `ManagedTerminalPreparation`. Both expose an execution ID before Start, as does `prepare_detached`. Use that ID to inspect or stop the tree across connections.

See [Host Client API Guide](../../docs/client-api.md) for target resolution, `GuestClient` configuration, `open_attached_shell`, session states, I/O ownership rules, and error handling, and [Wire Protocol Specification](../../docs/wire-protocol.md) for the underlying wire contract.
