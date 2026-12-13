# Getting Started

This guide walks through configuring `systemd-nspawn` to run `lasper-guest-runtime` inside a non-systemd container and connecting to it from the host with `lasper-guest-test-client`. You can use it to test a rootfs image manually before integrating `lasper-guest-host-transport` into a host application.

Inside the container, the broker is a long-running background process that listens on `/var/opt/lasper/guest-exec.sock` and supervises command and shell sessions. On the host, `lasper-guest-test-client` queries `systemd-machined` to verify the container leader and opens the broker socket through a pinned handle to the guest root without entering guest namespaces.

## Prerequisites

Use an `x86_64` or `aarch64` Linux host with `pidfs` (Linux 6.9 or newer), `systemd-nspawn`, a system D-Bus, and `systemd-machined` reporting a nonzero `LeaderPIDFDId` (systemd 258 or newer). You will need `sudo` on the host so the client can inspect `/proc/<leader>` and connect to the guest's `0700` socket directory.

Prepare a disposable directory copy of a non-systemd rootfs matching your host architecture, such as Alpine, Void, Devuan, Slackware, or Gentoo OpenRC. The examples use `/bin/sh`, `/bin/sleep`, a root account in `/etc/passwd`, `/proc`, `/dev/null`, and `/dev/ptmx`. The standard runtime has no libc dependency. Guest programs and optional PAM sessions use the libraries provided by the image.

## Getting the binaries

### From a release archive

