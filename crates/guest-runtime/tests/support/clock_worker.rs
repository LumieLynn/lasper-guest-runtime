use super::*;

// These control-loop tests isolate report delivery from account loading. The
// child still has a real session, status pipe, output pipes and pidfd.
pub(in crate::session) fn prepared(worker: WorkerBootstrap<'_>) -> ! {
    if StatusMessage::Prepared.send(&worker.status).is_err() {
        linux::exit(126);
    }
    hold()
}

pub(in crate::session) fn idle_terminal(worker: WorkerBootstrap<'_>) -> ! {
    let mut packet = [0; lasper_guest_protocol::MAX_IDENTITY_MESSAGE_BYTES];
    // Simulate the status pipe closing on exec, with the PTY slave still open.
    drop(worker.await_start(None, &mut packet));
    hold()
}

fn hold() -> ! {
    loop {
        let _ = linux::poll(&mut [], Some(10));
    }
}
