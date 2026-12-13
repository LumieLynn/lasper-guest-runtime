# Protocol extension negotiation

Hello establishes the base execution protocol. It selects a profile, a base `FeatureSet`, and frame limits, and records whether both peers support extension negotiation. An operation that uses an extension then negotiates that extension's own capabilities on the same connection, before Prepare. Managed login and PAM shell each use this exchange.

For example, a host requesting a PAM shell with an explicit program needs `MANAGED_EXECUTION` from Hello, then `MANAGED_LIFETIME` and `COMMAND` from the shell extension. If it also supplies `TERM`, it requests `ENVIRONMENT` in the same exchange. An ordinary attached command skips extension selection entirely.

## Base execution paths

```mermaid
flowchart TD
    subgraph API["guest-host-transport public API"]
        A["prepare / prepare_with_start_options"]
        B["open_attached_shell · attached account shell"]
        C["prepare_detached"]
        M["list / inspect / stop"]
        B --> A
    end
    A -->|"Requires EXECUTION_TIMEOUT when requested"| H
    C -->|"Requires MANAGED_EXECUTION"| H
    subgraph Protocol["Execution connection"]
        H["Hello selects profile, base FeatureSet, and limits"]
        H --> P["Prepare and worker verification"]
        P --> S["Start"]
    end
    P -->|"Attached"| T["Session and I/O"]
    P -->|"Detached"| I["DetachedPreparation with ExecutionId"]
    M --> R["Separate management connection"]
    I -.->|"ID for inspect and stop"| M
```

## Extension execution path

```mermaid
sequenceDiagram
    participant C as Client code
    participant T as guest-host-transport
    participant G as guest-runtime

    C->>T: prepare, prepare_detached, prepare_login, or prepare_shell
    T->>G: Hello with profile range, base capabilities, limits, and extension negotiation support
    G-->>T: Selected base profile, capabilities, limits, and negotiation mode

    alt Base execution
        T->>G: Prepare execution
        G-->>T: Ready
        T-->>C: Prepared or DetachedPreparation
    else Managed terminal extension
        T->>G: SelectExtension with login or shell ID, host support, and required extension features
        G-->>T: ExtensionSelection with guest support and selected extension features or a reason
        alt Required extension features selected
            T->>G: Prepare managed terminal
            G-->>T: Terminal Ready
            T-->>C: ManagedTerminalPreparation
        else Extension unavailable
            T-->>C: ManagedTerminalPrepareError
        end
    end
```

The Ready steps include worker verification. The caller submits Start separately after receiving a preparation. `ManagedTerminalPreparation` and `DetachedPreparation` expose an `ExecutionId` before Start, so a caller can inspect the same ID if submission is unconfirmed.

## Capability declarations

The profile describes which base protocol the peers speak. The base `FeatureSet` describes capabilities available to execution requests, such as `WORKER_PIDFD`, `EXECUTION_TIMEOUT`, and `MANAGED_EXECUTION`. Support for extension negotiation is a separate Hello result. It enables the second exchange even when the selected base set lacks `MANAGED_EXECUTION`.

An `ExtensionDefinition` owns an ID and the meaning of the `ExtensionFeatures` bits under that ID. It declares the set required to select the extension and the base dependencies of each individual bit. The same bit position can mean something different under another extension ID. `LOGIN_SESSION` is extension ID `1`.

| Login capability | Bit | Base dependencies | When required |
| --- | --- | --- | --- |
| `MANAGED_LIFETIME` | `0` | `MANAGED_EXECUTION` | Every managed login. The broker tracks the tree by ID and the host can observe launcher exit before final tree completion. |
| `TERMINAL_ENVIRONMENT` | `1` | None | Prepare includes `TERM`, `COLORTERM`, or `NO_COLOR`. |

`SHELL_SESSION` is extension ID `2`.

