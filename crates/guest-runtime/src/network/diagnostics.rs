//! Bounded status and event records for the host0 network client.

use core::{
    fmt::{self, Write},
    net::Ipv4Addr,
};

use crate::diagnostic::Diagnostic;
use crate::linux::uapi::{
    errno::{EACCES, EFBIG, EINVAL, ENOENT},
    file::{O_APPEND, O_NONBLOCK, O_WRONLY, S_IFMT, S_IFREG},
};
use crate::linux::{self, filesystem, Descriptor, ProcessExit};

use super::{files, lease_info, NetworkError, SKIPPED_EXIT};

const STATUS: &core::ffi::CStr = c"host0.status";
const STATUS_TEMP: &core::ffi::CStr = c".host0.status.new";
const LOG: &core::ffi::CStr = c"host0.log";
const PREVIOUS_LOG: &core::ffi::CStr = c"host0.log.1";
const LOG_BYTES: u64 = 16 * 1024;
const PROGRESS_BYTES: usize = 512;
const STATUS_BYTES: usize = 1024;
const REFRESH_MS: u64 = 30_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Starting,
    WaitingForHost0,
    Unmanaged,
    WaitingForCarrier,
    Retrying,
    Selecting,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
    Skipped,
    Failed,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::WaitingForHost0 => "waiting-for-host0",
            Self::Unmanaged => "unmanaged",
            Self::WaitingForCarrier => "waiting-for-carrier",
            Self::Retrying => "retrying",
            Self::Selecting => "selecting",
            Self::Requesting => "requesting",
            Self::Bound => "bound",
            Self::Renewing => "renewing",
            Self::Rebinding => "rebinding",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) enum Ipv4ll {
    #[default]
    Off,
    Probing,
    Bound(Ipv4Addr),
}

impl fmt::Display for Ipv4ll {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => out.write_str("off"),
            Self::Probing => out.write_str("probing"),
            Self::Bound(address) => write!(out, "{address}/16"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Progress {
    phase: Phase,
    ipv4ll: Ipv4ll,
}

impl Progress {
    pub(super) fn new(phase: Phase, ipv4ll: Ipv4ll) -> Self {
        Self { phase, ipv4ll }
    }
}

#[derive(Clone, Copy)]
struct ErrorReport {
    error: NetworkError,
    count: u64,
    at: u64,
}

impl ErrorReport {
    fn record(previous: Option<Self>, error: NetworkError, at: u64) -> Self {
        let count = previous
            .filter(|last| last.error == error)
            .map_or(1, |last| last.count.saturating_add(1));
        Self { error, count, at }
    }
}

pub(super) struct Reporter<'a> {
    storage: Storage<'a>,
    pid: i32,
    progress: Progress,
    last_error: Option<ErrorReport>,
    refresh_at: u64,
    changed: bool,
}

impl<'a> Reporter<'a> {
    pub(super) fn new(directory: &'a Descriptor) -> Self {
        Self {
            storage: Storage::new(directory),
            pid: linux::pid(),
            progress: Progress::new(Phase::Starting, Ipv4ll::Off),
            last_error: None,
            refresh_at: 0,
            changed: true,
        }
    }

    pub(super) fn event(&mut self, message: fmt::Arguments<'_>) {
        self.storage
            .event(linux::boottime_ms().unwrap_or(0), message);
    }

    pub(super) fn error(&mut self, error: NetworkError) {
        let report = ErrorReport::record(self.last_error, error, linux::boottime_ms().unwrap_or(0));
        self.last_error = Some(report);
        if report.count.is_power_of_two() {
            self.changed = true;
            self.storage.event(
                report.at,
                format_args!(
                    "{} (errno {}, occurrences {})",
                    error.operation, error.errno, report.count
                ),
            );
        }
    }

    pub(super) fn update(&mut self, progress: Progress, now: u64) {
        if self.progress != progress {
            self.progress = progress;
            self.storage.event(
                now,
                format_args!(
                    "host0 state={} ipv4ll={}",
                    progress.phase.name(),
                    progress.ipv4ll
                ),
            );
            self.changed = true;
        }
        if self.changed || now >= self.refresh_at {
            self.save(now);
        }
    }

