# Host Client API Guide

`lasper-guest-host-transport` is the asynchronous Tokio library that lets a Linux host program run commands and interactive shells inside a `systemd-nspawn` container running `lasper-guest-runtime`. The host stays in its own namespaces throughout every connection, pinning the container instance by `pidfd` and cgroup and verifying both the broker and each prepared worker through kernel socket credentials.

This guide covers target acquisition, client configuration, process preparation, session state transitions, I/O ownership, and error handling. For wire framing and JSON schemas, see [Wire Protocol Specification](wire-protocol.md).

## Crate dependencies and re-exports

Applications depend on `lasper-guest-host-transport` alongside `tokio`. Add `lasper-guest-protocol` directly as well when you configure custom `ControlLimits` or `FeatureSet` flags on `ClientOptions`, or when you inspect `ErrorFrame`, `NegotiatedProtocol`, or `CompatibilityError` values.

`lasper-guest-host-transport` re-exports `TerminalSize`, `ExitReport`, `ExecutionStatus`, `ExitStatus`, `ExitReason`, `CleanupStatus`, `GuestFailure`, and `GuestFailureStage` from `lasper-guest-protocol`. All high-level execution types live at the crate root, while lower-level framing and readiness primitives for protocol tests live under `lasper_guest_host_transport::raw`.

## Execution model

Resolve a running container into a `MachineTarget`, then construct a `GuestClient`. Cloning the client shares its `Arc<MachineTarget>` and copies its options. Each preparation opens a fresh execution connection for one worker and at most one Start.