| Shell capability | Bit | Base dependencies | When required |
| --- | --- | --- | --- |
| `MANAGED_LIFETIME` | `0` | `MANAGED_EXECUTION` | Every managed shell. |
| `COMMAND` | `1` | None | The caller supplies an executable and optional argv. |
| `ENVIRONMENT` | `2` | None | The request includes environment entries, including forwarded terminal values. |

The host sends its implemented capabilities and the features required for this request. The guest advertises its implemented capabilities when policy permits the extension. Both peers use the same definition to calculate the selection.

1. Form the required set from the definition's minimum and the request's requirements.
2. Intersect the two offers and keep the features declared for this ID. If the result lacks a required feature, return `MissingFeatures`.
3. Keep each common feature whose base dependencies are present in the negotiated `FeatureSet`. If this drops a required feature, return `MissingDependencies`. An optional feature can be dropped while the extension remains available.

The host checks the reply against the original request and recomputes the selection from the guest offer before sending Prepare. An unknown ID or a known extension disabled by guest policy can be declined without allocating a worker.

The meaning and base dependencies of a published bit are part of its wire contract. New optional capabilities use new bits and can be selected when both peers offer them. An extension can declare empty base dependencies for features that use only the existing request and worker paths.

## Request admission after selection

Both peers pin the extension ID and selected features in `NegotiatedExtension`. The next Prepare must satisfy the selected profile, base capabilities, and the rules of the selected extension before the guest allocates a worker. An execution connection selects at most one extension and prepares at most one worker. `ManagedLogin` specifically requires a selected login extension with `MANAGED_LIFETIME` and, when terminal values are present, `TERMINAL_ENVIRONMENT`.

With an extension selected, `WireSessionState::allows_prepare` checks the definition's admission rule for the request and the features it needs. A future working-directory extension, for example, can admit `Prepare(Command)` and declare empty base dependencies. The protocol fixture exercises an extension of this kind through Hello, selection, and command Prepare on both peers. With the same base capabilities, the login selection returns `MissingDependencies`. The runtime serves login and shell. Each admits only its own process variants.

## Wire exchange

Bit 63 in Hello `offer.supported_features` advertises support for the second exchange. Both offers must contain it before either peer uses extension frames. The runtime and host transport call `HelloOffer::local(limits).with_extension_negotiation()` explicitly. The lower-level `HelloRequest::new()` constructor advertises base features only. The base feature selection masks it out. This uses the existing Hello payload shape and leaves the negotiated profile range independent of any one capability.

| Message | Kind | Payload fields in order |
| --- | --- | --- |
| `SelectExtension` | 13 | Extension ID (`u16`), host supported features (`u64`), host required features (`u64`). |
| `ExtensionSelection` | 14 | Extension ID (`u16`), status (`u8`), guest supported features (`u64`), selected features (`u64`). |

All fields are little-endian and the frames carry zero descriptors. The reply echoes the request's ID and extension ID. Status is `0` for success, `1` for an unknown extension, `2` for missing base dependencies, `3` for a policy-disabled extension, and `4` for missing extension features. A declined selection has an empty selected set. An unknown or disabled extension also has an empty guest offer. Hello, selection, and Prepare share one request ID sequence.

## Layer responsibilities

| Layer | Responsibility |
| --- | --- |
| Public API | Expose an entry point and preparation type for each operation. The caller chooses when to start and which handle to retain. |
| Host transport | Translate the operation into an extension offer and check the guest's selection. Report unavailability before Prepare. |
| Protocol | Define the base capabilities, extension definitions, exchange, selection rules, and Prepare gates. |
| Guest runtime | Advertise the capabilities it can serve under guest policy and implement the selected operation's identity, I/O, and lifecycle. |

Both `prepare_login` and `prepare_shell` report `ManagedTerminalPrepareError::Unavailable(reason)` when the peer lacks the exchange (`NegotiationUnsupported`) or declines selection. The CLI reports the error for [login](login.md). Only `shell` falls back to attached execution on this error. A malformed response, a failed Prepare or a failure after Start ends the attempt. See [PAM shell sessions](pam-shell.md) for the guest requirements.
