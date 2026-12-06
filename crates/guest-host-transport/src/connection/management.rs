//! Exchanges one request with the broker's management endpoint.

use lasper_guest_protocol::{
    endpoint::MANAGEMENT_SOCKET_NAME_STR,
    managed::{
        decode_response_header, CommandPreview, ExecutionTimeout, Request, Status,
        COMMAND_PREVIEW_BYTES, COMMAND_PREVIEW_HEADER_BYTES, EXECUTION_TIMEOUT_BYTES,
        RESPONSE_HEADER_BYTES, STATUS_BYTES,
    },
};
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::{timeout_at, Instant};

use super::{connect_endpoint, peer};
use crate::{MachineTarget, ManagedResponse};

pub(crate) async fn manage(
    target: &MachineTarget,
    endpoint: &str,
    request: Request,
    deadline: Instant,
) -> io::Result<ManagedResponse> {
    let (directory, _) = endpoint
        .rsplit_once('/')
        .ok_or(io::ErrorKind::InvalidInput)?;
    let path = format!("{directory}/{MANAGEMENT_SOCKET_NAME_STR}");
    timeout_at(deadline, async {
        let mut stream = connect_endpoint(target, &path, deadline)
            .await
            .map_err(io::Error::other)?;
        let peer = peer::identify(&stream, target)?;
        stream.write_all(&request.encode()).await?;
        let response = read_response(&mut stream, request).await?;
        target.verify_process(&peer)?;
        Ok(response)
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

async fn read_response(stream: &mut UnixStream, request: Request) -> io::Result<ManagedResponse> {
    let expected_id = match request {
        Request::List => None,
        Request::Inspect(id) | Request::Stop(id) => Some(id),
    };
    let mut header = [0; RESPONSE_HEADER_BYTES];
    stream.read_exact(&mut header).await?;
    let (broker, count) = decode_response_header(header).ok_or(io::ErrorKind::InvalidData)?;
    if let Some(id) = expected_id {
        if id.broker != broker {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "execution belongs to a different broker generation",
            ));
        }
        if count > 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }

    let mut statuses = Vec::new();
    for _ in 0..count {
        let mut bytes = [0; STATUS_BYTES];
        stream.read_exact(&mut bytes).await?;
        let status = Status::decode(bytes).ok_or(io::ErrorKind::InvalidData)?;
        if expected_id.is_some_and(|id| id.preparation != status.preparation) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Grow with the records received. A count alone does not justify allocating.
        statuses.try_reserve(1).map_err(io::Error::other)?;
        statuses.push(status);
    }

    let (command, execution_timeout) = if matches!(request, Request::Inspect(_)) && count == 1 {
        let command = read_command(stream).await?;
        let mut bytes = [0; EXECUTION_TIMEOUT_BYTES];
        stream.read_exact(&mut bytes).await?;
        let timeout = ExecutionTimeout::decode(bytes).ok_or(io::ErrorKind::InvalidData)?;
        (Some(command), Some(timeout))
    } else {
        (None, None)
    };
    Ok(ManagedResponse {
        broker,
        statuses,
        command,
        execution_timeout,
    })
}

async fn read_command(stream: &mut UnixStream) -> io::Result<CommandPreview> {
    let mut bytes = [0; COMMAND_PREVIEW_HEADER_BYTES + COMMAND_PREVIEW_BYTES];
    stream
        .read_exact(&mut bytes[..COMMAND_PREVIEW_HEADER_BYTES])
        .await?;
    let length = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    if length > COMMAND_PREVIEW_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let end = COMMAND_PREVIEW_HEADER_BYTES + length;
    stream
        .read_exact(&mut bytes[COMMAND_PREVIEW_HEADER_BYTES..end])
        .await?;
    CommandPreview::decode(&bytes[..end]).ok_or_else(|| io::ErrorKind::InvalidData.into())
}
