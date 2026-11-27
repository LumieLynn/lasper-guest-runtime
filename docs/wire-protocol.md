# Wire Protocol Specification

`lasper-guest-protocol` defines the wire protocol shared by `lasper-guest-host-transport` on the host and `lasper-guest-runtime` inside the container. The crate is `no_std`, forbids `unsafe` code, and performs framing, JSON validation, capability checking, and state-machine enforcement without opening sockets or managing processes.

This document specifies the binary framing, `SCM_RIGHTS` descriptor transfer rules, JSON message schemas, `IdentityV1` verification channel, and session state machine. Version negotiation and profile registration are specified in [Version & Capability Compatibility](compatibility.md), and fixed decode workspace bounds are documented in [Memory & Stack Budgets](memory-layout.md).

## Transports and channels

One execution uses two `AF_UNIX` sockets between the host client and the guest guardian/worker.

The control connection is a stream socket (`AF_UNIX`, `SOCK_STREAM`) bound at `/var/opt/lasper/guest-exec.sock` inside the guest. It carries framed control messages for `Hello`, worker preparation, lease renewal, `Start`, cancellation/closure, and `Exit` reports, and transfers session file descriptors in `PrepareReady`.

The identity channel is an unnamed sequential-packet socketpair (`AF_UNIX`, `SOCK_SEQPACKET`) delivered to the host in `PrepareReady`. The host uses it to challenge the prepared worker directly and verify its kernel `SCM_CREDENTIALS` (and optional `SCM_PIDFD`) before returning `Prepared` or submitting `Start`.

## Control frame format

Every message on the control stream consists of a fixed 32-byte header followed immediately by `payload_bytes` of UTF-8 JSON with no trailing NUL byte (`32 + payload_bytes` bytes in total, excluding ancillary data). All multibyte header integers are unsigned little-endian values, and byte ranges below are half-open (`start..end`).

| Byte range | Size | Field | Encoding and validation |
| --- | --- | --- | --- |
| `0..8` | 8 | `magic` | ASCII `LSPGCTL1` (`4c 53 50 47 43 54 4c 31`). |
| `8..10` | 2 | `framing_format` | `u16`, must be `1`. |
| `10..12` | 2 | `message_kind` | `u16`, one of `1..=12` in the table below. |
| `12..14` | 2 | `protocol_major` | `u16`, sender's advertised major during `Hello` and the selected major once `Established`. |
| `14..16` | 2 | `protocol_minor` | `u16`, `0` during `Hello` and the selected minor once `Established`. |
| `16..24` | 8 | `request_id` | `u64` request/response correlation ID. |
| `24..28` | 4 | `payload_bytes` | `u32` byte length of the JSON payload immediately following byte `32`. |
| `28..30` | 2 | `descriptor_count` | `u16` count of `SCM_RIGHTS` file descriptors attached to this frame. |
| `30..32` | 2 | `reserved` | Both bytes must be `0`. |

| `message_kind` | Name | Direction | `message_kind` | Name | Direction |
| --- | --- | --- | --- | --- | --- |
| `1` | `HelloRequest` | host -> guest | `7` | `Start` | request (host -> guest) or acceptance (guest -> host) |
| `2` | `HelloResponse` | guest -> host | `8` | `Cancel` | request (host -> guest) or reply (guest -> host) |
| `3` | `PrepareRequest` | host -> guest | `9` | `Close` | request (host -> guest) or reply (guest -> host) |
| `4` | `PrepareReady` | guest -> host | `10` | `Exit` | guest -> host |
| `5` | `KeepPrepared` | request or reply | `11` | `Error` | guest -> host |
| `6` | `Recheck` | request or reply | `12` | `HelloRejected` | guest -> host |

Because `SOCK_STREAM` does not preserve message boundaries, a sender must finish writing every byte of a frame before starting another frame in the same direction, and a receiver uses `payload_bytes` to delimit frames. Receivers validate all 32 header bytes against active frame and descriptor limits before allocating or reading payload storage. If magic bytes, framing format, reserved bytes, lengths, or ancillary descriptors fail framing checks, the receiver closes the socket immediately rather than scanning the byte stream for another header.

## Bootstrap and negotiated capacities

Before a session profile is selected, `HelloRequest`, `HelloResponse`, and `HelloRejected` use the fixed bootstrap envelope (`BOOTSTRAP_MANIFEST`), which limits each complete frame to `1024` bytes (`992` payload bytes) and `0` descriptors with `protocol_minor = 0`.

