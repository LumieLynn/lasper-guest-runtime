//! The broker endpoint is relative to the guest root. The terminal and D-Bus
//! paths refer to the host.

/// This default must match the runtime's directory and socket name.
pub const BROKER_SOCKET: &str = "/var/opt/lasper/guest-exec.sock";
/// Interactive I/O uses the controlling terminal even when stdio is redirected.
pub const CONTROLLING_TERMINAL: &str = "/dev/tty";

// These object paths address managers on the host system bus.
pub const MACHINE_MANAGER: &str = "/org/freedesktop/machine1";
pub const SYSTEM_MANAGER: &str = "/org/freedesktop/systemd1";
