//! Serves one management request per connection on the broker's event loop.

use core::fmt::Write;
use lasper_guest_protocol::{
    managed::{
        response_header, Inspection, ManagedKinds, Request, Status, KINDS_ACCEPTED, REQUEST_BYTES,
        RESPONSE_HEADER_BYTES, STATUS_BYTES,
    },
    BrokerId,
};

use crate::diagnostic::Diagnostic;
use crate::linux::uapi::{
    errno::{EAGAIN, EFBIG},
    poll::POLLOUT,
    socket::MSG_NOSIGNAL,
};
use crate::linux::{self, Descriptor, PollFd};
use crate::memory::Mapping;

use super::{
    listener::{Accepted, Socket},
    storage::MappedVec,
    Registry,
};

const MAX_CONNECTIONS: usize = 8;
const IO_TIMEOUT_MS: u64 = 1_000;
const INLINE_RESPONSE_BYTES: usize = RESPONSE_HEADER_BYTES + STATUS_BYTES;
pub(super) const POLL_FDS: usize = MAX_CONNECTIONS + 1;

pub(super) struct Management {
    connections: [Option<Connection>; MAX_CONNECTIONS],
}

struct Connection {
    socket: Descriptor,
    deadline_ms: u64,
    kinds: Option<ManagedKinds>,
    io: ConnectionIo,
}

enum ConnectionIo {
    Acknowledging,
    Reading {
        request: [u8; REQUEST_BYTES],
        received: usize,
    },
    Writing {
        response: Response,
        sent: usize,
    },
}

enum Response {
    Inline {
        bytes: [u8; INLINE_RESPONSE_BYTES],
        length: usize,
    },
    Mapped(Mapping),
}

impl Management {
    pub(super) const fn new() -> Self {
        Self {
            connections: [const { None }; MAX_CONNECTIONS],
        }
    }

    pub(super) fn advance(&mut self, now: u64, id: BrokerId, registry: &mut Registry) {
        for slot in &mut self.connections {
            if let Some(connection) = slot {
                if now >= connection.deadline_ms || !connection.advance(id, registry) {
                    *slot = None;
                }
            }
        }
    }

    /// Returns the recovered accept error when the reserve FD admits a connection.
    pub(super) fn accept(
        &mut self,
        listener: &Socket,
        now: u64,
        reserve: &mut Option<Descriptor>,
    ) -> Result<Option<i32>, i32> {
        for slot in self.connections.iter_mut().filter(|slot| slot.is_none()) {
            match listener.accept_with_reserve(reserve) {
                Ok(Accepted::Socket(socket)) => *slot = Some(Connection::new(socket, now)),
                Ok(Accepted::WithReserve { socket, errno }) => {
                    *slot = Some(Connection::new(socket, now));
                    return Ok(Some(errno));
                }
                Err(EAGAIN) => break,
                Err(errno) => return Err(errno),
            }
        }
        Ok(None)
    }

    pub(super) fn poll(
        &self,
        listener: Option<&Socket>,
        fds: &mut MappedVec<PollFd>,
    ) -> Option<u64> {
        if let Some(listener) = listener.filter(|_| self.connections.iter().any(Option::is_none)) {
            fds.push(PollFd::new(listener.raw()));
        }
        self.connections
            .iter()
            .flatten()
            .map(|connection| {
                let mut fd = PollFd::new(connection.socket.raw());
                if !matches!(connection.io, ConnectionIo::Reading { .. }) {
                    fd.events = POLLOUT;
                }
                fds.push(fd);
                connection.deadline_ms
            })
            .min()
    }
}

impl Connection {
    fn new(socket: Descriptor, now: u64) -> Self {
        Self {
            socket,
            deadline_ms: now.saturating_add(IO_TIMEOUT_MS),
            kinds: None,
            io: ConnectionIo::Reading {
                request: [0; REQUEST_BYTES],
                received: 0,
            },
        }
    }

