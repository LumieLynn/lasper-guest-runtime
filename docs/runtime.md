# Guest Runtime Reference

`lasper-guest-runtime` is the guest-side executable that runs inside a `systemd-nspawn` container to serve host-initiated commands and interactive shells. It is compiled as a freestanding `no_std` static Linux PIE with no libc or general-purpose heap allocator, allowing it to run inside minimal or non-systemd root filesystems without external dependencies.

For a practical walkthrough with `lasper-guest-test-client`, see [Getting Started](getting-started.md). For automatic IPv4 configuration on `host0`, see [IPv4 on `host0`](network-ipv4.md).

## Command-line interface

```text
lasper-guest-runtime --broker <DIRECTORY> [--network-ipv4]
lasper-guest-runtime wrap [--network-ipv4] -- <PROGRAM> [ARGS...]
lasper-guest-runtime --identify
lasper-guest-runtime --help | -h
lasper-guest-runtime wrap --help | -h
```

| Invocation | Behavior |
| --- | --- |
| `--broker <DIRECTORY>` | Run the session broker directly in `<DIRECTORY>`, which must already exist inside the guest with owner `uid 0` and mode `0700`. |
| `wrap -- <PROGRAM> [ARGS...]` | Prepare `/var/opt/lasper`, fork the broker, wait for its listener, and replace the wrapper process via `execve` with `<PROGRAM>` (an absolute guest path). |
| `--network-ipv4` | Enable the broker-supervised `host0` DHCPv4 client when `container=systemd-nspawn` is present (available only in `network-ipv4` builds). |
| `--identify` | Write the fixed 32-byte [`RuntimeIdentity`](compatibility.md#static-runtimeidentity-and-live-negotiation) build record to `stdout` and exit `0`. |
| `argv[0]` equal to `/lib/systemd/systemd` or `/usr/lib/systemd/systemd` | Automatic PID 1 init wrapper; prepares `/var/opt/lasper`, forks the broker, sets `argv[0]` to `/sbin/init`, and `execve`s `/sbin/init` with all remaining arguments. |

## Starting modes

All paths in the `.nspawn` configurations below refer to the guest filesystem unless explicitly marked as a host path.

### Direct broker (`Boot=no`)

When a container does not need a separate init system or foreground application, start the broker directly as the main container process.

```ini
[Exec]
Boot=no
ProcessTwo=no
Parameters=/opt/lasper/guest-runtime --broker /var/opt/lasper

[Files]
TemporaryFileSystem=/var/opt/lasper:mode=0700
BindReadOnly=/absolute/host/path/lasper-guest-runtime:/opt/lasper/guest-runtime
```

With `ProcessTwo=no`, the broker runs as PID 1 and acts as a child subreaper. Setting `ProcessTwo=yes` places `systemd-nspawn`'s stub init at PID 1 and runs the broker beneath it as PID 2. Because `--broker` never creates directories on its own, the `TemporaryFileSystem=` mount (or a pre-created `0700` root-owned directory) is required.

### Explicit command wrapper (`Boot=no` with `wrap`)

When a container should run a specific guest program while also accepting host sessions, launch that program through `wrap`.

```ini
[Exec]
Boot=no
Parameters=/opt/lasper/guest-runtime wrap -- /absolute/guest/program arg1 arg2

[Files]
TemporaryFileSystem=/var/opt/lasper:mode=0700
BindReadOnly=/absolute/host/path/lasper-guest-runtime:/opt/lasper/guest-runtime
```

The wrapper prepares `/var/opt/lasper`, forks the broker child with `CLONE_PIDFD`, and waits up to 5 seconds for the broker to bind its socket before calling `execve` on the target program, which keeps the wrapper's PID. Across `execve`, the wrapper preserves the original working directory, standard I/O descriptors, inherited file descriptors, signal mask and dispositions, and `umask`. It also checks device and inode numbers beforehand so it refuses to `execve` itself recursively.

The broker holds a `pidfd` for the wrapper/payload process and waits on a `CLOEXEC` status socketpair before admitting host clients. If `execve` fails, the wrapper reports the `errno` over that channel and the broker unlinks its socket and exits cleanly; once `execve` succeeds, the broker begins serving connections and shuts down automatically when the payload process eventually exits.

### Automatic PID 1 init handoff (`Boot=yes`)

When booting a full non-systemd distribution image under `Boot=yes`, `systemd-nspawn` probes `/lib/systemd/systemd` and `/usr/lib/systemd/systemd` before `/sbin/init`. Binding `lasper-guest-runtime` over one of those unused candidate paths lets `nspawn` invoke the runtime as PID 1 without modifying `/sbin/init` in the image.

```ini
[Exec]
Boot=yes

[Files]
TemporaryFileSystem=/var/opt/lasper:mode=0700
BindReadOnly=/absolute/host/path/lasper-guest-runtime:/lib/systemd/systemd
```

Before using this configuration, verify inside a `chroot` of the guest rootfs that neither `/lib/systemd/systemd` nor `/usr/lib/systemd/systemd` exists (even as a broken or relative symlink) and that `/sbin/init` resolves to the image's real init executable; see [Getting Started](getting-started.md#booting-the-images-sbininit-bootyes) for the verification script. Binding over an installed systemd binary will break container boot.

When invoked via either init-candidate path, the runtime checks `argv[0]` before any CLI flag parsing, verifies that its guest PID is `1` (exiting with status `64` otherwise), starts the broker, rewrites `argv[0]` to `/sbin/init` so multi-call inits like BusyBox select the right applet, and forwards every remaining argument unchanged to `/sbin/init`. Any `Parameters=` setting in `[Exec]` therefore passes arguments to `/sbin/init` rather than to `lasper-guest-runtime`, so remove any `Boot=no` `Parameters=` entry when switching modes.

## Runtime directory (`/var/opt/lasper`)

The runtime places its state in `/var/opt/lasper` rather than `/run` because non-systemd init scripts commonly mount a new `tmpfs` over `/run` after PID 1 starts, which would hide a socket bound before `execve(/sbin/init)`. Mounting `TemporaryFileSystem=/var/opt/lasper:mode=0700` in `.nspawn` also gives the broker private writable storage when the container rootfs is mounted with `ReadOnly=yes`.

If no `tmpfs` is mounted on `/var/opt/lasper` and the guest rootfs is writable, `wrap` and the `Boot=yes` entry create missing parent directories with mode `0755` and `/var/opt/lasper` with mode `0700` while leaving existing directories' permissions untouched. Regardless of how the directory is created, startup fails unless the final `/var/opt/lasper` directory is a real directory (not a symlink) owned by guest `uid 0` with exact mode `0700`.

| File in `/var/opt/lasper` | Mode | Purpose |
| --- | --- | --- |
| `guest-exec.sock` | `0600` | `AF_UNIX` (`SOCK_STREAM`) control listener. Pass `--socket` / `ClientOptions.endpoint` on the host if `--broker` uses another directory. |
| `broker.lock` | `0600` | Persistent lock file acquired before removing a stale `guest-exec.sock`, keeping a stable inode across broker restarts. |
| `host0.lease`, `host0.status`, `host0.log`, `host0.log.1` | `0600` | Lease, status, and rotating event logs written when `network-ipv4` is active; see [IPv4 on `host0`](network-ipv4.md#runtime-files-and-diagnostics). |

## Process supervision and account setup

```text
broker (up to 32 active guardian slots; PR_SET_CHILD_SUBREAPER)
 ├── guardian (one per host connection; runs protocol loop and reaps worker tree)
 │    └── worker (resolves guest account, hands off FDs, waits for Start, calls execve)
 │         └── target command or login shell (+ descendants)
 └── network child (optional; manages DHCPv4 on host0)
```

The broker accepts connections on `guest-exec.sock` and forks an isolated guardian process for each connection, up to 32 concurrent guardians. A guardian slot remains occupied until `wait` confirms the guardian has exited, even after its socket closes, and the broker reaps any leftover descendants if a guardian fails abnormally.

Each connection prepares one worker and permits at most one `Start` request. During `PrepareRequest`, the guardian creates the PTY or `stdout`/`stderr` pipes (`stdin` for piped commands comes from `/dev/null`), forks the worker, and sends `PrepareReady` with the data descriptors, worker `pidfd`, and `IdentityV1` socket. A subsequent `StartAccepted` frame confirms only that the guardian accepted `Start`; actual `execve` success or failure, command exit status, and descendant reaping are reported in `Exit` frames until a final report sets `cleanup` to `Complete`. If the host cancels, sends `Close`, or disconnects at any point, the guardian terminates and reaps the worker and its descendants automatically, even when it can no longer deliver the final `Exit` report over the closed socket.

Worker account setup reads `/etc/passwd` and (when present) `/etc/group` directly inside the guest without libc, NSS, PAM, `logind`, or password authentication. Each file may be at most 64 KiB, every non-comment record must be valid, `uid` and `gid` may not be `u32::MAX`, and an account may belong to at most 256 groups in total (if `/etc/group` is missing, supplementary groups are cleared to the primary GID). For PTY sessions, the worker assigns terminal ownership to the target `uid` and `gid`, switches supplementary groups, GID, and UID, and changes to the account's home directory. Login shells require an executable shell path in `/etc/passwd` whose basename is neither `nologin` nor `false` (otherwise setup fails at stage `login_disabled` with `errno 13`) and receive a leading `-` in `argv[0]`; explicit commands execute `argv[0]` directly as an absolute guest path without invoking a shell unless one is specified.

Before `execve`, the worker populates `HOME`, `USER`, `LOGNAME`, and `SHELL` from `/etc/passwd`, sets `PATH` to `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, and adds `TERM=dumb` for `Terminal` sessions only. Caller-supplied `environment` entries are then applied in wire order, replacing any default of the same name (an empty string `""` produces `NAME=` rather than unsetting the variable) without altering the already-established credentials or working directory.

## Timeout and lease environment variables

Running commands have no time limit unless the host includes `execution_timeout_ms` in `Start`, which is measured on the guest's monotonic clock starting when `Start` is accepted. Pre-start handshake, preparation, and lease budgets are configured on the guest through environment variables read when `lasper-guest-runtime` starts.

| Variable | Default (ms) | Allowed range (ms) | Purpose |
| --- | --- | --- | --- |
| `LASPER_GUEST_HELLO_TIMEOUT_MS` | `1000` | `1 ..= u64::MAX / 2` | Maximum time between accepting a connection and finishing `Hello`. |
| `LASPER_GUEST_PREPARE_RECEIVE_TIMEOUT_MS` | `5000` | `1 ..= u64::MAX / 2` | Maximum time after `Hello` to receive a complete `PrepareRequest`. |
| `LASPER_GUEST_WORKER_SETUP_TIMEOUT_MS` | `5000` | `1 ..= u64::MAX / 2` | Maximum time to fork and set up the worker after validating `PrepareRequest`. |
| `LASPER_GUEST_PREPARED_LEASE_MS` | `45000` | `1 ..= 300000` (Profile 1.0) | Lease duration granted in `PrepareReady` and on each `KeepPrepared` renewal. |

Every variable must be a positive ASCII decimal integer within range, or runtime startup aborts immediately with exit code `78`. Once `Start` is accepted, `LASPER_GUEST_PREPARED_LEASE_MS` no longer applies. If a slow guest environment needs longer setup budgets, increase both the guest variable above and the corresponding `ClientTimeouts` field on the host (see [Host Client API Guide](client-api.md#timeouts-and-prepared-leases)).

## Runtime exit codes and diagnostics

Startup, CLI, and wrapper handoff failures write a diagnostic line to `stderr` identifying the failure category, operation, and `errno` (when available), then exit with the corresponding `FailureClass` code below. Session-level errors after the broker is running do not terminate the broker; they are returned to the host over the control socket as `Error` or `Exit` frames.

| Exit code | `FailureClass` | Condition |
| --- | --- | --- |
| `0` | — | Clean broker exit, `--help`, or `--identify`. |
| `64` | `Usage` | Invalid CLI arguments, init-candidate path invoked outside PID 1, relative wrapper program, or wrapper pointed at itself. |
| `65` | `Protocol` | Unrecoverable framing or protocol violation. |
| `69` | `Unavailable` | Missing kernel support (such as `pidfd`), or `host0` client skipped due to namespace checks. |
| `70` | `Internal` | Internal invariant failure or panic (`panic = "abort"`). |
| `71` | `System` | OS syscall failure with an `errno` other than `EACCES`, `EPERM`, or `ETIMEDOUT`. |
| `74` | `Io` | I/O error writing CLI output or reading internal startup channels. |
| `75` | `TimedOut` | Wrapper-to-broker readiness wait or timed operation expired (`ETIMEDOUT`). |
| `77` | `Permission` | Permission or ownership check failed (`EACCES` or `EPERM`). |
| `78` | `Configuration` | Invalid `LASPER_GUEST_*` environment value or invalid `/var/opt/lasper` ownership/mode. |
| `126` | `Exec` | Wrapper failed to `stat` or `execve` the target payload. |
| `127` | `Artifact` | Missing runtime artifact. |

## Trust boundary

Host-side checks in `lasper-guest-host-transport` prove via `systemd-machined`, `pidfd`s, `/proc`, and kernel socket credentials which container and guest UID/GID own the broker and worker processes. Those checks treat `lasper-guest-runtime` itself as trusted guest supervisor code; they cannot independently prove what binary a compromised guardian or guest root administrator chose to `execve`.
