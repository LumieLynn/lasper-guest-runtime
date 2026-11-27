# `lasper-rootfs-path`

`lasper-rootfs-path` resolves guest filesystem paths safely from the host relative to an already-pinned container root directory descriptor (`RootfsAccess`). It wraps Linux `openat2` with `O_PATH | O_CLOEXEC` and `RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS` so guest-absolute symlinks stay confined inside the container root and procfs magic links cannot escape to the host.

`lasper-guest-host-transport` uses `RootfsAccess` to locate `/var/opt/lasper/guest-exec.sock` inside a pinned container leader's root without calling `setns()`; see [Host Client API Guide](../../docs/client-api.md).
