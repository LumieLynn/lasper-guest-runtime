use core::{ffi::CStr, ptr};

use crate::linux::{
    result_or_errno,
    uapi::{
        file::{AT_EMPTY_PATH, F_SETFD},
        nr,
    },
    Descriptor,
};
use crate::syscall::{syscall2, syscall3, syscall5};

const MFD_CLOEXEC: usize = 1;
const MFD_ALLOW_SEALING: usize = 2;
const MFD_NOEXEC_SEAL: usize = 8;
const MFD_EXEC: usize = 16;
const F_ADD_SEALS: usize = 1033;
const F_SEAL_SEAL: usize = 1;
const F_SEAL_SHRINK: usize = 2;
const F_SEAL_GROW: usize = 4;
const F_SEAL_WRITE: usize = 8;
const F_SEAL_EXEC: usize = 32;

pub(super) struct File(Descriptor);

impl File {
    pub(super) fn new(name: &CStr, executable: bool) -> Result<Self, i32> {
        let flags = MFD_CLOEXEC
            | MFD_ALLOW_SEALING
            | if executable {
                MFD_EXEC
            } else {
                MFD_NOEXEC_SEAL
            };
        // SAFETY: name is a live NUL-terminated C string.
        Descriptor::adopt(unsafe { syscall2(nr::MEMFD_CREATE, name.as_ptr() as usize, flags) })
            .map(Self)
    }

    pub(super) fn raw(&self) -> i32 {
        self.0.raw()
    }

    pub(super) fn write(&self, bytes: &[u8]) -> Result<(), i32> {
        self.0.write_all(bytes)
    }

    pub(super) fn seal(&self) -> Result<(), i32> {
        let seals = F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_EXEC;
        result_or_errno(unsafe { syscall3(nr::FCNTL, self.raw() as usize, F_ADD_SEALS, seals) })
            .map(|_| ())
    }

    pub(super) fn inherit(&self) -> Result<(), i32> {
        inherit(&self.0)
    }

    pub(super) fn exec(&self, argv: &[*const u8; 4]) -> i32 {
        let environment = [ptr::null::<u8>()];
        // SAFETY: PreparedShell holds the descriptors and every argv string
        // across this call. Both pointer arrays have a final null slot.
        -unsafe {
            syscall5(
                nr::EXECVEAT,
                self.raw() as usize,
                c"".as_ptr() as usize,
                argv.as_ptr() as usize,
                environment.as_ptr() as usize,
                AT_EMPTY_PATH,
            )
        } as i32
    }
}

pub(super) fn seek(file: &Descriptor, offset: usize) -> Result<(), i32> {
    const SEEK_SET: usize = 0;
    result_or_errno(unsafe { syscall3(nr::LSEEK, file.raw() as usize, offset, SEEK_SET) })
        .map(|_| ())
}

pub(super) fn inherit(file: &Descriptor) -> Result<(), i32> {
    result_or_errno(unsafe { syscall3(nr::FCNTL, file.raw() as usize, F_SETFD, 0) }).map(|_| ())
}
