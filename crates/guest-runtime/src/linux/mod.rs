pub(crate) mod children;
pub(crate) mod filesystem;
pub(crate) mod signals;
pub(crate) mod uapi;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessExit {
    Exited(i32),
    Signaled(i32),
}

use core::ffi::CStr;
use core::mem::{align_of, offset_of, size_of};

use crate::linux::uapi::{
    errno::{EINTR, EIO},
    file::{
        AT_FDCWD, FD_CLOEXEC, F_DUPFD_CLOEXEC, F_GETFD, F_GETFL, F_SETFD, F_SETFL, O_CLOEXEC,
        O_DIRECTORY, O_NOCTTY, O_NONBLOCK, O_RDWR,
    },
    nr,
    poll::POLLIN,
    process::{CLD_EXITED, PR_SET_CHILD_SUBREAPER, P_PID, WEXITED, WNOHANG, WNOWAIT},
    signal::{
        SIGCHLD, SIGCONT, SIGHUP, SIGINT, SIGPIPE, SIGQUIT, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU,
        SIG_BLOCK, SIG_SETMASK,
    },
    socket::{AF_UNIX, SOCK_SEQPACKET, SOL_SOCKET, SO_PASSCRED},
    terminal::{TIOCGPTPEER, TIOCSCTTY, TIOCSPGRP, TIOCSPTLCK, TIOCSWINSZ},
    time::CLOCK_MONOTONIC,
};
use crate::paths;
use crate::socket::close;
use crate::syscall::{syscall1, syscall2, syscall3, syscall4, syscall5};
use lasper_guest_protocol::TerminalSize;

pub(crate) struct Descriptor(i32);

impl Descriptor {
    pub(crate) fn adopt(result: isize) -> Result<Self, i32> {
        let fd = result_or_errno(result)? as i32;
        if fd >= 3 {
            return Ok(Self(fd));
        }
        // Private descriptors stay out of stdin/stdout/stderr so child stdio
        // setup cannot overwrite them.
        let duplicate = unsafe { syscall3(nr::FCNTL, fd as usize, F_DUPFD_CLOEXEC, 3) };
        let _ = close(fd);
        result_or_errno(duplicate).map(|fd| Self(fd as i32))
    }

    pub(crate) const fn raw(&self) -> i32 {
        self.0
    }

    pub(crate) fn into_raw(self) -> i32 {
        let fd = self.0;
        core::mem::forget(self);
        fd
    }

    pub(crate) fn nonblocking(&self) -> Result<(), i32> {
        let flags = result_or_errno(unsafe { syscall3(nr::FCNTL, self.0 as usize, F_GETFL, 0) })?;
        result_or_errno(unsafe {
            syscall3(nr::FCNTL, self.0 as usize, F_SETFL, flags | O_NONBLOCK)
        })?;
        Ok(())
    }

    pub(crate) fn cloexec(&self) -> Result<(), i32> {
        let flags = result_or_errno(unsafe { syscall3(nr::FCNTL, self.0 as usize, F_GETFD, 0) })?;
        result_or_errno(unsafe {
            syscall3(nr::FCNTL, self.0 as usize, F_SETFD, flags | FD_CLOEXEC)
        })?;
        Ok(())
    }

    pub(crate) fn duplicate_to(&self, target: i32) -> Result<(), i32> {
        result_or_errno(unsafe { syscall3(nr::DUP3, self.0 as usize, target as usize, 0) })?;
        Ok(())
    }

    pub(crate) fn read(&self, bytes: &mut [u8]) -> Result<usize, i32> {
        loop {
            // SAFETY: The kernel can write only within this exclusive slice.
            let result = unsafe {
                syscall3(
                    nr::READ,
                    self.0 as usize,
                    bytes.as_mut_ptr() as usize,
                    bytes.len(),
                )
            };
            if result != -(EINTR as isize) {
                return result_or_errno(result);
            }
        }
    }

    pub(crate) fn write(&self, bytes: &[u8]) -> Result<usize, i32> {
        write(self.0, bytes)
    }

    pub(crate) fn write_all(&self, mut bytes: &[u8]) -> Result<(), i32> {
        while !bytes.is_empty() {
            let count = self.write(bytes)?;
            if count == 0 {
                return Err(EIO);
            }
            bytes = &bytes[count..];
        }
        Ok(())
    }
}

