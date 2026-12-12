use super::login::FeatureSet as LoginFeatures;
use super::shell::FeatureSet as ShellFeatures;
use super::*;
use crate::{
    negotiate_hello, BrokerId, CommandArgv, ControlFrame, ControlLimits, ExecutionKind,
    GuestOperation, GuestProcess, HelloOffer, HelloRequest, PayloadCodecError, PrepareFrameError,
    PrepareRequest, PrepareRequestFrame, ProcessEnvironment, ShellCommand, TerminalSize,
    WireSessionState, MAX_PREPARE_UNESCAPE_BYTES,
};

const COMMAND_CORE: ExtensionFeatures = ExtensionFeatures::from_bits(1 << 0);
const COMMAND_TIMED: ExtensionFeatures = ExtensionFeatures::from_bits(1 << 1);
pub(super) const COMMAND_EXTENSION_ID: ExtensionId = ExtensionId(42);
pub(super) const COMMAND_EXTENSION: ExtensionDefinition = ExtensionDefinition {
    id: COMMAND_EXTENSION_ID,
    required_features: COMMAND_CORE,
    features: &[
        ExtensionFeature {
            feature: COMMAND_CORE,
            requires_base: FeatureSet::EMPTY,
        },
        ExtensionFeature {
            feature: COMMAND_TIMED,
            requires_base: FeatureSet::EXECUTION_TIMEOUT,
        },
    ],
    prepare_features: |request| {
        matches!(request.process(), GuestProcess::Command(_)).then_some(ExtensionFeatures::EMPTY)
    },
};

#[test]
fn connection_negotiates_the_mode_separately_from_base_features() {
    let base = HelloOffer::local(ControlLimits::CURRENT);
    let extended = base.with_extension_negotiation();
    let request = HelloRequest::from_offer(extended, FeatureSet::EMPTY).unwrap();
    let ordinary = negotiate_hello(request, base).unwrap();
    let negotiated = negotiate_hello(request, extended).unwrap();
    assert!(!ordinary.supports_extension_negotiation());
    assert!(negotiated.supports_extension_negotiation());
    assert_eq!(ordinary.features(), negotiated.features());
    assert!(HelloRequest::from_offer(extended, FeatureSet::from_bits(1 << 63)).is_err());
}

#[test]
fn login_capabilities_are_selected_from_both_offers() {
    let definition = login::DEFINITION;
    let all = definition.defined_features();
    let lifetime = LoginFeatures::MANAGED_LIFETIME;
    let terminal = LoginFeatures::TERMINAL_ENVIRONMENT;
    let implemented = lifetime.union(terminal);
    let request = |supported: LoginFeatures, required: LoginFeatures| {
        definition
            .offer(supported.capabilities(), required.into_wire())
            .unwrap()
    };
    let plain = request(implemented, LoginFeatures::EMPTY);
    let base = FeatureSet::WORKER_PIDFD.union(FeatureSet::MANAGED_EXECUTION);
    let selected = |features| {
        Selection::Selected(NegotiatedExtension {
            id: definition.id(),
            features,
        })
    };

    let unknown_bit = ExtensionFeatures::from_bits(1 << 9);
    assert!(definition.capabilities(unknown_bit).is_err());
    assert!(definition
        .offer(
            COMMAND_EXTENSION
                .capabilities(COMMAND_EXTENSION.defined_features())
                .unwrap(),
            ExtensionFeatures::EMPTY,
        )
        .is_err());
    let mut future_offer = plain;
    future_offer.supported = all.union(unknown_bit);
    assert_eq!(
        future_offer.select(base, Some(all.union(unknown_bit))),
        selected(all)
    );
    assert_eq!(
        plain.select(base, Some(lifetime.into_wire())),
        selected(lifetime.into_wire())
    );
    assert_eq!(
        request(lifetime, LoginFeatures::EMPTY).select(base, Some(all)),
        selected(lifetime.into_wire())
    );
    assert_eq!(
        plain.select(FeatureSet::WORKER_PIDFD, Some(all)),
        Selection::Unavailable(ExtensionUnavailable::MissingDependencies)
    );
    let terminal = request(implemented, terminal);
    assert_eq!(
        terminal.select(base, Some(lifetime.into_wire())),
        Selection::Unavailable(ExtensionUnavailable::MissingFeatures)
    );
    assert_eq!(
        terminal.select(base, None),
        Selection::Unavailable(ExtensionUnavailable::Disabled)
    );
    let mut unknown = terminal;
    unknown.id = ExtensionId(200);
    assert_eq!(
        unknown.select(base, None),
        Selection::Unavailable(ExtensionUnavailable::Unsupported)
    );
}

