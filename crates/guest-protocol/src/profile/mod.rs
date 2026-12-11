//! Registered wire schemas, capacities and base capabilities by version.

mod fields;
mod manifest;

pub use crate::connection::{
    negotiate_hello, CompatibilityError, HelloOffer, HelloSelection, NegotiatedProtocol,
    ProtocolRange,
};
pub use manifest::*;

#[cfg(test)]
use crate::connection::negotiation::{negotiate_with, offer_from_profiles};

#[cfg(test)]
#[path = "../../tests/profile/decoding.rs"]
mod decoding_tests;
#[cfg(test)]
#[path = "../../tests/profile/dispatch.rs"]
mod dispatch_tests;
#[cfg(test)]
#[path = "../../tests/profile/gates.rs"]
mod gate_tests;
#[cfg(test)]
#[path = "../../tests/profile/negotiation.rs"]
mod negotiation_tests;
#[cfg(test)]
#[path = "../../tests/profile/schema.rs"]
pub(crate) mod schema_fixture;
