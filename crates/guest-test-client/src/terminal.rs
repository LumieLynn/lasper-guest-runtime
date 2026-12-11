use anyhow::{Context, Result};
use lasper_guest_host_transport::{LoginLauncherExit, LoginWaitError, PtyMaster, TerminalSize};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    future::Future,
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
use tokio::{
    io::{unix::AsyncFd, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    signal::unix::{signal, SignalKind},
    sync::Notify,
    time::{sleep, sleep_until, timeout, Duration, Instant},
};

const REOPEN_RETRY: Duration = Duration::from_millis(50);
const LOGOUT_DRAIN: Duration = Duration::from_millis(250);
const DETACH_INTERVAL: Duration = Duration::from_secs(1);
const DETACH_BYTE: u8 = 0x1d;
const LOGIN_INPUT_CAPACITY: usize = 16 * 1024;

pub struct Terminal {
    file: File,
    original: libc::termios,
}

impl Terminal {
    pub fn open() -> Result<Self> {
        // A separate open file description keeps O_NONBLOCK changes off stdin.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(crate::paths::CONTROLLING_TERMINAL)
            .context("interactive mode requires a controlling host terminal")?;
        let original = read_attributes(file.as_raw_fd())?;
        Ok(Self { file, original })
    }
    pub fn size(&self) -> Result<TerminalSize> {
        size(self.file.as_raw_fd())
    }
    pub async fn relay(&self, master: PtyMaster) -> Result<()> {
        let _restore = self.raw_mode()?;
        let host = Fd::new(self.file.try_clone()?.into())?;
        let mut resize = signal(SignalKind::window_change())?;
        master.resize(self.size()?)?;
        let (mut host_read, mut host_write) = tokio::io::split(host);
        let (mut guest_read, mut guest_write) = master.split();
        // Retain the copy futures through resize so their buffers stay live.
        let input = tokio::io::copy(&mut host_read, &mut guest_write);
        let output = tokio::io::copy(&mut guest_read, &mut host_write);
        tokio::pin!(input, output);
        let mut input_done = false;
        loop {
            tokio::select! {
                result = &mut output => { result?; return Ok(()); }
                result = &mut input, if !input_done => {
                    input_done = true;
                    match result {
                        Err(error) if matches!(error.raw_os_error(), Some(libc::EIO | libc::EPIPE)) => {},
                        Err(error) => return Err(error.into()),
                        Ok(_) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "host terminal closed").into()),
                    }
                }
                _ = resize.recv() => master.resize(self.size()?)?,
            }
        }
    }

    /// Returns the launcher observation, or None after a local detach.
    pub async fn relay_login(
        &self,
        master: PtyMaster,
        interactive: bool,
        launcher: impl Future<Output = Result<LoginLauncherExit, LoginWaitError>>,
    ) -> Result<Option<LoginLauncherExit>> {
        let _restore = self.raw_mode()?;
        let host = Fd::new(self.file.try_clone()?.into())?;
        let mut resize = signal(SignalKind::window_change())?;
        if interactive {
            master.resize(self.size()?)?;
        }
        let (mut host_read, mut host_write) = tokio::io::split(host);
        let (mut guest_read, mut guest_write) = master.split();
        let launcher_done = Notify::new();
        let input = login_input(&mut host_read, &mut guest_write);
        let output = login_output(&mut guest_read, &mut host_write, &launcher_done);
        tokio::pin!(input, output, launcher);
        loop {
            tokio::select! {
                biased;
                result = &mut launcher => {
                    launcher_done.notify_one();
                    if let Ok(drained) = timeout(LOGOUT_DRAIN, &mut output).await {
                        drained?;
                    }
                    return Ok(Some(result?));
                }
                result = &mut input, if interactive => { result?; return Ok(None); }
                result = &mut output => { result?; return Ok(Some(launcher.await?)); }
                _ = resize.recv(), if interactive => master.resize(self.size()?)?,
            }
        }
    }

    fn raw_mode(&self) -> Result<Restore> {
        let mut raw = self.original;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(self.file.as_raw_fd(), libc::TCSANOW, &raw) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // The restore guard also runs when the relay future is cancelled.
        Ok(Restore {
            fd: self.file.as_raw_fd(),
            original: self.original,
        })
    }
}

async fn login_output(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    launcher_done: &Notify,
) -> io::Result<()> {
    let mut bytes = [0; 4096];
    let mut draining = false;
    loop {
        match reader.read(&mut bytes).await {
            Ok(count) if count != 0 => {
                writer.write_all(&bytes[..count]).await?;
                tokio::task::consume_budget().await;
                continue;
            }
            Ok(_) => {}
            Err(error) if error.raw_os_error() == Some(libc::EIO) => {}
            Err(error) => return Err(error),
        }
        if draining {
            return Ok(());
        }
        // A reopen may have queued output since the last EOF or EIO. Read again
        // when the launcher observation ends, even if the retry timer is pending.
        tokio::select! {
            _ = launcher_done.notified() => draining = true,
            _ = sleep(REOPEN_RETRY) => {},
        }
    }
}