#[test]
fn shell_prepare_requires_its_own_features_for_command_and_environment() {
    let definition = shell::DEFINITION;
    let lifetime = ShellFeatures::MANAGED_LIFETIME;
    let supported = lifetime
        .union(ShellFeatures::COMMAND)
        .union(ShellFeatures::ENVIRONMENT);
    let size = TerminalSize::new(80, 24).unwrap();
    let plain =
        PrepareRequest::managed_shell("alice", None, ProcessEnvironment::default(), size).unwrap();
    let command = PrepareRequest::managed_shell(
        "alice",
        Some(ShellCommand::new("/bin/sh", &["guest-sh", "-i"]).unwrap()),
        ProcessEnvironment::new([("COLORTERM", "truecolor")]).unwrap(),
        size,
    )
    .unwrap();
    let plain_offer = definition
        .offer_for_prepare(supported.capabilities(), &plain)
        .unwrap();
    let command_offer = definition
        .offer_for_prepare(supported.capabilities(), &command)
        .unwrap();
    assert_eq!(plain_offer.required(), lifetime.into_wire());
    assert_eq!(command_offer.required(), supported.into_wire());

    let base = FeatureSet::WORKER_PIDFD;
    assert_eq!(
        plain_offer.select(base, Some(supported.into_wire())),
        Selection::Unavailable(ExtensionUnavailable::MissingDependencies)
    );
    let base = base.union(FeatureSet::MANAGED_EXECUTION);
    let without_environment = lifetime.union(ShellFeatures::COMMAND);
    assert_eq!(
        command_offer.select(base, Some(without_environment.into_wire())),
        Selection::Unavailable(ExtensionUnavailable::MissingFeatures)
    );
    let Selection::Selected(selected) =
        plain_offer.select(base, Some(without_environment.into_wire()))
    else {
        panic!("plain shell requires neither command nor environment");
    };
    let mut wire = WireSessionState::after_hello(1);
    assert!(!wire.allows_prepare(&plain));
    wire.select_extension(2, selected).unwrap();
    assert!(wire.allows_prepare(&plain));
    assert!(!wire.allows_prepare(&command));
    assert_eq!(LoginFeatures::selected(selected), None);
}

#[test]
fn extension_features_can_combine_multiple_optional_base_capabilities() {
    const COMBINED: FeatureSet = FeatureSet::MANAGED_EXECUTION.union(FeatureSet::EXECUTION_TIMEOUT);
    let definition = ExtensionDefinition {
        features: &[
            ExtensionFeature {
                feature: COMMAND_CORE,
                requires_base: FeatureSet::EMPTY,
            },
            ExtensionFeature {
                feature: COMMAND_TIMED,
                requires_base: COMBINED,
            },
        ],
        ..COMMAND_EXTENSION
    };
    let common = definition.defined_features();
    for base in [
        FeatureSet::EMPTY,
        FeatureSet::MANAGED_EXECUTION,
        FeatureSet::EXECUTION_TIMEOUT,
    ] {
        let Selection::Selected(selection) =
            definition.select_features(base, common, ExtensionFeatures::EMPTY)
        else {
            panic!("independent core must remain available");
        };
        assert_eq!(selection.features(), COMMAND_CORE);
        assert_eq!(
            definition.select_features(base, common, COMMAND_TIMED),
            Selection::Unavailable(ExtensionUnavailable::MissingDependencies)
        );
    }
    let Selection::Selected(selection) =
        definition.select_features(COMBINED, common, COMMAND_TIMED)
    else {
        panic!("both dependencies are available");
    };
    assert_eq!(selection.features(), common);
}

