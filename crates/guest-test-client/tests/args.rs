use super::*;
fn parse(args: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(std::iter::once("lasper-guest-test-client").chain(args.iter().copied()))
}

fn process(args: Args) -> (Target, Process) {
    let Args { target, invocation } = args;
    match invocation {
        Invocation::Process(process) => (target, process),
        Invocation::Login | Invocation::Management(_) => panic!("expected process invocation"),
    }
}

#[test]
fn command_arguments_are_not_reparsed() {
    let (_, process) = process(
        parse(&[
            "exec",
            "--machine",
            "demo",
            "--",
            "/bin/bash",
            "-c",
            "printf '%s' \"$1\"",
            "--user",
        ])
        .unwrap(),
    );
    assert_eq!(
        process.program,
        Program::Argv(vec![
            "/bin/bash".into(),
            "-c".into(),
            "printf '%s' \"$1\"".into(),
            "--user".into(),
        ])
    );
    assert_eq!(process.user, "root");
    assert_eq!(process.stdio, Stdio::Piped);
    assert_eq!(process.execution_timeout, None);
}

#[test]
fn account_shell_is_interactive_without_a_command() {
    let (_, process) = process(parse(&["shell", "--machine", "demo", "--user", "alice"]).unwrap());
    assert_eq!(process.program, Program::LoginShell);
    assert_eq!(process.stdio, Stdio::Terminal);
    assert_eq!(process.user, "alice");
    assert_eq!(process.execution_timeout, None);
}

#[test]
fn login_is_a_separate_invocation_without_a_guest_account_argument() {
    let args = parse(&["login", "--machine", "demo", "--socket", "/run/custom.sock"]).unwrap();
    assert_eq!(args.invocation, Invocation::Login);
    assert_eq!(args.target.machine, "demo");
    assert_eq!(args.target.socket, "/run/custom.sock");
    assert!(parse(&["login", "--machine", "demo", "--user", "alice"]).is_err());
    assert!(parse(&["login", "--machine", "demo", "--", "/bin/sh"]).is_err());
}

#[test]
fn exec_accepts_a_positive_timeout_with_or_without_a_pty() {
    for tty in [false, true] {
        let mut arguments = vec!["exec", "--machine", "demo", "--timeout", "180"];
        if tty {
            arguments.push("--tty");
        }
        arguments.extend(["--", "/bin/sleep", "120"]);
        let (_, process) = process(parse(&arguments).unwrap());
        assert_eq!(process.execution_timeout, Some(Duration::from_secs(180)));
        assert_eq!(
            process.stdio,
            if tty { Stdio::Terminal } else { Stdio::Piped }
        );
    }
}

#[test]
fn exec_rejects_invalid_or_excessive_timeouts() {
    let above_maximum = (StartOptions::MAX_EXECUTION_TIMEOUT.as_secs() + 1).to_string();
    for value in [
        "0",
        "-1",
        "1.5",
        above_maximum.as_str(),
        "18446744073709551",
        "18446744073709552",
        "18446744073709551616",
    ] {
        assert!(
            parse(&[
                "exec",
                "--machine",
                "demo",
                "--timeout",
                value,
                "--",
                "/bin/true"
            ])
            .is_err(),
            "{value}"
        );
    }
}

#[test]
fn exec_accepts_the_largest_whole_second_timeout() {
    let maximum = StartOptions::MAX_EXECUTION_TIMEOUT.as_secs();
    let (_, process) = process(
        parse(&[
            "exec",
            "--machine",
            "demo",
            "--timeout",
            &maximum.to_string(),
            "--",
            "/bin/true",
        ])
        .unwrap(),
    );
    assert_eq!(
        process.execution_timeout,
        Some(Duration::from_secs(maximum))
    );
}

#[test]
fn rejects_incomplete_or_ambiguous_invocations() {
    for args in [
        vec!["exec", "--machine", "demo"],
        vec!["exec", "--machine", "demo", "--", "bash"],
        vec!["shell", "--machine", "demo", "--", "/bin/sh"],
        vec!["shell", "--machine", "demo", "--machine", "other"],
        vec!["shell", "--machine"],
        vec!["shell", "--machine", ""],
        vec!["shell", "--machine", "demo", "--user", ""],
        vec!["shell", "--machine", "demo", "--socket", "relative.sock"],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
}

#[test]
fn help_is_available_for_root_and_subcommands() {
    for args in [
        &["--help"][..],
        &["-h"][..],
        &["exec", "--help"][..],
        &["shell", "-h"][..],
        &["login", "--help"][..],
        &["help", "exec"][..],
    ] {
        let error = parse(args).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DisplayHelp);
        assert!(error.to_string().contains("Usage:"));
        assert!(!error.use_stderr());
    }
}

#[test]
fn guest_help_arguments_are_not_client_help() {
    let (_, process) = process(
        parse(&[
            "exec",
            "--machine",
            "demo",
            "--",
            "/bin/sh",
            "--help",
            "--user",
            "other",
            "--timeout",
            "0",
        ])
        .unwrap(),
    );
    assert_eq!(process.user, "root");
    assert_eq!(
        process.program,
        Program::Argv(vec![
            "/bin/sh".into(),
            "--help".into(),
            "--user".into(),
            "other".into(),
            "--timeout".into(),
            "0".into(),
        ])
    );
    assert_eq!(process.execution_timeout, None);
}

#[test]
fn detached_commands_and_management_parse_separately() {
    let (_, process) =
        process(parse(&["exec", "--machine", "demo", "-d", "--", "/bin/true"]).unwrap());
    assert_eq!(process.stdio, Stdio::Detached);
    assert!(parse(&[
        "exec",
        "--machine",
        "demo",
        "-d",
        "--tty",
        "--",
        "/bin/true"
    ])
    .is_err());
    let id = "12".repeat(32);
    let stop = parse(&["session", "--machine", "demo", "stop", &id]).unwrap();
    assert_eq!(
        stop.invocation,
        Invocation::Management(Management::Stop {
            id: id.parse().unwrap(),
        })
    );
    assert!(parse(&["session", "--machine", "demo", "inspect", "invalid"]).is_err());
}
