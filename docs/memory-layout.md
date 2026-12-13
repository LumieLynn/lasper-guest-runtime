# Memory & Stack Budgets

The static runtime uses anonymous mappings for large request and worker buffers. The guardian decodes a `PrepareRequest` into views that borrow the original payload. This lets it release the decoder workspace before forking while keeping the strings available to the worker.

This document summarizes the runtime's per-process memory mappings and stack budgets, explains how profile capacities determine scratch and environment sizes, and details the compile-time layout checks on `PrepareDecodeStorage`. For protocol field capacities, see [Version & Capability Compatibility](compatibility.md#profile-10-manifest-and-capacities).

## Global memory and stack summary (Profile 1.0)

The fixed decode and worker workspaces use multiples of `64 KiB` to accommodate Linux page sizes of `4 KiB`, `16 KiB` and `64 KiB`. Variable-size buffers such as the Prepare payload request the actual byte count from `mmap`. The kernel rounds the mapping to its page size.

| Region | Size (Profile 1.0) | Owner | Lifetime |
| --- | --- | --- | --- |
| `PrepareStorage` payload mapping | `payload_bytes`, at most the negotiated frame limit minus the 32-byte header (`1 MiB − 32 bytes` at the profile ceiling) | Guardian and worker, via a private copy-on-write mapping | The guardian retains the payload through cleanup. The worker borrows it until exec or exit. |
| Guardian decode mapping (`PrepareDecodeStorage` + unescape scratch) | `64 KiB` (`48 KiB` metadata + `16 KiB` scratch) | Guardian | Allocated to decode and validate `PrepareRequest`; unmapped before forking the worker. |
| Worker base workspace (`WorkerMemory`) | `192 KiB` (`Account` snapshot + `64 KiB + 1` file/argv scratch + `64 KiB` identity packet buffer, rounded up to `64 KiB` boundary) | Worker | From worker preparation until exec or exit. |
| Worker environment workspace (commands, attached shells and managed login) | `64 KiB` (`16 KiB` unescape scratch + `32 KiB` merged `NAME=VALUE\0` buffer + `39` `envp` pointers + padding) | Worker | From worker preparation until exec or exit. |
| [Mapped process stack](../crates/guest-runtime/src/entry_stack.rs) | `1 MiB` worker stack budget plus `64 KiB` for inherited frames, with one additional inaccessible guard page | Broker or wrapper and forked children | The runtime switches stacks before forking. The original stack stays mapped for borrowed arguments and environment strings. |