Inside `Hello`, both peers advertise post-handshake `ControlLimits` as a JSON object.

```json
{
  "max_control_frame_bytes": 1048576,
  "max_descriptors": 4
}
```

Negotiation takes the minimum of the host offer, the guest offer, and the selected profile's ceiling (`1048576` bytes and `4` descriptors in Profile 1.0). If the resulting `max_control_frame_bytes` is below the profile minimum (`4096` bytes in Profile 1.0), negotiation fails with `InsufficientFrameCapacity`. Negotiated limits apply symmetrically in both directions on all subsequent frames.

Negotiation can succeed with `max_descriptors` below `4`, but `PrepareReady` must deliver all descriptors for the requested execution mode in a single frame (`3` for `Terminal`, `4` for `Piped`). If `max_descriptors` is too small for the requested mode, the host rejects preparation locally with `PrepareCapacityError::ReadyDescriptors`, and the guest rejects such a `PrepareRequest` with `GuestErrorCode::InvalidRequest` before forking a worker.

## Correlation and instance identifiers

| Identifier | Wire representation | Scope and validation |
| --- | --- | --- |
| `request_id` | Header `u64` | Assigned by the host in strictly increasing order per connection (starting at `1` for `HelloRequest`, never wrapping). Responses and `Error` frames echo the `request_id` of the request they answer; all `Exit` frames echo the `request_id` of `PrepareRequest`. |
| `broker_id` | JSON array of 16 `u8` integers (`0..=255`) | Generated from kernel randomness (`getrandom`) when the broker starts and published in `HelloResponse`. Identifies one broker generation; echoed and verified on every session message. |
| `preparation_id` | JSON array of 16 `u8` integers (`0..=255`) | Generated from kernel randomness per prepared worker and published in `PrepareReady`. Bound to the single connection that created it; cannot reattach to a session from another connection. |

## `PrepareReady` descriptors and `SCM_RIGHTS` framing

Each control connection prepares at most one worker and submits at most one `Start`. `PrepareReady` is the only control frame permitted to carry file descriptors (`descriptor_count > 0`); every other control frame must set `descriptor_count = 0` and carry no ancillary data.

| Execution kind | `descriptor_count` | Attached FD order (`SCM_RIGHTS`) |
| --- | --- | --- |
| `"terminal"` | `3` | `[0]` PTY master, `[1]` `IdentityV1` socket, `[2]` worker `pidfd` |
| `"piped"` | `4` | `[0]` `IdentityV1` socket, `[1]` worker `pidfd`, `[2]` `stdout` pipe read end, `[3]` `stderr` pipe read end |

To bind ancillary descriptors unambiguously on a byte stream, the sender attaches a single `SOL_SOCKET` / `SCM_RIGHTS` control message to byte `0` of the `PrepareReady` header (the `'L'` of `LSPGCTL1`, `CONTROL_FRAME_DESCRIPTOR_ANCHOR_BYTES = 1`). If that first `sendmsg` call writes at least one byte (`> 0`), the kernel has queued the descriptors with byte `0` and any remaining header or payload writes must send plain bytes only; if the first `sendmsg` returns `EINTR` or `EAGAIN` without writing a byte, the sender retries from offset `0` with the ancillary record intact.

When reading any control frame, the receiver first calls `recvmsg` (`MSG_CMSG_CLOEXEC`) for a single anchor byte to capture any ancillary data, then reads the remaining 31 header bytes and `payload_bytes` while continuing to check that no ancillary data arrives after byte `0`. The receiver closes all received descriptors and drops the connection if ancillary data arrives after byte `0`, if `MSG_TRUNC` or `MSG_CTRUNC` is set, if non-`SCM_RIGHTS` ancillary records (including `SCM_PIDFD`) or multiple/empty `SCM_RIGHTS` records appear, or if the received FD count disagrees with `descriptor_count` or the `PrepareReady` execution kind.

## JSON message schemas (Profile 1.0)

Every frame payload contains one UTF-8 JSON object with no unknown fields. Unit enum variants are always serialized as plain strings (for example, `"login_shell"` or `"cleanup_requested"`), never as `{"login_shell": null}`.

### Bootstrap messages (`HelloRequest`, `HelloResponse`, `HelloRejected`)

`FeatureSet` is serialized transparently as a `u64` bitmask (`1` = `WORKER_PIDFD`, `2` = `EXECUTION_TIMEOUT`).

