use super::*;
use std::{os::fd::FromRawFd, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{timeout, Duration},
};

#[tokio::test]
async fn empty_io_does_not_wait_for_readiness() {
    use std::future::Future;
    let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut fd = Fd::new(socket.into()).unwrap();
    {
        let mut empty = [];
        let mut read = std::pin::pin!(fd.read(&mut empty));
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await,
            Poll::Ready(Ok(0))
        ));
    }
    assert_eq!(fd.write(&[]).await.unwrap(), 0);
}

// SIGWINCH is process-wide. Exercise these scenarios in one runtime, as
// the real client does, without unrelated terminal signal subscribers.
#[tokio::test]
async fn terminal_io() {
    relay_preserves_binary_data_resizes_and_restores_on_cancellation().await;
    relay_drains_final_output_and_restores_on_guest_exit().await;
    read_eio_policy_distinguishes_pty_eof_from_errors().await;
}

#[tokio::test]
async fn login_input_forwards_short_escape_sequences_and_consumes_detach() {
    let mut input = &b"first\x1d\x1dxsecond\x1d\x1d\x1dignored"[..];
    let mut output = Vec::new();
    login_input(&mut input, &mut output).await.unwrap();
    assert_eq!(output, b"first\x1d\x1dxsecond");
}

#[tokio::test]
async fn login_detach_remains_available_when_guest_write_is_blocked() {
    let (mut host, mut input) = tokio::io::duplex(16);
    let (mut output, mut guest) = tokio::io::duplex(1);
    let mut relay = std::pin::pin!(login_input(&mut input, &mut output));
    host.write_all(b"blocked").await.unwrap();
    assert!(matches!(
        std::future::poll_fn(|cx| Poll::Ready(relay.as_mut().poll(cx))).await,
        Poll::Pending
    ));

    host.write_all(&[DETACH_BYTE; 3]).await.unwrap();
    timeout(Duration::from_secs(1), relay.as_mut())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(guest.read_u8().await.unwrap(), b'b');
}

#[tokio::test]
async fn login_input_reports_when_pending_guest_input_exceeds_the_buffer() {
    let payload = vec![b'x'; LOGIN_INPUT_CAPACITY + 2];
    let (mut output, _guest) = tokio::io::duplex(1);
    let mut input = payload.as_slice();
    let error = timeout(Duration::from_secs(1), login_input(&mut input, &mut output))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("login input buffer filled"));

    login_input(&mut payload.as_slice(), &mut tokio::io::sink())
        .await
        .unwrap();
}

#[tokio::test]
async fn login_detach_does_not_require_room_for_pending_input() {
    // The first byte fills the guest sink, and the rest fill the relay queue.
    let payload = vec![b'x'; LOGIN_INPUT_CAPACITY + 1];
    let (mut host, mut input) = tokio::io::duplex(payload.len());
    let (mut output, _guest) = tokio::io::duplex(1);
    let mut relay = std::pin::pin!(login_input(&mut input, &mut output));
    host.write_all(&payload).await.unwrap();
    assert!(matches!(
        std::future::poll_fn(|cx| Poll::Ready(relay.as_mut().poll(cx))).await,
        Poll::Pending
    ));

    host.write_all(b"x\x1d\x1d\x1d").await.unwrap();
    timeout(Duration::from_secs(1), relay.as_mut())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn login_output_survives_a_closed_and_reopened_slave() {
    let (master, slave) = pty();
    let slave_path = std::fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd())).unwrap();
    drop(slave);
    let mut master = Fd::new(master).unwrap();
    let (mut writer, mut reader) = tokio::io::duplex(64);
    let launcher_exited = Arc::new(Notify::new());
    let signal = Arc::clone(&launcher_exited);
    let relay = tokio::spawn(async move { login_output(&mut master, &mut writer, &signal).await });
    let mut bytes = [0; 5];
    assert!(
        timeout(Duration::from_millis(80), reader.read_exact(&mut bytes))
            .await
            .is_err()
    );
    let mut slave = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(slave_path)
        .unwrap();
    std::io::Write::write_all(&mut slave, b"ready").unwrap();
    timeout(Duration::from_secs(2), reader.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&bytes, b"ready");
    drop(slave);
    launcher_exited.notify_one();
    timeout(Duration::from_secs(2), relay)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn login_exit_notification_retries_the_read_after_eio() {
    let (master, slave) = pty();
    let slave_path = std::fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd())).unwrap();
    drop(slave);
    let mut master = Fd::new(master).unwrap();
    let mut probe = [0];
    let error = timeout(Duration::from_secs(1), master.read(&mut probe))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));

    let launcher_done = Notify::new();
    let mut output = Vec::new();
    {
        let mut relay = std::pin::pin!(login_output(&mut master, &mut output, &launcher_done));
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(relay.as_mut().poll(cx))).await,
            Poll::Pending
        ));

        let mut slave = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(slave_path)
            .unwrap();
        std::io::Write::write_all(&mut slave, b"logout").unwrap();
        drop(slave);
        launcher_done.notify_one();
        timeout(Duration::from_secs(1), relay.as_mut())
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(output, b"logout");
}

