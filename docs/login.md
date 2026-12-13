# Managed login sessions

Use `login` when the guest should prompt for an account and authenticate the user. The client connects your terminal to the guest's `/bin/login` over a PTY. If the host chooses the account, see [PAM shell sessions](pam-shell.md).

## Starting a login

With the [automatic wrapper](runtime.md#starting-modes) and a guest that provides `/bin/login`, run the following from a host terminal. Set `CLIENT` as in [Getting Started](getting-started.md).

```sh
sudo "$CLIENT" login --machine lasper-test
```

During [extension negotiation](protocol-extensions.md), the guardian checks how the runtime started. An explicit `wrap -- /sbin/init` leaves login disabled even if the guest boots normally. The automatic wrapper can offer login before guest services are ready. If the guest lacks `/bin/login`, the launch fails when the worker tries to execute it after Start.

The client prints an execution ID before submitting Start. If the connection drops before the client confirms launch, use `session inspect` with that ID to check whether the login started. Retrying could open a second login.

## From worker verification to the login prompt

The account is still unknown when the host verifies the worker. The host checks that the worker runs as guest root using the pinned worker identity, kernel socket credentials and guest UID and GID mappings. After Start the worker executes `/bin/login` with no arguments on the controlling PTY.

A successful `execve` means the login program is running. The user still has to enter an account at the prompt. The guest handles authentication, switches accounts and sets up the session, including PAM where configured.

`LoginTerminal` accepts `TERM`, `COLORTERM`, and `NO_COLOR`. When the caller supplies any of them, transport requests `TERMINAL_ENVIRONMENT` and the guest checks that selection before starting a worker. The launcher starts with the runtime's fixed `PATH`, `TERM=dumb`, and any supplied terminal values. The values the final shell receives depend on the guest login program and its session policy.

## Disconnecting, logging out and stopping a login

**Disconnecting** leaves the login running. Press `Ctrl+]` three times within one second to detach. The client also detaches on local input EOF. The guardian keeps the PTY open and drains output, so a shell waiting for input can remain alive indefinitely. There is no way to reattach.

**Logging out** ends the shell. The client reports the status of the process that ran `/bin/login`. If the login program replaces itself with the shell, the client receives the shell's status. If a parent waits for the shell, its status can differ. [BusyBox login](https://github.com/mirror/busybox/blob/master/loginutils/login.c) can run the session in a child depending on its build configuration. [Shadow 4.13](https://github.com/shadow-maint/shadow/blob/4.13/src/login.c) can keep a parent for PAM cleanup.

Descendants can keep the PTY slave open after the launcher exits. Waiting for EOF could then keep the host terminal occupied indefinitely. Once the launcher exits, the client drains trailing output for up to 250 ms and returns. The guardian continues to supervise any remaining processes.

**Stopping the login** requests termination of the entire execution tree. This can include a [service started from the shell](execution-lifecycle.md#services-started-from-an-execution). Set `ID` to the printed execution ID and check the tree before stopping it. Since the broker can acknowledge a queued request, inspect the same ID again to confirm completion.

```sh
sudo "$CLIENT" session --machine lasper-test inspect "$ID"
sudo "$CLIENT" session --machine lasper-test stop "$ID"
sudo "$CLIENT" session --machine lasper-test inspect "$ID"
```

## Observing a login from Rust

`prepare_login()` returns a `ManagedTerminalPreparation` with the execution ID and verified launcher observation. Save the ID before submitting Start so it is available if the future is cancelled or startup is unconfirmed.

`start()` consumes the preparation. An accepted Start yields the `ManagedTerminalSession` and `PtyMaster` for interactive relay. If the launcher already exited or cleanup is underway, a reported outcome can yield both handles for output and observation only. An early launch failure is available in `ManagedTerminalStart::report` alongside the PTY and session. See the [client API reference](client-api.md#managed-terminals-and-attached-shells) for the Start results.

`wait_for_primary()` resolves on a launcher wait status, a final report without a status, or loss of observation. The first validated report with a wait status supplies the launcher result even after stop or tree completion updates. Use the separate management connection to observe the tree at any point. Dropping the session handle after Start disconnects the observer.

## Terminal behavior

[util-linux login](https://github.com/util-linux/util-linux/blob/v2.42.4/login-utils/login.c) can close and reopen the PTY slave during startup. While the slave is closed, a read from the master can return `EIO` even though the login program is still running. Since the [Linux PTY driver](https://github.com/torvalds/linux/blob/master/drivers/tty/pty.c) allows the same master to become usable again, the host retries after a delay while watching for launcher exit. A launcher result wakes a pending retry so the relay can read any queued output before returning.

While attached, the host relay reads the PTY and handles resizes. The guardian retains a copy of the master to keep the terminal open when the host closes its copy. Both descriptors share file status flags. Once the control connection is gone, the guardian restores `O_NONBLOCK`, polls for PTY readiness, and discards output in bounded batches so broker stop and child reaping can still run. If the slave hangs up, the guardian temporarily removes the master from its wait set and retries on a timer.

The host continues reading for the detach escape while a guest write is blocked. It queues up to 16 KiB of ordinary input awaiting a write. Detach forwards queued input the guest PTY can accept immediately. If pending input exceeds the buffer capacity, the client reports the overflow and disconnects, leaving the login managed by its execution ID.

## Checking a guest login implementation

Start `login` from a terminal and inspect the printed ID from a second terminal. Check that the guest prompts for the account. After login, compare the terminal settings with those of the host and run `exit 23`. The status returned to the host depends on whether the login program replaced itself with the shell or waited for a child.

Repeat the login and press `Ctrl+]` three times within one second. Use `session inspect` to check the tree, then `session stop` to end it. Inspect the same ID again to confirm cleanup. The [wrapper tests](development.md#standalone-elf-entry-wrapper-and-pid-1-suites) exercise the launch protocol with a fixture. These manual checks also exercise the image's login binary, account database and session configuration.