```json
// HelloRequest (kind = 1, host -> guest)
{
  "offer": {
    "protocols": { "major": 1, "min_minor": 0, "max_minor": 0 },
    "supported_features": 3,
    "limits": { "max_control_frame_bytes": 1048576, "max_descriptors": 4 }
  },
  "required_features": 1
}

// HelloResponse (kind = 2, guest -> host)
{
  "offer": {
    "protocols": { "major": 1, "min_minor": 0, "max_minor": 0 },
    "supported_features": 3,
    "limits": { "max_control_frame_bytes": 1048576, "max_descriptors": 4 }
  },
  "selected": {
    "version": { "major": 1, "minor": 0 },
    "features": 3,
    "limits": { "max_control_frame_bytes": 1048576, "max_descriptors": 4 }
  },
  "broker_id": [18, 52, 86, 120, 154, 188, 222, 240, 1, 2, 3, 4, 5, 6, 7, 8]
}
```

If negotiation fails, the guest replies with `HelloRejected` (`kind = 12`) and closes the socket. Unlike session enums, `CompatibilityError` in `HelloRejected.reason` uses externally tagged **PascalCase** variants (`"InvalidOffer"`, `{"MajorMismatch": {"local": 1, "peer": 2}}`, `{"NoCommonMinor": {"local": {...}, "peer": {...}}}`, `{"MissingFeatures": {"required": 3, "available": 1}}`, or `{"InsufficientFrameCapacity": {"required": 4096, "available": 1024}}`; `InvalidSelection` is host-local and invalid on the wire).

### `PrepareRequest` (`PrepareV1`, kind = 3) and `PrepareReady` (`ReadyV1`, kind = 4)

```json
// Terminal login shell request
{
  "user": "root",
  "execution": "terminal",
  "process": "login_shell",
  "environment": [
    { "name": "COLORTERM", "value": "truecolor" },
    { "name": "TERM", "value": "xterm-256color" }
  ],
  "initial_size": { "cols": 120, "rows": 40 }
}

// Piped command request (initial_size must be omitted)
{
  "user": "root",
  "execution": "piped",
  "process": { "command": ["/bin/sh", "-c", "printf hello"] },
  "environment": []
}

// PrepareReady response (with 3 or 4 SCM_RIGHTS FDs)
{
  "preparation_id": [9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9],
  "broker_id": [18, 52, 86, 120, 154, 188, 222, 240, 1, 2, 3, 4, 5, 6, 7, 8],
  "remaining_lease_ms": 45000
}
```

Field validation rules for `PrepareV1`:

| Field | Constraints in Profile 1.0 |
| --- | --- |
| `user` | `1..=32` ASCII bytes; must not start with `-` or contain whitespace, control characters, `/`, `\`, or `@`. |
| `execution` | `"terminal"` or `"piped"`. |
| `initial_size` | Required object `{"cols": u16, "rows": u16}` (both `>= 1`) when `execution == "terminal"`; must be absent when `execution == "piped"`. |
| `process` | `"login_shell"` or `{"command": [argv0, ...]}` where `argv0` is a nonempty absolute guest path (`/`), at most `256` arguments follow `argv0`, each decoded argument is `<= 4096` bytes with no NUL, and `sum(len(arg)) + (len - 1) <= 65536`. |
| `environment` | Required JSON array of `<= 32` `{"name": ..., "value": ...}` objects. Decoded `name` matches `[A-Za-z_][A-Za-z0-9_]*`, neither string contains a decoded NUL, entries appear in **strictly increasing ASCII byte order of decoded `name`** (rejecting duplicates in one pass), and `sum(len(name) + 1 + len(value) + 1) <= 16384`. |

In `ReadyV1`, `remaining_lease_ms` is a `u32` in `1..=300000` (Profile 1.0).

### Session control requests (`ControlRequestV1`) and replies (`ControlReplyV1`)

`KeepPrepared` (`5`), `Recheck` (`6`), `Cancel` (`8`), and `Close` (`9`) requests carry only the session binding token.

```json
{ "broker_id": [/* 16 bytes */], "preparation_id": [/* 16 bytes */] }
```

Successful responses echo the request's `message_kind` and `request_id` with a `status` field. `KeepPrepared` (renews lease) and `Recheck` (queries remaining lease without renewing) are valid only while the worker is `Prepared` and must return `{"prepared": {"remaining_lease_ms": <1..=300000>}}`. `Cancel` (valid only while `Prepared`; sets cleanup reason `cancelled`) and `Close` (valid in `Prepared`, `Starting`, or `Running`; sets cleanup reason `client_closed`) must return `"cleanup_requested"`.

### `Start` (`StartV1` and `StartAcceptedV1`, kind = 7)

```json
// Start request (host -> guest)
{
  "broker_id": [/* 16 bytes */],
  "preparation_id": [/* 16 bytes */],
  "terminal_size": { "cols": 120, "rows": 40 },
  "execution_timeout_ms": 30000
}

