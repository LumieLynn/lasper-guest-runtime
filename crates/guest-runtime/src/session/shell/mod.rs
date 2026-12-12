//! Stages the embedded executor and its input without running guest PAM before Start.

mod interpreter;
mod memfd;

use core::ptr;
use lasper_guest_protocol::{GuestProcess, PrepareRequest};

use self::interpreter::Interpreter;
use self::memfd::File;
use super::{WorkerFailure, WorkerStage};
use crate::linux::{
    uapi::errno::{E2BIG, EINVAL},
    Descriptor,
};

pub(super) fn available() -> bool {
    Interpreter::discover().is_ok()
}

pub(super) struct PreparedShell {
    executor: File,
    input: File,
}

impl PreparedShell {
    pub(super) fn new(
        request: &PrepareRequest<'_>,
        scratch: &mut [u8],
    ) -> Result<Self, WorkerFailure> {
        let fail = |errno| WorkerFailure::new(WorkerStage::ShellExecutor, errno);
        let interpreter = Interpreter::discover().map_err(fail)?;
        let executor = File::new(c"lasper-pam-shell", true).map_err(fail)?;
        executor
            .write(interpreter.executor())
            .and_then(|()| executor.seal())
            .map_err(fail)?;
        let input = File::new(c"lasper-pam-request", false).map_err(fail)?;
        write_request(&input, request, scratch)
            .and_then(|()| input.seal())
            .map_err(fail)?;
        Ok(Self { executor, input })
    }

    pub(super) fn execute(self, status: &Descriptor) -> WorkerFailure {
        let launch = || {
            self.input.inherit()?;
            memfd::inherit(status)?;
            let mut input_arg = [0; 11];
            let mut status_arg = [0; 11];
            let argv = [
                c"lasper-pam-shell".as_ptr().cast(),
                decimal(status.raw(), &mut status_arg),
                decimal(self.input.raw(), &mut input_arg),
                ptr::null(),
            ];
            // Only descriptor numbers cross argv. In particular, the dynamic
            // loader and root PAM process never receive the request as envp.
            Err(self.executor.exec(&argv))
        };
        let result: Result<(), i32> = launch();
        WorkerFailure::new(WorkerStage::ShellExecutor, result.unwrap_err())
    }
}

fn write_request(
    input: &File,
    request: &PrepareRequest<'_>,
    scratch: &mut [u8],
) -> Result<(), i32> {
    let user = request.user().ok_or(EINVAL)?;
    input.write(user.as_bytes())?;
    input.write(b"\0")?;
    for entry in request.environment().entries() {
        let (name, value) = entry.decode_into(scratch).map_err(|_| EINVAL)?;
        input.write(name.as_bytes())?;
        input.write(b"=")?;
        input.write(value.as_bytes())?;
        input.write(b"\0")?;
    }
    input.write(b"\0")?;
    match request.process() {
        GuestProcess::ManagedShell => Ok(()),
        GuestProcess::ManagedShellCommand(command) => {
            let len = command
                .write_nul_terminated_into(scratch)
                .map_err(|_| E2BIG)?;
            input.write(&scratch[..len])
        }
        _ => Err(EINVAL),
    }
}

fn decimal(fd: i32, buffer: &mut [u8; 11]) -> *const u8 {
    let mut value = fd as u32;
    let mut index = buffer.len() - 1;
    loop {
        index -= 1;
        buffer[index] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            return buffer[index..].as_ptr();
        }
    }
}
