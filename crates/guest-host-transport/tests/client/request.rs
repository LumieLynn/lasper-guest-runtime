use super::*;
use lasper_guest_protocol::{ExecutionKind, GuestProcess};
use std::collections::BTreeMap;

#[test]
fn process_spec_maps_to_the_prepare_request() {
    let size = crate::TerminalSize::new(100, 40).unwrap();
    let spec = ProcessSpec {
        user: "alice".into(),
        program: Program::Argv(vec!["/usr/bin/printf".into(), "hello".into()]),
        stdio: Stdio::Terminal { size },
        environment: BTreeMap::from([("LANG".into(), "C.UTF-8".into())]),
    };
    let request = to_prepare_request(&spec).unwrap();

    assert_eq!(request.user(), Some("alice"));
    assert_eq!(request.execution(), ExecutionKind::Terminal);
    assert_eq!(request.initial_size(), Some(size));
    assert!(matches!(request.process(), GuestProcess::Command(argv) if argv.argument_count() == 1));
}

#[test]
fn invalid_argv_is_reported_at_the_process_api_boundary() {
    let error = to_prepare_request(&ProcessSpec {
        user: "alice".into(),
        program: Program::Argv(vec!["printf".into()]),
        stdio: Stdio::Piped,
        environment: BTreeMap::new(),
    })
    .unwrap_err();

    assert_eq!(error.field, "program.argv");
}
