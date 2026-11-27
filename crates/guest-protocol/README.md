# `lasper-guest-protocol`

`lasper-guest-protocol` defines the wire framing, bounded JSON codecs, `Hello` version and feature negotiation, fixed decode workspaces, and session state machine shared by `lasper-guest-runtime` and `lasper-guest-host-transport`. The crate is `no_std`, requires no heap allocator, and forbids `unsafe` code.

See [Wire Protocol Specification](../../docs/wire-protocol.md) for binary headers, `SCM_RIGHTS` descriptor rules, JSON schemas, `IdentityV1` verification, and state transitions, [Version & Capability Compatibility](../../docs/compatibility.md) for profile registration and `--identify` metadata, and [Memory & Stack Budgets](../../docs/memory-layout.md) for workspace bounds.