    pub(super) fn finish(&mut self, phase: Phase) {
        self.update(
            Progress::new(phase, Ipv4ll::Off),
            linux::boottime_ms().unwrap_or(0),
        );
    }

    pub(super) fn save(&mut self, now: u64) {
        let mut status = Text::<PROGRESS_BYTES>::new();
        let result = (|| {
            writeln!(status, "PID={}", self.pid)?;
            writeln!(status, "STATE={}", self.progress.phase.name())?;
            writeln!(status, "UPDATED_BOOTTIME_MS={now}")?;
            writeln!(status, "IPV4LL={}", self.progress.ipv4ll)?;
            if let Some(error) = self.last_error {
                writeln!(status, "LAST_OPERATION={}", error.error.operation)?;
                writeln!(status, "LAST_ERRNO={}", error.error.errno)?;
                writeln!(status, "LAST_ERROR_BOOTTIME_MS={}", error.at)?;
                writeln!(status, "ERROR_OCCURRENCES={}", error.count)?;
            }
            Ok(())
        })();
        self.storage.status(result.map(|()| status.bytes()));
        self.refresh_at = now.saturating_add(REFRESH_MS);
        self.changed = false;
    }
}

pub(crate) fn starting(directory: &Descriptor) {
    let mut storage = Storage::new(directory);
    storage.status(Ok(b"STATE=starting\n"));
    clear_lease(&mut storage, linux::boottime_ms().unwrap_or(0));
}

pub(crate) fn start_failed(directory: &Descriptor, operation: &str, errno: i32) {
    let mut storage = Storage::new(directory);
    let now = linux::boottime_ms().unwrap_or(0);
    storage.event(now, format_args!("{operation} (errno {errno})"));
    let mut status = Text::<STATUS_BYTES>::new();
    let result = write!(
        status,
        "STATE=start-failed\nUPDATED_BOOTTIME_MS={now}\nLAST_OPERATION={operation}\nLAST_ERRNO={errno}\n"
    );
    storage.status(result.map(|()| status.bytes()));
}

pub(crate) fn reaped(directory: &Descriptor, pid: i32, exit: ProcessExit, stop_requested: bool) {
    let mut storage = Storage::new(directory);
    let now = linux::boottime_ms().unwrap_or(0);
    clear_lease(&mut storage, now);
    let stop_requested = if stop_requested { "yes" } else { "no" };
    let state = match exit {
        ProcessExit::Exited(SKIPPED_EXIT) => "skipped",
        ProcessExit::Exited(0) if stop_requested == "yes" => "stopped",
        _ => "exited",
    };
    storage.event(
        now,
        format_args!("child {pid} {state} ({exit:?}, broker stop requested: {stop_requested})"),
    );
    // The child has been reaped and the broker still holds the directory lock.
    // Preserve the last progress and error reported by this child.
    let mut previous = [0; PROGRESS_BYTES + 1];
    let last = match read_status(directory, pid, &mut previous) {
        Ok(last) => last,
        Err(errno) => {
            storage.event(now, format_args!("read last host0 status (errno {errno})"));
            ""
        }
    };
    let mut status = Text::<STATUS_BYTES>::new();
    let result = (|| {
        writeln!(status, "PID={pid}\nSTATE={state}\nEXITED_BOOTTIME_MS={now}")?;
        writeln!(status, "BROKER_STOP_REQUESTED={stop_requested}")?;
        match exit {
            ProcessExit::Exited(code) => writeln!(status, "EXIT_CODE={code}")?,
            ProcessExit::Signaled(signal) => writeln!(status, "EXIT_SIGNAL={signal}")?,
        }
        if !last.is_empty() {
            append_last_status(&mut status, last)?;
        }
        Ok(())
    })();
    storage.status(result.map(|()| status.bytes()));
}

fn append_last_status(status: &mut Text<STATUS_BYTES>, last: &str) -> fmt::Result {
    for line in last.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.strip_prefix("LAST_").unwrap_or(key);
        writeln!(status, "LAST_{key}={value}")?;
    }
    Ok(())
}

fn clear_lease(storage: &mut Storage<'_>, now: u64) {
    if let Err(errno) = lease_info::remove_published_lease(storage.directory) {
        storage.event(
            now,
            format_args!("remove stale host0 lease information (errno {errno})"),
        );
    }
}

