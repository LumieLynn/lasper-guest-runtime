//! Field declarations referenced by the compatibility manifest.

use super::{FeatureField, SchemaId};
use crate::FeatureSet;

#[derive(Clone, Copy)]
pub(crate) struct SchemaFields {
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
    pub gated: &'static [FeatureField],
}

impl SchemaId {
    pub(crate) const fn fields(self) -> SchemaFields {
        let (required, optional, gated): (
            &'static [&'static str],
            &'static [&'static str],
            &'static [FeatureField],
        ) = match self {
            Self::PrepareV1 => (
                &["execution", "process", "environment"],
                &["user", "initial_size"],
                &[],
            ),
            Self::ReadyV1 => (
                &["broker_id", "preparation_id", "remaining_lease_ms"],
                &[],
                &[],
            ),
            Self::ControlRequestV1 | Self::StartAcceptedV1 => {
                (&["broker_id", "preparation_id"], &[], &[])
            }
            Self::ControlReplyV1 => (&["broker_id", "preparation_id", "status"], &[], &[]),
            Self::StartV1 => (
                &["broker_id", "preparation_id"],
                &["terminal_size", "execution_timeout_ms"],
                &[FeatureField {
                    path: "execution_timeout_ms",
                    requires: FeatureSet::EXECUTION_TIMEOUT,
                }],
            ),
            Self::ExitV1 => (
                &[
                    "broker_id",
                    "preparation_id",
                    "execution",
                    "cleanup",
                    "reason",
                ],
                &["exit", "failure"],
                &[],
            ),
            Self::ErrorV1 => (
                &["broker_id", "operation", "code"],
                &["preparation_id", "errno", "stage"],
                &[],
            ),
            #[cfg(test)]
            Self::TestPrepare | Self::TestStart | Self::TestExit => {
                return crate::profile::schema_fixture::fields(self)
            }
        };
        SchemaFields {
            required,
            optional,
            gated,
        }
    }
}
