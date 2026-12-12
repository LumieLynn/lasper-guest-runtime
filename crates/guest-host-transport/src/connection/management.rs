//! Exchanges one request with the broker's management endpoint.

use lasper_guest_protocol::{
    endpoint::MANAGEMENT_SOCKET_NAME_STR,
    managed::{
        self, decode_response_header, Inspection, InspectionDetails, Request, Status,
        RESPONSE_HEADER_BYTES, STATUS_BYTES,
    },
    BrokerId,
};
use std::{io, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::{timeout_at, Instant};

use super::{connect_endpoint, peer};
use crate::{
    CommandPreview, ExecutionDetails, ExecutionId, ExecutionInspection, ExecutionSummary,
    ExecutionTimeout, MachineTarget, StopOutcome, StopResult, Tree,
};

pub(crate) async fn exchange<T>(
    target: &MachineTarget,
    endpoint: &str,
    request: Request,
    deadline: Instant,
    read: impl AsyncFnOnce(&mut UnixStream) -> io::Result<T>,
) -> io::Result<T> {
    let (directory, _) = endpoint
        .rsplit_once('/')
        .ok_or(io::ErrorKind::InvalidInput)?;
    let path = format!("{directory}/{MANAGEMENT_SOCKET_NAME_STR}");
    timeout_at(deadline, async {
        let mut stream = connect_endpoint(target, &path, deadline)
            .await
            .map_err(io::Error::other)?;
        let peer = peer::identify(&stream, target)?;
        if !advertise_kinds(&mut stream).await? {
            // Original LGS3 brokers close on unknown operations. Only the
            // advertisement has been sent, so even Stop is submitted once.
            drop(stream);
            stream = connect_endpoint(target, &path, deadline)
                .await
                .map_err(io::Error::other)?;
            let legacy = peer::identify(&stream, target)?;
            if legacy.pidfd_inode()? != peer.pidfd_inode()? {
                return Err(io::Error::other(
                    "management broker changed during negotiation",
                ));
            }
        }
        stream.write_all(&request.encode()).await?;
        let response = read(&mut stream).await?;
        target.verify_process(&peer)?;
        Ok(response)
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

async fn advertise_kinds(stream: &mut UnixStream) -> io::Result<bool> {
    let offer = Request::AdvertiseKinds(managed::ManagedKinds::SUPPORTED);
    stream.write_all(&offer.encode()).await?;
    let mut ack = [0];
    match stream.read(&mut ack).await? {
        0 => Ok(false),
        1 if ack[0] == managed::KINDS_ACCEPTED => Ok(true),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

async fn read_header(stream: &mut UnixStream) -> io::Result<(BrokerId, usize)> {
    let mut header = [0; RESPONSE_HEADER_BYTES];
    stream.read_exact(&mut header).await?;
    decode_response_header(header).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

async fn read_summary(stream: &mut UnixStream, broker: BrokerId) -> io::Result<ExecutionSummary> {
    let mut bytes = [0; STATUS_BYTES];
    stream.read_exact(&mut bytes).await?;
    let status = Status::decode(bytes).ok_or(io::ErrorKind::InvalidData)?;
    Ok(summary(broker, status))
}

async fn read_single(
    stream: &mut UnixStream,
    id: ExecutionId,
) -> io::Result<Option<ExecutionSummary>> {
    let Some(broker) = read_single_broker(stream, id).await? else {
        return Ok(None);
    };
    let summary = read_summary(stream, broker).await?;
    if summary.id == id {
        Ok(Some(summary))
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

async fn read_single_broker(
    stream: &mut UnixStream,
    id: ExecutionId,
) -> io::Result<Option<BrokerId>> {
    let (broker, count) = read_header(stream).await?;
    if broker != id.broker {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "execution belongs to a different broker generation",
        ));
    }
    match count {
        0 => Ok(None),
        1 => Ok(Some(broker)),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub(crate) async fn read_list(stream: &mut UnixStream) -> io::Result<Vec<ExecutionSummary>> {
    let (broker, count) = read_header(stream).await?;
    let mut summaries = Vec::new();
    for _ in 0..count {
        let summary = read_summary(stream, broker).await?;
        // Grow with the records received. A count alone does not justify allocating.
        summaries.try_reserve(1).map_err(io::Error::other)?;
        summaries.push(summary);
    }
    Ok(summaries)
}

pub(crate) async fn read_inspection(
    stream: &mut UnixStream,
    id: ExecutionId,
) -> io::Result<Option<ExecutionInspection>> {
    let Some(broker) = read_single_broker(stream, id).await? else {
        return Ok(None);
    };
    let mut body = [0; managed::INSPECTION_MAX_BYTES];
    stream.read_exact(&mut body[..STATUS_BYTES]).await?;
    let status = Status::decode(body[..STATUS_BYTES].try_into().unwrap())
        .ok_or(io::ErrorKind::InvalidData)?;
    let prefix_length = Inspection::prefix_len(status.kind);
    stream
        .read_exact(&mut body[STATUS_BYTES..prefix_length])
        .await?;
    let body_length = Inspection::encoded_len_from_prefix(&body[..prefix_length])
        .ok_or(io::ErrorKind::InvalidData)?;
    stream
        .read_exact(&mut body[prefix_length..body_length])
        .await?;
    let inspection = Inspection::decode(&body[..body_length]).ok_or(io::ErrorKind::InvalidData)?;
    if inspection.status.preparation != id.preparation {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let summary = summary(broker, inspection.status);
    let details = match inspection.details {
        InspectionDetails::DetachedCommand {
            command,
            execution_timeout,
        } => {
            let execution_timeout = match execution_timeout {
                managed::ExecutionTimeout::NotStarted => ExecutionTimeout::NotStarted,
                managed::ExecutionTimeout::Unbounded => ExecutionTimeout::Unbounded,
                managed::ExecutionTimeout::AfterMillis(milliseconds) => {
                    ExecutionTimeout::After(Duration::from_millis(milliseconds))
                }
            };
            ExecutionDetails::DetachedCommand {
                command: command_preview(command)?,
                execution_timeout,
            }
        }
        InspectionDetails::LoginSession => ExecutionDetails::LoginSession,
        InspectionDetails::ShellSession => ExecutionDetails::ShellSession,
    };
    Ok(Some(ExecutionInspection { summary, details }))
}

fn summary(broker: BrokerId, status: Status) -> ExecutionSummary {
    ExecutionSummary {
        id: ExecutionId {
            broker,
            preparation: status.preparation,
        },
        launch: status.launch,
        kind: status.kind,
        tree: status.tree,
        primary: status.primary,
        reason: status.reason,
    }
}

pub(crate) async fn read_stop(
    stream: &mut UnixStream,
    id: ExecutionId,
) -> io::Result<Option<StopResult>> {
    let Some(summary) = read_single(stream, id).await? else {
        return Ok(None);
    };
    let outcome = match summary.tree {
        Tree::Stopping => StopOutcome::Stopping,
        Tree::Complete => StopOutcome::Complete,
        Tree::GuardianLost => StopOutcome::GuardianLost,
        Tree::Active => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok(Some(StopResult {
        id: summary.id,
        kind: summary.kind,
        launch: summary.launch,
        primary: summary.primary,
        reason: summary.reason,
        outcome,
    }))
}

fn command_preview(preview: Option<managed::CommandPreview>) -> io::Result<Option<CommandPreview>> {
    let Some(preview) = preview else {
        return Ok(None);
    };
    let arguments = std::str::from_utf8(preview.as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        .split('\0')
        .map(str::to_owned)
        .collect();
    Ok(Some(CommandPreview {
        arguments,
        truncated: preview.is_truncated(),
    }))
}

#[cfg(test)]
#[path = "../../tests/connection/management.rs"]
mod tests;
