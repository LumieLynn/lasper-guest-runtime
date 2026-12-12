//! Owned requests and the public entry point for guest execution.
//!
//! An attached [`Session`] owns execution control while [`SessionIo`] owns the
//! data descriptors. After Start, a detached command can outlive its connection
//! and remains manageable by [`crate::ExecutionId`].

mod detached;
mod error;
mod login;
mod managed_shell;
mod managed_terminal;
mod management;
mod options;
mod request;
mod session;
mod shell;

pub use detached::{DetachedLaunchError, DetachedPreparation, DetachedStartError};
pub use error::{PrepareCapacityError, PrepareError, RequestError};
pub use login::{LoginSpec, LoginTerminal};
pub use managed_shell::{ShellProgram, ShellSpec};
pub use managed_terminal::{
    ManagedTerminalPreparation, ManagedTerminalPrepareError, ManagedTerminalSession,
    ManagedTerminalStart, ManagedTerminalStartError, ManagedTerminalWaitError,
};
pub use management::{
    CommandPreview, ExecutionDetails, ExecutionInspection, ExecutionSummary, ExecutionTimeout,
    StopOutcome, StopResult,
};
pub use options::{ClientOptions, ClientTimeouts, StartOptions, DEFAULT_ENDPOINT};
pub use request::{DetachedProcessSpec, ProcessSpec, Program, Stdio};
pub use session::Session;
pub use shell::{open_attached_shell, AttachedShellOpenError};

use crate::{
    BrokerConnectError, BrokerConnection, BrokerSession, MachineTarget, NegotiatedHello, SessionIo,
};
use lasper_guest_protocol::{ControlLimits, FeatureSet, PrepareRequest, StartRequest};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};

#[derive(Clone)]
pub struct GuestClient {
    target: Arc<MachineTarget>,
    options: ClientOptions,
}

#[derive(Clone, Debug)]
pub struct RuntimeInfo {
    pub hello: NegotiatedHello,
}

/// Execution is prepared but not submitted. Read or drain `io` independently
/// once Start returns; terminal input must wait for Start acceptance.
pub struct Prepared {
    pub session: Session,
    pub io: SessionIo,
}

impl GuestClient {
    pub fn new(target: Arc<MachineTarget>, options: ClientOptions) -> Result<Self, RequestError> {
        if !options.endpoint.starts_with('/')
            || options.endpoint.chars().any(char::is_control)
            || options.endpoint.split('/').any(|s| matches!(s, "." | ".."))
        {
            return Err(RequestError::invalid(
                "endpoint",
                "expected an absolute path without control characters or dot components",
            ));
        }
        ControlLimits::new(
            options.control_limits.max_control_frame_bytes(),
            options.control_limits.max_descriptors(),
        )
        .map_err(|error| RequestError::invalid("control_limits", error))?;
        let supported =
            lasper_guest_protocol::HelloOffer::local(options.control_limits).supported_features;
        if !supported.contains(options.required_features) {
            return Err(RequestError::invalid(
                "required_features",
                "unsupported feature bits",
            ));
        }
        for duration in [
            options.timeouts.connect_hello,
            options.timeouts.prepare,
            options.timeouts.operation,
            options.timeouts.cleanup_observation,
        ] {
            if duration.is_zero()
                || duration.as_millis() > u128::from(u64::MAX)
                || Instant::now().checked_add(duration).is_none()
            {
                return Err(RequestError::invalid(
                    "timeouts",
                    "expected positive representable durations",
                ));
            }
        }
        Ok(Self { target, options })
    }

    pub fn target(&self) -> &Arc<MachineTarget> {
        &self.target
    }

    async fn connect(
        &self,
        deadline: Instant,
        required: FeatureSet,
    ) -> Result<BrokerConnection, BrokerConnectError> {
        BrokerConnection::connect_with_features(
            Arc::clone(&self.target),
            &self.options.endpoint,
            self.options.control_limits,
            self.options.required_features.union(required),
            deadline.min(Instant::now() + self.options.timeouts.connect_hello),
        )
        .await
    }

    /// Exchanges Hello on a fresh connection without creating a worker.
    pub async fn probe(&self, deadline: Instant) -> Result<RuntimeInfo, BrokerConnectError> {
        let connection = self.connect(deadline, FeatureSet::EMPTY).await?;
        Ok(RuntimeInfo {
            hello: connection.hello(),
        })
    }

    /// Prepares an attached execution. Validates request capacities after Hello
    /// and verifies worker identity before returning. Cancellation releases the
    /// connection or its driver handle without waiting for guest cleanup.
    pub async fn prepare(
        &self,
        spec: ProcessSpec,
        deadline: Instant,
    ) -> Result<Prepared, PrepareError> {
        self.prepare_with_start_options(spec, &StartOptions::default(), deadline)
            .await
    }

    /// Uses the planned Start options to check validity and negotiate features
    /// before creating a worker. Pass the options to [`Session::start`] to apply
    /// them. The final values may change within the negotiated limits.
    pub async fn prepare_with_start_options(
        &self,
        spec: ProcessSpec,
        start: &StartOptions,
        deadline: Instant,
    ) -> Result<Prepared, PrepareError> {
        let request = request::to_prepare_request(&spec).map_err(PrepareError::InvalidRequest)?;
        StartRequest::validate_terminal_size(request.execution(), start.terminal_size).map_err(
            |error| PrepareError::InvalidRequest(RequestError::invalid("terminal_size", error)),
        )?;
        let (mut inner, info) = self
            .prepare_request(
                request,
                FeatureSet::EMPTY,
                start.execution_timeout,
                deadline,
            )
            .await?;
        let io = SessionIo::from_ready(inner.take_io().expect("Ready delivers data descriptors"))
            .map_err(|e| PrepareError::Session {
            error: e.into(),
            last_snapshot: inner.snapshot(),
        })?;
        Ok(Prepared {
            session: Session {
                inner,
                info,
                close_once: Mutex::new(false),
            },
            io,
        })
    }

    async fn prepare_request(
        &self,
        request: PrepareRequest<'_>,
        mut required: FeatureSet,
        execution_timeout: Option<Duration>,
        deadline: Instant,
    ) -> Result<(BrokerSession, RuntimeInfo), PrepareError> {
        let deadline = deadline.min(Instant::now() + self.options.timeouts.prepare);
        if let Some(timeout) = execution_timeout {
            crate::session::execution_timeout_ms(timeout).map_err(|error| {
                PrepareError::InvalidRequest(RequestError::invalid("execution_timeout", error))
            })?;
            required = required.union(FeatureSet::EXECUTION_TIMEOUT);
        }
        let connection = self
            .connect(deadline, required)
            .await
            .map_err(PrepareError::Connect)?;
        self.prepare_on(connection, request, deadline).await
    }

    async fn prepare_on(
        &self,
        connection: BrokerConnection,
        request: PrepareRequest<'_>,
        deadline: Instant,
    ) -> Result<(BrokerSession, RuntimeInfo), PrepareError> {
        let info = RuntimeInfo {
            hello: connection.hello(),
        };
        // Reject requests that exceed the negotiated limits before the driver
        // can send Prepare and create a worker.
        let encoded = crate::session::EncodedPrepare::encode(&connection, request)
            .map_err(PrepareError::encode)?;
        let inner = BrokerSession::prepare_encoded(
            connection,
            encoded,
            deadline,
            self.options.timeouts.clone(),
        )
        .await
        .map_err(|(error, last_snapshot)| PrepareError::Session {
            error,
            last_snapshot,
        })?;
        Ok((inner, info))
    }
}
