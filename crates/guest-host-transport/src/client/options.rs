//! Connection settings, host observation budgets, and worker start options.

use lasper_guest_protocol::{ControlLimits, FeatureSet, TerminalSize, MAX_EXECUTION_TIMEOUT_MS};
use std::time::Duration;

pub const DEFAULT_ENDPOINT: &str = "/var/opt/lasper/guest-exec.sock";

/// Host budgets for individual operations. A supplied deadline can shorten a
/// budget. These do not set the guest's execution timeout or prepared lease.
#[derive(Clone, Debug)]
pub struct ClientTimeouts {
    pub connect_hello: Duration,
    pub prepare: Duration,
    pub operation: Duration,
    pub cleanup_observation: Duration,
}

impl Default for ClientTimeouts {
    fn default() -> Self {
        Self {
            connect_hello: Duration::from_secs(1),
            prepare: Duration::from_secs(5),
            operation: Duration::from_secs(5),
            cleanup_observation: Duration::from_secs(15),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub endpoint: String,
    pub control_limits: ControlLimits,
    /// Additional features required in Hello on each execution connection.
    /// To declare execution options for one worker, use
    /// [`super::GuestClient::prepare_with_start_options`].
    pub required_features: FeatureSet,
    pub timeouts: ClientTimeouts,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.into(),
            control_limits: ControlLimits::CURRENT,
            required_features: FeatureSet::from_bits(0),
            timeouts: ClientTimeouts::default(),
        }
    }
}

/// Options sent with the one-shot Start operation.
#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub terminal_size: Option<TerminalSize>,
    pub execution_timeout: Option<Duration>,
}

impl StartOptions {
    /// Maximum execution timeout supported by this build. The negotiated
    /// protocol profile may impose a lower limit.
    pub const MAX_EXECUTION_TIMEOUT: Duration = Duration::from_millis(MAX_EXECUTION_TIMEOUT_MS);
}
