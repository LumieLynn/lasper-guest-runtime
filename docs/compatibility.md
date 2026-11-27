# Version & Capability Compatibility

`lasper-guest-protocol` manages protocol evolution through a static registry of minor-version profiles (`ProtocolProfile`) and capability bitmasks (`FeatureSet`). Every live control connection runs a bootstrap `Hello` handshake to select a mutually supported profile, enable compatible optional features, and clamp transport frame and descriptor limits before any session message is exchanged.

This document defines the versioning model, the `Hello` selection rules, the Profile 1.0 manifest, the static `--identify` build record, and the Rust interfaces in `lasper-guest-protocol`. Message encodings and session state rules are specified in [Wire Protocol Specification](wire-protocol.md).

## Versioning model

Protocol compatibility separates wire framing, breaking major versions, additive minor profiles, optional feature flags, and per-message schema codecs.

A build implements a single `major` protocol version alongside a continuous, gap-free range of `minor` versions (`min_minor..=max_minor`), each backed by a registered `ProtocolProfile`. Two peers with different major versions or disjoint minor ranges cannot communicate. When their minor ranges overlap, both peers select the **highest common minor version** and use that profile's exact codecs, field limits, and state-machine rules for the rest of the connection—retaining older profile codecs ensures a newer binary behaves identically to an older peer when negotiating the older minor version.

Within a minor version, `FeatureSet` bit flags gate optional capabilities without splitting the version graph. Each feature records the `ProtocolVersion` in which it was introduced (`FEATURE_MANIFEST`). A profile may require a feature across all connections (`profile.required_features()`), while the host may require additional features for a specific session via `HelloRequest.required_features()`.

Each message entry in a profile points to a local `SchemaId` (such as `PrepareV1`, `StartV1`, or `ExitV1`), whose `V` suffix tracks revisions to that individual message independently of the protocol minor number. For example, a future Profile 1.1 that revises only `PrepareRequest` can register `PrepareV2` while continuing to share `StartV1` and `ExitV1` with Profile 1.0. `IdentitySchemaId` (`IdentityV1`) applies the same rule to the `SOCK_SEQPACKET` identity channel.

## `Hello` negotiation rules

Both endpoints compute and verify negotiation using the pure function `negotiate_hello(request, guest_offer)`.

```rust
pub fn negotiate_hello(
    request: HelloRequest,
    guest: HelloOffer,
) -> Result<NegotiatedProtocol, CompatibilityError>;
```

1. Both `HelloOffer` values must satisfy `min_minor <= max_minor` and `max_control_frame_bytes >= 32`, and `request.required_features()` must be a subset of `request.offer().supported_features` (otherwise return `InvalidOffer`). If `host.major != guest.major`, return `MajorMismatch`.
2. Compute `low = max(host.min_minor, guest.min_minor)` and `high = min(host.max_minor, guest.max_minor)`. If `low > high`, return `NoCommonMinor`. Otherwise look up the registered `ProtocolProfile` for `(major, high)`, returning `InvalidOffer` rather than falling back to a lower version if none is registered.
3. Intersect `host.supported_features`, `guest.supported_features`, and `profile.features()` to form `enabled`, and take the union `required = request.required_features() | profile.required_features()`. If `required` is not a subset of `enabled`, return `MissingFeatures { required, available: enabled }`.
4. Intersect `host.limits`, `guest.limits`, and the profile ceilings (`max_control_frame_bytes` and `max_control_descriptors`). If the resulting `max_control_frame_bytes` is below `profile.capacities().min_control_frame_bytes`, return `InsufficientFrameCapacity`.
5. Return a `NegotiatedProtocol` binding the selected `&'static ProtocolProfile` to `enabled` features and enforced `ControlLimits`.

| Host range | Guest range | Negotiation outcome |
| --- | --- | --- |
| `1.[0..=3]` | `1.[1..=2]` | Selects Profile `1.2`. |
| `1.[2..=3]` | `1.[0..=1]` | Fails with `NoCommonMinor`. |
| `1.[0..=3]` | `2.[0..=3]` | Fails with `MajorMismatch`. |
| Both include `1.0`, guest lacks a host-required feature | Same | Fails with `MissingFeatures` before `PrepareRequest`. |

