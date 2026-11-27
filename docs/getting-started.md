# Getting Started

This guide walks through configuring `systemd-nspawn` to run `lasper-guest-runtime` inside a non-systemd container and connecting to it from the host with `lasper-guest-test-client`. You can use it to test a rootfs image manually before integrating `lasper-guest-host-transport` into a host application.

Inside the container, the broker is a long-running background process that listens on `/var/opt/lasper/guest-exec.sock` and supervises command and shell sessions. On the host, `lasper-guest-test-client` queries `systemd-machined` to verify the container leader and opens the broker socket through a pinned handle to the guest root without entering guest namespaces.

## Prerequisites

The host must run Linux (`x86_64` or `aarch64`) with `pidfd_open`, `openat2`, and `SO_PEERPIDFD` (Linux 6.5+), along with `systemd-nspawn`, `systemd-machined` reporting a nonzero `LeaderPIDFDId`, and a system D-Bus. You will need `sudo` on the host so the client can inspect `/proc/<leader>` and connect to the guest's `0700` socket directory.

Prepare a disposable directory copy of a non-systemd rootfs matching your host architecture, such as Alpine, Void, Devuan, Slackware, or Gentoo OpenRC. The guest needs `/proc`, `/dev/null`, `/dev/ptmx`, and `/etc/passwd`, and does not need libc, systemd, or D-Bus.

## Getting the binaries

If you downloaded a prebuilt release archive, set shell variables for the binaries, diagnostic script, and guest rootfs from inside the extracted directory.

```sh
RUNTIME="$(realpath ./lasper-guest-runtime)"
CLIENT="$(realpath ./lasper-guest-test-client)"
DIAG_SCRIPT="$(realpath ./collect-diagnostics.sh)"
ROOTFS=/absolute/path/to/test-rootfs
```

If you are working from a source checkout, install the musl target for your architecture, build both binaries from the repository root, and record their paths. On `aarch64`, replace `x86_64-unknown-linux-musl` with `aarch64-unknown-linux-musl` and use `cargo build-guest-runtime-aarch64`.

```sh
rustup target add x86_64-unknown-linux-musl
cargo build-guest-runtime-x86-64
cargo build -p lasper-guest-test-client --locked

RUNTIME="$(realpath target/x86_64-unknown-linux-musl/guest-runtime/lasper-guest-runtime)"
CLIENT="$(realpath target/debug/lasper-guest-test-client)"
DIAG_SCRIPT="$(realpath crates/guest-test-client/scripts/collect-diagnostics.sh)"
ROOTFS=/absolute/path/to/test-rootfs
```

If you open a second host terminal to run client commands while `systemd-nspawn` stays in the foreground, define `CLIENT` and `DIAG_SCRIPT` in that terminal as well. Both executables provide `--help` output (including `"$CLIENT" exec --help`, `"$CLIENT" shell --help`, and `"$RUNTIME" wrap --help`) without a running container.

## Starting the runtime in `systemd-nspawn`

The runtime binary is bind-mounted read-only into the guest and stores its socket and lock file in `/var/opt/lasper`. All examples below register the container under the machine name `lasper-test`.

