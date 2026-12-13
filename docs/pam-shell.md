# PAM shell sessions

Use `shell --user USER` when the host chooses the account and the guest should apply its PAM account and session policy. The executor skips password authentication because the host has already selected the user. The guest can still deny access through its account or session checks. For an interactive password prompt, use [login](login.md).

The CLI first requests a managed shell. If the extension is unavailable, the CLI announces an attached fallback. That shell bypasses PAM and ends on disconnect. To request it explicitly, use `shell-attached`. If the guest accepts the extension but PAM later rejects the account, the client reports the failure without retrying.

A managed shell has an execution ID. See [Execution lifecycle](execution-lifecycle.md#terminal-disconnect-and-logout) for what happens when you disconnect or log out.

## How a static runtime uses guest libraries

The broker and guardian run as a freestanding static PIE, but PAM loads modules from the guest at runtime. Those modules need a compatible dynamic loader and libc. A [PAM build](development.md#guest-runtime-with-pam-shell-sessions) embeds two smaller dynamic PIE executables for the same CPU architecture. Only the selected shell worker runs one of them. This keeps the guest's dynamic loader, libc, PAM library and PAM modules together in a separate process.

```mermaid
flowchart TD
    A["Static runtime with two embedded ELFs"] --> B{"Guest interpreter"}
    B -->|glibc| C["shell-glibc"]
    B -->|musl| D["shell-musl"]
    C --> E["Prepare seals executor and request in separate memfds"]
    D --> E
    E --> F["Start runs the executor via execveat"]
    F --> G["Guest loader and libc"]
    G --> H["Guest libpam.so.0 and login service"]
    H --> I["Child runs the requested program"]
    I --> J["Executor reports child status and closes PAM session"]
```

The [build script](../crates/guest-runtime/build/shell.rs) compiles the same C source twice with Zig, targeting `gnu.2.17` and `musl`. It checks each ELF's interpreter and libc dependency with `readelf` before embedding the bytes. A static musl executor would be unable to load PAM dynamically.

The glibc target sets a symbol version baseline so building on a recent distribution does not force the guest to match the build machine's glibc. The guest still needs a compatible loader and libraries. Neither libc nor PAM modules are bundled. A successful ELF check alone cannot establish that a particular guest's PAM policy works.

## Selecting an executor

The guest offers managed shell only when the runtime entered via the [automatic wrapper](runtime.md#starting-modes), was built with `pam-shell` and can [identify the interpreter](../crates/guest-runtime/src/session/shell/interpreter.rs). An explicit `wrap -- /sbin/init` leaves this extension disabled even when the payload runs as PID 1.

| Architecture | glibc loader | musl loader |
| --- | --- | --- |
| x86_64 | `/lib64/ld-linux-x86-64.so.2` | `/lib/ld-musl-x86_64.so.1` |
| aarch64 | `/lib/ld-linux-aarch64.so.1` | `/lib/ld-musl-aarch64.so.1` |

With one installed loader, the runtime selects its executor directly. With both present, it reads the ELF `PT_INTERP` entry of `/bin/sh`, `/usr/bin/env` and `/proc/1/exe` in order, taking the first recognized path. This accommodates guests with compatibility loaders. If neither loader exists or the choice remains ambiguous, the extension is unavailable.

## From Prepare to cleanup

1. **Prepare** writes the selected ELF and the serialized request to separate sealed memory files. The host verifies the guest-root launcher. No PAM session has opened yet.
2. **Start** runs the executor with `execveat(AT_EMPTY_PATH)`. Its environment is empty. Only the status and request descriptor numbers follow its name in argv. Caller environment entries travel inside the request.
3. **Account setup** uses guest libc to look up the user and initialize supplementary groups. The [executor](../crates/guest-runtime/src/session/shell/executor.c) loads `libpam.so.0` with `dlopen`, selects the `login` PAM service and sets `PAM_TTY`. It seeds the PAM environment with account defaults and caller entries.
4. **Session setup** runs `pam_acct_mgmt`, attempts to establish credentials and calls `pam_open_session`. The executor checks the selected account after both the account and session stacks. A credential establishment error is diagnostic. Account or session rejection prevents launch. The executor never calls `pam_authenticate`.
5. **Program launch** uses the resulting PAM environment. The child takes the foreground process group, sets terminal ownership, switches GID and UID, enters the home directory and executes the program. The default shell receives a login-style argv[0]. An explicit command uses the supplied argv.
6. **Exit** reports the program's wait status. The executor closes the PAM session, deletes credentials and ends the transaction. The guardian continues supervising descendants until the tree is empty.

## Interpreting failures

| Observation | What to check |
| --- | --- |
| CLI announces attached fallback | Check the running runtime variant, automatic wrapper entry and loader paths. The SDK reports extension unavailability to the caller. |
| `shell_executor` failure | Check the reported errno and PTY diagnostics. Preparing executable memory files, launching the ELF or loading guest Linux-PAM can fail. |
| `pam` failure | Check the guest's `login` service, installed modules and account policy. An interactive challenge cannot be answered on this path. |
| Execution ID but no program status | Inspect launch state and reason. A failure before the requested program ran can produce a final report without a wait status. |
| Program exited but tree still active | PAM teardown or descendants may still be running. Inspect the same ID again or request a stop. |

The guest selects the executor before it tries to load PAM. For example, a guest can have a recognized loader and lack `libpam.so.0`. That failure occurs after Start. The CLI reports it and never retries through the attached path.