fn read_status<'a>(
    directory: &Descriptor,
    pid: i32,
    buffer: &'a mut [u8; PROGRESS_BYTES + 1],
) -> Result<&'a str, i32> {
    let file = match files::open(directory, STATUS, O_NONBLOCK) {
        Ok(file) => file,
        Err(ENOENT) => return Ok(""),
        Err(errno) => return Err(errno),
    };
    let size = private_file_size(directory, &file)?;
    if size >= buffer.len() as u64 {
        return Err(EFBIG);
    }
    let mut used = 0;
    loop {
        let count = file.read(&mut buffer[used..])?;
        if count == 0 {
            break;
        }
        used += count;
        if used == buffer.len() {
            return Err(EFBIG);
        }
    }
    let content = core::str::from_utf8(&buffer[..used]).map_err(|_| EINVAL)?;
    let Some((header, tail)) = content.split_once('\n') else {
        return Ok("");
    };
    if header.strip_prefix("PID=").and_then(|id| id.parse().ok()) == Some(pid)
        && tail.starts_with("STATE=")
        && tail.ends_with('\n')
    {
        Ok(tail)
    } else {
        Ok("")
    }
}

struct Storage<'a> {
    directory: &'a Descriptor,
    status_error: Option<i32>,
    log_error: Option<i32>,
}

impl<'a> Storage<'a> {
    fn new(directory: &'a Descriptor) -> Self {
        Self {
            directory,
            status_error: None,
            log_error: None,
        }
    }

    fn status(&mut self, content: Result<&[u8], fmt::Error>) {
        let result = content.map_err(|_| EFBIG).and_then(|bytes| {
            files::replace(self.directory, STATUS, STATUS_TEMP, |file| {
                file.write_all(bytes)
            })
        });
        report_io(&mut self.status_error, "write host0.status", result);
    }

    fn event(&mut self, now: u64, message: fmt::Arguments<'_>) {
        let _ = writeln!(Diagnostic, "lasper guest network: {message}");
        let mut line = Text::<512>::new();
        let result = writeln!(line, "{now}ms {message}")
            .map_err(|_| EFBIG)
            .and_then(|()| append(self.directory, line.bytes()));
        report_io(&mut self.log_error, "write host0.log", result);
    }
}

fn report_io(last: &mut Option<i32>, operation: &str, result: Result<(), i32>) {
    let error = result.err();
    if let Some(errno) = error.filter(|_| error != *last) {
        let _ = writeln!(
            Diagnostic,
            "lasper guest network: {operation} (errno {errno})"
        );
    }
    *last = error;
}

fn append(directory: &Descriptor, line: &[u8]) -> Result<(), i32> {
    let flags = O_WRONLY | O_APPEND | O_NONBLOCK;
    let file = match files::open(directory, LOG, flags) {
        Ok(file) => file,
        Err(ENOENT) => return files::create(directory, LOG, flags)?.write_all(line),
        Err(errno) => return Err(errno),
    };
    let size = private_file_size(directory, &file)?;
    if size.saturating_add(line.len() as u64) <= LOG_BYTES {
        return file.write_all(line);
    }
    if size <= LOG_BYTES {
        files::rename(directory, LOG, PREVIOUS_LOG)?;
    } else {
        files::remove(directory, LOG)?;
    }
    files::create(directory, LOG, flags)?.write_all(line)
}

fn private_file_size(directory: &Descriptor, file: &Descriptor) -> Result<u64, i32> {
    let stat = filesystem::log_metadata(file)?;
    if stat.mode & S_IFMT != S_IFREG
        || stat.mode & 0o7777 != 0o600
        || stat.links != 1
        || stat.uid != filesystem::ownership(directory)?.uid
    {
        return Err(EACCES);
    }
    Ok(stat.size)
}

struct Text<const N: usize> {
    bytes: [u8; N],
    used: usize,
}

impl<const N: usize> Text<N> {
    fn new() -> Self {
        Self {
            bytes: [0; N],
            used: 0,
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.used]
    }
}

impl<const N: usize> Write for Text<N> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.used + text.len();
        self.bytes
            .get_mut(self.used..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.used = end;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/network/diagnostics.rs"]
mod tests;
