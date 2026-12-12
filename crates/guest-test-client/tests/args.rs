use super::*;
fn parse(args: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(std::iter::once("lasper-guest-test-client").chain(args.iter().copied()))
}

fn process(args: Args) -> (Target, Process) {
    let Args { target, invocation } = args;
    match invocation {
        Invocation::Process(process) => (target, process),
        other => panic!("expected process invocation, got {other:?}"),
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
fn attached_shell_is_interactive_without_a_command() {
    let (_, process) =
        process(parse(&["shell-attached", "--machine", "demo", "--user", "alice"]).unwrap());
    assert_eq!(process.program, Program::LoginShell);
    assert_eq!(process.stdio, Stdio::Terminal);
    assert_eq!(process.user, "alice");
    assert_eq!(process.execution_timeout, None);
}

#[test]
fn attached_shell_passes_environment_to_the_process_request() {
    let (_, process) = process(
        parse(&[
            "shell-attached",
            "--machine",
            "demo",
            "--user",
            "alice",
            "-E",
            "TERM=xterm",
            "--env",
            "MESSAGE=a=b",
            "-E",
            "TERM=vt100",
            "-E",
            "EMPTY=",
        ])
        .unwrap(),
    );
    let size = lasper_guest_host_transport::TerminalSize::new(80, 24).unwrap();
    let spec = crate::attached_process_spec(process, Some(size)).unwrap();
    assert_eq!(spec.user, "alice");
    assert!(matches!(
        spec.program,
        lasper_guest_host_transport::Program::LoginShell
    ));
    assert!(
        matches!(spec.stdio, lasper_guest_host_transport::Stdio::Terminal { size: actual } if actual == size)
    );
    assert_eq!(spec.environment["TERM"], "vt100");
    assert_eq!(spec.environment["MESSAGE"], "a=b");
    assert_eq!(spec.environment["EMPTY"], "");
}

#[test]
fn shell_selects_the_account_shell_unless_a_command_is_given() {
    let args = parse(&["shell", "--machine", "demo", "--user", "alice"]).unwrap();
    assert_eq!(
        args.invocation,
        Invocation::Shell {
            user: "alice".into(),
            program: ShellProgram::AccountShell,
            environment: BTreeMap::new(),
        }
    );
}

#[test]
fn shell_keeps_guest_argv_separate_from_the_requested_environment() {
    let args = parse(&[
        "shell",
        "--machine",
        "demo",
        "--user",
        "alice",
        "-E",
        "TERM=xterm",
        "--env",
        "MESSAGE=a=b",
        "-E",
        "TERM=vt100",
        "--",
        "/bin/sh",
        "--help",
    ])
    .unwrap();
    assert_eq!(
        args.invocation,
        Invocation::Shell {
            user: "alice".into(),
            program: ShellProgram::Command {
                executable: "/bin/sh".into(),
                argv: vec!["/bin/sh".into(), "--help".into()],
            },
            environment: BTreeMap::from([
                ("TERM".into(), "vt100".into()),
                ("MESSAGE".into(), "a=b".into()),
            ]),
        }
    );
}

#[test]
fn login_is_a_separate_invocation_without_a_guest_account_argument() {
    let args = parse(&["login", "--machine", "demo", "--socket", "/run/custom.sock"]).unwrap();
    assert_eq!(args.invocation, Invocation::Login);
    assert_eq!(args.target.machine, "demo");
    assert_eq!(args.target.socket, "/run/custom.sock");
    assert!(parse(&["login", "--machine", "demo", "--user", "alice"]).is_err());
    assert!(parse(&["login", "--machine", "demo", "-E", "TERM=xterm"]).is_err());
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
        vec!["shell", "--machine", "demo", "--", "sh"],
        vec!["shell", "--machine", "demo", "-E", "TERM"],
        vec!["shell-attached", "--machine", "demo", "-E", "TERM"],
        vec!["shell-attached", "--machine", "demo", "-E", "=value"],
        vec!["shell-attached", "--machine", "demo", "--", "/bin/sh"],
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
        &["shell-attached", "--help"][..],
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
fn shell_and_login_help_use_the_same_compact_option_layout() {
    for (command, takes_environment) in
        [("shell", true), ("shell-attached", true), ("login", false)]
    {
        let help = parse(&[command, "--help"]).unwrap_err().to_string();
        assert_eq!(help, parse(&[command, "-h"]).unwrap_err().to_string());
        assert!(!help.contains("[default:"), "{help}");
        assert!(
            help.lines().any(|line| {
                line.trim_start().starts_with("--socket <PATH>")
                    && line.contains("Override the broker socket")
            }),
            "{help}"
        );
        assert_eq!(help.contains("-E, --env <NAME=VALUE>"), takes_environment);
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
