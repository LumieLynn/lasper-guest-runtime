//! File operations relative to an already-open directory.

use core::ffi::CStr;

use crate::linux::uapi::{
    errno::ENOENT,
    file::{O_CLOEXEC, O_CREAT, O_EXCL, O_NOFOLLOW},
    nr,
};
use crate::linux::{self, Descriptor};
use crate::syscall::{syscall2, syscall3, syscall4};

pub(super) fn open(directory: &Descriptor, path: &CStr, flags: usize) -> Result<Descriptor, i32> {
    // SAFETY: openat borrows the live directory and NUL-terminated name.
    Descriptor::adopt(unsafe {
        syscall4(
            nr::OPENAT,
            directory.raw() as usize,
            path.as_ptr() as usize,
            flags | O_NOFOLLOW | O_CLOEXEC,
            0o600,
        )
    })
}

pub(super) fn create(directory: &Descriptor, path: &CStr, flags: usize) -> Result<Descriptor, i32> {
    let file = open(directory, path, flags | O_CREAT | O_EXCL)?;
    // Apply the required mode explicitly because umask can clear its permission bits.
    if let Err(errno) =
        linux::result_or_errno(unsafe { syscall2(nr::FCHMOD, file.raw() as usize, 0o600) })
    {
        let _ = remove(directory, path);
        return Err(errno);
    }
    Ok(file)
}

pub(super) fn replace(
    directory: &Descriptor,
    path: &CStr,
    temp: &CStr,
    write: impl FnOnce(&Descriptor) -> Result<(), i32>,
) -> Result<(), i32> {
    remove(directory, temp)?;
    let file = create(directory, temp, crate::linux::uapi::file::O_WRONLY)?;
    let result = write(&file).and_then(|()| rename(directory, temp, path));
    if result.is_err() {
        let _ = remove(directory, temp);
    }
    result
}

pub(super) fn rename(directory: &Descriptor, from: &CStr, to: &CStr) -> Result<(), i32> {
    let fd = directory.raw() as usize;
    // SAFETY: renameat borrows the live directory and both NUL-terminated names.
    linux::result_or_errno(unsafe {
        syscall4(
            nr::RENAMEAT,
            fd,
            from.as_ptr() as usize,
            fd,
            to.as_ptr() as usize,
        )
    })
    .map(|_| ())
}

pub(super) fn remove(directory: &Descriptor, path: &CStr) -> Result<(), i32> {
    // SAFETY: unlinkat borrows the live directory and NUL-terminated name.
    match linux::result_or_errno(unsafe {
        syscall3(
            nr::UNLINKAT,
            directory.raw() as usize,
            path.as_ptr() as usize,
            0,
        )
    }) {
        Ok(_) | Err(ENOENT) => Ok(()),
        Err(errno) => Err(errno),
    }
}