#[test]
fn missing_base_dependencies_exclude_only_the_features_that_need_them() {
    let common = COMMAND_EXTENSION.defined_features();
    let selected = |features| {
        Selection::Selected(NegotiatedExtension {
            id: COMMAND_EXTENSION_ID,
            features,
        })
    };
    assert_eq!(
        COMMAND_EXTENSION.select_features(FeatureSet::EMPTY, common, ExtensionFeatures::EMPTY),
        selected(COMMAND_CORE)
    );
    assert_eq!(
        COMMAND_EXTENSION.select_features(FeatureSet::EMPTY, common, COMMAND_TIMED),
        Selection::Unavailable(ExtensionUnavailable::MissingDependencies)
    );
    assert_eq!(
        COMMAND_EXTENSION.select_features(FeatureSet::EXECUTION_TIMEOUT, common, COMMAND_TIMED),
        selected(common)
    );
}

#[test]
fn independent_extension_admits_command_prepare_without_managed_execution() {
    let offer = HelloOffer {
        supported_features: FeatureSet::WORKER_PIDFD,
        ..HelloOffer::local(ControlLimits::CURRENT)
    }
    .with_extension_negotiation();
    let hello = HelloRequest::from_offer(offer, FeatureSet::WORKER_PIDFD).unwrap();
    let protocol = negotiate_hello(hello, offer).unwrap();
    assert_eq!(protocol.features(), FeatureSet::WORKER_PIDFD);

    let command = PrepareRequest::new(
        "alice",
        ExecutionKind::Piped,
        GuestProcess::Command(CommandArgv::new(&["/bin/true"]).unwrap()),
        ProcessEnvironment::default(),
        None,
    )
    .unwrap();
    let supported = COMMAND_EXTENSION
        .capabilities(COMMAND_EXTENSION.defined_features())
        .unwrap();
    let mut host = WireSessionState::after_hello(1);
    let mut guest = host;
    let selection_request = COMMAND_EXTENSION
        .offer_for_prepare(supported, &command)
        .unwrap()
        .request(host.next_extension_request_id().unwrap());
    let (header, payload) = selection_request.encode(protocol).unwrap();
    let request =
        ExtensionRequest::decode(protocol, header, &payload, guest.last_request_id()).unwrap();
    assert!(request
        .encode_selection(
            protocol,
            Some(LoginFeatures::MANAGED_LIFETIME.capabilities()),
        )
        .is_err());
    let (selection, header, payload) = request.encode_selection(protocol, Some(supported)).unwrap();
    let Selection::Selected(extension) = selection else {
        panic!("independent extension was declined: {selection:?}");
    };
    assert_eq!(extension.features(), COMMAND_CORE);
    assert_eq!(LoginFeatures::selected(extension), None);
    assert_eq!(
        selection_request.decode_selection(protocol, header, &payload),
        Ok(selection)
    );
    guest
        .select_extension(request.request_id(), extension)
        .unwrap();
    host.select_extension(selection_request.request_id(), extension)
        .unwrap();

    let broker = BrokerId::new([1; 16]);
    assert!(host.allows_prepare(&command));
    let prepare = PrepareRequestFrame::new(3, broker, command);
    let mut bytes = [0; 4096];
    let length = protocol.encode_prepare_frame(&prepare, &mut bytes).unwrap();
    let frame = ControlFrame::decode(&bytes[..length]).unwrap();
    let decoded = protocol
        .decode_prepare_frame(
            frame.header(),
            frame.payload(),
            0,
            broker,
            &mut [0; MAX_PREPARE_UNESCAPE_BYTES],
        )
        .unwrap();
    assert!(guest.allows_prepare(decoded.request()));
    guest
        .request(decoded.request_id(), GuestOperation::Prepare)
        .unwrap();

    let login_request = PrepareRequest::managed_login(
        ProcessEnvironment::default(),
        TerminalSize::new(80, 24).unwrap(),
    )
    .unwrap();
    assert!(!host.allows_prepare(&login_request));
    let login_frame = PrepareRequestFrame::new(3, broker, login_request.clone());
    assert_eq!(
        protocol.encode_prepare_frame(&login_frame, &mut [0; 4096]),
        Err(PrepareFrameError::Payload(
            PayloadCodecError::InvalidRequest
        )),
    );
    let login_features = LoginFeatures::MANAGED_LIFETIME
        .union(LoginFeatures::TERMINAL_ENVIRONMENT)
        .capabilities();
    let login = login::DEFINITION
        .offer_for_prepare(login_features, &login_request)
        .unwrap()
        .request(2);
    let (selection, header, payload) = login
        .encode_selection(protocol, Some(login_features))
        .unwrap();
    assert_eq!(
        selection,
        Selection::Unavailable(ExtensionUnavailable::MissingDependencies)
    );
    assert_eq!(
        login.decode_selection(protocol, header, &payload),
        Ok(selection)
    );
}

