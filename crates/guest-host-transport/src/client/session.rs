//! Public control handle backed by the session driver's single command sender.

use super::{RuntimeInfo, StartOptions};
use crate::{
    BrokerSession, BrokerSessionError, Completion, SessionSnapshot, StartError, StartOutcome,
    WorkerIdentityObservation,
};
use std::fmt;
use tokio::{
    sync::{watch, Mutex},
    time::Instant,
};

/// Owns an attached execution. Dropping this handle triggers a cleanup request.
/// [`Self::close`] also waits for the cleanup report. Data descriptors and
/// snapshot receivers do not keep the session alive.
pub struct Session {
    pub(super) inner: BrokerSession,
    pub(super) info: RuntimeInfo,
    pub(super) close_once: Mutex<bool>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}

impl Session {
    pub fn runtime_info(&self) -> &RuntimeInfo {
        &self.info
    }

    pub fn observation(&self) -> &WorkerIdentityObservation {
        self.inner.observation()
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.inner.snapshot()
    }

    pub fn subscribe(&self) -> watch::Receiver<SessionSnapshot> {
        self.inner.subscribe()
    }

    pub async fn recheck(
        &mut self,
        deadline: Instant,
    ) -> Result<&WorkerIdentityObservation, BrokerSessionError> {
        self.inner.recheck_until(deadline).await
    }

    /// Rechecks identity before submitting Start. The reply confirms acceptance,
    /// while a later observation reports the exec result.
    ///
    /// Cancelling this future after submission requests cleanup.
    pub async fn start(
        &mut self,
        options: StartOptions,
        deadline: Instant,
    ) -> Result<StartOutcome, StartError> {
        self.inner.start_until(options, deadline).await
    }

    /// Cancels a preparation or requests cleanup of a submitted execution, then
    /// waits for its report. Drain the command's output endpoints concurrently.
    pub async fn close(&self) -> Completion {
        {
            let mut closed = self.close_once.lock().await;
            if !*closed {
                let snapshot = self.snapshot();
                if !matches!(
                    snapshot.phase,
                    crate::SessionPhase::Closing | crate::SessionPhase::Finished
                ) {
                    let _ = if snapshot.submission == crate::StartSubmission::NotSubmitted {
                        self.inner.cancel().await
                    } else {
                        self.inner.close().await
                    };
                }
                *closed = true;
            }
        }
        self.wait().await
    }

    /// Waits for the final report or the end of host observation. An error
    /// means the host could not confirm cleanup, not that guest cleanup failed.
    pub async fn wait(&self) -> Completion {
        self.inner.wait().await
    }
}
