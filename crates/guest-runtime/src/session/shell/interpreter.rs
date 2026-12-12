use core::ffi::CStr;

use super::memfd;
use crate::linux::{
    self, filesystem,
    uapi::{
        errno::{ENOENT, ENOEXEC},
        file::{S_IFMT, S_IFREG},
    },
    Descriptor,
};

#[cfg(target_arch = "x86_64")]
const GLIBC: &CStr = c"/lib64/ld-linux-x86-64.so.2";
#[cfg(target_arch = "x86_64")]
const MUSL: &CStr = c"/lib/ld-musl-x86_64.so.1";
#[cfg(target_arch = "aarch64")]
const GLIBC: &CStr = c"/lib/ld-linux-aarch64.so.1";
#[cfg(target_arch = "aarch64")]
const MUSL: &CStr = c"/lib/ld-musl-aarch64.so.1";

pub(super) enum Interpreter {
    Glibc,
    Musl,
}

impl Interpreter {
    pub(super) fn discover() -> Result<Self, i32> {
        match (installed(GLIBC), installed(MUSL)) {
            (true, false) => Ok(Self::Glibc),
            (false, true) => Ok(Self::Musl),
            (false, false) => Err(ENOENT),
            // Compatibility loaders can coexist with the native one. Inspect
            // the ELF interpreter, not the process name or distribution.
            (true, true) => [c"/bin/sh", c"/usr/bin/env", c"/proc/1/exe"]
                .into_iter()
                .find_map(|path| from_program(path).ok())
                .ok_or(ENOEXEC),
        }
    }

    pub(super) const fn executor(&self) -> &'static [u8] {
        match self {
            Self::Glibc => include_bytes!(concat!(env!("OUT_DIR"), "/shell-glibc")),
            Self::Musl => include_bytes!(concat!(env!("OUT_DIR"), "/shell-musl")),
        }
    }
}

fn installed(path: &CStr) -> bool {
    filesystem::stat_path(path).is_ok_and(|stat| stat.mode & S_IFMT == S_IFREG)
}

fn from_program(path: &CStr) -> Result<Interpreter, i32> {
    if !installed(path) {
        return Err(ENOEXEC);
    }
    let file = linux::open(path, false)?;
    let mut elf = [0; 64];
    read_exact(&file, &mut elf)?;
    const ELF64_LE: &[u8] = b"\x7fELF\x02\x01\x01";
    if !elf.starts_with(ELF64_LE) || u16::from_le_bytes([elf[54], elf[55]]) != 56 {
        return Err(ENOEXEC);
    }
    let phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes([elf[56], elf[57]]);
    if phnum > 128 {
        return Err(ENOEXEC);
    }
    memfd::seek(&file, phoff)?;
    const PT_INTERP: u32 = 3;
    for _ in 0..phnum {
        let mut header = [0; 56];
        read_exact(&file, &mut header)?;
        if u32::from_le_bytes(header[..4].try_into().unwrap()) != PT_INTERP {
            continue;
        }
        let offset = u64::from_le_bytes(header[8..16].try_into().unwrap()) as usize;
        let len = u64::from_le_bytes(header[32..40].try_into().unwrap()) as usize;
        let mut name = [0; 64];
        let name = name.get_mut(..len).ok_or(ENOEXEC)?;
        memfd::seek(&file, offset)?;
        read_exact(&file, name)?;
        return if name == GLIBC.to_bytes_with_nul() {
            Ok(Interpreter::Glibc)
        } else if name == MUSL.to_bytes_with_nul() {
            Ok(Interpreter::Musl)
        } else {
            Err(ENOEXEC)
        };
    }
    Err(ENOEXEC)
}

fn read_exact(file: &Descriptor, mut bytes: &mut [u8]) -> Result<(), i32> {
    while !bytes.is_empty() {
        let count = file.read(bytes)?;
        if count == 0 {
            return Err(ENOEXEC);
        }
        bytes = &mut bytes[count..];
    }
    Ok(())
}
