use lasper_guest_protocol::managed::{
    CommandPreview, ExecutionTimeout, Inspection, InspectionDetails, Launch, ManagedKind, Status,
    Tree, STATUS_BYTES,
};
use lasper_guest_protocol::{CommandArgv, ExitReason, PreparationId};

fn status() -> Status {
    Status {
        preparation: PreparationId::new([7; 16]),
        kind: ManagedKind::DetachedCommand,
        launch: Launch::Started,
        primary: None,
        tree: Tree::Active,
        reason: None,
    }
}

#[test]
fn inspection_round_trips_both_execution_kinds() {
    let argv = CommandArgv::new(&["/bin/sleep", "120"]).unwrap();
    let command = CommandPreview::from_argv(&argv).unwrap();
    let login_status = Status {
        kind: ManagedKind::LoginSession,
        ..status()
    };

    for inspection in [
        Inspection {
            status: status(),
            details: InspectionDetails::DetachedCommand {
                command: None,
                execution_timeout: ExecutionTimeout::NotStarted,
            },
        },
        Inspection {
            status: Status {
                reason: Some(ExitReason::ExecutionTimedOut),
                ..status()
            },
            details: InspectionDetails::DetachedCommand {
                command: Some(command),
                execution_timeout: ExecutionTimeout::AfterMillis(180_000),
            },
        },
        Inspection {
            status: login_status,
            details: InspectionDetails::LoginSession,
        },
    ] {
        let mut bytes = [0; lasper_guest_protocol::managed::INSPECTION_MAX_BYTES];
        let length = inspection.encode_into(&mut bytes).unwrap();
        assert_eq!(length, inspection.encoded_len());
        assert_eq!(
            Inspection::encoded_len_from_prefix(
                &bytes[..Inspection::prefix_len(inspection.status.kind)]
            ),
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
        details: InspectionDetails::DetachedCommand {
            command: None,
            execution_timeout: ExecutionTimeout::Unbounded,
        },
    };
    let mut bytes = [0; lasper_guest_protocol::managed::INSPECTION_MAX_BYTES];
    let length = inspection.encode_into(&mut bytes).unwrap();
    let prefix = Inspection::prefix_len(ManagedKind::DetachedCommand);

    let mut invalid = bytes;
    invalid[27..29].copy_from_slice(&u16::MAX.to_le_bytes());
    assert_eq!(
        Inspection::encoded_len_from_prefix(&invalid[..prefix]),
        None
    );

    let mut invalid = bytes;
    invalid[29] = 1;
    assert_eq!(
        Inspection::encoded_len_from_prefix(&invalid[..prefix]),
        None
    );

    assert_eq!(Inspection::decode(&bytes[..length + 1]), None);
    let mut invalid_timeout = bytes;
    invalid_timeout[length - 9] = 3;
    assert_eq!(Inspection::decode(&invalid_timeout[..length]), None);
}

#[test]
fn login_inspection_consists_of_the_status_only() {
    let details = InspectionDetails::LoginSession;
    let mut bytes = [0; lasper_guest_protocol::managed::INSPECTION_MAX_BYTES];
    assert_eq!(
        Inspection {
            status: status(),
            details
        }
        .encode_into(&mut bytes),
        None
    );

    let length = Inspection {
        status: Status {
            kind: ManagedKind::LoginSession,
            ..status()
        },
        details,
    }
    .encode_into(&mut bytes)
    .unwrap();
    assert_eq!(length, STATUS_BYTES);
    assert_eq!(Inspection::decode(&bytes[..length + 1]), None);
}
