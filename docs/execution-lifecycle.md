# Execution lifecycle

A client can disconnect while a program runs. A program can exit while its descendants keep running. The broker tracks these events separately so another client can inspect or stop a managed execution.

## Choose a lifetime

| CLI operation | Standard I/O | Primary process | After the client disconnects following Start |
| --- | --- | --- | --- |
| `exec` | Null stdin, piped stdout and stderr | Requested command | Guardian requests cleanup |
| `exec --tty` | PTY | Requested command | Guardian requests cleanup |
| `shell-attached` or attached fallback | PTY | Account shell or fallback command | Guardian requests cleanup |
| `exec -d` | All streams on `/dev/null` | Requested command | Guardian supervises the tree by ID |
| `login` | PTY | Guest login launcher | Guardian keeps the PTY and supervises the tree by ID |
| Managed `shell` | PTY | Account shell or requested command | Guardian keeps the PTY and supervises the tree by ID |

Only the [automatic wrapper](runtime.md#starting-modes) offers managed login. Managed shell also requires a [PAM build and a recognized guest loader](pam-shell.md#selecting-an-executor). An explicit `wrap -- /sbin/init` offers neither managed terminal extension. Detached commands are available in all startup modes with `MANAGED_EXECUTION` negotiated.

The CLI prints **Managed shell session** and an execution ID when it selects the PAM path. If the extension is unavailable, `shell` announces attached fallback. A failure after selection ends the attempt. The [SDK](client-api.md#managed-terminals-and-attached-shells) leaves fallback to the caller.

## From preparation to launch

The broker starts a guardian for an execution connection. The guardian prepares a worker and the requested I/O. The host verifies the worker before submitting Start. A managed preparation exposes an execution ID composed of the broker ID and the preparation ID.

| Observation | What the caller knows |
| --- | --- |
| Prepare returned | The worker is ready. The caller can still abandon the preparation. |
| Start accepted | The guest accepted responsibility for the launch attempt. Setup or exec can still fail. |
| Launch started | The primary executable has started. For login, authentication may still be ahead. |
| Primary status available | The observed process exited or was signaled. Descendants or PAM teardown can still be active. |
| Tree complete | The guardian confirmed that all children in its care have been reaped. |

Save the ID before submitting Start. If the reply is lost, inspect that ID over the [management socket](wire-protocol.md#management-socket). Resubmitting could run the same work twice. Before Start, losing the control connection or letting the preparation lease expire causes cleanup for every mode.

## A command that outlives its parent

In a guest with `/bin/sh` and `sleep`, run the following from the host. Set `CLIENT` as in [Getting Started](getting-started.md).

```sh
ID=$(sudo "$CLIENT" exec --machine lasper-test -d -- /bin/sh -c 'sleep 120 & exit 23')
sudo "$CLIENT" session --machine lasper-test inspect "$ID"
```

The client writes the execution ID to standard output after confirming launch. The example saves it in `ID`. Once the shell exits, the primary status is 23. While `sleep` is still running, the tree remains active. A later inspection shows a complete tree with the same primary status. To end the wait early, use the original ID.

```sh
sudo "$CLIENT" session --machine lasper-test stop "$ID"
sudo "$CLIENT" session --machine lasper-test inspect "$ID"
```

Stop queues termination. If inspection still shows `Stopping`, check again after the guardian has reaped the remaining processes. A configured execution timeout or broker shutdown can also end a live tree.

## Terminal disconnect and logout

Pressing `Ctrl+]` three times within one second detaches the managed terminal client. The guardian retains a PTY master and drains subsequent output so a writer can continue. There is no terminal replay or reattach operation. A shell waiting for input can remain alive indefinitely. Use `session stop` to terminate it.

A shell can run a builtin, replace itself with another program under the same PID or start a background job before the first prompt. Since a process snapshot cannot reliably tell whether the shell is idle, the guardian keeps supervising it even when it is the only process left.

Logging out can return the host terminal while descendants remain. The client waits for the primary result and briefly drains trailing output. The SDK exposes this boundary through `wait_for_primary()`. A `draining` report carries a primary status while supervision continues.

- [Managed login](login.md) starts `/bin/login` without arguments. Some implementations replace themselves with the shell. Others keep a parent to wait for the shell and close the session. The parent's status can differ from the shell's.
- [Managed shell](pam-shell.md#from-prepare-to-cleanup) reports the program's status through the PAM executor. A failure before the program runs can leave a complete tree without a primary status.

## How the guardian determines completion

The primary process can exit while its children are still running. To keep track of them, the [guardian](../crates/guest-runtime/src/session/children.rs) acts as a child subreaper. Linux reparents orphaned descendants to the nearest living subreaper in their ancestry. This gives the guardian a way to wait for them even if they leave the original process group.

A nonblocking wait returning zero means children remain. Once the guardian has reaped the last child, a further wait returns `ECHILD` and the guardian reports completion.

The broker is also a subreaper so it can adopt children left behind if a guardian exits unexpectedly. When the broker reaps the guardian, it first checks for queued reports. Without a completion report, the [broker registry](../crates/guest-runtime/src/broker/registry.rs) records `GuardianLost` and preserves any observed primary status. Cleanup remains unconfirmed.

### Services started from an execution

Many OpenRC and SysVinit service scripts start the daemon themselves and rely on the kernel to reparent it to PID 1 when its parent exits. Because the guardian sets `PR_SET_CHILD_SUBREAPER` before it creates the worker, a daemon started this way through `exec` or a guest shell normally becomes a child of the guardian. A double fork or a call to `setsid()` still leaves it in the execution's process tree.

For example, on an OpenRC guest, replace `example` with the name of a service that starts a daemon this way.

```sh
ID=$(sudo "$CLIENT" exec --machine lasper-test -d -- /sbin/rc-service example start)
sudo "$CLIENT" session --machine lasper-test inspect "$ID"
```

You may see a successful exit status for `rc-service` while the tree remains active. The daemon keeps the execution alive. What happens next depends on how you started it.

- With `exec -d`, `session stop` requests termination of the entire tree, including the daemon.
- With attached `exec`, cleanup begins when `rc-service` exits. The daemon can therefore stop immediately even though the script reported success.
- With managed `login` or `shell`, the daemon can keep the execution active after logout. Stopping the original terminal session can also stop the service.

If the service should run independently of the session, configure the guest to start it at boot or ask an existing supervisor outside the session to launch it. In the [automatic wrapper setup](runtime.md#starting-modes), PID 1 starts the broker and the boot services in separate branches of the process tree. The guardian can only adopt descendants in its own branch.

## Finding a missing execution

1. Check whether the operation printed a managed ID. Attached sessions have no management record.
2. Check the machine and broker generation. A restart clears the registry and invalidates previous IDs.
3. Check the querying client. The broker filters list, inspect and stop by the [kinds the client understands](wire-protocol.md#management-socket). A client using the original LGS3 operations can see login and detached command records while shell records remain hidden.
4. Check retention. The broker lists active executions followed by the last 64 reaped records, newest first. A missing historical record alone cannot establish whether a command ran.
