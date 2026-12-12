//! Capabilities offered and selected for an extension after Hello.

mod exchange;
pub mod login;
pub mod shell;

pub(crate) use exchange::direction;
pub use exchange::{ExtensionFrameError, ExtensionRequest, REQUEST_BYTES, RESPONSE_BYTES};

use crate::{FeatureSet, PrepareRequest};

/// Unknown identifiers can be declined without changing the base profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionId(u16);

impl ExtensionId {
    pub const LOGIN_SESSION: Self = Self(1);
    pub const SHELL_SESSION: Self = Self(2);

    pub fn definition(self) -> Option<&'static ExtensionDefinition> {
        match self {
            Self::LOGIN_SESSION => Some(&login::DEFINITION),
            Self::SHELL_SESSION => Some(&shell::DEFINITION),
            #[cfg(test)]
            tests::COMMAND_EXTENSION_ID => Some(&tests::COMMAND_EXTENSION),
            _ => None,
        }
    }
}

/// The bit assignments are local to the extension identified by the offer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionFeatures(u64);

impl ExtensionFeatures {
    pub const EMPTY: Self = Self(0);

    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionFeature {
    pub feature: ExtensionFeatures,
    pub requires_base: FeatureSet,
}

/// Defines a capability namespace and the minimum features for selecting it.
#[derive(Clone, Copy, Debug)]
pub struct ExtensionDefinition {
    id: ExtensionId,
    required_features: ExtensionFeatures,
    features: &'static [ExtensionFeature],
    prepare_features: fn(&PrepareRequest<'_>) -> Option<ExtensionFeatures>,
}

impl ExtensionDefinition {
    pub const fn id(&self) -> ExtensionId {
        self.id
    }

    pub const fn features(&self) -> &'static [ExtensionFeature] {
        self.features
    }

    pub const fn required_features(&self) -> ExtensionFeatures {
        self.required_features
    }

    pub fn defined_features(&self) -> ExtensionFeatures {
        self.features()
            .iter()
            .fold(ExtensionFeatures::EMPTY, |set, feature| {
                set.union(feature.feature)
            })
    }

    /// Declares the capabilities implemented by one peer for this extension.
    pub fn capabilities(
        &self,
        features: ExtensionFeatures,
    ) -> Result<ExtensionCapabilities, ExtensionFrameError> {
        if !self.defined_features().contains(features) {
            return Err(ExtensionFrameError);
        }
        Ok(ExtensionCapabilities {
            id: self.id,
            features,
        })
    }

    /// Builds an offer from the local implementation and this operation's needs.
    pub fn offer(
        &self,
        supported: ExtensionCapabilities,
        required: ExtensionFeatures,
    ) -> Result<ExtensionOffer, ExtensionFrameError> {
        let required = self.required_features.union(required);
        if supported.id != self.id || !supported.features.contains(required) {
            return Err(ExtensionFrameError);
        }
        Ok(ExtensionOffer {
            id: self.id,
            supported: supported.features,
            required,
        })
    }

    /// Builds the offer for a Prepare the extension knows how to serve.
    pub fn offer_for_prepare(
        &self,
        supported: ExtensionCapabilities,
        request: &PrepareRequest<'_>,
    ) -> Result<ExtensionOffer, ExtensionFrameError> {
        let required = self
            .required_for_prepare(request)
            .ok_or(ExtensionFrameError)?;
        self.offer(supported, required)
    }

    fn required_for_prepare(&self, request: &PrepareRequest<'_>) -> Option<ExtensionFeatures> {
        if request
            .required_extension()
            .is_some_and(|required| required != self.id)
        {
            return None;
        }
        let features = (self.prepare_features)(request)?;
        Some(self.required_features.union(features))
    }

    pub(crate) fn base_features_for_prepare(
        &self,
        request: &PrepareRequest<'_>,
    ) -> Option<FeatureSet> {
        let required = self.required_for_prepare(request)?;
        Some(
            self.features()
                .iter()
                .filter(|feature| required.contains(feature.feature))
                .fold(FeatureSet::EMPTY, |base, feature| {
                    base.union(feature.requires_base)
                }),
        )
    }

    fn select_features(
        &self,
        base: FeatureSet,
        common: ExtensionFeatures,
        required: ExtensionFeatures,
    ) -> Selection {
        let required = self.required_features.union(required);
        let mut supported = ExtensionFeatures::EMPTY;
        let mut features = ExtensionFeatures::EMPTY;
        for feature in self.features() {
            if !common.contains(feature.feature) {
                continue;
            }
            supported = supported.union(feature.feature);
            if base.contains(feature.requires_base) {
                features = features.union(feature.feature);
            }
        }
        if !supported.contains(required) {
            return Selection::Unavailable(ExtensionUnavailable::MissingFeatures);
        }
        if !features.contains(required) {
            return Selection::Unavailable(ExtensionUnavailable::MissingDependencies);
        }
        Selection::Selected(NegotiatedExtension {
            id: self.id,
            features,
        })
    }
}

/// A local implementation's advertised set, scoped to its extension ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionCapabilities {
    id: ExtensionId,
    features: ExtensionFeatures,
}

/// The capability set selected for one execution connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NegotiatedExtension {
    id: ExtensionId,
    features: ExtensionFeatures,
}

impl NegotiatedExtension {
    pub const fn id(self) -> ExtensionId {
        self.id
    }

    pub const fn features(self) -> ExtensionFeatures {
        self.features
    }

    pub fn supports(self, id: ExtensionId, features: ExtensionFeatures) -> bool {
        self.id == id && self.features.contains(features)
    }

    pub(crate) fn allows_prepare(self, request: &PrepareRequest<'_>) -> bool {
        self.id
            .definition()
            .and_then(|definition| definition.required_for_prepare(request))
            .is_some_and(|required| self.features.contains(required))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ExtensionUnavailable {
    Unsupported = 1,
    MissingDependencies = 2,
    Disabled = 3,
    MissingFeatures = 4,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selection {
    Selected(NegotiatedExtension),
    Unavailable(ExtensionUnavailable),
}

/// The initiator's implemented capabilities and minimum acceptable selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionOffer {
    id: ExtensionId,
    supported: ExtensionFeatures,
    required: ExtensionFeatures,
}

impl ExtensionOffer {
    pub const fn supported(self) -> ExtensionFeatures {
        self.supported
    }

    pub const fn required(self) -> ExtensionFeatures {
        self.required
    }

    pub const fn request(self, request_id: u64) -> ExtensionRequest {
        ExtensionRequest::new(request_id, self)
    }

    // A missing guest offer is a policy decline when the ID is known here.
    fn select(self, base: FeatureSet, guest: Option<ExtensionFeatures>) -> Selection {
        let Some(definition) = self.id.definition() else {
            return Selection::Unavailable(ExtensionUnavailable::Unsupported);
        };
        let Some(guest) = guest else {
            return Selection::Unavailable(ExtensionUnavailable::Disabled);
        };
        definition.select_features(base, self.supported.intersection(guest), self.required)
    }
}

#[cfg(test)]
#[path = "../../tests/extension/selection.rs"]
mod tests;
