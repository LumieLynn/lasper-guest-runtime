extern crate std;

use super::super::{prepare, test_fixture as fixture};
use super::*;
use crate::session::{broker_channel, worker::clock_fixture, ExecOutcome, WorkerExit};
use lasper_guest_protocol::extension::{login, Selection};
use lasper_guest_protocol::managed::Launch;
use lasper_guest_protocol::*;
use std::{
    io::Read,
    net::Shutdown,
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Scenario {
    CleanupFinished,
    ClientReadClosed,
    LauncherExited,
    DetachedIdleTerminal,
    LoginReplyPeerClosed,
}

impl Scenario {
    fn managed_login(self) -> bool {
        matches!(
            self,
            Self::LauncherExited | Self::DetachedIdleTerminal | Self::LoginReplyPeerClosed
        )
    }

    fn terminal_handoff(self) -> bool {
        matches!(
            self,
            Self::DetachedIdleTerminal | Self::LoginReplyPeerClosed
        )
    }
}

fn run(context: GuardianContext, scenario: Scenario) -> i32 {
    let run = || -> Result<(), GuardianError> {
        let mut wire = WireSessionState::after_hello(context.hello_request_id());
        let storage = prepare::receive(&context, &mut wire)?.expect("base Prepare");
        let request = storage
            .request_with(context.negotiated_protocol())
            .map_err(GuardianError::PrepareStorage)?;
        let now = linux::monotonic_ms().context("read test preparation clock")?;
        let (preparation, mut guardian) =
            prepare::assign(&context, &request, now, clock_fixture::prepared)?;
        loop {
            let observation = guardian.poll(now)?;
            if observation.phase == SessionPhase::Prepared
                && guardian
                    .deliver_ready(now, &mut IoBudget::new())?
                    .is_ready()
            {
                wire.reply(
                    request.request_id(),
                    GuestOperation::Prepare,
                    WireReply::Ready,
                )
                .map_err(|_| GuardianError::InvalidStatus)?;
                break;
            }
            linux::poll(&mut [], Some(1)).context("wait for test Ready")?;
        }
        let mut driver = ControlLoop {
            context: &context,
            request: &request,
            preparation,
            input: None,
            wire,
            sending_reply: None,
            reported: None,
            terminal_drain: TerminalDrain::Attached,
            prepare_rejected: false,
            failure: None,
        };
        if scenario == Scenario::LauncherExited {
            return launcher_exited(&mut driver, &mut guardian, now);
        }
        let observed_phase = guardian.phase();
        // Reproduce cleanup completing after the iteration's initial poll.
        // No socket input or worker event remains to wake an incorrect wait.
        guardian.force_cleanup(CleanupReason::ClientClosed);
        while guardian.poll(now)?.phase != SessionPhase::Closed {
            linux::poll(&mut [], Some(1)).context("wait for test cleanup")?;
        }
        if guardian.has_reply()
            || guardian.next_deadline_ms().is_some()
            || guardian.poll_descriptors() != [-1, -1]
        {
            return Err(GuardianError::InvalidStatus);
        }
        if scenario == Scenario::ClientReadClosed {
            // The host sends this byte after shutting down its read half.
            // Advance will try to send Exit before polling for peer shutdown.
            let mut byte = 0u8;
            let read = unsafe {
                libc::recv(
                    context.connection().as_raw_fd(),
                    (&mut byte as *mut u8).cast(),
                    1,
                    0,
                )
            };
            if read != 1 || byte != 1 {
                return Err(GuardianError::InvalidStatus);
            }
        }
        driver.wait(&guardian, observed_phase, true, now, None, false)?;
        driver.drive(&mut guardian, linux::monotonic_ms)
    };
    run().map_or(71, |()| 0)
}

fn launcher_exited(
    driver: &mut ControlLoop<'_, '_>,
    guardian: &mut SessionGuardian<'_, '_>,
    now: u64,
) -> Result<(), GuardianError> {
    let id = driver.request.request_id() + 1;
    driver
        .wire
        .request(id, GuestOperation::Start)
        .map_err(|_| GuardianError::InvalidStatus)?;
    let start = StartRequest::new(driver.request, driver.preparation, None, None)
        .map_err(GuardianError::InvalidStart)?;
    let accepted = guardian.start(now, StartFrame::new(id, start))?;
    let payload = Payload::encode(4096, |output| {
        driver
            .context
            .negotiated_protocol()
            .encode_start_accepted(&accepted, output)
            .map_err(GuardianError::SessionFrame)
    })?;
    guardian.queue_reply(ReplyKind::Command, now, payload)?;
    driver.sending_reply = Some((id, GuestOperation::Start, WireReply::StartAccepted));

    // Keep the child idle and supply the observation a quick launcher exit
    // would have produced while StartAccepted was still pending.
    let mut observation = guardian.poll(now)?;
    observation.phase = SessionPhase::Running;
    observation.worker.exec = Some(ExecOutcome::Started);
    observation.worker.exit = Some(WorkerExit::Exited(7));
    let reports = ExecutionReports::new(&observation);
    driver.advance(guardian, &reports, now, &mut IoBudget::new())?;
    if driver.wire.phase() != WireSessionPhase::ExitReceived {
        return Err(GuardianError::InvalidStatus);
    }
    Ok(())
}

#[test]
fn cleanup_completed_after_observation_sends_exit_without_waiting_for_another_event() {
    exercise(Scenario::CleanupFinished);
}

#[test]
fn peer_shutdown_during_exit_delivery_ends_the_control_session_without_failure() {
    exercise(Scenario::ClientReadClosed);
}

#[test]
fn launcher_exit_is_sent_after_a_pending_start_reply_in_the_same_turn() {
    exercise(Scenario::LauncherExited);
}

#[test]
fn control_read_distinguishes_disconnect_from_a_truncated_header() {
    use crate::transport::GuestControlStream;
    use std::{io::Write, os::fd::IntoRawFd, os::unix::net::UnixStream};

    for partial in [false, true] {
        let (mut host, guest) = UnixStream::pair().unwrap();
        // SAFETY: The connected guest endpoint moves exclusively into the stream.
        let connection = unsafe { GuestControlStream::from_raw_fd(guest.into_raw_fd()) };
        let input = Input::new(&connection).unwrap();
        if partial {
            host.write_all(&[1]).unwrap();
        }
        host.shutdown(Shutdown::Write).unwrap();
        let result = input.advance(0, &mut IoBudget::new());
        if partial {
            assert!(matches!(
                result,
                Err(GuardianError::Control(TransportError::UnexpectedEof))
            ));
        } else {
            assert!(matches!(result, Ok(InputProgress::Disconnected)));
        }
    }
}

#[test]
fn disconnect_restores_nonblocking_reads_on_the_shared_login_master() {
    exercise(Scenario::DetachedIdleTerminal);
}

#[test]
fn failed_reply_takes_over_login_terminal_before_waiting() {
    exercise(Scenario::LoginReplyPeerClosed);
}

fn exercise(scenario: Scenario) {
    use std::io::Write;

    let mut child = match scenario {
        Scenario::CleanupFinished => {
            fixture::ForkedGuardian::spawn(|context| run(context, Scenario::CleanupFinished))
        }
        Scenario::ClientReadClosed => {
            fixture::ForkedGuardian::spawn(|context| run(context, Scenario::ClientReadClosed))
        }
        Scenario::LauncherExited => {
            fixture::ForkedGuardian::spawn(|context| run(context, Scenario::LauncherExited))
        }
        Scenario::DetachedIdleTerminal | Scenario::LoginReplyPeerClosed => {
            fixture::ForkedGuardian::spawn_booted(|context| {
                super::super::run_with_worker(&context, clock_fixture::idle_terminal)
                    .map_or(71, |()| 0)
            })
        }
    };
    child
        .control
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let prepare = if scenario.managed_login() {
        PrepareRequest::managed_login(
            ProcessEnvironment::default(),
            TerminalSize::new(80, 24).unwrap(),
        )
    } else {
        PrepareRequest::new(
            "root",
            ExecutionKind::Piped,
            GuestProcess::LoginShell,
            ProcessEnvironment::default(),
            None,
        )
    }
    .unwrap();
    let request = PrepareRequestFrame::new(10, BrokerId::new([1; 16]), prepare);
    let protocol = child.protocol;
    if scenario.terminal_handoff() {
        select_login(&child);
    }
    let mut bytes = [0; 2048];
    let length = protocol.encode_prepare_frame(&request, &mut bytes).unwrap();
    let header = ControlFrameHeader::decode(&bytes[..CONTROL_FRAME_HEADER_BYTES]).unwrap();
    fixture::wire::send(
        child.control.as_raw_fd(),
        header,
        &bytes[CONTROL_FRAME_HEADER_BYTES..length],
        &[],
    )
    .unwrap();
    if scenario.terminal_handoff() {
        register_login(&child);
    }
    let ready = fixture::wire::receive(child.control.as_raw_fd()).unwrap();
    let ready_frame = protocol
        .decode_ready(
            &request,
            ready.header,
            &ready.payload,
            ready.descriptors.len(),
        )
        .unwrap();
    if scenario.terminal_handoff() {
        check_terminal_handoff(
            &mut child,
            &request,
            ready_frame.response().preparation_id(),
            ready.descriptors[0].as_raw_fd(),
            scenario,
        );
        return;
    }
    if scenario == Scenario::ClientReadClosed {
        child.control.shutdown(Shutdown::Read).unwrap();
        child.control.write_all(&[1]).unwrap();
        child.wait();
        return;
    }
    if scenario == Scenario::LauncherExited {
        let accepted = fixture::wire::receive(child.control.as_raw_fd()).unwrap();
        protocol
            .decode_start_accepted(
                request.request_id() + 1,
                &request,
                ready_frame.response().preparation_id(),
                accepted.header,
                &accepted.payload,
                accepted.descriptors.len(),
            )
            .unwrap();
    }
    let exit = fixture::wire::receive(child.control.as_raw_fd()).unwrap();
    let exit = protocol
        .decode_exit(
            &request,
            ready_frame.response().preparation_id(),
            exit.header,
            &exit.payload,
            exit.descriptors.len(),
        )
        .unwrap();
    if scenario == Scenario::LauncherExited {
        assert_eq!(exit.report().cleanup(), CleanupStatus::Draining);
        assert_eq!(exit.report().exit(), Some(ExitStatus::Exited(7)));
    } else {
        assert_eq!(exit.report().reason(), ExitReason::ClientClosed);
        assert!(exit.report().is_final());
    }
    assert_eq!(child.control.read(&mut [0]).unwrap(), 0);
    child.wait();
}

fn select_login(child: &fixture::ForkedGuardian) {
    let features = login::FeatureSet::MANAGED_LIFETIME;
    let request = login::DEFINITION
        .offer(features.capabilities(), features.into_wire())
        .unwrap()
        .request(2);
    let (header, payload) = request.encode(child.protocol).unwrap();
    let fd = child.control.as_raw_fd();
    fixture::wire::send(fd, header, &payload, &[]).unwrap();
    let reply = fixture::wire::receive(fd).unwrap();
    let selection = request
        .decode_selection(child.protocol, reply.header, &reply.payload)
        .unwrap();
    assert!(matches!(selection, Selection::Selected(_)));
}

fn register_login(child: &fixture::ForkedGuardian) {
    let report = read_broker_status(child);
    assert_eq!(
        report.status.kind,
        lasper_guest_protocol::managed::ManagedKind::LoginSession
    );
    assert_eq!(report.status.launch, Launch::Preparing);
    child
        .broker
        .write_all(&[broker_channel::REGISTERED])
        .unwrap();
}

fn read_broker_status(child: &fixture::ForkedGuardian) -> broker_channel::ManagedStatus {
    let mut broker = [PollFd::new(child.broker.raw())];
    let mut packet = [0; broker_channel::STATUS_PACKET_BYTES];
    linux::poll(&mut broker, Some(3_000)).unwrap();
    assert!(broker[0].ready(), "guardian did not send login status");
    let length = child.broker.read(&mut packet).unwrap();
    assert_eq!(length, packet.len());
    assert_eq!(packet[0], broker_channel::STATUS);
    broker_channel::ManagedStatus::decode(&packet[1..]).unwrap()
}

fn check_terminal_handoff(
    child: &mut fixture::ForkedGuardian,
    request: &PrepareRequestFrame<'_>,
    preparation: PreparationId,
    master: i32,
    scenario: Scenario,
) {
    let protocol = child.protocol;
    let fd = child.control.as_raw_fd();
    let start_id = request.request_id() + 1;
    let start = StartRequest::new(request, preparation, None, None).unwrap();
    let mut bytes = [0; 1024];
    let (header, length) = protocol
        .encode_start_frame(&StartFrame::new(start_id, start), &mut bytes)
        .unwrap();
    fixture::wire::send(fd, header, &bytes[..length], &[]).unwrap();
    let accepted = fixture::wire::receive(fd).unwrap();
    protocol
        .decode_start_accepted(
            start_id,
            request,
            preparation,
            accepted.header,
            &accepted.payload,
            accepted.descriptors.len(),
        )
        .unwrap();

    // The broker may see Starting first or observe exec in the same turn.
    let mut status = read_broker_status(child).status;
    if status.launch == Launch::Starting {
        status = read_broker_status(child).status;
    }
    assert_eq!(status.launch, Launch::Started);

    // The slave stays open and idle. A blocking read would strand the guardian.
    let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
    assert!(flags >= 0);
    assert_ne!(flags & libc::O_NONBLOCK, 0);
    assert_eq!(
        unsafe { libc::fcntl(master, libc::F_SETFL, flags & !libc::O_NONBLOCK) },
        0
    );
    if scenario == Scenario::LoginReplyPeerClosed {
        // Closing only the read half keeps the guest's read poll live. Send a
        // request that produces a reply without changing the running tree.
        child.control.shutdown(Shutdown::Read).unwrap();
        let (header, length) = protocol
            .encode_control_request(
                &PreparationControlFrame::new(
                    start_id + 1,
                    PreparationControlKind::Recheck,
                    PreparationControl::new(request.broker_id(), preparation),
                ),
                &mut bytes,
            )
            .unwrap();
        fixture::wire::send(fd, header, &bytes[..length], &[]).unwrap();
    } else {
        child.control.shutdown(Shutdown::Both).unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
        assert!(flags >= 0);
        if flags & libc::O_NONBLOCK != 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "guardian did not take over the PTY"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    child.broker.write_all(&[broker_channel::STOP]).unwrap();
    child.wait();
}
