//! Publishes lease details and applies the DHCP hostname and timezone.

use core::{
    ffi::CStr,
    fmt::{self, Write},
};

use crate::linux::uapi::{
    errno::{EINVAL, EIO},
    file::{S_IFMT, S_IFREG},
    nr,
};
use crate::linux::{self, filesystem, Descriptor};
use crate::syscall::{syscall1, syscall2, syscall3};

use super::dhcp::{Lease, Text};
use super::diagnostics::Reporter;
use super::{files, NetworkResult};

const LEASE_FILE: &CStr = c"host0.lease";
const LEASE_TEMP: &CStr = c".host0.lease.new";

pub(super) struct LeaseInfo<'a> {
    directory: &'a Descriptor,
    hostname: Hostname,
    timezone: Option<Text<128>>,
}

impl<'a> LeaseInfo<'a> {
    pub(super) fn new(directory: &'a Descriptor, own_uts: bool) -> Self {
        Self {
            directory,
            hostname: Hostname::new(own_uts),
            timezone: None,
        }
    }

    pub(super) fn hostname(&self) -> &[u8] {
        self.hostname.original.bytes()
    }

    pub(super) fn update(&mut self, lease: Option<&Lease>, reporter: &mut Reporter<'_>) {
        if let Err(error) = self.publish(lease).at("publish host0 lease information") {
            reporter.error(error);
        }
        let hostname = lease
            .map(|lease| lease.hostname)
            .filter(|name| !name.bytes().is_empty());
        if let Err(error) = self.hostname.apply(hostname).at("set guest DHCP hostname") {
            reporter.error(error);
        }
        let timezone = lease
            .map(|lease| lease.timezone)
            .filter(|name| !name.bytes().is_empty());
        if let Err(error) = update_timezone(&mut self.timezone, timezone, set_timezone)
            .at("set guest DHCP timezone")
        {
            reporter.error(error);
        }
    }

    fn publish(&self, lease: Option<&Lease>) -> Result<(), i32> {
        let Some(lease) = lease else {
            return remove_published_lease(self.directory);
        };
        files::replace(self.directory, LEASE_FILE, LEASE_TEMP, |file| {
            write_lease(file, lease)
        })
    }
}

fn update_timezone(
    applied: &mut Option<Text<128>>,
    timezone: Option<Text<128>>,
    apply: impl FnOnce(&[u8]) -> Result<(), i32>,
) -> Result<(), i32> {
    if timezone == *applied {
        return Ok(());
    }
    if let Some(timezone) = timezone {
        apply(timezone.bytes())?;
    }
    *applied = timezone;
    Ok(())
}

pub(super) fn remove_published_lease(directory: &Descriptor) -> Result<(), i32> {
    let lease = files::remove(directory, LEASE_FILE);
    lease.and(files::remove(directory, LEASE_TEMP))
}

fn write_lease(fd: &Descriptor, lease: &Lease) -> Result<(), i32> {
    let mut writer = Output { fd, error: None };
    let result = (|| {
        writeln!(writer, "ADDRESS={}/{}", lease.address, lease.prefix)?;
        writeln!(writer, "SERVER={}", lease.server)?;
        writeln!(writer, "EXPIRES_BOOTTIME_MS={}", lease.expires_at)?;
        if let Ok(hostname) = core::str::from_utf8(lease.hostname.bytes()) {
            writeln!(writer, "HOSTNAME={hostname}")?;
        }
        if let Ok(timezone) = core::str::from_utf8(lease.timezone.bytes()) {
            writeln!(writer, "TIMEZONE={timezone}")?;
        }
        write!(writer, "NTP=")?;
        let mut separator = "";
        for address in lease.ntp.iter().filter(|address| !address.is_unspecified()) {
            write!(writer, "{separator}{address}")?;
            separator = " ";
        }
        writeln!(writer)
    })();
    result.map_err(|_| writer.error.unwrap_or(EIO))
}

struct Output<'a> {
    fd: &'a Descriptor,
    error: Option<i32>,
}

impl Write for Output<'_> {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        self.fd.write_all(value.as_bytes()).map_err(|errno| {
            self.error = Some(errno);
            fmt::Error
        })
    }
}

struct Hostname {
    original: Text<65>,
    applied: Option<Text<64>>,
    managed: bool,
}

impl Hostname {
    fn new(own_uts: bool) -> Self {
        let original = current_hostname().unwrap_or_else(|_| Text::new(b"", |_| false));
        let mut bytes = [0; 256];
        let has_static = linux::open(c"/etc/hostname", false)
            .and_then(|file| file.read(&mut bytes))
            .is_ok_and(|length| {
                bytes[..length].split(|byte| *byte == b'\n').any(|line| {
                    line.iter()
                        .copied()
                        .find(|byte| !byte.is_ascii_whitespace())
                        .is_some_and(|byte| byte != b'#')
                })
            });
        Self {
            original,
            applied: None,
            managed: own_uts && !has_static,
        }
    }

    fn apply(&mut self, hostname: Option<Text<64>>) -> Result<(), i32> {
        if !self.managed || hostname == self.applied {
            return Ok(());
        }
        let expected = self
            .applied
            .as_ref()
            .map_or(self.original.bytes(), Text::bytes);
        if current_hostname()?.bytes() != expected {
            self.managed = false;
            return Ok(());
        }
        let value = hostname.as_ref().map_or(self.original.bytes(), Text::bytes);
        // SAFETY: the kernel borrows the initialized hostname for this syscall.
        linux::result_or_errno(unsafe {
            syscall2(nr::SETHOSTNAME, value.as_ptr() as usize, value.len())
        })?;
        self.applied = hostname;
        Ok(())
    }
}

fn current_hostname() -> Result<Text<65>, i32> {
    let mut fields = [0; 65 * 6];
    // SAFETY: Linux uname writes six 65-byte fields on both supported targets.
    linux::result_or_errno(unsafe { syscall1(nr::UNAME, fields.as_mut_ptr() as usize) })?;
    let name = &fields[65..130];
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    Ok(Text::new(&name[..end], |_| true))
}

fn set_timezone(timezone: &[u8]) -> Result<(), i32> {
    const PREFIX: &[u8] = b"/usr/share/zoneinfo/";
    const TEMP: &CStr = c".lasper-host0-localtime.new";
    if timezone
        .split(|byte| *byte == b'/')
        .any(|component| component.is_empty())
    {
        return Err(EINVAL);
    }
    let mut path = [0; 160];
    path[..PREFIX.len()].copy_from_slice(PREFIX);
    path[PREFIX.len()..PREFIX.len() + timezone.len()].copy_from_slice(timezone);
    let path = CStr::from_bytes_until_nul(&path).map_err(|_| EINVAL)?;
    if filesystem::stat_path(path)?.mode & S_IFMT != S_IFREG {
        return Err(EINVAL);
    }
    let etc = linux::open(c"/etc", true)?;
    // Use an exclusive symlink and rename it in the same directory. A read-only
    // or bind-mounted localtime retains the administrator's configuration.
    let _ = files::remove(&etc, TEMP);
    linux::result_or_errno(unsafe {
        syscall3(
            nr::SYMLINKAT,
            path.as_ptr() as usize,
            etc.raw() as usize,
            TEMP.as_ptr() as usize,
        )
    })?;
    let result = files::rename(&etc, TEMP, c"localtime");
    if result.is_err() {
        let _ = files::remove(&etc, TEMP);
    }
    result
}

#[cfg(test)]
#[path = "../../tests/network/lease_info.rs"]
mod tests;