    fn advance(&mut self, id: BrokerId, registry: &mut Registry) -> bool {
        match &mut self.io {
            ConnectionIo::Acknowledging => self.acknowledge(),
            ConnectionIo::Writing { response, sent } => {
                Self::send_response(&self.socket, response, sent)
            }
            ConnectionIo::Reading { request, received } => {
                match self.socket.read(&mut request[*received..]) {
                    Ok(0) => return false,
                    Ok(count) => *received += count,
                    Err(EAGAIN) => return true,
                    Err(_) => return false,
                }
                if *received < REQUEST_BYTES {
                    return true;
                }
                let Some(request) = Request::decode(*request) else {
                    return false;
                };
                if let Request::AdvertiseKinds(kinds) = request {
                    if self.kinds.is_some() {
                        return false;
                    }
                    self.kinds = Some(kinds);
                    self.io = ConnectionIo::Acknowledging;
                    return self.acknowledge();
                }
                let kinds = self.kinds.unwrap_or(ManagedKinds::LEGACY);
                let response = match Response::build(request, id, registry, kinds) {
                    Ok(response) => response,
                    Err(errno) => {
                        let _ = writeln!(
                            Diagnostic,
                            "lasper guest runtime: build execution response (errno {errno})"
                        );
                        return false;
                    }
                };
                let mut sent = 0;
                if !Self::send_response(&self.socket, &response, &mut sent) {
                    return false;
                }
                self.io = ConnectionIo::Writing { response, sent };
                true
            }
        }
    }

    fn acknowledge(&mut self) -> bool {
        let result = crate::socket::send(self.socket.raw(), &[KINDS_ACCEPTED], MSG_NOSIGNAL);
        match linux::result_or_errno(result) {
            Ok(1) => {
                self.io = ConnectionIo::Reading {
                    request: [0; REQUEST_BYTES],
                    received: 0,
                };
                true
            }
            Err(EAGAIN) => true,
            _ => false,
        }
    }

    fn send_response(socket: &Descriptor, response: &Response, sent: &mut usize) -> bool {
        let response = response.bytes();
        let result = crate::socket::send(socket.raw(), &response[*sent..], MSG_NOSIGNAL);
        match linux::result_or_errno(result) {
            Ok(count) => {
                *sent += count;
                *sent < response.len()
            }
            Err(EAGAIN) => true,
            Err(_) => false,
        }
    }
}

impl Response {
    fn build(
        request: Request,
        id: BrokerId,
        registry: &mut Registry,
        kinds: ManagedKinds,
    ) -> Result<Self, i32> {
        match request {
            Request::List => Self::list(id, registry, kinds),
            Request::Inspect(execution) if execution.broker == id => {
                let record = registry.inspect(execution.preparation);
                Self::inspection(id, record.filter(|r| kinds.contains(r.status.kind)))
            }
            Request::Stop(execution) if execution.broker == id => Ok(Self::single(
                id,
                registry.request_stop(execution.preparation, kinds),
            )),
            _ => Ok(Self::single(id, None)),
        }
    }

    fn inspection(id: BrokerId, inspection: Option<Inspection>) -> Result<Self, i32> {
        let Some(inspection) = inspection else {
            return Ok(Self::single(id, None));
        };
        let response_length = RESPONSE_HEADER_BYTES + inspection.encoded_len();
        let mut bytes = Mapping::new(response_length)?;
        bytes.dont_fork()?;
        let (header, body) = bytes.as_mut().split_at_mut(RESPONSE_HEADER_BYTES);
        header.copy_from_slice(&response_header(id, 1));
        inspection.encode_into(body).ok_or(EFBIG)?;
        Ok(Self::Mapped(bytes))
    }

    fn list(id: BrokerId, registry: &Registry, kinds: ManagedKinds) -> Result<Self, i32> {
        // Send a snapshot so later reaping cannot change a partially sent list.
        let count = u32::try_from(registry.list(kinds).count()).map_err(|_| EFBIG)?;
        if count <= 1 {
            return Ok(Self::single(id, registry.list(kinds).next()));
        }
        let mut bytes = Mapping::new(RESPONSE_HEADER_BYTES + count as usize * STATUS_BYTES)?;
        bytes.dont_fork()?;
        let (header, records) = bytes.as_mut().split_at_mut(RESPONSE_HEADER_BYTES);
        header.copy_from_slice(&response_header(id, count));
        let (records, _) = records.as_chunks_mut::<STATUS_BYTES>();
        for (record, status) in records.iter_mut().zip(registry.list(kinds)) {
            *record = status.encode();
        }
        Ok(Self::Mapped(bytes))
    }

    fn single(id: BrokerId, status: Option<Status>) -> Self {
        let mut bytes = [0; INLINE_RESPONSE_BYTES];
        let (header, record) = bytes.split_at_mut(RESPONSE_HEADER_BYTES);
        header.copy_from_slice(&response_header(id, u32::from(status.is_some())));
        let length = if let Some(status) = status {
            record.copy_from_slice(&status.encode());
            INLINE_RESPONSE_BYTES
        } else {
            RESPONSE_HEADER_BYTES
        };
        Self::Inline { bytes, length }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Inline { bytes, length } => &bytes[..*length],
            Self::Mapped(bytes) => bytes.as_ref(),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/broker/management.rs"]
mod tests;
