# Guest Runtime Reference

`lasper-guest-runtime` is the guest-side executable that runs inside a `systemd-nspawn` container to serve host-initiated commands and interactive shells. The broker and guardians run in a freestanding `no_std` static Linux PIE without libc or a general-purpose heap allocator. Guest programs use their own dependencies. The optional PAM shell executor loads the guest's libc and Linux-PAM after Start.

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
| `--identify` | Write the fixed 32-byte `RuntimeIdentity` build record to `stdout` and exit `0`. |
| `argv[0]` equal to `/lib/systemd/systemd` or `/usr/lib/systemd/systemd` | Select the automatic wrapper before CLI parsing. Requires guest PID 1. See [Starting modes](#starting-modes). |

## Starting modes

All paths in the `.nspawn` configurations below refer to the guest filesystem unless explicitly marked as a host path.

The runtime selects the **automatic wrapper** when its own `argv[0]` exactly matches `/lib/systemd/systemd` or `/usr/lib/systemd/systemd` and its guest PID is 1. A matching name at any other PID exits with status 64. The runtime checks this before parsing CLI flags.

The internal `booted` flag records which entry was taken. The runtime never reads the host's `Boot=` setting or tests whether the payload implements init. For example, launching the runtime as PID 1 with `wrap -- /sbin/init` selects the explicit wrapper even if the payload boots the entire distribution.

| Runtime entry | `booted` | Managed terminal policy |
| --- | --- | --- |
| Direct `--broker`, even as PID 1 | false | Neither terminal extension is offered. |
| Explicit `wrap`, including `wrap -- /sbin/init` as PID 1 | false | Same as direct broker. |
| Automatic wrapper | true | The guest offers login. Shell additionally requires a `pam-shell` build and a recognized guest loader. |

The wrapper checks that the payload does not resolve to the wrapper itself. The broker checks the `execve` handoff and monitors the payload with a pidfd. Neither check establishes service readiness. The guest can offer login even if `/bin/login` is missing. Launching it will then fail after Start.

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

Use this configuration only on images without systemd. Run the [guest filesystem checks](getting-started.md#booting-the-images-sbininit-bootyes) before mounting the runtime. They check that both candidate paths are unused and that `/sbin/init` is executable. Verify separately that it points to the init program you intend to run.

The automatic wrapper first sets `argv[0]` to `/sbin/init` so multi-call programs such as BusyBox select the init applet. It starts the broker, waits for its listener and executes `/sbin/init` with the remaining arguments unchanged. Remove any `Parameters=` line intended for the runtime CLI when switching to this setup.

After the handoff, PID 1 can start services alongside the broker. With one execution running, the process tree might look like this.

```text
PID 1: image's /sbin/init
├── lasper-guest-runtime broker (child subreaper)
│   └── guardian (session subreaper)
│       └── worker and its descendants
└── services started independently by init
```

The guardian can only adopt processes in its own branch of the tree. Services started by PID 1 are outside that branch. Running the same service script from a shell under the guardian can therefore change [who supervises the daemon](#process-supervision).

## Runtime directory (`/var/opt/lasper`)

The runtime places its state in `/var/opt/lasper` rather than `/run` because non-systemd init scripts commonly mount a new `tmpfs` over `/run` after PID 1 starts, which would hide a socket bound before `execve(/sbin/init)`. Mounting `TemporaryFileSystem=/var/opt/lasper:mode=0700` in `.nspawn` also gives the broker private writable storage when the container rootfs is mounted with `ReadOnly=yes`.

If no `tmpfs` is mounted on `/var/opt/lasper` and the guest rootfs is writable, the explicit and automatic wrappers create missing parent directories with mode `0755` and `/var/opt/lasper` with mode `0700` while leaving existing directories' permissions untouched. Regardless of how the directory is created, startup fails unless the final `/var/opt/lasper` directory is a real directory (not a symlink) owned by guest `uid 0` with exact mode `0700`.

| File in `/var/opt/lasper` | Mode | Purpose |
| --- | --- | --- |
| `guest-exec.sock` | `0600` | `AF_UNIX` (`SOCK_STREAM`) control listener. Pass `--socket` / `ClientOptions.endpoint` on the host if `--broker` uses another directory. |
| `guest-sessions.sock` | `0600` | Management listener for listing, inspecting, and stopping managed executions by ID. |
| `broker.lock` | `0600` | Persistent lock file acquired before removing a stale `guest-exec.sock`, keeping a stable inode across broker restarts. |
| `host0.lease`, `host0.status`, `host0.log`, `host0.log.1` | `0600` | Lease, status, and rotating event logs written when `network-ipv4` is active; see [IPv4 on `host0`](network-ipv4.md#runtime-files-and-diagnostics). |

## Process supervision

```text
broker (PR_SET_CHILD_SUBREAPER)
 ├── guardian (one per execution connection, supervises and reaps the worker tree)
 │    └── worker (execs the command, account shell, login launcher or PAM executor after Start)
 │         └── descendants
 └── network child (optional; manages DHCPv4 on host0)
```

The broker accepts connections on `guest-exec.sock` and forks an isolated guardian for each. The registry grows as guardians are admitted. Each record stays active until `wait` confirms the guardian has exited, even after its socket closes. The broker reaps any leftover descendants if a guardian fails abnormally.

Each execution connection prepares one worker and permits at most one `Start` request. The guardian allocates the selected I/O, forks the worker, and sends `PrepareReady` with any data descriptors, the worker `pidfd`, and the `IdentityV1` socket. `StartAccepted` acknowledges receipt of Start. `Exit` reports carry exec, wait, and cleanup observations.

The guardian cleans up a preparation abandoned before Start or an attached execution whose host disconnects. A detached command, managed login or managed shell can outlive the connection after Start. Its guardian continues to reap descendants. The broker's management listener reports the tree state and accepts stop requests while the guardian is active.

For both managed terminal modes the guardian keeps a PTY master and drains output after disconnect. This lets programs continue writing after the client leaves. The management socket exposes primary exit and tree completion separately. A queued stop requests termination of the tree. The broker retains up to 64 reaped results in memory.

### Services and child subreapers

The broker and each guardian enable Linux `PR_SET_CHILD_SUBREAPER`. This affects OpenRC and SysVinit service scripts that launch a daemon directly and rely on PID 1 to adopt it when its parent exits. If the script runs under a guardian, the kernel normally reparents the daemon to that guardian, the nearest living subreaper in its ancestry.

For example, `exec -d -- /sbin/rc-service example start` can leave the daemon under the guardian after `rc-service` exits. The execution ID remains active and `session stop` can terminate the service. With attached `exec`, cleanup begins as soon as `rc-service` exits and can terminate the daemon immediately. See [Services started from an execution](execution-lifecycle.md#services-started-from-an-execution).

## Account and environment setup

### Commands and attached shells

For attached and detached commands and attached account shells, the worker reads `/etc/passwd` and (when present) `/etc/group` directly inside the guest. Each file may be at most 64 KiB, every non-comment record must be valid, `uid` and `gid` may not be `u32::MAX`, and an account may belong to at most 256 groups in total (if `/etc/group` is missing, supplementary groups are cleared to the primary GID). The worker assigns PTY ownership to the target account when applicable, switches supplementary groups, GID, and UID, and changes to the account's home directory. An attached account shell requires an executable shell path in `/etc/passwd` whose basename is neither `nologin` nor `false` (otherwise setup fails at stage `login_disabled` with `errno 13`) and receives a leading `-` in `argv[0]`. An explicit command executes its supplied absolute path directly.

On those paths the worker populates `HOME`, `USER`, `LOGNAME`, and `SHELL` from `/etc/passwd`, sets `PATH` to `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, and adds `TERM=dumb` for PTYs. Caller-supplied environment entries replace defaults of the same name. An empty value produces `NAME=`.

### Managed login and PAM shell

Both managed terminal extensions require the [automatic wrapper](#starting-modes). Managed login invokes `/bin/login` as guest root with no arguments. The guest login program prompts for the account and handles authentication, account switching, and session setup.

A `pam-shell` build also checks for a supported glibc or musl loader before offering managed shells. After Start the embedded executor uses the guest's libc and Linux-PAM to check the selected account, open a session and supervise the requested program. The primary status belongs to that program. A PAM failure can leave the tree complete without a program exit status.

## Timeout and lease environment variables

Running commands have no time limit unless the host includes `execution_timeout_ms` in `Start`, which is measured on the guest's monotonic clock starting when `Start` is accepted. Pre-start handshake, preparation, and lease budgets are configured on the guest through environment variables read when `lasper-guest-runtime` starts.

| Variable | Default (ms) | Allowed range (ms) | Purpose |
| --- | --- | --- | --- |
| `LASPER_GUEST_HELLO_TIMEOUT_MS` | `1000` | `1 ..= u64::MAX / 2` | Maximum time between accepting a connection and finishing `Hello`. |
| `LASPER_GUEST_PREPARE_RECEIVE_TIMEOUT_MS` | `5000` | `1 ..= u64::MAX / 2` | Time after `Hello` to finish any extension exchange and receive a complete `PrepareRequest`. |
| `LASPER_GUEST_WORKER_SETUP_TIMEOUT_MS` | `5000` | `1 ..= u64::MAX / 2` | Maximum time to fork and set up the worker after validating `PrepareRequest`. |
| `LASPER_GUEST_PREPARED_LEASE_MS` | `45000` | `1 ..= 300000` (Profile 1.0) | Lease duration granted in `PrepareReady` and on each `KeepPrepared` renewal. |

Each of these four timeout and lease values must be a positive ASCII decimal integer within range, or runtime startup aborts immediately with exit code `78`. Once `Start` is accepted, `LASPER_GUEST_PREPARED_LEASE_MS` no longer applies. If a slow guest environment needs longer setup budgets, increase both the guest variable above and the corresponding `ClientTimeouts` field on the host.

## Runtime exit codes and diagnostics

Startup, CLI, and wrapper handoff failures write a diagnostic line to `stderr` identifying the failure category, operation, and `errno` (when available), then exit with the corresponding `FailureClass` code below. Session-level errors after the broker is running do not terminate the broker; they are returned to the host over the control socket as `Error` or `Exit` frames.

| Exit code | `FailureClass` | Condition |
| --- | --- | --- |
| `0` | — | Clean broker exit, `--help`, or `--identify`. |
| `64` | `Usage` | Invalid CLI arguments, init-candidate path invoked outside PID 1, relative wrapper program, or wrapper pointed at itself. |
| `65` | `Protocol` | Unrecoverable framing or protocol violation. |
| `69` | `Unavailable` | Missing kernel support (such as `pidfd`). A failed namespace check can also cause the network child alone to exit with `69` while the broker continues running. |
| `70` | `Internal` | Internal invariant failure or panic (`panic = "abort"`). |
| `71` | `System` | OS syscall failure with an `errno` other than `EACCES`, `EPERM`, or `ETIMEDOUT`. |
| `74` | `Io` | I/O error writing CLI output or reading internal startup channels. |
| `75` | `TimedOut` | Wrapper-to-broker readiness wait or timed operation expired (`ETIMEDOUT`). |
| `77` | `Permission` | Permission or ownership check failed (`EACCES` or `EPERM`), including invalid directory ownership or mode in direct `--broker` mode. |
| `78` | `Configuration` | Invalid timeout or lease setting, or failure to prepare `/var/opt/lasper` in either wrapper mode. |
| `126` | `Exec` | Wrapper failed to `stat` or `execve` the target payload. |
| `127` | `Artifact` | Missing runtime artifact. |

## Trust boundary

Host-side checks in `lasper-guest-host-transport` prove via `systemd-machined`, `pidfd`s, `/proc`, and kernel socket credentials which container and guest UID/GID own the broker and worker processes. Those checks treat `lasper-guest-runtime` itself as trusted guest supervisor code; they cannot independently prove what binary a compromised guardian or guest root administrator chose to `execve`.
