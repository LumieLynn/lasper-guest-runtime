use super::*;
use lasper_guest_host_transport::{
    ExtensionExchangeError, PrepareError, RequestError, TerminalSize,
};

fn shell_spec(program: ShellProgram) -> ShellSpec {
    ShellSpec {
        user: "alice".into(),
        program,
        size: TerminalSize::new(80, 24).unwrap(),
        environment: BTreeMap::from([
            ("TERM".into(), "vt100".into()),
            ("MESSAGE".into(), "a=b".into()),
        ]),
    }
}

#[test]
fn unavailable_extension_falls_back_to_the_same_account_shell() {
    let spec = shell_spec(ShellProgram::AccountShell);
    for reason in [
        ExtensionUnavailable::NegotiationUnsupported,
        ExtensionUnavailable::Unsupported,
        ExtensionUnavailable::Disabled,
        ExtensionUnavailable::MissingDependencies,
        ExtensionUnavailable::MissingFeatures,
    ] {
        let (reported, attached) = attached_shell_fallback(
            spec.clone(),
            ManagedTerminalPrepareError::Unavailable(reason),
        )
        .unwrap();
        assert_eq!(reported, reason);
        assert_eq!(attached.user, spec.user);
        assert_eq!(attached.environment, spec.environment);
        assert!(matches!(attached.program, Program::LoginShell));
        assert!(matches!(attached.stdio, Stdio::Terminal { size } if size == spec.size));
    }
}

#[test]
fn attached_fallback_preserves_the_explicit_command_and_environment() {
    let argv = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "printf '%s' \"$MESSAGE\"".to_owned(),
    ];
    let spec = shell_spec(ShellProgram::Command {
        executable: argv[0].clone(),
        argv: argv.clone(),
    });
    let (_, attached) = attached_shell_fallback(
        spec.clone(),
        ManagedTerminalPrepareError::Unavailable(ExtensionUnavailable::Disabled),
    )
    .unwrap();
    assert_eq!(attached.user, spec.user);
    assert_eq!(attached.environment, spec.environment);
    assert!(matches!(attached.program, Program::Argv(args) if args == argv));
    assert!(matches!(attached.stdio, Stdio::Terminal { size } if size == spec.size));
}

#[test]
fn a_failed_exchange_or_preparation_does_not_fall_back() {
    let spec = shell_spec(ShellProgram::AccountShell);
    assert!(matches!(
        attached_shell_fallback(
            spec.clone(),
            ManagedTerminalPrepareError::Negotiation(ExtensionExchangeError::Deadline),
        ),
        Err(ManagedTerminalPrepareError::Negotiation(
            ExtensionExchangeError::Deadline
        ))
    ));
    assert!(matches!(
        attached_shell_fallback(
            spec,
            ManagedTerminalPrepareError::Prepare(PrepareError::InvalidRequest(
                RequestError::invalid("user", "invalid user"),
            )),
        ),
        Err(ManagedTerminalPrepareError::Prepare(PrepareError::InvalidRequest(error)))
            if error.field == "user"
    ));
}
