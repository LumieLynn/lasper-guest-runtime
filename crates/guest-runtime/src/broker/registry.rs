use core::fmt::Write;
use lasper_guest_protocol::{
    managed::{
        CommandPreview, Inspection, InspectionDetails, ManagedKind, ManagedKinds, Status, Tree,
    },
    PreparationId,
};

use crate::diagnostic::Diagnostic;
use crate::linux::uapi::{
    errno::{EAGAIN, ESRCH},
    poll::POLLOUT,
    signal::SIGCONT,
    socket::MSG_NOSIGNAL,
};
use crate::linux::{self, Descriptor, PollFd};
use crate::session::broker_channel::{self, ManagedStatus};

use super::storage::MappedVec;

const RETAINED: usize = 64;

// Keep child ownership until wait confirms guardian exit. Sorting by PID keeps
// the orphan scan from walking the entire registry for every direct child.
pub(super) struct Registry {
    guardians: MappedVec<Guardian>,
    // Keep previews out of the status table so only detached commands use them.
    commands: CommandPreviews,
    retained: [Option<ManagedStatus>; RETAINED],
    next_retained: usize,
}

struct Guardian {
    pid: i32,
    pidfd: Option<Descriptor>,
    channel: Option<Descriptor>,
    // Index in the broker's event array, refreshed before each poll.
    poll_index: Option<usize>,
    execution: Option<ManagedStatus>,
    command_received: bool,
    stop_pending: bool,
    registration_pending: bool,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum MetadataOwner {
    Guardian(i32),
    // Retained metadata uses slot IDs so a reused guardian PID cannot select it.
    Retained(usize),
}

#[derive(Clone, Copy)]
struct CommandRecord {
    owner: MetadataOwner,
    preview: CommandPreview,
}

struct CommandPreviews(MappedVec<CommandRecord>);

impl CommandPreviews {
    const fn new() -> Self {
        Self(MappedVec::new())
    }

    fn get(&self, owner: MetadataOwner) -> Option<CommandPreview> {
        self.0
            .binary_search_by_key(&owner, |record| record.owner)
            .ok()
            .map(|index| self.0[index].preview)
    }

    fn insert(&mut self, owner: MetadataOwner, preview: CommandPreview) -> Result<(), i32> {
        match self.0.binary_search_by_key(&owner, |record| record.owner) {
            Ok(index) => self.0[index].preview = preview,
            Err(index) => {
                self.0.reserve_capacity(self.0.len() + 1)?;
                self.0.insert(index, CommandRecord { owner, preview });
            }
        }
        Ok(())
    }

    fn remove(&mut self, owner: MetadataOwner) -> Option<CommandPreview> {
        let index = self
            .0
            .binary_search_by_key(&owner, |record| record.owner)
            .ok()?;
        Some(self.0.remove(index).preview)
    }

    fn retain(&mut self, owner: MetadataOwner, slot: usize) {
        let retained = MetadataOwner::Retained(slot);
        self.remove(retained);
        if let Some(preview) = self.remove(owner) {
            let index = self.0.partition_point(|record| record.owner < retained);
            // Removing the active record frees the slot needed for reinsertion.
            self.0.insert(
                index,
                CommandRecord {
                    owner: retained,
                    preview,
                },
            );
        }
    }
}

impl Registry {
    pub(super) const fn new() -> Self {
        Self {
            guardians: MappedVec::new(),
            commands: CommandPreviews::new(),
            retained: [None; RETAINED],
            next_retained: 0,
        }
    }

    pub(super) fn reserve(&mut self) -> Result<Reservation<'_>, i32> {
        let required = self.guardians.len() + 1;
        self.guardians.reserve_capacity(required)?;
        Ok(Reservation {
            guardians: &mut self.guardians,
        })
    }

    pub(super) fn contains(&self, pid: i32) -> bool {
        self.guardians
            .binary_search_by_key(&pid, |child| child.pid)
            .is_ok()
    }

    pub(super) fn len(&self) -> usize {
        self.guardians.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.guardians.is_empty()
    }

