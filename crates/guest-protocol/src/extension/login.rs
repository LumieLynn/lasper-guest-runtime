//! Capabilities of the managed login extension.

use super::{
    ExtensionCapabilities, ExtensionDefinition, ExtensionFeature, ExtensionFeatures, ExtensionId,
    NegotiatedExtension,
};
use crate::{FeatureSet as BaseFeatures, GuestProcess, PrepareRequest};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeatureSet(ExtensionFeatures);

impl FeatureSet {
    pub const EMPTY: Self = Self(ExtensionFeatures::EMPTY);
    /// Keeps the login tree under management after Start and reports launcher
    /// exit independently of tree completion.
    pub const MANAGED_LIFETIME: Self = Self(ExtensionFeatures::from_bits(1 << 0));
    /// Accepts TERM, COLORTERM and NO_COLOR from the caller in Prepare.
    pub const TERMINAL_ENVIRONMENT: Self = Self(ExtensionFeatures::from_bits(1 << 1));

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
    id: ExtensionId::LOGIN_SESSION,
    required_features: FeatureSet::MANAGED_LIFETIME.into_wire(),
    features: &[
        ExtensionFeature {
            feature: FeatureSet::MANAGED_LIFETIME.into_wire(),
            requires_base: BaseFeatures::MANAGED_EXECUTION,
        },
        ExtensionFeature {
            feature: FeatureSet::TERMINAL_ENVIRONMENT.into_wire(),
            requires_base: BaseFeatures::EMPTY,
        },
    ],
    prepare_features,
};

fn prepare_features(request: &PrepareRequest<'_>) -> Option<ExtensionFeatures> {
    match request.process() {
        GuestProcess::ManagedLogin if request.environment().entries().is_empty() => {
            Some(FeatureSet::EMPTY.into_wire())
        }
        GuestProcess::ManagedLogin => Some(FeatureSet::TERMINAL_ENVIRONMENT.into_wire()),
        _ => None,
    }
}
