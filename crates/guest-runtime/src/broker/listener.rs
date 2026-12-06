use core::ffi::CStr;
use core::fmt::Write;
use core::mem::{align_of, offset_of, size_of};
use lasper_guest_protocol::endpoint::MANAGEMENT_SOCKET_NAME;

use crate::linux::uapi::{
    errno::{EACCES, EAGAIN, EINTR, EINVAL, EMFILE, ENFILE, ENOENT},
    file::{
        AT_FDCWD, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK, O_RDWR, S_IFDIR, S_IFMT,
        S_IFREG, S_IFSOCK,
    },
    nr,
    socket::{AF_UNIX, SOCK_STREAM},
};
use crate::linux::{self, filesystem, result_or_errno, Descriptor, PollFd};
use crate::paths::{BROKER_LOCK_NAME, BROKER_SOCKET_NAME, PROC_SELF_FD};
use crate::syscall::{syscall1, syscall2, syscall3, syscall4};

const LOCK_EXCLUSIVE_NONBLOCKING: usize = 2 | 4;
const LISTEN_BACKLOG: usize = 32;

pub(super) struct Listener {
    pub(super) execution: Socket,
    pub(super) management: Socket,
    lock: Descriptor,
}

pub(super) struct Socket {
    socket: Descriptor,
    directory: Descriptor,
    name: &'static CStr,
    inode: u64,
}

pub(super) enum Accepted {
    Socket(Descriptor),
    WithReserve { socket: Descriptor, errno: i32 },
}

impl Listener {
    pub(super) fn bind(path: &CStr) -> Result<Self, i32> {
        // The lock and socket need owner access regardless of the caller's umask.
        // The original mask is restored before any guardian is forked.
        let old_mask = result_or_errno(unsafe { syscall1(nr::UMASK, 0o077) })?;
        let listener = Self::bind_private(path);
        result_or_errno(unsafe { syscall1(nr::UMASK, old_mask) })?;
        listener
    }

    fn bind_private(path: &CStr) -> Result<Self, i32> {
        // The open fd keeps later socket operations tied to this directory if
        // its pathname changes.
        let directory = Descriptor::adopt(unsafe {
            syscall4(
                nr::OPENAT,
                AT_FDCWD,
                path.as_ptr() as usize,
                O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
                0,
            )
        })?;
        let stat = filesystem::ownership(&directory)?;
        if stat.mode & S_IFMT != S_IFDIR || stat.mode & 0o7777 != 0o700 || stat.uid != 0 {
            return Err(EACCES);
        }
        // SAFETY: directory remains open; BROKER_LOCK_NAME is NUL-terminated.
        let lock = Descriptor::adopt(unsafe {
            syscall4(
                nr::OPENAT,
                directory.raw() as usize,
                BROKER_LOCK_NAME.as_ptr() as usize,
                O_CREAT | O_RDWR | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK,
                0o600,
            )
        })?;
        let stat = filesystem::ownership(&lock)?;
        if stat.mode & S_IFMT != S_IFREG
            || stat.uid != 0
            || stat.mode & 0o7777 != 0o600
            || stat.links != 1
        {
            return Err(EACCES);
        }
        result_or_errno(unsafe {
            syscall2(nr::FLOCK, lock.raw() as usize, LOCK_EXCLUSIVE_NONBLOCKING)
        })?;
        let execution = Socket::bind(&directory, BROKER_SOCKET_NAME)?;
        let management = Socket::bind(&directory, MANAGEMENT_SOCKET_NAME)?;
        Ok(Self {
            execution,
            management,
            lock,
        })
    }

    pub(super) fn descriptors(&self) -> [i32; 5] {
        [
            self.execution.raw(),
            self.execution.directory.raw(),
            self.management.raw(),
            self.management.directory.raw(),
            self.lock.raw(),
        ]
    }

    #[cfg(feature = "network-ipv4")]
    pub(super) fn directory_and_lock(&self) -> (&Descriptor, &Descriptor) {
        (&self.execution.directory, &self.lock)
    }
}