When negotiation succeeds on the guest, the guardian sends `HelloResponse` containing its `HelloOffer`, the computed `HelloSelection`, and its `BrokerId`, then transitions to `Established`. On receiving `HelloResponse`, the host checks that the bootstrap header carries `(response.offer.protocols.major, 0)` and re-runs `negotiate_hello()` locally against its original `HelloRequest`; if the guest's `selected` payload disagrees, the host aborts locally with `CompatibilityError::InvalidSelection` and closes the socket without sending a reply.

When negotiation fails on the guest, the guardian sends `HelloRejected` (`message_kind = 12`) with its `HelloOffer` and `CompatibilityError`, then closes the socket. Only the guest may send `HelloRejected`, and `InvalidSelection` is never valid on the wire. When the host validates a `HelloRejected` frame, it verifies the rejection reason with `negotiate_hello()` and swaps `local` and `peer` in `MajorMismatch` and `NoCommonMinor` so callers inspect errors from the host's perspective.

| `CompatibilityError` variant | Meaning |
| --- | --- |
| `MajorMismatch { local, peer }` | Host and guest advertise different major versions. |
| `NoCommonMinor { local, peer }` | Valid minor ranges have an empty intersection. |
| `MissingFeatures { required, available }` | Intersected feature set lacks a feature required by the profile or host request. |
| `InsufficientFrameCapacity { required, available }` | Intersected frame limit is below `profile.capacities().min_control_frame_bytes`. |
| `InvalidOffer` | Reversed minor range, frame limit `< 32`, host requires a feature it does not support, or selected version has no local profile. |
| `InvalidSelection` | Host-local failure when `HelloResponse` or `HelloRejected` violates bootstrap header or selection rules. |

## Profile 1.0 manifest and capacities

Profile 1.0 registers `PrepareRequest` (`PrepareV1`), `PrepareReady` (`ReadyV1`), `KeepPrepared`/`Recheck`/`Cancel`/`Close` (`ControlRequestV1` and `ControlReplyV1`), `Start` (`StartV1` and `StartAcceptedV1`), `Exit` (`ExitV1`), and `Error` (`ErrorV1`), alongside `IdentitySchemaId::IdentityV1` and all six `RequiredBehavior` invariants (`WorkerPidfdBinding`, `ReadyIoHandoff`, `AcceptedDoesNotConfirmExec`, `EnvironmentV1`, `StatusOnlyExit`, and `CleanupOnDisconnect`).

Two capability bits exist in `FEATURE_MANIFEST` as of Profile 1.0:

| Feature constant | Bitmask | Profile 1.0 status | Effect |
| --- | --- | --- | --- |
| `FeatureSet::WORKER_PIDFD` | `1 << 0` (`1`) | Required by profile | Binds `PrepareReady` and identity checks to a kernel worker `pidfd`. |
| `FeatureSet::EXECUTION_TIMEOUT` | `1 << 1` (`2`) | Optional (gated on `StartV1.execution_timeout_ms`) | Allows `Start` to carry an explicit execution timeout enforced by the guardian. |

Field limits are fixed per profile in `ProfileCapacities` rather than negotiated per connection, whereas `BUILD_CAPACITIES` computes the compile-time maximum across all profiles in the binary to size static buffers. Receivers never allocate buffers from an untrusted peer offer and always validate incoming messages against the connection's selected `ProtocolProfile`.

| `ProfileCapacities` field | Profile 1.0 value | Notes |
| --- | --- | --- |
| `user_name_bytes` | `32` | Maximum ASCII byte length of `PrepareRequest.user`. |
| `command_arguments` | `256` | Maximum arguments after `argv[0]` (`257` total items). |
| `command_argument_bytes` | `4096` | Maximum decoded UTF-8 bytes in a single argument. |
| `command_total_bytes` | `65536` (`64 KiB`) | Decoded `argv` bytes plus separating NULs (excluding final NUL). |
| `environment_entries` | `32` | Maximum caller-supplied environment pairs. |
| `environment_bytes` | `16384` (`16 KiB`) | Sum of `len(name) + 1 + len(value) + 1` across caller entries. |
| `default_environment_bytes` | `16384` (`16 KiB`) | Budget for guest account default environment entries. |
| `min_control_frame_bytes` | `4096` | Minimum negotiated control frame limit (including 32-byte header). |
| `max_control_frame_bytes` | `1048576` (`1 MiB`) | Profile ceiling for `max_control_frame_bytes` (including header). |
| `max_control_descriptors` | `4` | Profile ceiling for `SCM_RIGHTS` descriptors per frame. |
| `max_execution_timeout_ms` | `u64::MAX / 2` | Maximum `Start.execution_timeout_ms`. |
| `max_prepared_lease_ms` | `300000` (`5 min`) | Maximum prepared-worker lease (`45000 ms` guest default). |

