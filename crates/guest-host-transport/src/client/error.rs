use crate::{BrokerConnectError, BrokerSessionError, SessionSnapshot};
use lasper_guest_protocol::{ControlLimitError, PrepareFrameError, PrepareRequestField};
use std::fmt;

#[derive(Clone, Debug)]
pub struct RequestError {
    pub field: &'static str,
    pub message: String,
}

impl RequestError {
    pub fn invalid(field: &'static str, error: impl fmt::Debug) -> Self {
        Self {
            field,
            message: format!("{error:?}"),
        }
    }
}

impl fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for RequestError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrepareCapacityError {
    FrameBytes { required: usize, available: usize },
    ReadyDescriptors { required: u16, available: u16 },
}
#[derive(Debug)]
pub enum PrepareError {
    InvalidRequest(RequestError),
    Connect(BrokerConnectError),
    Capacity(PrepareCapacityError),
    Session {
        error: BrokerSessionError,
        last_snapshot: SessionSnapshot,
    },
}
impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(e) => e.fmt(f),
            Self::Connect(e) => e.fmt(f),
            Self::Session { error, .. } => error.fmt(f),
            Self::Capacity(capacity) => write!(f, "Prepare capacity exceeded: {capacity:?}"),
        }
    }
}
impl std::error::Error for PrepareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidRequest(e) => Some(e),
            Self::Connect(e) => Some(e),
            Self::Session { error, .. } => Some(error),
            Self::Capacity(_) => None,
        }
    }
}

impl PrepareError {
    pub(super) fn encode(error: PrepareFrameError) -> Self {
        match error {
            PrepareFrameError::Limit(ControlLimitError::FrameTooLarge { declared, maximum }) => {
                Self::Capacity(PrepareCapacityError::FrameBytes {
                    required: declared as usize,
                    available: maximum as usize,
                })
            }
            PrepareFrameError::Limit(ControlLimitError::TooManyDescriptors {
                declared,
                maximum,
            }) => Self::Capacity(PrepareCapacityError::ReadyDescriptors {
                required: declared,
                available: maximum,
            }),
            PrepareFrameError::InvalidRequestField(field) => {
                let field = match field {
                    PrepareRequestField::User => "user",
                    PrepareRequestField::Argv => "program.argv",
                    PrepareRequestField::Environment => "environment",
                    PrepareRequestField::Stdio => "stdio",
                };
                Self::InvalidRequest(RequestError::invalid(field, "invalid for selected profile"))
            }
            error => Self::InvalidRequest(RequestError::invalid("process", error)),
        }
    }
}