impl Socket {
    fn bind(directory: &Descriptor, name: &'static CStr) -> Result<Self, i32> {
        let directory =
            Descriptor::adopt(crate::socket::duplicate_cloexec(directory.raw())? as isize)?;
        // The startup lock prevents unlinking a live broker's listener.
        match filesystem::stat_at(&directory, name) {
            Ok(stat) if stat.mode & S_IFMT == S_IFSOCK => unlink(&directory, name)?,
            Ok(_) => return Err(EINVAL),
            Err(ENOENT) => {}
            Err(errno) => return Err(errno),
        }
        let socket = Descriptor::adopt(unsafe {
            syscall3(nr::SOCKET, AF_UNIX, SOCK_STREAM | O_NONBLOCK | O_CLOEXEC, 0)
        })?;
        let address = Address::new(directory.raw(), name)?;
        // SAFETY: Address is the Linux sockaddr_un layout and includes its NUL.
        result_or_errno(unsafe {
            syscall3(
                nr::BIND,
                socket.raw() as usize,
                &address as *const _ as usize,
                address.length(),
            )
        })?;
        let stat = filesystem::stat_at(&directory, name)?;
        let listener = Self {
            socket,
            directory,
            name,
            inode: stat.inode,
        };
        result_or_errno(unsafe {
            syscall4(
                nr::FCHMODAT,
                listener.directory.raw() as usize,
                listener.name.as_ptr() as usize,
                0o600,
                0,
            )
        })?;
        result_or_errno(unsafe {
            syscall2(nr::LISTEN, listener.socket.raw() as usize, LISTEN_BACKLOG)
        })?;
        Ok(listener)
    }

    pub(super) fn raw(&self) -> i32 {
        self.socket.raw()
    }

    fn accept(&self) -> Result<Descriptor, i32> {
        loop {
            // Host authorization is enforced by the elevated client. This
            // listener relies on the socket's guest-root-only permissions.
            let result = unsafe {
                syscall4(
                    nr::ACCEPT4,
                    self.raw() as usize,
                    0,
                    0,
                    O_CLOEXEC | O_NONBLOCK,
                )
            };
            if result != -(EINTR as isize) {
                return Descriptor::adopt(result);
            }
        }
    }

    pub(super) fn accept_with_reserve(
        &self,
        reserve: &mut Option<Descriptor>,
    ) -> Result<Accepted, i32> {
        match self.accept() {
            Ok(socket) => Ok(Accepted::Socket(socket)),
            Err(errno @ (EMFILE | ENFILE)) => {
                // accept4 can fail before checking whether anyone is waiting.
                // Spend the reserve only when there is a connection to take.
                let mut events = [PollFd::new(self.raw())];
                match linux::poll(&mut events, Some(0)) {
                    Ok(()) if events[0].ready() => {}
                    Ok(()) | Err(EINTR) => return Err(EAGAIN),
                    Err(errno) => return Err(errno),
                }
                let Some(descriptor) = reserve.take() else {
                    return Err(errno);
                };
                drop(descriptor);
                self.accept()
                    .map(|socket| Accepted::WithReserve { socket, errno })
            }
            Err(errno) => Err(errno),
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // This listener only owns the socket inode it created.
        if filesystem::stat_at(&self.directory, self.name)
            .is_ok_and(|stat| stat.inode == self.inode && stat.mode & S_IFMT == S_IFSOCK)
        {
            let _ = unlink(&self.directory, self.name);
        }
    }
}

fn unlink(directory: &Descriptor, name: &CStr) -> Result<(), i32> {
    result_or_errno(unsafe {
        syscall3(
            nr::UNLINKAT,
            directory.raw() as usize,
            name.as_ptr() as usize,
            0,
        )
    })
    .map(|_| ())
}

#[repr(C)]
struct Address {
    family: u16,
    path: [u8; 108],
}
impl Address {
    fn new(directory: i32, name: &CStr) -> Result<Self, i32> {
        let mut value = Self {
            family: AF_UNIX as u16,
            path: [0; 108],
        };
        let mut path = SocketPath {
            bytes: &mut value.path,
            length: 0,
        };
        let proc_fd = PROC_SELF_FD.to_str().map_err(|_| EINVAL)?;
        let socket = name.to_str().map_err(|_| EINVAL)?;
        // bind cannot take a directory fd. The procfs path keeps socket creation
        // tied to the open directory if its pathname changes.
        write!(path, "{proc_fd}/{directory}/{socket}").map_err(|_| EINVAL)?;
        Ok(value)
    }
    fn length(&self) -> usize {
        2 + self.path.iter().position(|byte| *byte == 0).unwrap() + 1
    }
}
struct SocketPath<'a> {
    bytes: &'a mut [u8],
    length: usize,
}
impl core::fmt::Write for SocketPath<'_> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let end = self
            .length
            .checked_add(text.len())
            .ok_or(core::fmt::Error)?;
        if end >= self.bytes.len() {
            return Err(core::fmt::Error);
        }
        self.bytes[self.length..end].copy_from_slice(text.as_bytes());
        self.length = end;
        Ok(())
    }
}
const _: () = {
    assert!(size_of::<Address>() == 110);
    assert!(align_of::<Address>() == 2);
    assert!(offset_of!(Address, path) == 2);
};
