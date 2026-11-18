use anyhow::{Context, Result};
use std::{future::Future, io};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::time::{timeout, Duration};

// A held external writer must not keep this diagnostic client alive forever
// after control observation has ended. This is an output drain budget only.
const DRAIN_BUDGET: Duration = Duration::from_secs(1);

pub struct StopSignals {
    terminate: Signal,
    interrupt: Option<Signal>,
}

impl StopSignals {
    pub fn new(tty: bool) -> io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            // In terminal mode Ctrl-C travels to the guest over the PTY.
            interrupt: if tty {
                None
            } else {
                Some(signal(SignalKind::interrupt())?)
            },
        })
    }

    pub async fn recv(&mut self) {
        match &mut self.interrupt {
            Some(interrupt) => tokio::select! {
                _ = self.terminate.recv() => {},
                _ = interrupt.recv() => {},
            },
            None => {
                self.terminate.recv().await;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAction {
    WaitForExit,
    RequestCleanup,
}

pub async fn observe<T>(
    mut action: SessionAction,
    wait: impl Future<Output = T>,
    close: impl Future<Output = T>,
    stop: impl Future<Output = ()>,
    drain: impl Future<Output = Result<()>>,
) -> Result<T> {
    tokio::pin!(wait, close, stop, drain);
    let mut drained = false;
    let mut output_error = None;
    let completion = loop {
        tokio::select! {
            result = &mut drain, if !drained => {
                drained = true;
                if let Err(error) = result {
                    output_error = Some(error);
                    action = SessionAction::RequestCleanup;
                }
            }
            completion = &mut wait, if action == SessionAction::WaitForExit => break completion,
            completion = &mut close, if action == SessionAction::RequestCleanup => break completion,
            _ = &mut stop, if action == SessionAction::WaitForExit => action = SessionAction::RequestCleanup,
        }
    };
    if let Some(error) = output_error {
        return Err(error);
    }
    if !drained {
        timeout(DRAIN_BUDGET, &mut drain)
            .await
            .context("data streams did not reach EOF within the post-completion drain budget")??;
    }
    Ok(completion)
}

#[cfg(test)]
#[path = "../tests/session.rs"]
mod tests;