Commands, attached shells and managed login use `256 KiB` of worker workspace (`192 KiB` + `64 KiB`). A [managed PAM shell](pam-shell.md#from-prepare-to-cleanup) uses the `192 KiB` base workspace and prepares two sealed memory files for the executor and request. It skips the ordinary environment mapping because the executor builds the program environment through PAM after Start.

## Derived scratch and environment formulas

For a connection using `c = selected_profile.capacities()`, the unescape scratch buffer, merged environment byte buffer, and `execve` `envp` pointer array have exact bounds derived from `ProfileCapacities`.

```text
c = selected_profile.capacities()
prepare_unescape_bytes    = max(c.command_argument_bytes, c.environment_bytes)
merged_environment_bytes  = c.default_environment_bytes + c.environment_bytes
environment_pointer_slots = 6 + c.environment_entries + 1

# Profile 1.0 values
prepare_unescape_bytes    = max(4096, 16384) = 16384  (16 KiB)
merged_environment_bytes  = 16384 + 16384    = 32768  (32 KiB)
environment_pointer_slots = 6 + 32 + 1       = 39
```

Build-wide constants (such as `MAX_PREPARE_UNESCAPE_BYTES` and `BUILD_MERGED_ENVIRONMENT_BYTES`) represent compile-time storage ceilings across all profiles in the build, whereas codec validation always checks a connection against its negotiated `c`.

Instead of copying every decoded string into separate heap buffers, `PrepareRequest` stores lightweight borrowed slices (`EscapedStr` / `&str`) pointing directly into the raw JSON payload held in `PrepareStorage`. During validation, the decoder reuses the single `16 KiB` unescape scratch buffer one string at a time to check UTF-8 validity, decoded byte length, and NUL absence. To verify that `environment` names are strictly sorted and unique without allocating a second `16 KiB` buffer, the decoder streams the previous entry's borrowed name view fragment by fragment against the current decoded name in scratch.

## `PrepareDecodeStorage` 48 KiB metadata layout

`PrepareDecodeStorage` (`crates/guest-protocol/src/session/prepare/storage.rs`) holds the intermediate `WirePrepareRequest`, the validated `PrepareRequestFrame`, and `DecoderWorkspace` in caller-supplied mapped memory so recursive serde visitors never place view arrays on the stack.

At Profile 1.0 capacity, a request holds at most `257` `argv` views (`argv[0]` plus `256` arguments) and `32` `(name, value)` pairs (`64` views), totaling `321` borrowed string views of at most `32` bytes each (`align <= 16`). A managed shell command uses the same 257 slots for one executable and up to 256 argv entries. The separate executable consumes space in the same 64 KiB command budget.

| Component or slot | Size / bound | Notes |
| --- | --- | --- |
| `257` `argv` views (`257 * 32`) | `<= 8224 bytes` | Borrowed views into `PrepareStorage`. |
| `64` environment name/value views (`32 * 2 * 32`) | `<= 2048 bytes` | Borrowed views into `PrepareStorage`. |
| `user`, `execution`, discriminant, `initial_size`, lengths, padding | `<= 1024 bytes` | Remaining request fields and alignment padding. |
| **Per-request compile-time metadata bound** | **`<= 11296 bytes`** | Asserted for both `WirePrepareRequest` and `PrepareRequestFrame`. |
| `WirePrepareRequest` slot (`offset 0`) | `16 KiB` | In-place deserialization target. |
| `PrepareRequestFrame` slot (`offset 16 KiB`) | `16 KiB` | Validated output target (coexists with `WirePrepareRequest` during conversion). |
| `DecoderWorkspace` slot (`offset 32 KiB`) | `8 KiB` | Visitor state and error tracking. |
| Reserved headroom (`offset 40 KiB`) | `8 KiB` | Explicit spare space. |
| **Total `PrepareDecodeStorage` size** | **`48 KiB`** | Combined with `16 KiB` scratch = `64 KiB` guardian decode mapping. |

Compile-time assertions in `storage.rs` check `size_of`, `align_of`, and `offset_of` for every slot on each target architecture, failing compilation if a type change pushes either request past `11296` bytes or `PrepareDecodeStorage` past `48 KiB`. Runtime layout tests additionally decode a maximum-capacity escaped fixture inside an exact `64 KiB` mapping surrounded by canary bytes. Note that `BUILD_CAPACITIES` resizes view arrays automatically when a new profile raises `command_arguments` or `environment_entries`, so any future profile that exceeds the `11296`-byte / `16 KiB` slot bounds requires updating `storage.rs` slots and layout tests together.

## Worker environment merge and `execve` storage

When the worker prepares a command, attached shell or managed login, it uses its dedicated `64 KiB` environment mapping rather than the guardian's already-unmapped decode buffer. Keeping `16 KiB` of unescape scratch separate from the `32 KiB` merged `NAME=VALUE\0` region ensures that unescaping a later caller variable cannot overwrite an earlier entry already written into the merged buffer.

For commands and attached shells, the worker writes up to six account defaults (`HOME`, `USER`, `LOGNAME`, `SHELL`, fixed `PATH`, and `TERM=dumb` for `Terminal` mode) within the `16 KiB` `default_environment_bytes` budget, then decodes and merges up to `32` caller `environment` entries (`16 KiB` `environment_bytes`), replacing existing pointers in place when a caller entry overrides a default and terminating the `39`-slot `envp` pointer array with a trailing null pointer. Meanwhile, `WorkerMemory` (`192 KiB`) provides `64 KiB + 1` bytes of scratch—used first to read `/etc/passwd` and `/etc/group` (checking the `64 KiB` file cap via the `+ 1` byte) and then reused to write NUL-terminated `argv` strings (`64 KiB` plus the final NUL)—alongside the `Account` snapshot and `64 KiB` `IdentityV1` packet buffer.
