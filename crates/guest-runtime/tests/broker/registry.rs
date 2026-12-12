use super::*;
use lasper_guest_protocol::managed::{
    ExecutionTimeout, Launch, ManagedKind, COMMAND_PREVIEW_BYTES, EXECUTION_TIMEOUT_BYTES,
    STATUS_BYTES,
};

fn guardian(number: u8, tree: Tree) -> Guardian {
    Guardian {
        pid: i32::from(number),
        pidfd: None,
        channel: None,
        poll_index: None,
        execution: Some(ManagedStatus {
            status: Status {
                preparation: PreparationId::new([number; 16]),
                kind: ManagedKind::DetachedCommand,
                launch: Launch::Started,
                primary: None,
                tree,
                reason: None,
            },
            timeout: ExecutionTimeout::NotStarted,
        }),
        command_received: false,
        stop_pending: false,
        registration_pending: false,
    }
}

fn preview() -> lasper_guest_protocol::managed::CommandPreview {
    let argv = lasper_guest_protocol::CommandArgv::new(&["/bin/true"]).unwrap();
    lasper_guest_protocol::managed::CommandPreview::from_argv(&argv).unwrap()
}

#[test]
fn list_filters_active_and_retained_records_by_client_support() {
    let mut registry = Registry::new();
    registry.guardians.reserve_capacity(3).unwrap();
    let mut shell = guardian(1, Tree::Complete);
    shell.execution.as_mut().unwrap().status.kind = ManagedKind::ShellSession;
    registry.guardians.push(shell);
    registry.guardians.push(guardian(2, Tree::Active));
    let mut login = guardian(3, Tree::Active);
    login.execution.as_mut().unwrap().status.kind = ManagedKind::LoginSession;
    registry.guardians.push(login);
    for retained in [false, true] {
        if retained {
            assert!(registry.reaped(1));
        }
        let mut visible = registry.list(ManagedKinds::LEGACY);
        assert_eq!(visible.next().unwrap().kind, ManagedKind::DetachedCommand);
        assert_eq!(visible.next().unwrap().kind, ManagedKind::LoginSession);
        assert!(visible.next().is_none());
        assert_eq!(registry.list(ManagedKinds::SUPPORTED).count(), 3);
        let shell_only = ManagedKinds::EMPTY.with(ManagedKind::ShellSession);
        assert_eq!(registry.list(shell_only).count(), 1);
    }
}

#[test]
fn unsupported_kinds_cannot_be_stopped() {
    let mut registry = Registry::new();
    registry.guardians.reserve_capacity(1).unwrap();
    let mut child = guardian(1, Tree::Active);
    child.execution.as_mut().unwrap().status.kind = ManagedKind::ShellSession;
    registry.guardians.push(child);
    let id = PreparationId::new([1; 16]);
    assert_eq!(registry.request_stop(id, ManagedKinds::LEGACY), None);
    assert_eq!(registry.inspect(id).unwrap().status.tree, Tree::Active);
    assert!(registry.request_stop(id, ManagedKinds::SUPPORTED).is_some());
}

#[test]
fn list_keeps_active_records_then_the_last_64_reaped() {
    let mut registry = Registry::new();
    registry.guardians.reserve_capacity(2).unwrap();
    registry.guardians.push(guardian(1, Tree::Active));
    registry.remember_command(1, preview());
    assert_eq!(
        registry
            .inspect(PreparationId::new([1; 16]))
            .unwrap()
            .details,
        InspectionDetails::DetachedCommand {
            command: Some(preview()),
            execution_timeout: ExecutionTimeout::NotStarted,
        }
    );
    for number in 2..=67 {
        let mut child = guardian(number, Tree::Complete);
        child.execution.as_mut().unwrap().timeout =
            ExecutionTimeout::AfterMillis(u64::from(number) * 1_000);
        if number == 67 {
            child.execution.as_mut().unwrap().status.reason =
                Some(lasper_guest_protocol::ExitReason::ExecutionTimedOut);
        }
        registry.guardians.push(child);
        registry.remember_command(i32::from(number), preview());
        assert!(registry.reaped(i32::from(number)));
    }

    let mut list = registry.list(ManagedKinds::SUPPORTED);
    assert_eq!(list.next().unwrap().tree, Tree::Active);
    for number in (4..=67).rev() {
        let status = list.next().unwrap();
        assert_eq!(status.preparation, PreparationId::new([number; 16]));
        assert_eq!(status.tree, Tree::Complete);
    }
    assert_eq!(list.next(), None);
    assert_eq!(registry.inspect(PreparationId::new([3; 16])), None);
    assert_eq!(registry.commands.0.len(), RETAINED + 1);
    assert_eq!(
        registry
            .inspect(PreparationId::new([1; 16]))
            .unwrap()
            .details,
        InspectionDetails::DetachedCommand {
            command: Some(preview()),
            execution_timeout: ExecutionTimeout::NotStarted,
        }
    );
    assert_eq!(
        registry
            .inspect(PreparationId::new([67; 16]))
            .unwrap()
            .details,
        InspectionDetails::DetachedCommand {
            command: Some(preview()),
            execution_timeout: ExecutionTimeout::AfterMillis(67_000),
        }
    );
    assert_eq!(
        registry
            .inspect(PreparationId::new([67; 16]))
            .unwrap()
            .status
            .reason,
        Some(lasper_guest_protocol::ExitReason::ExecutionTimedOut)
    );
}

#[test]
fn registry_does_not_embed_command_preview_storage() {
    assert!(
        core::mem::size_of::<Registry>() < RETAINED * COMMAND_PREVIEW_BYTES,
        "Registry should keep preview buffers in its on-demand command table"
    );
}

