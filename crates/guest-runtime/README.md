# `lasper-guest-runtime`

`lasper-guest-runtime` is the freestanding `no_std` static Linux PIE that runs inside a `systemd-nspawn` container to supervise command and login-shell sessions for the host. It operates without libc, a dynamic linker, D-Bus, or guest systemd, and can run directly (`--broker`), wrap a target program (`wrap`), or interpose on `Boot=yes` startup before handing PID 1 off to `/sbin/init`. When built with the optional `network-ipv4` feature, its broker also supervises a built-in DHCPv4 client on `host0`.

See [Guest Runtime Reference](../../docs/runtime.md) for CLI options, `.nspawn` configurations, `/var/opt/lasper` directory rules, timeout variables, and exit codes, [IPv4 on `host0`](../../docs/network-ipv4.md) for the built-in DHCPv4 client, and [Development & Testing](../../docs/development.md) for static-PIE build commands and test suites.
