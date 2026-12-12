//! Capabilities of the PAM-backed shell extension.

use super::{
    ExtensionCapabilities, ExtensionDefinition, ExtensionFeature, ExtensionFeatures, ExtensionId,
    NegotiatedExtension,
};
use crate::{FeatureSet as BaseFeatures, GuestProcess, PrepareRequest};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeatureSet(ExtensionFeatures);

impl FeatureSet {
    pub const EMPTY: Self = Self(ExtensionFeatures::EMPTY);
    /// Keeps the PAM session's process tree managed after the host disconnects.
    pub const MANAGED_LIFETIME: Self = Self(ExtensionFeatures::from_bits(1 << 0));
    /// Starts an explicit executable instead of the account's login shell.
    pub const COMMAND: Self = Self(ExtensionFeatures::from_bits(1 << 1));
    /// Supplies initial entries to the PAM session environment.
    pub const ENVIRONMENT: Self = Self(ExtensionFeatures::from_bits(1 << 2));

    pub const fn union(self, other: Self) -> Self {
        Self(self.0.union(other.0))
    }

    pub const fn contains(self, required: Self) -> bool {
        self.0.contains(required.0)
    }

    pub const fn capabilities(self) -> ExtensionCapabilities {
        ExtensionCapabilities {
            id: DEFINITION.id(),
            features: self.0,
        }
    }

    pub fn selected(extension: NegotiatedExtension) -> Option<Self> {
        (extension.id() == DEFINITION.id()).then_some(Self(extension.features()))
    }

    pub const fn into_wire(self) -> ExtensionFeatures {
        self.0
    }
}

pub const DEFINITION: ExtensionDefinition = ExtensionDefinition {
    id: ExtensionId::SHELL_SESSION,
    required_features: FeatureSet::MANAGED_LIFETIME.into_wire(),
    features: &[
        ExtensionFeature {
            feature: FeatureSet::MANAGED_LIFETIME.into_wire(),
            requires_base: BaseFeatures::MANAGED_EXECUTION,
        },
        ExtensionFeature {
            feature: FeatureSet::COMMAND.into_wire(),
            requires_base: BaseFeatures::EMPTY,
        },
        ExtensionFeature {
            feature: FeatureSet::ENVIRONMENT.into_wire(),
            requires_base: BaseFeatures::EMPTY,
        },
    ],
    prepare_features,
};

fn prepare_features(request: &PrepareRequest<'_>) -> Option<ExtensionFeatures> {
    let mut required = match request.process() {
        GuestProcess::ManagedShell => FeatureSet::EMPTY,
        GuestProcess::ManagedShellCommand(_) => FeatureSet::COMMAND,
        _ => return None,
    };
    if !request.environment().entries().is_empty() {
        required = required.union(FeatureSet::ENVIRONMENT);
    }
    Some(required.into_wire())
}