#[test]
fn selection_correlates_both_replies_and_the_following_prepare() {
    let offer = HelloOffer::local(ControlLimits::CURRENT).with_extension_negotiation();
    let hello = HelloRequest::from_offer(offer, FeatureSet::EMPTY).unwrap();
    let protocol = negotiate_hello(hello, offer).unwrap();
    let request = login::DEFINITION
        .offer(
            LoginFeatures::MANAGED_LIFETIME
                .union(LoginFeatures::TERMINAL_ENVIRONMENT)
                .capabilities(),
            ExtensionFeatures::EMPTY,
        )
        .unwrap()
        .request(2);
    let (header, payload) = request.encode(protocol).unwrap();
    assert_eq!(
        ExtensionRequest::decode(protocol, header, &payload, 1),
        Ok(request)
    );
    assert!(ExtensionRequest::decode(protocol, header, &payload, 2).is_err());

    let (selection, header, mut payload) = request
        .encode_selection(
            protocol,
            Some(LoginFeatures::MANAGED_LIFETIME.capabilities()),
        )
        .unwrap();
    let Selection::Selected(selected) = selection else {
        panic!("{selection:?}");
    };
    assert_eq!(
        request.decode_selection(protocol, header, &payload),
        Ok(selection)
    );
    for (offset, byte) in [
        (0, 99),
        (11, login::DEFINITION.defined_features().bits() as u8),
        (2, ExtensionUnavailable::Disabled as u8),
    ] {
        let original = core::mem::replace(&mut payload[offset], byte);
        assert!(request
            .decode_selection(protocol, header, &payload)
            .is_err());
        payload[offset] = original;
    }

    let mut wire = WireSessionState::after_hello(1);
    let size = crate::TerminalSize::new(80, 24).unwrap();
    let login = crate::PrepareRequest::managed_login(
        crate::ProcessEnvironment::new([("TERM", "vt100")]).unwrap(),
        size,
    )
    .unwrap();
    let plain_login =
        crate::PrepareRequest::managed_login(crate::ProcessEnvironment::default(), size).unwrap();
    let shell = crate::PrepareRequest::new(
        "alice",
        crate::ExecutionKind::Terminal,
        crate::GuestProcess::LoginShell,
        crate::ProcessEnvironment::default(),
        login.initial_size(),
    )
    .unwrap();
    assert!(wire.allows_prepare(&shell));
    assert!(!wire.allows_prepare(&login));
    assert_eq!(wire.next_extension_request_id(), Ok(2));
    wire.select_extension(2, selected).unwrap();
    assert_eq!(wire.extension(), Some(selected));
    assert!(!wire.allows_prepare(&shell));
    assert!(wire.allows_prepare(&plain_login));
    assert!(!wire.allows_prepare(&login));
    assert!(wire.request(2, GuestOperation::Prepare).is_err());
    assert!(wire.select_extension(3, selected).is_err());
    assert!(wire.request(3, GuestOperation::Prepare).is_ok());
}

#[test]
fn managed_login_prepare_rejects_environment_for_privileged_programs() {
    use crate::{PrepareRequest, ProcessEnvironment, TerminalSize};
    let size = TerminalSize::new(80, 24).unwrap();
    assert!(PrepareRequest::managed_login(
        ProcessEnvironment::new([("LOGIN_PRE_SUID_SCRIPT", "/bin/true")]).unwrap(),
        size
    )
    .is_err());
}