## Static `RuntimeIdentity` and live negotiation

Running `lasper-guest-runtime --identify` writes a fixed 32-byte binary `RuntimeIdentity` record to `stdout` for CI and release verification (`cargo run -p lasper-guest-protocol --example verify_identity`). This static record describes the highest profile and compiled capabilities in the binary artifact; it does not prove host or guest kernel support and never replaces the live `Hello` exchange.

| Byte range | Size | Field | Encoding and validation |
| --- | --- | --- | --- |
| `0..8` | 8 | `magic` | ASCII `LSPRGRT1` (`4c 53 50 52 47 52 54 31`). |
| `8..10` | 2 | `format` | Little-endian `u16`, fixed at `1`. |
| `10..12` | 2 | `build_protocol_version.major` | Little-endian `u16`, highest compiled profile major. |
| `12..14` | 2 | `build_protocol_version.minor` | Little-endian `u16`, highest compiled profile minor. |
| `14..16` | 2 | `architecture` | Little-endian `u16`: `1` = `X86_64`, `2` = `Aarch64`. |
| `16..24` | 8 | `compiled_features` | Little-endian `u64` union of features across compiled profiles. |
| `24..28` | 4 | `compiled_max_control_frame_bytes` | Little-endian `u32` largest `max_control_frame_bytes` across compiled profiles. |
| `28..32` | 4 | `reserved` | All four bytes must be `0`. |

## Rust registry and codec API in `lasper-guest-protocol`

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtocolRange {
    pub major: u16,
    pub min_minor: u16,
    pub max_minor: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HelloOffer {
    pub protocols: ProtocolRange,
    pub supported_features: FeatureSet,
    pub limits: ControlLimits,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HelloSelection {
    pub version: ProtocolVersion,
    pub features: FeatureSet,
    pub limits: ControlLimits,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HelloRequest { /* private fields */ }

impl HelloRequest {
    pub const fn new(required_features: FeatureSet, limits: ControlLimits)
        -> Result<Self, PayloadCodecError>;
    pub const fn from_offer(offer: HelloOffer, required_features: FeatureSet)
        -> Result<Self, PayloadCodecError>;
    pub const fn offer(self) -> HelloOffer;
    pub const fn required_features(self) -> FeatureSet;
    pub const fn limits(self) -> ControlLimits;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HelloResponse { /* private fields */ }

impl HelloResponse {
    pub fn accept(request: HelloRequest, offer: HelloOffer, broker_id: BrokerId)
        -> Result<(Self, NegotiatedProtocol), CompatibilityError>;
    pub const fn offer(self) -> HelloOffer;
    pub const fn selected(self) -> HelloSelection;
    pub const fn features(self) -> FeatureSet;
    pub const fn broker_id(self) -> BrokerId;
    pub const fn limits(self) -> ControlLimits;
}
```

Registered profiles are inspected via `protocol_profiles() -> &'static [ProtocolProfile]` and `protocol_profile(version) -> Option<&'static ProtocolProfile>`. Codec methods on `ProtocolProfile` itself are crate-private so callers cannot accidentally skip connection-specific limits or feature gates; external callers encode and decode all session messages (`encode_prepare_frame`, `decode_prepare_into`, `encode_ready`, `decode_ready`, `encode_control_request`, `decode_control_reply`, `encode_start_frame`, `decode_start_accepted`, `decode_exit`, `decode_error`, etc.) through `NegotiatedProtocol`.

*(In `lasper-guest-host-transport`, `UnixControlStream::handshake()` wraps the completed `HelloRequest`, `HelloResponse`, and `NegotiatedProtocol` into `NegotiatedHello`, exposed on `RuntimeInfo.hello`; see [Host Client API Guide](client-api.md#configuring-guestclient-and-timeouts).)*

## Adding a new profile

When introducing a new minor profile, register it in `crates/guest-protocol/src/profile/manifest.rs` while keeping `PROFILES` continuous in minor numbers, preserve existing `SchemaId` implementations unchanged for older profiles, update `PrepareDecodeStorage` and worker memory bounds if view counts or scratch requirements grow (see [Memory & Stack Budgets](memory-layout.md)), and add cross-version negotiation and field-gate tests under `crates/guest-protocol/tests/profile/` (`cargo test -p lasper-guest-protocol --locked`).