fn pty() -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0
    );
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

async fn relay_preserves_binary_data_resizes_and_restores_on_cancellation() {
    let mut phase = "setup";
    let result = timeout(Duration::from_secs(5), async {
        let (host_master, host_slave) = pty();
        let original = read_attributes(host_slave.as_raw_fd()).unwrap();
        let check = host_slave.try_clone().unwrap();
        let terminal = Terminal {
            file: File::from(host_slave),
            original,
        };
        let (guest_master, guest_slave) = pty();
        let mut raw = read_attributes(guest_slave.as_raw_fd()).unwrap();
        unsafe { libc::cfmakeraw(&mut raw) };
        assert_eq!(
            unsafe { libc::tcsetattr(guest_slave.as_raw_fd(), libc::TCSANOW, &raw) },
            0
        );
        let master = PtyMaster::from_owned_fd(guest_master).unwrap();
        let task = tokio::spawn(async move { terminal.relay(master).await });
        let mut host = PtyMaster::from_owned_fd(host_master).unwrap();
        let mut guest = Fd::new(guest_slave).unwrap();
        phase = "enter raw mode";
        // Wait for raw mode before sending bytes which canonical mode
        // would interpret (including Ctrl-C and Ctrl-D).
        while read_attributes(check.as_raw_fd()).unwrap().c_lflag & libc::ICANON != 0 {
            tokio::task::yield_now().await;
        }
        phase = "forward Ctrl+] through the attached relay";
        let mut received = [0; 3];
        host.write_all(&[DETACH_BYTE; 3]).await.unwrap();
        guest.read_exact(&mut received).await.unwrap();
        assert_eq!(received, [DETACH_BYTE; 3]);

        let payload: Vec<u8> = (0..65_536).map(|n| (n % 256) as u8).collect();
        let mut received = vec![0; payload.len()];
        phase = "forward host input";
        let (write, read) = tokio::join!(host.write_all(&payload), guest.read_exact(&mut received));
        write.unwrap();
        read.unwrap();
        assert_eq!(received, payload);

        phase = "propagate resize";
        host.resize(TerminalSize::new(113, 41).unwrap()).unwrap();
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGWINCH) }, 0);
        while size(guest.io.get_ref().as_raw_fd()).unwrap() != TerminalSize::new(113, 41).unwrap() {
            tokio::task::yield_now().await;
        }
        // Exercise the opposite direction after a resize; the persistent
        // relay future must retain its original buffered-copy state.
        phase = "forward guest output";
        let (write, read) = tokio::join!(guest.write_all(&payload), host.read_exact(&mut received));
        write.unwrap();
        read.unwrap();
        assert_eq!(received, payload);
        phase = "restore terminal";
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let restored = read_attributes(check.as_raw_fd()).unwrap();
        assert_eq!(restored.c_lflag, original.c_lflag);
        assert_eq!(restored.c_iflag, original.c_iflag);
        assert_eq!(restored.c_oflag, original.c_oflag);
        assert_eq!(restored.c_cc, original.c_cc);
    })
    .await;
    assert!(result.is_ok(), "terminal test timed out: {phase}");
}

async fn relay_drains_final_output_and_restores_on_guest_exit() {
    timeout(Duration::from_secs(3), async {
        use std::io::Write;
        let (host_master, host_slave) = pty();
        let original = read_attributes(host_slave.as_raw_fd()).unwrap();
        let check = host_slave.try_clone().unwrap();
        let terminal = Terminal {
            file: File::from(host_slave),
            original,
        };
        let (guest_master, guest_slave) = pty();
        let mut guest = File::from(guest_slave);
        let master = PtyMaster::from_owned_fd(guest_master).unwrap();
        let task = tokio::spawn(async move { terminal.relay(master).await });
        let mut host = PtyMaster::from_owned_fd(host_master).unwrap();
        while read_attributes(check.as_raw_fd()).unwrap().c_lflag & libc::ICANON != 0 {
            tokio::task::yield_now().await;
        }
        guest.write_all(b"final guest output").unwrap();
        drop(guest);
        let mut output = [0; 18];
        host.read_exact(&mut output).await.unwrap();
        assert_eq!(&output, b"final guest output");
        task.await.unwrap().unwrap();
        assert_eq!(
            read_attributes(check.as_raw_fd()).unwrap().c_lflag,
            original.c_lflag
        );
    })
    .await
    .unwrap();
}

async fn read_eio_policy_distinguishes_pty_eof_from_errors() {
    let (master, slave) = pty();
    drop(slave);
    let mut master = PtyMaster::from_owned_fd(master).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), master.read(&mut [0; 16]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    let (master, slave) = pty();
    drop(slave);
    let mut terminal = Fd::new(master).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), terminal.read(&mut [0; 16]))
            .await
            .unwrap()
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EIO)
    );
}