// StartAccepted response (guest -> host, kind = 7)
{
  "broker_id": [/* 16 bytes */],
  "preparation_id": [/* 16 bytes */]
}
```

Both `terminal_size` and `execution_timeout_ms` are optional; if present in the JSON object, neither field may be `null`. `terminal_size` is permitted only when `PrepareRequest.execution` was `"terminal"`. `execution_timeout_ms` requires `EXECUTION_TIMEOUT` to have been negotiated in `Hello` and must be in `1..=(u64::MAX / 2)` (Profile 1.0).

### `Exit` (`ExitV1`, kind = 10)

`Exit` frames correlate with the `request_id` of `PrepareRequest` and carry status only (never command output). Multiple `Exit` frames may report progress until a final frame sets `cleanup` to `"complete"`.

```json
{
  "broker_id": [/* 16 bytes */],
  "preparation_id": [/* 16 bytes */],
  "execution": "started",
  "exit": { "exited": 0 },
  "cleanup": "complete",
  "reason": "worker_exited"
}
```

| Field | Allowed JSON encodings |
| --- | --- |
| `execution` | `"not_started"`, `"starting"`, `"started"`, `{"failed": {"errno": <1..=4095>}}`, or `"unknown"`. |
| `exit` | `null` (or omitted), `{"exited": <0..=255>}`, or `{"signaled": <1..=64>}`. |
| `cleanup` | `"in_progress"`, `{"pending": {"errno": <null or 1..=4095>}}`, or `"complete"`. |
| `reason` | `"preparation_expired"`, `"worker_preparation_failed"`, `"worker_observation_failed"`, `"clock_failed"`, `"ready_delivery_failed"`, `"cancelled"`, `"lease_expired"`, `"client_closed"`, `"broker_exited"`, `"worker_exited_before_start"`, `"worker_exited"`, `"exec_failed"`, `"start_outcome_unknown"`, `"supervisor_stopped"`, or `"execution_timed_out"`. |
| `failure` | Omitted (or `null`), or `{"stage": "<stage>", "errno": <1..=4095>}`. Permitted only when `reason` is `"worker_preparation_failed"` (`stage != "exec"`) or `"exec_failed"` (`stage == "exec"` and `errno` matches `execution.failed.errno`). |

`GuestFailureStage` (`stage`) values are `"descriptors"`, `"session"`, `"standard_io"`, `"account"`, `"start"`, `"exec"`, `"signals"`, `"identity"`, `"group_database"`, `"supplementary_groups"`, `"group_identity"`, `"user_identity"`, `"home_directory"`, `"login_shell"`, `"login_disabled"`, `"terminal_ownership"`, `"environment"`, and `"memory"`.

Cross-field invariants require that `execution == "starting"` cannot pair with a non-null `exit` or `cleanup == "complete"`, `cleanup == "complete"` requires a non-null `exit`, `reason == "exec_failed"` requires `execution` to be `{"failed": ...}`, and `reason == "start_outcome_unknown"` requires `execution == "unknown"`.

### `Error` (`ErrorV1`, kind = 11)

`Error` rejects an individual request and echoes that request's `request_id`.

```json
{
  "broker_id": [/* 16 bytes */],
  "preparation_id": null,
  "operation": "prepare",
  "code": "system",
  "errno": 2,
  "stage": "account"
}
```

`operation` is one of `"prepare"`, `"keep_prepared"`, `"recheck"`, `"start"`, `"cancel"`, or `"close"` and must match the rejected request's kind; `preparation_id` may be `null`/omitted only when `operation == "prepare"`. `code` is one of `"invalid_request"`, `"invalid_state"`, `"expired"`, `"worker_exited_before_start"`, `"unavailable"`, or `"system"`. `errno` (`1..=4095`) must be non-null if and only if `code == "system"`, and `stage` (`GuestFailureStage`) may appear only when `code == "system"`.

## Identity channel (`IdentityV1`)

The identity descriptor delivered in `PrepareReady` must be an `AF_UNIX` socket of type `SOCK_SEQPACKET`, with packets bounded to `MAX_IDENTITY_MESSAGE_BYTES` (`65536` bytes). Before returning `Prepared`—and again on `Recheck` and before `Start`—the host enables `SO_PASSCRED` (plus `SO_PASSPIDFD` when supported by the host kernel), generates 32 fresh random bytes (`getrandom`), and sends an `IdentityChallenge` packet.

```json
// Challenge (host -> worker)
{
  "preparation_id": [/* 16 bytes */],
  "nonce": [/* 32 u8 integers */]
}