    pub(super) fn reaped(&mut self, pid: i32) -> bool {
        let Ok(index) = self.guardians.binary_search_by_key(&pid, |child| child.pid) else {
            return false;
        };
        let mut guardian = self.guardians.remove(index);
        if let Some(command) = guardian.advance() {
            self.remember_command(pid, command);
        }
        let owner = MetadataOwner::Guardian(pid);
        if let Some(mut execution) = guardian.execution {
            if execution.status.tree != Tree::Complete {
                execution.status.tree = Tree::GuardianLost;
            }
            let slot = self.next_retained;
            self.commands.retain(owner, slot);
            self.retained[slot] = Some(execution);
            self.next_retained = (slot + 1) % RETAINED;
        } else {
            self.commands.remove(owner);
        }
        true
    }

    pub(super) fn reclaim_unused(&mut self, page_size: usize) {
        self.guardians.reclaim_unused(page_size);
        self.commands.0.reclaim_unused(page_size);
    }

    pub(super) fn advance(&mut self, fds: &[PollFd]) {
        for index in 0..self.guardians.len() {
            let ready = self.guardians[index]
                .poll_index
                .and_then(|poll_index| fds.get(poll_index))
                .is_some_and(PollFd::ready);
            if !ready {
                continue;
            }
            let pid = self.guardians[index].pid;
            if let Some(command) = self.guardians[index].advance() {
                self.remember_command(pid, command);
            }
        }
    }

    pub(super) fn poll(&mut self, fds: &mut MappedVec<PollFd>) {
        for child in self.guardians.iter_mut() {
            child.poll_index = None;
            if let Some(channel) = &child.channel {
                let mut fd = PollFd::new(channel.raw());
                if child.stop_pending || child.registration_pending {
                    fd.events |= POLLOUT;
                }
                child.poll_index = Some(fds.len());
                fds.push(fd);
            }
        }
    }

