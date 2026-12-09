use lasper_guest_protocol::managed::{
    CommandPreview, ExecutionTimeout, Inspection, Launch, Status, Tree, INSPECTION_PREFIX_BYTES,
};
use lasper_guest_protocol::{CommandArgv, ExitReason, PreparationId};

fn status() -> Status {
    Status {
        preparation: PreparationId::new([7; 16]),
        launch: Launch::Started,
        primary: None,
        tree: Tree::Active,
        reason: None,
    }
}

#[test]
fn inspection_round_trips_with_and_without_command_preview() {
    let argv = CommandArgv::new(&["/bin/sleep", "120"]).unwrap();
    let command = CommandPreview::from_argv(&argv).unwrap();

    for inspection in [
        Inspection {
            status: status(),
            command: None,
            execution_timeout: ExecutionTimeout::NotStarted,
        },
        Inspection {
            status: Status {
                reason: Some(ExitReason::ExecutionTimedOut),
                ..status()
            },
            command: Some(command),
            execution_timeout: ExecutionTimeout::AfterMillis(180_000),
        },
    ] {
        let mut bytes = [0; lasper_guest_protocol::managed::INSPECTION_MAX_BYTES];
        let length = inspection.encode_into(&mut bytes).unwrap();
        assert_eq!(length, inspection.encoded_len());
        assert_eq!(
            Inspection::encoded_len_from_prefix(&bytes[..INSPECTION_PREFIX_BYTES]),
            Some(length)
        );
        assert_eq!(Inspection::decode(&bytes[..length]), Some(inspection));
        assert_eq!(inspection.encode_into(&mut bytes[..length - 1]), None);
    }
}

#[test]
fn inspection_rejects_invalid_prefixes_and_trailing_bytes() {
    let inspection = Inspection {
        status: status(),
        command: None,
        execution_timeout: ExecutionTimeout::Unbounded,
    };
    let mut bytes = [0; lasper_guest_protocol::managed::INSPECTION_MAX_BYTES];
    let length = inspection.encode_into(&mut bytes).unwrap();

    let mut invalid = bytes;
    invalid[27..29].copy_from_slice(&u16::MAX.to_le_bytes());
    assert_eq!(
        Inspection::encoded_len_from_prefix(&invalid[..INSPECTION_PREFIX_BYTES]),
        None
    );

    let mut invalid = bytes;
    invalid[29] = 1;
    assert_eq!(
        Inspection::encoded_len_from_prefix(&invalid[..INSPECTION_PREFIX_BYTES]),
        None
    );

    assert_eq!(Inspection::decode(&bytes[..length + 1]), None);
    let mut invalid_timeout = bytes;
    invalid_timeout[length - 9] = 3;
    assert_eq!(Inspection::decode(&invalid_timeout[..length]), None);
}