| Operation | Preparation | What the caller retains after Start |
| --- | --- | --- |
| `prepare` or `prepare_with_start_options` | `Prepared` | An attached `Session` and independent `SessionIo` descriptors. |
| `prepare_detached` | `DetachedPreparation` | An `ExecutionId` for [management](#detached-commands-and-management). |
| `prepare_login` or `prepare_shell` | `ManagedTerminalPreparation` | A [managed terminal](#managed-terminals-and-attached-shells) with a session, PTY and execution ID. |

Dropping an attached `Session` requests cleanup. For managed operations, save the ID before submitting Start so you can inspect the execution even if you lose the reply. See the [piped command example](#end-to-end-piped-command-example) for a complete attached execution.

## Resolving a machine target

Before constructing a `GuestClient`, resolve the running container into a `MachineTarget` using an implementation of `MachineTargetSource`.

```rust
pub struct MachineTarget { /* private */ }

impl MachineTarget {
    pub async fn resolve(
        source: &impl MachineTargetSource,
        machine: &str,
    ) -> std::io::Result<Self>;

    pub fn leader_pid(&self) -> i32;
    pub fn root(&self) -> std::os::fd::BorrowedFd<'_>;
    pub fn recheck(&self) -> std::io::Result<()>;
    pub fn verify_worker(&self, worker: &raw::WorkerProcess) -> std::io::Result<()>;
}

pub trait MachineTargetSource {
    fn registration(
        &self,
        machine: &str,
    ) -> impl std::future::Future<Output = std::io::Result<MachineRegistration>> + Send;

    fn control_group(
        &self,
        unit: &str,
    ) -> impl std::future::Future<Output = std::io::Result<std::path::PathBuf>> + Send;
}

pub struct MachineRegistration { /* private */ }

impl MachineRegistration {
    pub fn new(
        name: String,
        unit: String,
        leader_pid: u32,
        leader_pidfd_id: u64,
        leader_pidfd: std::os::fd::OwnedFd,
    ) -> std::io::Result<Self>;

    pub fn name(&self) -> &str;
    pub fn unit(&self) -> &str;
    pub fn leader_pid(&self) -> u32;
}
```

The [test client's `MachineTargetSource`](../crates/guest-test-client/src/target.rs) queries the system D-Bus using `zbus`. Its `registration()` implementation reads `Name`, `Unit`, `Leader`, and `LeaderPIDFDId` from `org.freedesktop.machine1.Machine` (systemd 258 or newer). It rejects a zero pidfd ID, opens a pidfd for `Leader`, and repeats the lookup to detect a concurrent restart.

Pass the registered PID, pidfd ID, and open descriptor to `MachineRegistration::new()`. The constructor verifies both the PID and the pidfd inode before reading the pinned process's start time. The source's `control_group()` method reads the hosting scope or service's `ControlGroup` property from systemd.

`MachineTarget::resolve()` brackets those queries with its own consistency checks and retains the pinned leader `pidfd`, guest root handle, namespace references, and unit cgroup. If the container stops or restarts, resolve a fresh `MachineTarget` and create a new `GuestClient`; an old `MachineTarget` never reattaches to a replacement container even if the machine name, unit, and numeric PID recur.

## Configuring `GuestClient` and timeouts

```rust
pub const DEFAULT_ENDPOINT: &str = "/var/opt/lasper/guest-exec.sock";

#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub endpoint: String,
    pub control_limits: lasper_guest_protocol::ControlLimits,
    pub required_features: lasper_guest_protocol::FeatureSet,
    pub timeouts: ClientTimeouts,
}

impl Default for ClientOptions;

#[derive(Clone, Debug)]
pub struct ClientTimeouts {
    pub connect_hello: std::time::Duration,
    pub prepare: std::time::Duration,
    pub operation: std::time::Duration,
    pub cleanup_observation: std::time::Duration,
}

impl Default for ClientTimeouts;

#[derive(Clone)]
pub struct GuestClient { /* private */ }

#[derive(Clone, Debug)]
pub struct RuntimeInfo {
    pub hello: NegotiatedHello,
}

pub struct Prepared {
    pub session: Session,
    pub io: SessionIo,
}

impl GuestClient {
    pub fn new(
        target: std::sync::Arc<MachineTarget>,
        options: ClientOptions,
    ) -> Result<Self, RequestError>;

    pub fn target(&self) -> &std::sync::Arc<MachineTarget>;

    pub async fn probe(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<RuntimeInfo, BrokerConnectError>;

    pub async fn prepare(
        &self,
        spec: ProcessSpec,
        deadline: tokio::time::Instant,
    ) -> Result<Prepared, PrepareError>;

    pub async fn prepare_with_start_options(
        &self,
        spec: ProcessSpec,
        start: &StartOptions,
        deadline: tokio::time::Instant,
    ) -> Result<Prepared, PrepareError>;
}
```

`ClientOptions::default()` connects to `DEFAULT_ENDPOINT` (`/var/opt/lasper/guest-exec.sock`), advertises `ControlLimits::CURRENT`, sets `required_features` to empty (`WORKER_PIDFD` is added automatically as a baseline host requirement), and uses `ClientTimeouts::default()`. `GuestClient::new()` validates that `endpoint` is an absolute path without control characters or `.`/`..` segments, that `control_limits` can hold a control header, that `required_features` are supported by the local build, and that every timeout duration is positive and representable on `Instant`.

`prepare_with_start_options()` validates the planned `StartOptions` before connecting. An explicit timeout requires timeout support during `Hello`, before preparing the worker. Pass the final options to `Session::start()` to set the duration.

### Timeouts and prepared leases

| `ClientTimeouts` field | Default | Scope |
| --- | --- | --- |
| `connect_hello` | `1 s` | Socket lookup, connection retries, peer `SO_PEERPIDFD` verification, and the `Hello` exchange. |
| `prepare` | `5 s` | Entire `prepare()` call, including `connect_hello`, `PrepareReady` reception, and initial worker identity check. |
| `operation` | `5 s` | One `Session::start()` or `Session::recheck()` call, including worker re-verification and reply wait. |
| `cleanup_observation` | `15 s` | How long the background driver waits for a final `Exit` report once cleanup is first triggered. |

For `connect_hello`, `prepare`, and `operation`, the effective deadline is the earlier of the `deadline` passed to the method and `Instant::now() + budget`. Increasing a field in `ClientTimeouts` relaxes the library's cap without extending a tighter caller-supplied `deadline`. None of these host budgets limit how long an accepted guest command may run, nor do they alter the guest runtime's own `LASPER_GUEST_*` budgets (see [Guest Runtime Reference](runtime.md#timeout-and-lease-environment-variables)).

`probe()` opens a connection, verifies the broker peer, completes `Hello`, returns `RuntimeInfo`, and closes the socket without creating a worker. `prepare()` validates `ProcessSpec`, completes `Hello` on a new connection, verifies that the encoded `PrepareRequest` fits the negotiated frame size and descriptor count (returning `PrepareError::Capacity` before sending the Prepare frame if it does not fit), sends `PrepareRequest`, validates the `PrepareReady` descriptors, and verifies the worker's identity and container membership before returning `Prepared`.

While a session stays in `Prepared`, the background driver automatically renews its guest lease by scheduling `KeepPrepared` after one third of the `remaining_lease_ms` reported by the guest (measured conservatively from the request's send timestamp). If renewal misses that local expiry window, the driver stops permitting `Start` and initiates cleanup.

## Building execution requests and opening shells

```rust
#[derive(Clone, Debug)]
pub struct ProcessSpec {
    pub user: String,
    pub program: Program,
    pub stdio: Stdio,
    pub environment: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub enum Program {
    LoginShell,
    Argv(Vec<String>),
}

#[derive(Clone, Debug)]
pub enum Stdio {
    Terminal { size: TerminalSize },
    Piped,
}

#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub terminal_size: Option<TerminalSize>,
    pub execution_timeout: Option<std::time::Duration>,
}
```

`ProcessSpec.user` must be a nonempty ASCII account name of at most 32 bytes (Profile 1.0) that does not start with `-` or contain whitespace, control characters, `/`, `\`, or `@`. For `Program::Argv`, the first element is both the executable path and `argv[0]`, and must be an absolute path inside the guest; Profile 1.0 allows up to 256 additional arguments, 4096 bytes per argument, and 64 KiB across `argv` including separating NUL bytes. `Program::LoginShell` launches the shell configured in `/etc/passwd` with a login-shell `argv[0]`.

`Stdio::Terminal` allocates a PTY with initial dimensions `size` (`cols` and `rows` must both be nonzero), whereas `Stdio::Piped` connects `stdin` to `/dev/null` and delivers separate `stdout` and `stderr` pipes. `ProcessSpec.environment` overrides the guest account defaults (`HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, plus `TERM=dumb` on PTYs); because `BTreeMap` iterates keys in sorted byte order, its entries map directly to the sorted wire format (up to 32 entries and 16 KiB in Profile 1.0).

Preparation fixes the account, program, I/O mode, and environment. `StartOptions` at `start()` time can only update the PTY's `terminal_size` (rejected locally if `Stdio::Piped` was prepared) and set an optional `execution_timeout` (rounded up to whole milliseconds, up to `u64::MAX / 2` in Profile 1.0).

### Detached commands and management

See [Execution Lifecycle](execution-lifecycle.md) for a comparison of attached and managed operations and an example of inspecting a surviving descendant.

Use `prepare_detached(DetachedProcessSpec, deadline)` for a command with all three streams on `/dev/null`. The spec holds the user, argv, environment and optional execution timeout. The timeout begins when the guest accepts Start.

Save `DetachedPreparation::id()` before consuming the preparation with `start(deadline)`. An acknowledgement or an early report returns the ID. Use `wait_for_detached_launch(id, deadline)` to confirm exec, including after `DetachedStartError::Unconfirmed`. Its deadline bounds observation only. A timeout or missing record leaves the execution outcome uncertain.

The same [management connection protocol](wire-protocol.md#management-socket) serves detached commands, managed login and managed shell. Each call opens a fresh connection.

| GuestClient method | Successful result |
| --- | --- |
| `list_executions(deadline)` | A vector of active and retained `ExecutionSummary` records visible to this client. |
| `inspect_execution(id, deadline)` | An optional `ExecutionInspection` with the summary and kind-specific details. Only detached commands include a preview and timeout. |
| `stop_execution(id, deadline)` | An optional `StopResult`. For `Stopping`, inspect again to confirm completion. `GuardianLost` leaves cleanup unconfirmed. |

Read `summary.launch`, `summary.primary` and `summary.tree` independently. A successful launch may later exit with a nonzero status. A primary exit can coexist with an active tree. A missing record can also mean the broker restarted or evicted an old result.

### Managed terminals and attached shells

Choose the entry point according to who selects the account.

| Entry point | Guest behavior |
| --- | --- |
| `GuestClient::prepare_login(LoginSpec, deadline)` | The guest's `/bin/login` prompts for the account and authenticates over the PTY. Supply the terminal size and optional `TERM`, `COLORTERM` and `NO_COLOR` in `LoginTerminal`. |
| `GuestClient::prepare_shell(ShellSpec, deadline)` | The caller chooses the user, environment, terminal size and either `ShellProgram::AccountShell` or `ShellProgram::Command { executable, argv }`. After Start, the guest opens its PAM account and session stacks without a password conversation. |

Both methods negotiate their [extension](protocol-extensions.md) before Prepare. They return `Result<ManagedTerminalPreparation, ManagedTerminalPrepareError>`. The CLI only falls back to attached execution for shell when preparation returns `ManagedTerminalPrepareError::Unavailable`. The SDK leaves that choice to the caller. Negotiation errors and preparation failures propagate directly.

For [PAM shell](pam-shell.md) commands, `executable` is an absolute guest path. A nonempty `argv` includes argv[0], which may differ from that path. Passing an empty vector uses the executable as argv[0]. Profile 1.0 permits 256 argv entries here. The separate executable counts toward the 64 KiB total. The CLI supplies argv[0] itself, leaving room for 255 additional arguments.

`ManagedTerminalPreparation::launcher()` describes the verified guest-root launcher. Save the ID before calling `start()`, which consumes the preparation. Dropping an unstarted preparation releases it.

```rust
let preparation = client.prepare_shell(spec, prepare_deadline).await?;
let id = preparation.id();
let started = preparation.start(start_deadline).await?;
let interactive = started.accepts_input();
let session = started.session;
let pty = started.pty;
// Relay PTY output concurrently with session.wait_for_primary().
// Forward input only when interactive is true.
```

| Start outcome | Caller action |
| --- | --- |
| `Ok(ManagedTerminalStart { session, pty, report: None })` | Enable terminal I/O. The guest accepted Start. Program execution can still fail. |
| `Ok(ManagedTerminalStart { session, pty, report: Some(report) })` | Leave input disabled. Drain PTY diagnostics and check the report for early exit, failure or cleanup progress. |
| `Err(ManagedTerminalStartError::NotAccepted { id, cause })` | Check the local submission error or guest rejection. |
| `Err(ManagedTerminalStartError::Unconfirmed { id, cause })` | Inspect the saved ID before considering another submission. The same applies if the Start future is cancelled. |

`ManagedTerminalSession::wait_for_primary()` returns the first `ExitReport` with a wait status or a final report without one. The primary process is the login launcher for login and the requested program for shell. Check `reason()`, `execution()`, `failure()` and the optional `exit()` before interpreting an exit code. A later tree update preserves this first result. If observation ends early, `ManagedTerminalWaitError` carries the cause and last available report.

Managed-login PTY reads can return transient `EIO` while `login` reopens the slave. PAM teardown and descendants may continue after primary exit. Drop the PTY and session to disconnect the host. The guardian restores nonblocking mode on the shared PTY master when it takes over reading. Leave `O_NONBLOCK` enabled on any descriptor retained after disconnect. Use `inspect_execution()` with the ID to check tree state and `stop_execution()` to request cleanup.

#### Attached shell helper

For terminal adapters that want to prepare and immediately start an account's login shell using the client's configured `prepare` and `operation` budgets, the crate provides `open_attached_shell()` and `AttachedShellOpenError`.

```rust
#[derive(Debug)]
pub enum AttachedShellOpenError {
    Prepare(PrepareError),
    Start {
        outcome: Result<StartOutcome, StartError>,
        session: Session,
        pty: PtyMaster,
    },
}

pub async fn open_attached_shell(
    client: &GuestClient,
    user: String,
    size: TerminalSize,
    environment: std::collections::BTreeMap<String, String>,
) -> Result<(Session, PtyMaster), AttachedShellOpenError>;
```

`open_attached_shell()` returns `Ok((session, pty))` only when `start()` yields `Ok(StartOutcome::Accepted)`. Any other `start()` result returns `Err(AttachedShellOpenError::Start { outcome, session, pty })`, transferring both owners to the caller so startup diagnostics can still be drained from `pty` concurrently with `session.close()` before dropping them (never write user input to `pty` on that error path).

## Controlling an attached `Session` and interpreting completion

`wait()` observes completion. `close()` cancels a preparation or requests cleanup
of a submitted execution, then waits for the report. Dropping the `Session` also
requests cleanup and returns immediately.

```rust
pub struct Session { /* private */ }

impl Session {
    pub fn runtime_info(&self) -> &RuntimeInfo;
    pub fn observation(&self) -> &WorkerIdentityObservation;
    pub fn snapshot(&self) -> SessionSnapshot;
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<SessionSnapshot>;

    pub async fn recheck(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<&WorkerIdentityObservation, BrokerSessionError>;

    pub async fn start(
        &mut self,
        options: StartOptions,
        deadline: tokio::time::Instant,
    ) -> Result<StartOutcome, StartError>;

    pub async fn close(&self) -> Completion;
    pub async fn wait(&self) -> Completion;
}

#[derive(Clone, Debug)]
pub enum StartOutcome {
    Accepted,
    Reported(ExitReport),
    Unknown { cause: std::sync::Arc<BrokerSessionError> },
}

#[derive(Clone, Debug)]
pub enum StartError {
    NotSubmitted(BrokerSessionError),
    Rejected(lasper_guest_protocol::ErrorFrame),
}
```

`WorkerIdentityObservation` exposes `reply()` (the `GuestIdentityReply` containing `guest_user()`, `guest_uid()`, and `guest_gid()`) together with `host_uid()` and `host_gid()` observed by the host kernel via `SCM_CREDENTIALS`. Both `recheck()` and the pre-start check inside `start()` repeat worker identity and container-membership verification before sending a control request.

### Outcomes of `Session::start()`

| Return value | Meaning | Recommended caller action |
| --- | --- | --- |
| `Ok(StartOutcome::Accepted)` | Guest guardian accepted `Start`. | Relay PTY input if interactive, drain output, and await `wait()` (or `close()` to abort). |
| `Ok(StartOutcome::Reported(report))` | An `Exit` report arrived before `StartAccepted`. | Do not send PTY input; drain output and await `wait()` for final `Completion`. |
| `Ok(StartOutcome::Unknown { cause })` | `Start` was queued, then a write error, timeout, or disconnect left its reply unresolved. | Never retry non-idempotent commands automatically; call `close()` and drain remaining output. |
| `Err(StartError::NotSubmitted(err))` | Failed locally before queueing `Start` (invalid option, expired deadline, failed recheck, or early exit). | Inspect `snapshot()`; if phase is still `Prepared`, you may fix `StartOptions` and call `start()` again. |
| `Err(StartError::Rejected(frame))` | Guest explicitly rejected `Start`; driver has already requested `Close`. | Inspect `frame`, drain output, and await `close()` or `wait()` for `Completion`. |

Once `Start` has been queued for transmission, `Session` never permits a second `start()` call. `close()` sends `Cancel` if `Start` was never submitted, or `Close` otherwise, and waits for observation to finish; concurrent or repeated `close()` calls share a single cleanup request and the initial `cleanup_observation` budget. `wait()` awaits the end of observation without requesting termination.

### Snapshots, phases, and `Completion`

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPhase {
    Preparing,
    Prepared,
    Starting,
    Accepted,
    Closing,
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartSubmission {
    NotSubmitted,
    Unconfirmed,
    Accepted,
    Rejected,
}

#[derive(Clone, Debug)]
pub struct SessionSnapshot {
    pub phase: SessionPhase,
    pub submission: StartSubmission,
    pub report: Option<ExitReport>,
    pub error: Option<std::sync::Arc<BrokerSessionError>>,
}

#[derive(Clone, Debug)]
pub struct Completion {
    pub submission: StartSubmission,
    pub report: Option<ExitReport>,
    pub error: Option<std::sync::Arc<BrokerSessionError>>,
}
```

`SessionSnapshot` returned with a failed `Prepare` may report `Preparing`; a `Session` is returned only after `Prepared`. A normal execution then progresses through `Prepared -> Starting -> Accepted -> Closing -> Finished`. `submission` tracks what happened to the `Start` request itself (`NotSubmitted`, `Unconfirmed`, `Accepted`, or `Rejected`), whereas `report` holds the latest validated `ExitReport` from the guest guardian.

When observation ends (`SessionPhase::Finished`), `Completion` preserves the final `submission`, `report`, and first host-side `error`. Cleanup in the guest is confirmed **only** when `Completion.error` is `None` and `report.is_some_and(|r| r.is_final())` (`cleanup() == CleanupStatus::Complete`). If the socket disconnects or `cleanup_observation` expires first, `Completion.error` is populated to indicate that the host could not confirm cleanup—not that guest cleanup failed.

To extract an ordinary process exit code once `Completion.error` is `None`, call `report.command_exit()`, which returns `Some(ExitStatus::Exited(code))` or `Some(ExitStatus::Signaled(sig))` when `reason() == ExitReason::WorkerExited`, `cleanup() == CleanupStatus::Complete`, and `execution()` is `Started` or `Unknown` (fast exits can arrive before `execve` confirmation). Nonzero command exit codes, `execve` failures (`ExitReason::ExecFailed` with `report.failure()`), and execution timeouts (`ExitReason::ExecutionTimedOut`) are all represented inside `ExitReport` rather than as a `BrokerSessionError`.

## I/O ownership and PTY input rules

```rust
pub enum SessionIo {
    Terminal(PtyMaster),
    Pipes {
        stdout: PipeReader,
        stderr: PipeReader,
    },
}

pub struct PtyMaster { /* private */ }
pub struct PipeReader { /* private */ }
```

`PtyMaster` implements `tokio::io::AsyncRead`, `tokio::io::AsyncWrite`, `AsFd`, and `AsRawFd`, plus `resize(&self, size: TerminalSize) -> io::Result<()>` (`TIOCSWINSZ`) and `into_owned_fd(self) -> OwnedFd` (retaining `O_NONBLOCK`). On an attached PTY, a Linux `EIO` read after the last slave closes becomes EOF (`0` bytes). Managed terminals and `PipeReader` propagate `EIO`. During managed login, the guest can reopen the slave and make the same master readable again.

Although `PtyMaster` is returned during `prepare()`, callers must not write input to it until `start()` returns `Ok(StartOutcome::Accepted)` (or `snapshot().phase` becomes `SessionPhase::Accepted`), and must stop writing as soon as the phase enters `Closing` or `Finished`. `PtyMaster` does not track session state itself, so bytes written early remain in the kernel terminal buffer or generate line-discipline signals before the target program starts.

For piped commands, read `stdout` and `stderr` concurrently so kernel pipe backpressure cannot stall the worker. Because output bytes can remain buffered in the kernel after `Completion` arrives on the control stream, continue draining data descriptors until EOF or a caller-chosen drain deadline.

Dropping `SessionIo` closes its descriptors immediately, even without a control request. Closing the last PTY master triggers a terminal hangup and `SIGHUP` in the guest foreground process group, while closing a `PipeReader` causes subsequent guest writes to raise `SIGPIPE` or fail with `EPIPE`. For an attached command, read and discard unwanted output and call `Session::close()` to request cleanup. For a managed terminal, the guardian retains a PTY master and reads from it after the control connection ends. Drop the PTY and the `ManagedTerminalSession` to disconnect, or use `stop_execution()` to end its tree.

## Error types and cancellation

```rust
#[derive(Clone, Debug)]
pub struct RequestError {
    pub field: &'static str,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrepareCapacityError {
    FrameBytes { required: usize, available: usize },
    ReadyDescriptors { required: u16, available: u16 },
}

#[derive(Debug)]
pub enum PrepareError {
    InvalidRequest(RequestError),
    Connect(BrokerConnectError),
    Capacity(PrepareCapacityError),
    Session {
        error: BrokerSessionError,
        last_snapshot: SessionSnapshot,
    },
}

#[derive(Debug)]
pub enum BrokerConnectError {
    Target(std::io::Error),
    Endpoint(std::io::Error),
    Connect(std::io::Error),
    InvalidPeer(std::io::Error),
    Hello(std::io::Error),
    Incompatible(lasper_guest_protocol::CompatibilityError),
    Readiness(raw::WorkerReadinessError),
    Deadline,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum BrokerSessionError {
    Io(std::sync::Arc<std::io::Error>),
    Protocol(lasper_guest_protocol::SessionFrameError),
    Wire(lasper_guest_protocol::WireSessionError),
    Rejected(lasper_guest_protocol::ErrorFrame),
    InvalidRequest(String),
    InvalidState(SessionPhase),
    UnsupportedFeatures {
        required: lasper_guest_protocol::FeatureSet,
        available: lasper_guest_protocol::FeatureSet,
    },
    Deadline,
    DriverStopped,
}
```

Field-level validation failures before or after `Hello` return `PrepareError::InvalidRequest`, whereas valid requests whose encoded frame or response FD count exceeds the negotiated connection limits return `PrepareError::Capacity` without transmitting `PrepareRequest`.

For attached execution, dropping an in-flight `prepare()` future or dropping `Session` wakes the background driver to cancel or close the session without blocking the caller; the driver continues observing cleanup in the background up to `timeouts.cleanup_observation`. Dropping a `start()` future before the request is queued leaves the session `Prepared`, while cancelling `start()` after queueing triggers `Close` because execution may already be underway. Cancelling `wait()` only stops that wait call, and another `wait()` or `close()` call can still retrieve the final `Completion`.

## End-to-end piped command example

The function below prepares a piped command, submits `Start`, drains `stdout` and `stderr` concurrently with session observation, calls `close()` on a stream copy or flush error, a `start()` error or `StartOutcome::Unknown`, and bounds post-completion output draining with `drain_budget`. For `StartOutcome::Reported`, the guest has already sent an exit report, so the example waits for completion.

```rust
use lasper_guest_host_transport::{
    Completion, GuestClient, PipeReader, PrepareError, Prepared, ProcessSpec, Program, Session,
    SessionIo, StartError, StartOptions, StartOutcome, Stdio,
};
use std::{collections::BTreeMap, io, time::Duration};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    time::{timeout, Instant},
};

pub struct CommandRun {
    pub start: Result<StartOutcome, StartError>,
    pub completion: Completion,
    pub output_drained: io::Result<(u64, u64)>,
}

async fn forward_stream<W: AsyncWrite + Unpin>(
    mut reader: PipeReader,
    mut writer: W,
    session: &Session,
) -> io::Result<u64> {
    let copied = async {
        let bytes = tokio::io::copy(&mut reader, &mut writer).await?;
        writer.flush().await?;
        Ok(bytes)
    }
    .await;
    if copied.is_err() {
        let _ = session.close().await;
    }
    copied
}

pub async fn run_piped_command<W1, W2>(
    client: &GuestClient,
    user: String,
    argv: Vec<String>,
    stdout_sink: W1,
    stderr_sink: W2,
    drain_budget: Duration,
) -> Result<CommandRun, PrepareError>
where
    W1: AsyncWrite + Unpin,
    W2: AsyncWrite + Unpin,
{
    let Prepared { mut session, io } = client
        .prepare(
            ProcessSpec {
                user,
                program: Program::Argv(argv),
                stdio: Stdio::Piped,
                environment: BTreeMap::new(),
            },
            Instant::now() + Duration::from_secs(5),
        )
        .await?;
    let SessionIo::Pipes { stdout, stderr } = io else {
        unreachable!("Stdio::Piped always prepares stdout and stderr pipes");
    };

    let start = session
        .start(StartOptions::default(), Instant::now() + Duration::from_secs(5))
        .await;
    let should_close = matches!(&start, Err(_) | Ok(StartOutcome::Unknown { .. }));

    let drain = async {
        let (out, err) = tokio::join!(
            forward_stream(stdout, stdout_sink, &session),
            forward_stream(stderr, stderr_sink, &session),
        );
        Ok((out?, err?))
    };
    let observe = async {
        if should_close {
            session.close().await
        } else {
            session.wait().await
        }
    };
    tokio::pin!(drain, observe);

    let (completion, output_drained) = tokio::select! {
        res = &mut drain => (observe.await, res),
        comp = &mut observe => {
            let drained = timeout(drain_budget, &mut drain)
                .await
                .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "output drain timed out")));
            (comp, drained)
        }
    };

    Ok(CommandRun {
        start,
        completion,
        output_drained,
    })
}
```

## Low-level `raw` interfaces

`lasper_guest_host_transport::raw` exposes the building blocks underneath `GuestClient` (`BrokerConnection`, `UnixControlStream`, `ReceivedControlFrame`, `WorkerHello`, `WorkerReadiness`, `PreparedWorker`, `IdentityWorker`, `UnixIdentityChannel`, `WorkerProcess`, and `BrokerSession`) for protocol conformance and fault-injection tests. Callers using `raw` directly are responsible for assembling peer verification, identity challenges, and state-machine ordering themselves; production callers should always use `GuestClient` and `Session`.