Choose an archive and its matching `.sha256` file from [GitHub Releases](https://github.com/LumieLynn/lasper-guest-runtime/releases). The table shows the `v0.1.0-preview.3` archives for `x86_64`. On `aarch64`, replace `x86_64` in the filename with `aarch64`.

| Archive | Managed PAM shell | Built-in IPv4 client |
| --- | --- | --- |
| `lasper-guest-runtime-linux-x86_64.tar.gz` | No | No |
| `lasper-guest-runtime-linux-x86_64-network-ipv4.tar.gz` | No | Yes |
| `lasper-guest-runtime-linux-x86_64-pam-shell.tar.gz` | Yes | No |
| `lasper-guest-runtime-linux-x86_64-pam-shell-network-ipv4.tar.gz` | Yes | Yes |

All four variants support `exec -d` and `session` in every startup mode. The automatic wrapper also enables `login`. For a managed `shell`, choose a PAM variant and use the automatic wrapper with a guest that provides Linux-PAM. If the guest already manages `host0`, choose a variant without the built-in IPv4 client.

From the extracted directory, set the paths to both binaries, the diagnostic script, and your test rootfs.

```sh
RUNTIME="$(realpath ./lasper-guest-runtime)"
CLIENT="$(realpath ./lasper-guest-test-client)"
DIAG_SCRIPT="$(realpath ./collect-diagnostics.sh)"
ROOTFS=/absolute/path/to/test-rootfs
```

### From a source checkout

Follow [Building the binaries](development.md#building-the-binaries) in `docs/development.md` to build the client and select a runtime variant. The standard build is sufficient for the quick foreground run. To try managed `shell`, choose a `pam-shell` build and the automatic wrapper below.

From the repository root, set the paths for your native architecture.

```sh
RUNTIME="$(realpath target/$(uname -m)-unknown-linux-musl/guest-runtime/lasper-guest-runtime)"
CLIENT="$(realpath target/debug/lasper-guest-test-client)"
DIAG_SCRIPT="$(realpath crates/guest-test-client/scripts/collect-diagnostics.sh)"
ROOTFS=/absolute/path/to/test-rootfs
```

### Checking the binaries

Check both executables before starting the container. The client lists the commands available in your build.

```sh
"$RUNTIME" wrap --help
"$CLIENT" --help
```

If you open a second host terminal while `systemd-nspawn` stays in the foreground, define `CLIENT` and `DIAG_SCRIPT` there as well.

## Starting the runtime in `systemd-nspawn`

The runtime binary is bind-mounted read-only into the guest and stores its socket and lock file in `/var/opt/lasper`. All examples below register the container under the machine name `lasper-test`.

| Mode | Typical use | Container PID 1 |
| --- | --- | --- |
| `Boot=no` with `wrap` | Quick foreground testing, or running one guest program alongside the broker | Wrapped guest program (or nspawn's stub init with `--as-pid2`) |
| `Boot=no` with `--broker` | Dedicated command and shell sandbox with no separate init | `lasper-guest-runtime --broker` (or nspawn's stub init) |
| `Boot=yes` with the runtime bound at an init candidate | Full non-systemd distribution image (OpenRC, runit, SysVinit, BusyBox init) | The guest image's original `/sbin/init` |

For managed login or PAM shell, use the automatic wrapper setup below. The quick foreground example supports attached shells and detached commands. Changing its payload to `/sbin/init` leaves those capabilities unchanged.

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

For this setup, continue with [Connecting from the host](#connecting-from-the-host). The next section describes an alternative startup mode.

### Booting the image's `/sbin/init` (`Boot=yes`)

With `Boot=yes`, `systemd-nspawn` probes `/lib/systemd/systemd` and `/usr/lib/systemd/systemd` before falling back to `/sbin/init`. The bind mount below makes nspawn invoke the runtime as PID 1 with `argv[0]` set to `/lib/systemd/systemd`. This selects the [automatic wrapper](runtime.md#starting-modes). The runtime waits for the broker listener, then executes `/sbin/init` in the same process.

Use this setup only on images without systemd installed. Before adding the bind mount, run a `chroot` check inside the rootfs to confirm that `/sbin/init` is executable and neither systemd candidate path exists (running inside `chroot` ensures symlinks resolve against the guest root).

```sh
sudo chroot "$ROOTFS" /bin/sh -ec '
    test -f /sbin/init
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

Check that the displayed `/sbin/init` is the intended init program for this image. The checks above cannot establish what that program does.

An earlier test mount can leave an empty file or directory at `/lib/systemd/systemd`. If the check fails, inspect the existing path before reusing the rootfs.

Once the check passes, configure the container's `.nspawn` file (replacing `/absolute/host/path/lasper-guest-runtime` with the path in `RUNTIME`) and start the container.

```ini
[Exec]
Boot=yes

[Files]
TemporaryFileSystem=/var/opt/lasper:mode=0700
BindReadOnly=/absolute/host/path/lasper-guest-runtime:/lib/systemd/systemd
```

If you are switching an existing `.nspawn` file from `Boot=no` to `Boot=yes`, remove any `Parameters=` line that previously launched `--broker` or `wrap`. The automatic wrapper forwards all remaining arguments to `/sbin/init`. If the container also uses `VirtualEthernet=yes` and needs automatic IPv4 setup on `host0`, see [IPv4 on `host0`](network-ipv4.md).

## Connecting from the host

Before running commands, confirm on the host that `systemd-machined` has registered the running container.

```sh
machinectl show lasper-test -p Name -p Leader -p LeaderPIDFDId -p Unit
```

Check that `Leader` and `LeaderPIDFDId` are both present and nonzero. The client uses the second value to verify that its open pidfd refers to the process registered by `systemd-machined`. A numeric PID alone can be reused.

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
sudo "$CLIENT" exec --machine lasper-test --timeout 10 -- /bin/sleep 1
```

**Starting services on OpenRC and SysVinit guests.** Many service scripts launch a daemon and rely on PID 1 to adopt it when its parent exits. With attached `exec`, the runtime can adopt the daemon and terminate it as soon as the script exits, even if the script reported success. If the service should run independently, configure the guest to start it at boot. See [Services started from an execution](execution-lifecycle.md#services-started-from-an-execution).

### Running detached commands (`exec -d`)

A detached command uses `/dev/null` for all three standard streams. `exec -d` prints an execution ID when the broker has confirmed startup. The process tree stays under the guest guardian when the submitting client exits. The ID remains active while descendants are alive, including when the original command has already exited. Redirect output inside the guest if you need to keep it.

```sh
ID=$(sudo "$CLIENT" exec --machine lasper-test -d -- /bin/sleep 120)
sudo "$CLIENT" session --machine lasper-test list
sudo "$CLIENT" session --machine lasper-test inspect "$ID"
sudo "$CLIENT" session --machine lasper-test stop "$ID"
```

The example saves the ID from standard output. `list` shows active executions followed by up to 64 recent results, newest first. Restarting the broker clears the list.

For a detached command, `inspect` includes the command preview and execution timeout. Check the primary process status and the tree state separately. A shell can exit while a background job is still running. After `stop` queues termination, inspect the same ID again to confirm cleanup.

### Opening an interactive shell

Use `shell` from an interactive host terminal to open a shell for the chosen guest account.

```sh
sudo "$CLIENT" shell --machine lasper-test --user root
```

The client tries a [managed PAM session](pam-shell.md) first. This requires the [automatic wrapper](runtime.md#starting-modes), a runtime built with `pam-shell`, and a supported guest loader. The guest must also provide Linux-PAM and a working `login` service. The host selects the account. There is no password prompt.

Look at the message printed before the shell starts.

- **Managed shell session** includes an execution ID. Press `Ctrl+]` three times within one second to disconnect. The guardian keeps the PTY open and discards subsequent output. Use the ID with `session inspect` or `session stop`. There is no reattach command.
- **Attached fallback** (announced as `opening an attached session without PAM`) occurs when the guest cannot offer the requested extension, including on the standard build. Disconnecting triggers cleanup. Attached shells have no execution ID and never appear in `session list`. If preparation or PAM startup fails, the client reports the failure and does not retry.

By default the guest starts the account shell. Pass an absolute path after `--` to choose a program. The client forwards `TERM`, `COLORTERM` and `NO_COLOR` when present. Repeat `-E` to set or override values.

```sh
sudo "$CLIENT" shell --machine lasper-test --user root -E EDITOR=vi -- /bin/sh -l
```

To request attached lifetime explicitly, use `shell-attached` for the configured shell or `exec --tty` for a specific program.

```sh
sudo "$CLIENT" shell-attached --machine lasper-test --user root
sudo "$CLIENT" exec --tty --machine lasper-test --user root -- /bin/sh -l
```

Note that `shell-attached` doesn't offer Linux-PAM.

If a managed shell ID appears to be missing, use the same client binary and machine name for both commands. Check whether the broker restarted or the result has already left its retained history.

### Logging in through the guest (`login`)

Use the [automatic wrapper](runtime.md#starting-modes) with a guest that provides `/bin/login`. Run the following from an interactive host terminal.

```sh
sudo "$CLIENT" login --machine lasper-test
```

The guest's [`/bin/login`](login.md) prompts for the account and applies the guest's authentication and session policy. The client supplies any host terminal values to the login program, which controls what reaches the shell. The client prints an execution ID before submitting Start. On logout it returns after the launcher exits and it drains trailing terminal output for up to 250 ms.

Press `Ctrl+]` three times within one second to disconnect. The login and any remaining processes stay under the guardian. Use `session inspect` and `session stop` with the printed ID. Use the same ID to inspect an unconfirmed Start.

## Client CLI and exit status reference

| Command or flag | Default | Description |
| --- | --- | --- |
| `exec [OPTIONS] -- <PROGRAM> [ARGS...]` | — | Run `<PROGRAM>` (absolute guest path) with piped `stdout`/`stderr` and `/dev/null` stdin unless `--tty` is passed. |
| `shell [OPTIONS] [-- PROGRAM ARGS...]` | — | Try a managed PAM shell with attached fallback. |
| `shell-attached [OPTIONS]` | — | Run the account shell directly with attached lifetime. |
| `-E, --env NAME=VALUE` (both shell commands) | — | Set a guest environment entry. Repeat for multiple entries. |
| `login [OPTIONS]` | — | Start an interactive login with guest authentication and a managed lifetime. |
| `--machine <NAME>` | *(required)* | Registered container name in `systemd-machined`. |
| `--user <USER>` (`exec`, `shell`, `shell-attached`) | `root` | Select the guest account. |
| `--socket <PATH>` | `/var/opt/lasper/guest-exec.sock` | Broker socket path inside the guest root. |
| `session --machine NAME list` | — | List active and recently reaped managed executions. |
| `session --machine NAME inspect ID` | — | Show launch state, primary status and tree state. |
| `session --machine NAME stop ID` | — | Request cleanup of the execution tree. |
| `-d, --detach` (`exec` only) | off | Run with all three streams on `/dev/null` and print the execution ID. |
| `--tty` (`exec` only) | off | Run over an interactive PTY instead of pipes; requires a host terminal. |
| `--timeout <SECONDS>` (`exec` only) | unlimited | Whole-second execution limit measured from `Start` acceptance. |

| Outcome or signal | Exit code and behavior |
| --- | --- |
| Normal guest command exit with confirmed cleanup | Returns the guest command's exit status (`0..=255`). |
| Guest command terminated by signal with confirmed cleanup | Returns `128 + signal`. |
| Invalid command-line arguments | Prints usage message and exits with `2`. |
| Target lookup, connection, setup, timeout, or cleanup error | Prints diagnostic (including failing stage and `errno` when reported) to `stderr` and exits with `125`. |
| Guest `execve` returns `ENOENT` or `ENOTDIR` | Prints the error and exits with `127`. |
| Guest `execve` returns any other error | Prints the error and exits with `126`. |
| `exec -d` confirms startup | Prints the execution ID and exits with `0`. Use `session inspect` to read the primary process result. |
| Managed login reports a launcher exit (`worker_exited`) | Returns its exit status or `128 + signal`. A waiting login parent can report a different status from the account shell. |
| Managed shell reports program exit (`worker_exited`) | Returns the program status or `128 + signal`. PAM cleanup can continue. |
| Managed terminal is stopped by its supervisor (`supervisor_stopped`) | Prints the reason and exits with `125`, including when `session stop` terminates the launcher with `SIGTERM`. |
| `Ctrl+]` detach from a managed terminal | Exits with `0`. The tree remains available to `session inspect` and `session stop`. |
| Successful `session list`, `inspect`, or `stop` | Returns `0`. A queued stop may still be in progress. |
| Unknown execution ID or lost guardian on `session stop` | Returns `125`. |
| Uncertain `Start` outcome after submission | Warns on `stderr` that the command may have run, never retries automatically, and exits with `125`. |
| Attached output streams stay open more than 1 s after session completion | Stops waiting for external writers, reports a drain timeout, and exits with `125`. |
| `SIGINT` / `SIGTERM` in piped `exec`, or `SIGTERM` in an attached PTY session | Cancels before `Start` or requests session cleanup (`Close`), then exits with `125`. `Ctrl-C` in PTY mode goes to the guest over the PTY. |
| `SIGTERM` while observing a started managed terminal | Disconnects and exits with `143`. |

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