async fn login_input(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    let mut bytes = [0; 4096];
    let mut filtered = [0; 4098];
    let mut output = VecDeque::with_capacity(LOGIN_INPUT_CAPACITY);
    let mut pending = 0;
    let mut detach_deadline = Instant::now();
    let mut retry_write_at = detach_deadline;
    let tail_length = 'input: loop {
        let queued = output.as_slices().0;
        // A blocked guest write leaves the local detach escape available.
        // Prefer writing ready data to keep the queue short during a paste.
        tokio::select! {
            biased;
            _ = sleep_until(detach_deadline), if pending != 0 => {
                queue_login_input(&mut output, &[DETACH_BYTE; 2][..pending])?;
                pending = 0;
            }
            written = async {
                if retry_write_at > Instant::now() {
                    sleep_until(retry_write_at).await;
                }
                writer.write(queued).await
            }, if !queued.is_empty() => {
                match written {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(count) => { output.drain(..count); }
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                        retry_write_at = Instant::now() + REOPEN_RETRY;
                    }
                    Err(error) => return Err(error),
                }
            }
            read = reader.read(&mut bytes) => {
                let count = read?;
                if count == 0 {
                    filtered[..pending].fill(DETACH_BYTE);
                    break pending;
                }
                let mut length = 0;
                for &byte in &bytes[..count] {
                    if byte == DETACH_BYTE {
                        pending += 1;
                        if pending == 3 {
                            break 'input length;
                        }
                        if pending == 1 {
                            detach_deadline = Instant::now() + DETACH_INTERVAL;
                        }
                    } else {
                        filtered[length..length + pending].fill(DETACH_BYTE);
                        length += pending;
                        pending = 0;
                        filtered[length] = byte;
                        length += 1;
                    }
                }
                queue_login_input(&mut output, &filtered[..length])?;
            }
        }
        tokio::task::consume_budget().await;
    };

    // Forward queued bytes only while the guest can accept them immediately.
    let (first, second) = output.as_slices();
    let flush = async {
        writer.write_all(first).await?;
        writer.write_all(second).await?;
        writer.write_all(&filtered[..tail_length]).await
    };
    tokio::pin!(flush);
    tokio::select! {
        biased;
        result = &mut flush => match result {
            Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(()),
            result => result,
        },
        _ = std::future::ready(()) => Ok(()),
    }
}

fn queue_login_input(output: &mut VecDeque<u8>, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > LOGIN_INPUT_CAPACITY - output.len() {
        return Err(io::Error::other(
            "login input buffer filled while the guest terminal was not accepting input",
        ));
    }
    output.extend(bytes);
    Ok(())
}

struct Restore {
    fd: i32,
    original: libc::termios,
}
impl Drop for Restore {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) };
    }
}

fn read_attributes(fd: i32) -> io::Result<libc::termios> {
    // musl's tcgetattr leaves the libc-only entries in c_cc untouched.
    let mut attributes = MaybeUninit::<libc::termios>::zeroed();
    if unsafe { libc::tcgetattr(fd, attributes.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { attributes.assume_init() })
}

fn size(fd: i32) -> Result<TerminalSize> {
    let mut window = MaybeUninit::<libc::winsize>::uninit();
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, window.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let window = unsafe { window.assume_init() };
    TerminalSize::new(window.ws_col.max(1), window.ws_row.max(1))
        .map_err(|e| anyhow::anyhow!("invalid terminal size: {e:?}"))
}

struct Fd {
    io: AsyncFd<OwnedFd>,
}
impl Fd {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: AsyncFd owns the descriptor until it is dropped. No code
        // replaces or closes the descriptor through a borrowed raw fd.
        Ok(Self {
            io: unsafe { AsyncFd::register(fd) }.map_err(io::Error::from)?,
        })
    }
}
impl AsyncRead for Fd {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            let mut ready = std::task::ready!(self.io.poll_read_ready(cx))?;
            let result = ready.try_io(|fd| {
                let bytes = buffer.initialize_unfilled();
                let count = unsafe {
                    libc::read(
                        fd.get_ref().as_raw_fd(),
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                    )
                };
                if count >= 0 {
                    return Ok(count as usize);
                }
                Err(io::Error::last_os_error())
            });
            match result {
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(result) => {
                    buffer.advance(result?);
                    return Poll::Ready(Ok(()));
                }
                Err(_) => continue,
            }
        }
    }
}
impl AsyncWrite for Fd {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            let mut ready = std::task::ready!(self.io.poll_write_ready(cx))?;
            match ready.try_io(|fd| {
                let count = unsafe {
                    libc::write(fd.get_ref().as_raw_fd(), bytes.as_ptr().cast(), bytes.len())
                };
                if count >= 0 {
                    Ok(count as usize)
                } else {
                    Err(io::Error::last_os_error())
                }
            }) {
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(result) => return Poll::Ready(result),
                Err(_) => continue,
            }
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
#[path = "../tests/terminal.rs"]
mod tests;