pub(crate) fn write(fd: i32, bytes: &[u8]) -> Result<usize, i32> {
    loop {
        // SAFETY: The input slice remains readable for the syscall.
        let result =
            unsafe { syscall3(nr::WRITE, fd as usize, bytes.as_ptr() as usize, bytes.len()) };
        if result != -(EINTR as isize) {
            return result_or_errno(result);
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        let _ = close(self.0);
    }
}

pub(crate) struct Pipe {
    pub(crate) reader: Descriptor,
    pub(crate) writer: Descriptor,
}

impl Pipe {
    pub(crate) fn new() -> Result<Self, i32> {
        let mut fds = [-1i32; 2];
        // SAFETY: pipe2 initializes both slots on success.
        result_or_errno(unsafe { syscall2(nr::PIPE2, fds.as_mut_ptr() as usize, O_CLOEXEC) })?;
        let reader = Descriptor::adopt(fds[0] as isize);
        let writer = Descriptor::adopt(fds[1] as isize);
        Ok(Self {
            reader: reader?,
            writer: writer?,
        })
    }
}

/// Creates connected CLOEXEC endpoints without enabling credential delivery.
pub(crate) fn seqpacket_pair() -> Result<(Descriptor, Descriptor), i32> {
    let mut fds = [-1i32; 2];
    // SAFETY: socketpair initializes two FD slots; SOCK_CLOEXEC applies to both.
    result_or_errno(unsafe {
        syscall4(
            nr::SOCKETPAIR,
            AF_UNIX,
            SOCK_SEQPACKET | O_CLOEXEC,
            0,
            fds.as_mut_ptr() as usize,
        )
    })?;
    let first = Descriptor::adopt(fds[0] as isize);
    let second = Descriptor::adopt(fds[1] as isize);
    Ok((first?, second?))
}

/// Returns `(receiver, sender)`, with `SO_PASSCRED` enabled only on the receiver.
pub(crate) fn identity_pair() -> Result<(Descriptor, Descriptor), i32> {
    let (parent, child) = seqpacket_pair()?;
    let enabled = 1i32;
    // SAFETY: SO_PASSCRED reads this one integer during the call.
    result_or_errno(unsafe {
        syscall5(
            nr::SETSOCKOPT,
            parent.raw() as usize,
            SOL_SOCKET as usize,
            SO_PASSCRED,
            &enabled as *const _ as usize,
            size_of::<i32>(),
        )
    })?;
    Ok((parent, child))
}

pub(crate) fn open(path: &CStr, directory: bool) -> Result<Descriptor, i32> {
    let flags = O_CLOEXEC | if directory { O_DIRECTORY } else { 0 };
    // SAFETY: path includes its terminating NUL and no mode argument is needed.
    Descriptor::adopt(unsafe { syscall4(nr::OPENAT, AT_FDCWD, path.as_ptr() as usize, flags, 0) })
}

pub(crate) fn null_device() -> Result<Descriptor, i32> {
    Descriptor::adopt(unsafe {
        syscall4(
            nr::OPENAT,
            AT_FDCWD,
            paths::NULL_DEVICE.as_ptr() as usize,
            O_CLOEXEC | O_RDWR,
            0,
        )
    })
}

pub(crate) struct Terminal {
    pub(crate) master: Descriptor,
    pub(crate) slave: Descriptor,
}

impl Terminal {
    pub(crate) fn new(size: TerminalSize) -> Result<Self, i32> {
        let master = Descriptor::adopt(unsafe {
            syscall4(
                nr::OPENAT,
                AT_FDCWD,
                paths::PTY_MULTIPLEXER.as_ptr() as usize,
                O_RDWR | O_NOCTTY | O_CLOEXEC,
                0,
            )
        })?;
        let unlock = 0i32;
        result_or_errno(unsafe {
            syscall3(
                nr::IOCTL,
                master.raw() as usize,
                TIOCSPTLCK,
                &unlock as *const _ as usize,
            )
        })?;
        // TIOCGPTPEER opens this master's slave without resolving /dev/pts/N.
        let slave = Descriptor::adopt(unsafe {
            syscall3(
                nr::IOCTL,
                master.raw() as usize,
                TIOCGPTPEER,
                O_RDWR | O_NOCTTY | O_CLOEXEC,
            )
        })?;
        set_terminal_size(master.raw(), size)?;
        Ok(Self { master, slave })
    }
}

pub(crate) fn set_terminal_size(fd: i32, size: TerminalSize) -> Result<(), i32> {
    let dimensions = [size.rows(), size.cols(), 0, 0];
    // SAFETY: winsize is four u16 fields on both supported Linux architectures.
    result_or_errno(unsafe {
        syscall3(
            nr::IOCTL,
            fd as usize,
            TIOCSWINSZ,
            dimensions.as_ptr() as usize,
        )
    })?;
    Ok(())
}

pub(crate) fn setup_session(slave: Option<&Descriptor>) -> Result<(), i32> {
    result_or_errno(unsafe { syscall1(nr::SETSID, 0) })?;
    if let Some(slave) = slave {
        result_or_errno(unsafe { syscall3(nr::IOCTL, slave.raw() as usize, TIOCSCTTY, 0) })?;
        let pid = pid();
        result_or_errno(unsafe {
            syscall3(
                nr::IOCTL,
                slave.raw() as usize,
                TIOCSPGRP,
                &pid as *const _ as usize,
            )
        })?;
    }
    Ok(())
}

pub(crate) fn pid() -> i32 {
    unsafe { syscall1(nr::GETPID, 0) as i32 }
}

pub(crate) fn effective_uid() -> u32 {
    unsafe { syscall1(nr::GETEUID, 0) as u32 }
}

pub(crate) fn effective_gid() -> u32 {
    unsafe { syscall1(nr::GETEGID, 0) as u32 }
}

pub(crate) fn tid() -> i32 {
    unsafe { syscall1(nr::GETTID, 0) as i32 }
}

pub(crate) fn set_subreaper() -> Result<(), i32> {
    result_or_errno(unsafe { syscall5(nr::PRCTL, PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
    Ok(())
}

#[repr(C)]
struct SignalAction {
    handler: usize,
    flags: usize,
    restorer: usize,
    mask: u64,
}

const _: () = {
    assert!(size_of::<SignalAction>() == 32);
    assert!(align_of::<SignalAction>() == 8);
    assert!(offset_of!(SignalAction, handler) == 0);
    assert!(offset_of!(SignalAction, flags) == 8);
    assert!(offset_of!(SignalAction, restorer) == 16);
    assert!(offset_of!(SignalAction, mask) == 24);
};

fn signal_disposition(signal: i32, ignore: bool) -> Result<(), i32> {
    let action = SignalAction {
        handler: usize::from(ignore),
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    // SAFETY: This is the kernel sigaction layout, with an eight-byte sigset.
    result_or_errno(unsafe {
        syscall4(
            nr::RT_SIGACTION,
            signal as usize,
            &action as *const _ as usize,
            0,
            8,
        )
    })?;
    Ok(())
}

pub(crate) fn supervisor_dispositions() -> Result<(), i32> {
    // Children must remain waitable, including when the broker ignored SIGCHLD.
    for signal in [SIGCHLD, SIGINT, SIGQUIT, SIGTERM] {
        signal_disposition(signal, false)?;
    }
    Ok(())
}

pub(crate) fn ignore_sigpipe() -> Result<(), i32> {
    signal_disposition(SIGPIPE, true)
}

pub(crate) fn block_signals(mask: u64) -> Result<(), i32> {
    // SAFETY: mask is a live kernel-sized signal set, borrowed for this syscall.
    result_or_errno(unsafe {
        syscall4(
            nr::RT_SIGPROCMASK,
            SIG_BLOCK,
            &mask as *const _ as usize,
            0,
            8,
        )
    })?;
    Ok(())
}

pub(crate) fn signal_fd(mask: u64) -> Result<Descriptor, i32> {
    Descriptor::adopt(unsafe {
        syscall4(
            nr::SIGNALFD4,
            usize::MAX,
            &mask as *const _ as usize,
            8,
            O_NONBLOCK | O_CLOEXEC,
        )
    })
}

pub(crate) fn validate_descriptor(fd: i32) -> Result<(), i32> {
    result_or_errno(unsafe { syscall3(nr::FCNTL, fd as usize, F_GETFD, 0) })?;
    Ok(())
}

pub(crate) fn worker_signals() -> Result<(), i32> {
    for signal in [
        SIGHUP, SIGINT, SIGQUIT, SIGPIPE, SIGTERM, SIGCHLD, SIGCONT, SIGTSTP, SIGTTIN, SIGTTOU,
    ] {
        signal_disposition(signal, false)?;
    }
    let empty = 0u64;
    result_or_errno(unsafe {
        syscall4(
            nr::RT_SIGPROCMASK,
            SIG_SETMASK,
            &empty as *const _ as usize,
            0,
            8,
        )
    })?;
    Ok(())
}

/// The caller must use only fork-safe operations in the child until exec/exit.
pub(crate) unsafe fn fork() -> Result<i32, i32> {
    // A null child stack gives fork semantics. No VM, files, or signal handlers
    // are shared; the last two clone arguments are null on both architectures.
    result_or_errno(unsafe { syscall5(nr::CLONE, SIGCHLD as usize, 0, 0, 0, 0) })
        .map(|pid| pid as i32)
}

pub(crate) fn pidfd(pid: i32) -> Result<Descriptor, i32> {
    loop {
        let result = unsafe { syscall2(nr::PIDFD_OPEN, pid as usize, 0) };
        if result != -(EINTR as isize) {
            return Descriptor::adopt(result);
        }
    }
}

pub(crate) fn signal(pid: i32, signal: i32) -> Result<(), i32> {
    result_or_errno(unsafe { syscall2(nr::KILL, pid as usize, signal as usize) })?;
    Ok(())
}

#[repr(C, align(8))]
struct WaitInfo {
    signal: i32,
    errno: i32,
    code: i32,
    padding: i32,
    pid: i32,
    uid: u32,
    status: i32,
    rest: [u8; 100],
}

const _: () = {
    assert!(size_of::<WaitInfo>() == 128);
    assert!(align_of::<WaitInfo>() == 8);
    assert!(offset_of!(WaitInfo, signal) == 0);
    assert!(offset_of!(WaitInfo, errno) == 4);
    assert!(offset_of!(WaitInfo, code) == 8);
    assert!(offset_of!(WaitInfo, pid) == 16);
    assert!(offset_of!(WaitInfo, uid) == 20);
    assert!(offset_of!(WaitInfo, status) == 24);
    assert!(offset_of!(WaitInfo, rest) == 28);
};

pub(crate) fn observe_exit(pid: i32) -> Result<Option<ProcessExit>, i32> {
    let mut info = WaitInfo {
        signal: 0,
        errno: 0,
        code: 0,
        padding: 0,
        pid: 0,
        uid: 0,
        status: 0,
        rest: [0; 100],
    };
    loop {
        // SAFETY: waitid fills the whole siginfo_t. WNOWAIT leaves the child
        // unreaped so its PID/PGID cannot be reused before group cleanup.
        let result = unsafe {
            syscall5(
                nr::WAITID,
                P_PID,
                pid as usize,
                &mut info as *mut _ as usize,
                WEXITED | WNOHANG | WNOWAIT,
                0,
            )
        };
        if result != -(EINTR as isize) {
            result_or_errno(result)?;
            return Ok((info.pid != 0).then_some(if info.code == CLD_EXITED {
                ProcessExit::Exited(info.status)
            } else {
                ProcessExit::Signaled(info.status)
            }));
        }
    }
}

pub(crate) struct ReapedChild {
    pub(crate) pid: i32,
    pub(crate) exit: ProcessExit,
}

pub(crate) fn reap_one() -> Result<Option<ReapedChild>, i32> {
    loop {
        let mut status = 0i32;
        // SAFETY: wait4 writes one status integer. This is the only reaper;
        // retain the status even if the child exited after the WNOWAIT query.
        let result = unsafe {
            syscall4(
                nr::WAIT4,
                -1isize as usize,
                &mut status as *mut _ as usize,
                WNOHANG,
                0,
            )
        };
        if result != -(EINTR as isize) {
            let pid = result_or_errno(result)? as i32;
            return Ok((pid != 0).then_some(ReapedChild {
                pid,
                exit: if status & 0x7f == 0 {
                    ProcessExit::Exited((status >> 8) & 0xff)
                } else {
                    ProcessExit::Signaled(status & 0x7f)
                },
            }));
        }
    }
}

#[repr(C)]
pub(crate) struct PollFd {
    pub(crate) fd: i32,
    pub(crate) events: i16,
    pub(crate) returned: i16,
}

const _: () = {
    assert!(size_of::<PollFd>() == 8);
    assert!(align_of::<PollFd>() == 4);
    assert!(offset_of!(PollFd, fd) == 0);
    assert!(offset_of!(PollFd, events) == 4);
    assert!(offset_of!(PollFd, returned) == 6);
};

impl PollFd {
    pub(crate) const fn new(fd: i32) -> Self {
        Self {
            fd,
            events: POLLIN,
            returned: 0,
        }
    }

    pub(crate) const fn ready(&self) -> bool {
        self.returned != 0
    }
}

#[repr(C)]
struct Timespec {
    seconds: i64,
    nanoseconds: i64,
}

const _: () = {
    assert!(size_of::<Timespec>() == 16);
    assert!(align_of::<Timespec>() == 8);
    assert!(offset_of!(Timespec, seconds) == 0);
    assert!(offset_of!(Timespec, nanoseconds) == 8);
};

pub(crate) fn monotonic_ms() -> Result<u64, i32> {
    clock_ms(CLOCK_MONOTONIC)
}

#[cfg(feature = "network-ipv4")]
pub(crate) fn boottime_ms() -> Result<u64, i32> {
    clock_ms(uapi::time::CLOCK_BOOTTIME)
}

fn clock_ms(clock: usize) -> Result<u64, i32> {
    let mut time = Timespec {
        seconds: 0,
        nanoseconds: 0,
    };
    // SAFETY: The kernel initializes the complete timespec on success.
    result_or_errno(unsafe { syscall2(nr::CLOCK_GETTIME, clock, &mut time as *mut _ as usize) })?;
    Ok((time.seconds as u64).saturating_mul(1000) + time.nanoseconds as u64 / 1_000_000)
}

pub(crate) fn poll(fds: &mut [PollFd], timeout_ms: Option<u64>) -> Result<(), i32> {
    let mut timeout = timeout_ms.map(|ms| Timespec {
        seconds: (ms / 1000).min(i64::MAX as u64) as i64,
        nanoseconds: ((ms % 1000) * 1_000_000) as i64,
    });
    let pointer = timeout.as_mut().map_or(0, |value| value as *mut _ as usize);
    // SAFETY: The raw ppoll syscall can update both the pollfd array and the
    // optional timeout. Both remain writable for the duration of the call.
    result_or_errno(unsafe {
        syscall5(
            nr::PPOLL,
            fds.as_mut_ptr() as usize,
            fds.len(),
            pointer,
            0,
            8,
        )
    })?;
    Ok(())
}

pub(crate) fn read_directory(fd: &Descriptor, output: &mut [u8]) -> Result<usize, i32> {
    loop {
        let result = unsafe {
            syscall3(
                nr::GETDENTS64,
                fd.raw() as usize,
                output.as_mut_ptr() as usize,
                output.len(),
            )
        };
        if result != -(EINTR as isize) {
            return result_or_errno(result);
        }
    }
}

pub(crate) fn for_directory_entries(
    mut bytes: &[u8],
    mut visit: impl FnMut(&[u8]) -> Result<(), i32>,
) -> Result<(), i32> {
    while !bytes.is_empty() {
        if bytes.len() < 20 {
            return Err(EIO);
        }
        let length = u16::from_ne_bytes([bytes[16], bytes[17]]) as usize;
        if length < 20 || length > bytes.len() {
            return Err(EIO);
        }
        let name = &bytes[19..length];
        let end = name.iter().position(|byte| *byte == 0).ok_or(EIO)?;
        visit(&name[..end])?;
        bytes = &bytes[length..];
    }
    Ok(())
}

pub(crate) fn parse_pid(bytes: &[u8]) -> Option<i32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0i32;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(i32::from(byte - b'0'))?;
    }
    Some(value)
}

pub(crate) fn close_unrelated(retained: &[i32]) -> Result<(), i32> {
    let directory = open(paths::PROC_SELF_FD, true)?;
    let mut bytes = [0; 4096];
    loop {
        let length = read_directory(&directory, &mut bytes)?;
        if length == 0 {
            return Ok(());
        }
        for_directory_entries(&bytes[..length], |name| {
            if let Some(fd) = parse_pid(name) {
                if fd >= 3 && fd != directory.raw() && !retained.contains(&fd) {
                    let _ = close(fd);
                }
            }
            Ok(())
        })?;
    }
}

pub(crate) unsafe fn execve(program: &CStr, argv: &[*const u8], env: &[*const u8]) -> i32 {
    // SAFETY: The caller owns each NUL-terminated string and both pointer arrays
    // have a final null slot. All remain live until exec replaces this process.
    let result = unsafe {
        syscall3(
            nr::EXECVE,
            program.as_ptr() as usize,
            argv.as_ptr() as usize,
            env.as_ptr() as usize,
        )
    };
    -result as i32
}

pub(crate) fn exit(code: i32) -> ! {
    unsafe {
        syscall1(nr::EXIT_GROUP, code as usize);
    }
    // exit_group does not return, including when seccomp terminates the process.
    loop {
        core::hint::spin_loop();
    }
}

pub(crate) fn result_or_errno(result: isize) -> Result<usize, i32> {
    if result < 0 {
        Err(-result as i32)
    } else {
        Ok(result as usize)
    }
}

#[cfg(test)]
#[path = "../../tests/linux/filesystem.rs"]
mod tests;