| Mode | Typical use | Container PID 1 |
| --- | --- | --- |
| `Boot=no` with `wrap` | Quick foreground testing, or running one guest program alongside the broker | Wrapped guest program (or nspawn's stub init with `--as-pid2`) |
| `Boot=no` with `--broker` | Dedicated command and shell sandbox with no separate init | `lasper-guest-runtime --broker` (or nspawn's stub init) |
| `Boot=yes` init handoff | Full non-systemd distribution image (OpenRC, runit, SysVinit, BusyBox init) | The guest image's original `/sbin/init` |

### Quick foreground run (`Boot=no` with `wrap`)

The fastest way to try the runtime without writing a `.nspawn` file is to launch `systemd-nspawn` directly on the command line with `wrap`. The wrapper forks the broker, waits for the socket to become ready, and calls `execve` on `/bin/sleep 86400`, which inherits PID 1.

```sh
sudo systemd-nspawn \
    --settings=no \
    --directory="$ROOTFS" \
    --machine=lasper-test \
    --register=yes \
    --console=pipe \
    --tmpfs=/var/opt/lasper:mode=0700 \
    --bind-ro="$RUNTIME:/opt/lasper/guest-runtime" \
    /opt/lasper/guest-runtime wrap -- /bin/sleep 86400
```

Leave `systemd-nspawn` running in that terminal and open another host terminal for the connection tests below. When `/bin/sleep` exits, the broker stops automatically. Substitute another binary present in your image if `/bin/sleep` is absent, or see [Guest Runtime Reference](runtime.md#starting-modes) for `.nspawn` configurations that run `--broker` directly.

### Booting the image's `/sbin/init` (`Boot=yes`)

When `Boot=yes` is configured, `systemd-nspawn` looks for `/lib/systemd/systemd` and `/usr/lib/systemd/systemd` before falling back to `/sbin/init`. On a non-systemd rootfs where those systemd paths do not exist, binding `lasper-guest-runtime` to `/lib/systemd/systemd` causes `nspawn` to start the runtime as PID 1. The runtime forks the broker and immediately calls `execve` on `/sbin/init`, leaving the image's real init running as PID 1.

Use this setup only on images without systemd installed. Before adding the bind mount, run a `chroot` check inside the rootfs to confirm that `/sbin/init` is executable and neither systemd candidate path exists (running inside `chroot` ensures symlinks resolve against the guest root).

```sh
sudo chroot "$ROOTFS" /bin/sh -ec '
    test -x /sbin/init
    for candidate in /lib/systemd/systemd /usr/lib/systemd/systemd; do
        if test -e "$candidate" || test -L "$candidate"; then
            echo "Check failed: $candidate already exists; do not bind the runtime over it" >&2
            exit 1
        fi
    done
    ls -l /sbin/init
'
```

Note that an earlier test mount can leave an empty file or directory at `/lib/systemd/systemd`; remove that leftover mount target if you are reusing a disposable rootfs from an earlier run.

Once the check passes, configure the container's `.nspawn` file (replacing `/absolute/host/path/lasper-guest-runtime` with the path in `RUNTIME`) and start the container.

```ini
[Exec]
Boot=yes

[Files]
TemporaryFileSystem=/var/opt/lasper:mode=0700
BindReadOnly=/absolute/host/path/lasper-guest-runtime:/lib/systemd/systemd
```

If you are switching an existing `.nspawn` file from `Boot=no` to `Boot=yes`, remove any `Parameters=` line that previously launched `--broker` or `wrap`. In `Boot=yes` mode, every argument in `Parameters=` is forwarded directly to `/sbin/init` rather than parsed by `lasper-guest-runtime`. If the container also uses `VirtualEthernet=yes` and needs automatic IPv4 setup on `host0`, see [IPv4 on `host0`](network-ipv4.md).

## Connecting from the host

Before running commands, confirm on the host that `systemd-machined` has registered the running container.

```sh
machinectl show lasper-test -p Name -p Leader -p Unit
```

### Running piped commands (`exec`)

Run a short shell command to verify that `stdout`, `stderr`, and a nonzero exit status all travel back to the host independently. Turn off `set -e` in your host shell first if it is enabled.

```sh
sudo "$CLIENT" exec --machine lasper-test --user root -- \
    /bin/sh -c 'printf "stdout\n"; printf "stderr\n" >&2; exit 7'
printf 'client exit=%s\n' "$?"
```

You should see `stdout`, `stderr`, and `client exit=7`. Everything after `--` is passed to the guest, and the program path must be an absolute path inside the guest filesystem.

Commands have no execution time limit by default. Pass `--timeout SECONDS` to enforce a whole-second execution budget once the guest accepts `Start`.

```sh
sudo "$CLIENT" exec --machine lasper-test --timeout 180 -- /bin/sleep 120
```

### Opening an interactive shell (`shell` and `exec --tty`)

Use `shell` from an interactive host terminal to start the login shell configured in `/etc/passwd` for the chosen guest account.

```sh
sudo "$CLIENT" shell --machine lasper-test --user root
```

The runtime switches to the target account's UID, primary GID, and supplementary groups, enters its home directory, and sets `HOME`, `USER`, `LOGNAME`, `SHELL`, and `PATH` without prompting for a password or opening a PAM or `logind` session. Host `TERM`, `COLORTERM`, and `NO_COLOR` variables are forwarded automatically when present.

Once inside the guest shell, run `id`, `pwd`, and `tty` to check the session environment. You can run `stty size`, resize the host terminal window, and run `stty size` again to verify window-size updates, or run `sleep 30` and press `Ctrl-C` to confirm terminal signal delivery. If you booted with `Boot=yes`, inspect `readlink /proc/1/exe` and `/proc/1/cmdline` to confirm that PID 1 is now the guest's real init (`busybox`, `init`, or `runit`, depending on the distribution). Enter `exit 7` to close the shell and check `printf 'client exit=%s\n' "$?"` back on the host prompt, verifying that normal host terminal echo has been restored.

When you want to pick a specific shell binary or run another full-screen interactive program, use `exec --tty` instead of `shell`.

```sh
sudo "$CLIENT" exec --tty --machine lasper-test --user root -- /bin/bash -l
```

## Client CLI and exit status reference

| Command or flag | Default | Description |
| --- | --- | --- |
| `exec [OPTIONS] -- <PROGRAM> [ARGS...]` | — | Run `<PROGRAM>` (absolute guest path) with piped `stdout`/`stderr` and `/dev/null` stdin unless `--tty` is passed. |
| `shell [OPTIONS]` | — | Open the account's login shell from `/etc/passwd` on an interactive PTY. |
| `--machine <NAME>` | *(required)* | Registered container name in `systemd-machined`. |
| `--user <USER>` | `root` | Existing guest account in `/etc/passwd`. |
| `--socket <PATH>` | `/var/opt/lasper/guest-exec.sock` | Broker socket path inside the guest root. |
| `--tty` (`exec` only) | off | Run over an interactive PTY instead of pipes; requires a host terminal. |
| `--timeout <SECONDS>` (`exec` only) | unlimited | Whole-second execution limit measured from `Start` acceptance. |

| Outcome or signal | Exit code and behavior |
| --- | --- |
| Normal guest command exit with confirmed cleanup | Returns the guest command's exit status (`0..=255`). |
| Guest command terminated by signal with confirmed cleanup | Returns `128 + signal`. |
| Invalid command-line arguments | Prints usage message and exits with `2`. |
| Target lookup, connection, setup, `execve`, timeout, or cleanup error | Prints diagnostic (including failing stage and `errno` when reported) to `stderr` and exits with `125`. |
| Uncertain `Start` outcome after submission | Warns on `stderr` that the command may have run, never retries automatically, and exits with `125`. |
| Output streams stay open more than 1 s after session completion | Stops waiting for external writers, reports a drain timeout, and exits with `125`. |
| `SIGINT` / `SIGTERM` in piped `exec`, or `SIGTERM` in PTY mode | Cancels before `Start` or requests session cleanup (`Close`), then exits with `125` (`Ctrl-C` in PTY mode goes to the guest over the PTY). |

## Collecting diagnostics and stopping

If a connection fails while the container is still running, run `collect-diagnostics.sh` as root to record the `machined` registration, `LeaderPIDFDId`, host cgroup state, `/proc/<leader>` metadata, socket permissions, and recent unit logs. The script never enters guest namespaces and refuses to overwrite an existing output file.

```sh
mkdir -p /tmp/lasper-diagnostics
sudo bash "$DIAG_SCRIPT" lasper-test /tmp/lasper-diagnostics/lasper-test-state.txt
```

Non-systemd guests generally have no journald data for `journalctl -M lasper-test`, so inspect either a foreground `nspawn` terminal or the host unit journal when investigating boot issues.

```sh
unit=$(machinectl show lasper-test -p Unit --value)
sudo journalctl -b -u "$unit" -n 100
```

Stop the container from the host with `sudo machinectl terminate lasper-test`, or run `poweroff` inside a `Boot=yes` guest shell. Both `Boot=no` and `Boot=yes` setups have been verified across LXC rootfs images for `alpine-edge`, `voidlinux`, `devuan-excalibur`, `slackware-current`, and `gentoo-openrc` (where `/sbin/init` defaults to SysVinit unless configured for `openrc-init`).