#[test]
fn ordinary_execution_retains_status_without_command_storage() {
    let mut registry = Registry::new();
    registry.guardians.reserve_capacity(1).unwrap();
    registry.guardians.push(guardian(1, Tree::Complete));

    assert!(registry.reaped(1));
    assert!(registry.commands.0.is_empty());
    assert_eq!(
        registry
            .inspect(PreparationId::new([1; 16]))
            .unwrap()
            .details,
        InspectionDetails::DetachedCommand {
            command: None,
            execution_timeout: ExecutionTimeout::NotStarted,
        }
    );
}

#[test]
fn reaping_retains_login_status_until_the_slot_is_reused() {
    let (broker, guardian_socket) = crate::linux::seqpacket_pair().unwrap();
    broker.nonblocking().unwrap();
    let mut child = guardian(1, Tree::Complete);
    child.channel = Some(broker);
    let mut execution = child.execution.take().unwrap();
    execution.status.kind = ManagedKind::LoginSession;

    guardian_socket.write_all(&execution.encode()).unwrap();
    drop(guardian_socket);

    let mut registry = Registry::new();
    registry.guardians.reserve_capacity(1).unwrap();
    registry.guardians.push(child);
    assert!(registry.reaped(1));
    assert!(registry.commands.0.is_empty());
    assert_eq!(
        registry
            .inspect(execution.status.preparation)
            .unwrap()
            .details,
        InspectionDetails::LoginSession
    );

    for number in 2..=RETAINED + 1 {
        let number = u8::try_from(number).unwrap();
        registry.guardians.push(guardian(number, Tree::Complete));
        assert!(registry.reaped(i32::from(number)));
    }
    assert_eq!(registry.inspect(execution.status.preparation), None);
    assert!(registry.commands.0.is_empty());
}

#[test]
fn guardian_decodes_status_before_execution_timeout() {
    let (broker, guardian_socket) = crate::linux::seqpacket_pair().unwrap();
    broker.nonblocking().unwrap();
    let mut child = guardian(1, Tree::Active);
    child.channel = Some(broker);
    child.execution = None;

    let status = Status {
        preparation: PreparationId::new([1; 16]),
        kind: ManagedKind::DetachedCommand,
        launch: Launch::Preparing,
        primary: None,
        tree: Tree::Active,
        reason: None,
    };
    let timeout = ExecutionTimeout::AfterMillis(180_500);
    let mut message = [0; 1 + STATUS_BYTES + EXECUTION_TIMEOUT_BYTES];
    message[0] = broker_channel::STATUS;
    message[1..1 + STATUS_BYTES].copy_from_slice(&status.encode());
    message[1 + STATUS_BYTES..].copy_from_slice(&timeout.encode());
    guardian_socket.write_all(&message).unwrap();

    child.advance();

    assert_eq!(
        child.execution.map(|execution| execution.status),
        Some(status)
    );
    assert_eq!(
        child.execution.map(|execution| execution.timeout),
        Some(timeout)
    );
    assert_eq!(ManagedStatus { status, timeout }.encode(), message);
}

#[test]
fn guardian_channel_is_advanced_only_when_its_poll_entry_is_ready() {
    let (broker, guardian_socket) = crate::linux::seqpacket_pair().unwrap();
    broker.nonblocking().unwrap();
    let mut child = guardian(1, Tree::Active);
    child.channel = Some(broker);
    child.execution = None;

    let status = Status {
        preparation: PreparationId::new([1; 16]),
        kind: ManagedKind::DetachedCommand,
        launch: Launch::Preparing,
        primary: None,
        tree: Tree::Active,
        reason: None,
    };
    let timeout = ExecutionTimeout::NotStarted;
    let message = ManagedStatus { status, timeout }.encode();
    guardian_socket.write_all(&message).unwrap();

    let mut registry = Registry::new();
    registry.guardians.reserve_capacity(1).unwrap();
    registry.guardians.push(child);

    let mut fds = MappedVec::new();
    fds.reserve_capacity(2).unwrap();
    fds.push(PollFd::new(-1));
    registry.poll(&mut fds);
    registry.advance(&fds);

    assert!(registry.guardians[0].execution.is_none());

    fds[1].returned = crate::linux::uapi::poll::POLLIN;
    registry.advance(&fds);

    assert!(registry.guardians[0]
        .execution
        .is_some_and(|execution| execution.status == status && execution.timeout == timeout));
}

#[test]
fn stop_state_survives_an_in_flight_active_report() {
    let (broker, guardian_socket) = crate::linux::seqpacket_pair().unwrap();
    broker.nonblocking().unwrap();
    let mut child = guardian(1, Tree::Active);
    child.channel = Some(broker);

    let mut registry = Registry::new();
    registry.guardians.reserve_capacity(1).unwrap();
    registry.guardians.push(child);
    let preparation = PreparationId::new([1; 16]);
    assert_eq!(
        registry
            .request_stop(preparation, ManagedKinds::SUPPORTED)
            .unwrap()
            .tree,
        Tree::Stopping
    );

    let stale = ManagedStatus {
        status: Status {
            preparation,
            kind: ManagedKind::DetachedCommand,
            launch: Launch::Started,
            primary: None,
            tree: Tree::Active,
            reason: None,
        },
        timeout: ExecutionTimeout::NotStarted,
    };
    guardian_socket.write_all(&stale.encode()).unwrap();

    let mut fds = MappedVec::new();
    fds.reserve_capacity(1).unwrap();
    registry.poll(&mut fds);
    fds[0].returned = crate::linux::uapi::poll::POLLIN;
    registry.advance(&fds);

    assert_eq!(
        registry.guardians[0].execution.unwrap().status.tree,
        Tree::Stopping
    );
    let mut message = [0];
    guardian_socket.read(&mut message).unwrap();
    assert_eq!(message[0], broker_channel::STOP);
}