// Reply (worker -> host, accompanied by SCM_CREDENTIALS and optional SCM_PIDFD)
{
  "preparation_id": [/* 16 bytes */],
  "challenge": [/* 32 u8 integers matching nonce */],
  "guest_user": "root",
  "guest_uid": 0,
  "guest_gid": 0
}
```

The host rejects the check and shuts down the identity channel if the packet or ancillary buffer is truncated, if `preparation_id`, `challenge`, or `guest_user` does not match, if `SCM_CREDENTIALS` is missing or reports a non-positive host PID, if the sender process does not match the pinned `WorkerPidfd` and target container namespaces/cgroup, or if `guest_uid`/`guest_gid` do not map to the kernel-observed `SCM_CREDENTIALS` UID/GID through the worker's `/proc/<pid>/uid_map` and `gid_map`. On repeated checks, any change in the observed host or guest IDs also fails verification.

## Wire state machine

Both the host session driver and the guest guardian enforce `WireSessionState` after `ControlConnectionState` completes `Hello`. Transitions in the diagram below represent validated frames from the host's viewpoint; any non-terminal state also transitions to `ConnectionClosed` on EOF, I/O error, or framing/protocol violation.

```mermaid
stateDiagram-v2
    [*] --> Connected
    Connected --> HelloSent: host sends HelloRequest
    HelloSent --> HelloSelected: host receives HelloResponse
    HelloSent --> ConnectionClosed: HelloRejected / EOF
    HelloSelected --> Established: host validates selection
    HelloSelected --> ConnectionClosed: invalid selection
    Established --> PrepareSent: host sends PrepareRequest
    Established --> ConnectionClosed: host closes
    PrepareSent --> ReadyReceived: PrepareReady + valid FDs
    PrepareSent --> PrepareRejected: Prepare Error
    PrepareRejected --> ConnectionClosed: socket closed
    ReadyReceived --> PreparedReplyPending: KeepPrepared / Recheck
    PreparedReplyPending --> ReadyReceived: matching reply / Error
    ReadyReceived --> StartSent: sole Start
    StartSent --> StartAcceptedReceived: StartAccepted
    StartSent --> StartRejected: Start Error
    ReadyReceived --> Closing: Cancel / Close
    PreparedReplyPending --> Closing: Cancel / Close
    StartSent --> Closing: Close
    StartRejected --> Closing: Close
    StartAcceptedReceived --> Closing: Close
    ReadyReceived --> ExitReceived: Exit
    PreparedReplyPending --> ExitReceived: Exit
    StartSent --> ExitReceived: Exit
    StartRejected --> ExitReceived: Exit
    StartAcceptedReceived --> ExitReceived: Exit
    Closing --> Closing: outstanding reply / CleanupRequested
    Closing --> ExitReceived: Exit
    ExitReceived --> ExitReceived: progress Exit / outstanding reply
    ExitReceived --> ConnectionClosed: after final Exit (cleanup == complete)
    ConnectionClosed --> [*]
```

`KeepPrepared`, `Recheck`, and `Start` are serialized; the host must receive the preceding operation's reply before sending the next one, except that `Cancel` or `Close` may be sent while an earlier request is still awaiting its reply. If `Start` is rejected (`StartRejected`), the session never returns to `ReadyReceived`; only `Close` may follow.

Once cleanup begins in the guest (due to `Cancel`, `Close`, lease expiry, execution timeout, worker exit, or socket disconnect), the guardian stops accepting new operations, flushes any already-queued replies, kills and reaps the worker tree, and emits `Exit` reports until `cleanup == "complete"`. From the host's perspective, guest cleanup is confirmed if and only if a valid `Exit` frame with `cleanup == "complete"` is received on that same connection before disconnect; EOF, `pidfd` readability, or data pipe EOF alone never proves that all worker descendants have been reaped.