    pub(super) fn list(&self, kinds: ManagedKinds) -> impl Iterator<Item = Status> + '_ {
        self.guardians
            .iter()
            .filter_map(|child| child.execution.map(|execution| execution.status))
            .chain(self.retained().map(|(_, record)| record.status))
            .filter(move |status| kinds.contains(status.kind))
    }

    pub(super) fn inspect(&self, id: PreparationId) -> Option<Inspection> {
        let active = self.guardians.iter().filter_map(|child| {
            child
                .execution
                .map(|execution| (MetadataOwner::Guardian(child.pid), execution))
        });
        let retained = self
            .retained()
            .map(|(slot, execution)| (MetadataOwner::Retained(slot), execution));
        let (owner, execution) = active
            .chain(retained)
            .find(|(_, execution)| execution.status.preparation == id)?;
        let details = match execution.status.kind {
            ManagedKind::DetachedCommand => InspectionDetails::DetachedCommand {
                command: self.commands.get(owner),
                execution_timeout: execution.timeout,
            },
            ManagedKind::LoginSession => InspectionDetails::LoginSession,
            ManagedKind::ShellSession => InspectionDetails::ShellSession,
        };
        Some(Inspection {
            status: execution.status,
            details,
        })
    }

    pub(super) fn request_stop(
        &mut self,
        id: PreparationId,
        kinds: ManagedKinds,
    ) -> Option<Status> {
        for guardian in self.guardians.iter_mut() {
            let Some(execution) = &mut guardian.execution else {
                continue;
            };
            let status = &mut execution.status;
            if status.preparation != id || !kinds.contains(status.kind) {
                continue;
            }
            if status.tree == Tree::Active {
                guardian.stop_pending = guardian.channel.is_some();
                status.tree = if guardian.stop_pending {
                    Tree::Stopping
                } else {
                    Tree::GuardianLost
                };
            }
            return Some(*status);
        }
        self.retained()
            .map(|(_, execution)| execution.status)
            .find(|status| status.preparation == id && kinds.contains(status.kind))
    }

    fn remember_command(&mut self, pid: i32, command: CommandPreview) {
        if let Err(errno) = self.commands.insert(MetadataOwner::Guardian(pid), command) {
            let _ = writeln!(
                Diagnostic,
                "lasper guest runtime: retain execution command preview (errno {errno})"
            );
        }
    }

    fn retained(&self) -> impl Iterator<Item = (usize, ManagedStatus)> + '_ {
        (0..RETAINED)
            .map(|offset| (self.next_retained + RETAINED - offset - 1) % RETAINED)
            .filter_map(|slot| self.retained[slot].map(|execution| (slot, execution)))
    }

    pub(super) fn stop(&mut self) -> Result<(), i32> {
        for child in self.guardians.iter_mut() {
            child.channel.take();
        }
        let mut error = None;
        for child in self.guardians.iter() {
            // EOF cannot wake a stopped guardian. Resume it after closing the
            // channel so its control loop can clean up the worker tree.
            // The broker owns each child PID until wait reaps it, even when assignment fails.
            if let Err(errno) = linux::signal(child.pid, SIGCONT) {
                if errno != ESRCH {
                    error.get_or_insert(errno);
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
}

// The mutable borrow keeps the reserved space available across fork.
pub(super) struct Reservation<'a> {
    guardians: &'a mut MappedVec<Guardian>,
}
impl Reservation<'_> {
    pub(super) fn register(self, pid: i32, channel: Descriptor) -> Result<(), i32> {
        // Track the PID before opening its pidfd so failed setup remains registered.
        // Dropping the channel on failure wakes the guardian's Start read with EOF.
        let index = self.guardians.partition_point(|child| child.pid < pid);
        self.guardians.insert(
            index,
            Guardian {
                pid,
                pidfd: None,
                channel: None,
                poll_index: None,
                execution: None,
                command_received: false,
                stop_pending: false,
                registration_pending: false,
            },
        );
        let child = &mut self.guardians[index];
        child.pidfd = Some(linux::pidfd(pid)?);
        linux::result_or_errno(crate::socket::send(
            channel.raw(),
            &[broker_channel::GUARDIAN_START_BYTE],
            MSG_NOSIGNAL,
        ))?;
        child.channel = Some(channel);
        Ok(())
    }
}

impl Guardian {
    fn advance(&mut self) -> Option<CommandPreview> {
        let mut command = None;
        let mut bytes = [0; broker_channel::COMMAND_PACKET_BYTES];
        // Drain queued reports before reaping the guardian. Its final status
        // packet can arrive with the SIGCHLD notification.
        for _ in 0..32 {
            match self.channel.as_ref()?.read(&mut bytes) {
                Err(EAGAIN) => break,
                Ok(count) => match &bytes[..count] {
                    [broker_channel::STATUS, payload @ ..]
                        if count == broker_channel::STATUS_PACKET_BYTES =>
                    {
                        let Some(execution) = ManagedStatus::decode(payload).filter(|execution| {
                            !self.command_received
                                || execution.status.kind == ManagedKind::DetachedCommand
                        }) else {
                            let _ = writeln!(
                                Diagnostic,
                                "lasper guest runtime: invalid managed status from guardian {}",
                                self.pid
                            );
                            self.channel.take();
                            return command;
                        };
                        self.observe(execution);
                        continue;
                    }
                    packet if !self.command_received && self.execution.is_none() => {
                        if let Some(received) = broker_channel::decode_command(packet) {
                            self.command_received = true;
                            command = Some(received);
                            continue;
                        }
                    }
                    _ => {}
                },
                Err(_) => {}
            }
            self.channel.take();
            return command;
        }
        self.send_pending();
        command
    }

    fn send_pending(&mut self) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        for (pending, message) in [
            (&mut self.registration_pending, broker_channel::REGISTERED),
            (&mut self.stop_pending, broker_channel::STOP),
        ] {
            if *pending {
                match linux::result_or_errno(crate::socket::send(
                    channel.raw(),
                    &[message],
                    MSG_NOSIGNAL,
                )) {
                    Ok(_) => *pending = false,
                    Err(EAGAIN) => break,
                    Err(_) => {
                        self.channel.take();
                        break;
                    }
                }
            }
        }
    }

    fn observe(&mut self, mut execution: ManagedStatus) {
        if let Some(previous) = self.execution {
            if previous.status.preparation != execution.status.preparation
                || previous.status.kind != execution.status.kind
                || previous.status.tree == Tree::Complete
            {
                return;
            }
            // The guardian may have sent an Active report before seeing Stop.
            if previous.status.tree == Tree::Stopping && execution.status.tree == Tree::Active {
                execution.status.tree = Tree::Stopping;
            }
        } else {
            self.registration_pending = true;
        }
        self.execution = Some(execution);
    }
}

#[cfg(test)]
#[path = "../../tests/broker/registry.rs"]
mod tests;
