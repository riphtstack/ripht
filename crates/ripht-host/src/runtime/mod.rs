//! Worker process spawning, framed stdin/stdout IPC, HTTP serving, and
//! [`RuntimeError`].
//!
//! - [`WorkerCommand`] defines the executable, arguments, clean environment,
//!   working directory, runtime identity, and extension fingerprint used to
//!   spawn each PHP worker slot.
//! - [`WorkerRequestControl`] lets a [`RuntimeAdapter`](crate::RuntimeAdapter)
//!   send cooperative abort/disconnect signals to a running PHP request.
//! - [`serve_router`] serves an axum `Router` over TCP with `TCP_NODELAY` and
//!   [`Connection`] metadata attached for PHP.
//! - [`RuntimeError`] covers every worker startup, protocol, pool, timeout,
//!   and cleanup error.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::ExitStatus;
#[cfg(unix)]
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::Router;
use axum::serve::Listener;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::process::{Child, Command};
#[cfg(test)]
use tokio::sync::Semaphore;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use crate::TimeoutPhase;
use crate::host::HostRequestPort;
use crate::http::Connection;
use crate::pool::WorkerStopReason;
#[cfg(unix)]
use crate::process::inheritance::ChildDescriptors;
use crate::process::{ProcessSignal, ProcessTopology};
#[cfg(windows)]
use crate::windows_worker::{FramePipes, JobProcess, WorkerLaunch};
use crate::worker::ResponseSequence;
#[cfg(unix)]
use crate::worker_template::{ForkedWorker, WorkerTemplate};
use crate::write_deadline::WriteDeadlineListener;
use crate::{AdmissionError, PoolBuildError, PoolError, ShutdownError};
#[cfg(unix)]
use ripht_php_protocol::WORKER_APPLICATION_STDOUT_FD;
#[cfg(windows)]
use ripht_php_protocol::WORKER_CHANNEL_ENV;
use ripht_php_protocol::{
    DEFAULT_FRAME_LIMIT, HOST_CALL_FRAME_LIMIT, HOST_REPLY_FRAME_LIMIT, HOST_REQUEST_FRAME_LIMIT,
    HostCallFailure, HostCallResult, HostDecision, HostRefusal, ProtocolError,
    TRACE_CONFIGURATION_FRAME_LIMIT, TraceSelectionRefusal, WorkerControlAction, WorkerIdentity,
    WorkerInit, WorkerInputFrame, WorkerReady, WorkerResponseFrame, WorkerRuntimeIdentity,
    WorkerStartupFailed, encode_frame_with_limit, is_event_stream,
};

mod child;
mod command;
mod error;
mod serve;

pub use child::WorkerRequestControl;
pub use command::WorkerCommand;
pub use error::RuntimeError;
pub use serve::serve_router;

pub(crate) use child::{
    ChildWorker, FailedSpawnChild, IdleEvent, RequestSinks, WorkerTraceConfigurator,
};
#[cfg(all(test, unix))]
pub(crate) use command::ProcessFaultControl;
pub(crate) use serve::{NoDelayTcpListener, serve_tcp, serve_with_acceptor};

use child::*;
use command::*;
use error::*;

pub(crate) async fn write_frame_async<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), RuntimeError> {
    let bytes = encode_frame(value)?;

    write_encoded_frame(writer, &bytes).await
}

pub(crate) fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(value, DEFAULT_FRAME_LIMIT).map_err(RuntimeError::from_wire_protocol)
}

/// Frames a worker may write while its native waits on a host call: one
/// trace-selection refusal and one trace, the most a request carries.
const MAX_FRAMES_DURING_CALL: usize = 2;

/// Where a host call's reply goes.
struct HostCallReplyTo {
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
}

/// Runs one host call while the worker's output is still read, and returns the
/// frames read meanwhile, in order, for the frame loop to handle.
///
/// The worker's native is parked on the reply, so a frame of its request that
/// arrives means PHP stopped waiting (its client closed, its wait or deadline
/// ran out). That frame ends the exchange and drops `call`, which aborts the
/// handler. A trace or trace-selection refusal is not that proof, so the read
/// continues past one; a request carries at most one of each
/// ([`ResponseSequence`]), so a third such frame ends the request as a protocol
/// error instead of growing the queue. A report of prespawned children belongs
/// to no request and goes to `children_ready`. When the handler answers first,
/// the reply is written and the read already in flight is finished, never
/// restarted: a read cut short after its length prefix would split a frame.
async fn host_call_exchange<F: Future<Output = ()>>(
    call: impl Future<Output = HostCallResult>,
    stdout: &mut WorkerStdout,
    input: &WorkerInputWriter,
    reply_to: HostCallReplyTo,
    children_ready: &impl Fn(u32) -> F,
) -> Result<VecDeque<WorkerResponseFrame>, RuntimeError> {
    let HostCallReplyTo {
        request_id,
        identity,
        call_id,
    } = reply_to;
    let mut read = VecDeque::new();

    tokio::pin!(call);

    loop {
        let next = read_response_frame(stdout);

        tokio::pin!(next);

        tokio::select! {
            biased;
            result = &mut call => {
                let reply = encode_host_call_reply(request_id, identity, call_id, result)?;

                input.host_reply(request_id, identity, reply).await?;
                read.push_back(next.await?);

                return Ok(read);
            }
            frame = &mut next => {
                let frame = frame?;

                if let WorkerResponseFrame::ChildrenReady { identity: worker, count } = frame
                    && worker == identity
                {
                    children_ready(count).await;

                    continue;
                }

                let still_waiting = frame.request_id() == Some(request_id)
                    && frame.identity() == identity
                    && matches!(
                        frame,
                        WorkerResponseFrame::Trace { .. }
                            | WorkerResponseFrame::TraceSelectionRefused { .. }
                    );

                if !still_waiting {
                    read.push_back(frame);

                    return Ok(read);
                }

                if read.len() == MAX_FRAMES_DURING_CALL {
                    return Err(RuntimeError::from_wire_protocol(ProtocolError::FrameOrder {
                        expected: "host_call_reply",
                        actual: frame.kind(),
                    }));
                }

                read.push_back(frame);
            }
        }
    }
}

/// Encodes a host call reply, refusing one past [`HOST_CALL_FRAME_LIMIT`].
fn encode_host_call_reply(
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
    result: HostCallResult,
) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(
        &WorkerInputFrame::<()>::host_call_reply(request_id, identity, call_id, result),
        HOST_CALL_FRAME_LIMIT,
    )
    .map_err(RuntimeError::from_wire_protocol)
}

fn encode_host_reply(
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
    decision: HostDecision,
) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(
        &WorkerInputFrame::<()>::host_reply(request_id, identity, call_id, decision),
        HOST_REPLY_FRAME_LIMIT,
    )
    .map_err(RuntimeError::from_wire_protocol)
}

pub(crate) fn encode_trace_configuration(
    revision: u64,
    identity: WorkerIdentity,
    include: &[String],
    exclude: &[String],
    capture_types: bool,
) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(
        &WorkerInputFrame::<()>::ConfigureTrace {
            revision,
            identity,
            include: include.to_vec(),
            exclude: exclude.to_vec(),
            capture_types,
        },
        TRACE_CONFIGURATION_FRAME_LIMIT,
    )
    .map_err(RuntimeError::from_wire_protocol)
}

async fn write_encoded_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> Result<(), RuntimeError> {
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;

    Ok(())
}

/// Reads one worker response frame and applies the bound a host request or a
/// host call has.
///
/// Every frame is bounded by [`DEFAULT_FRAME_LIMIT`] while it is read, before
/// its kind is known. A host request carries only fixed-width fields, so one
/// longer than [`HOST_REQUEST_FRAME_LIMIT`] is refused with a typed
/// frame-too-large error before [`ResponseSequence::accept`] sees it, and a
/// host call longer than [`HOST_CALL_FRAME_LIMIT`] the same way.
async fn read_response_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<WorkerResponseFrame, RuntimeError> {
    decode_response_frame(&read_frame_bytes(reader).await?)
}

fn decode_response_frame(bytes: &[u8]) -> Result<WorkerResponseFrame, RuntimeError> {
    let frame: WorkerResponseFrame = decode_frame(bytes)?;
    let limit = match frame {
        WorkerResponseFrame::HostRequest { .. } => HOST_REQUEST_FRAME_LIMIT,
        WorkerResponseFrame::HostCall { .. } => HOST_CALL_FRAME_LIMIT,
        _ => DEFAULT_FRAME_LIMIT,
    };

    if bytes.len() > limit {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::FrameTooLarge {
                length: bytes.len(),
                limit,
            },
        ));
    }

    Ok(frame)
}

pub(crate) async fn read_frame_bytes<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, RuntimeError> {
    PartialFrame::default().read(reader).await
}

/// The part of a frame read so far. A canceled read keeps it for the next one.
#[derive(Default)]
struct PartialFrame {
    length: Vec<u8>,
    body: Vec<u8>,
}

impl PartialFrame {
    /// Reads the rest of the frame.
    async fn read<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Vec<u8>, RuntimeError> {
        read_up_to(reader, &mut self.length, size_of::<u32>()).await?;
        let length = self
            .length
            .first_chunk()
            .map_or(0, |length| u32::from_be_bytes(*length)) as usize;

        if length > DEFAULT_FRAME_LIMIT {
            return Err(RuntimeError::from_wire_protocol(
                ProtocolError::FrameTooLarge {
                    length,
                    limit: DEFAULT_FRAME_LIMIT,
                },
            ));
        }

        read_up_to(reader, &mut self.body, length).await?;
        self.length.clear();

        Ok(std::mem::take(&mut self.body))
    }
}

/// Appends to `bytes` until it holds `length` of them.
async fn read_up_to<R: AsyncRead + Unpin>(
    reader: &mut R,
    bytes: &mut Vec<u8>,
    length: usize,
) -> Result<(), RuntimeError> {
    bytes.reserve_exact(length - bytes.len());

    while bytes.len() < length {
        let missing = (length - bytes.len()) as u64;

        match (&mut *reader).take(missing).read_buf(bytes).await {
            Ok(0) => return Err(RuntimeError::UnexpectedEof),
            Ok(_) => {}
            // Linux ends a Unix socket whose peer closed with input unread
            // with a reset, once the frames the peer sent have been read.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
                return Err(RuntimeError::UnexpectedEof);
            }
            Err(error) => return Err(RuntimeError::Io(error)),
        }
    }

    Ok(())
}

/// How long a start that failed on a closed stream waits for the status of a
/// process that is exiting.
pub(crate) const EXIT_STATUS_WAIT: Duration = Duration::from_secs(1);

/// Replaces the `error` of a start whose stream closed with how the process
/// ended, when it ends within [`EXIT_STATUS_WAIT`].
pub(crate) async fn exited_before_ready(
    error: RuntimeError,
    exit: impl Future<Output = std::io::Result<ExitStatus>>,
) -> RuntimeError {
    let stream_closed = match &error {
        RuntimeError::UnexpectedEof => true,
        RuntimeError::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
        ),
        _ => false,
    };
    if !stream_closed {
        return error;
    }

    match tokio::time::timeout(EXIT_STATUS_WAIT, exit).await {
        Ok(Ok(status)) => RuntimeError::WorkerExitedBeforeReady(status),
        Ok(Err(_)) | Err(_) => error,
    }
}

/// The exit code and the signal that ended a process, for its log line.
pub(crate) fn exit_fields(status: ExitStatus) -> (Option<i32>, Option<i32>) {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(windows)]
    let signal = None;

    (status.code(), signal)
}

/// Reads a worker's handshake, or the startup failure the `expected` worker
/// sent in its place.
async fn read_handshake<R: AsyncRead + Unpin>(
    reader: &mut R,
    expected: WorkerIdentity,
) -> Result<WorkerReady, RuntimeError> {
    let bytes = read_frame_bytes(reader).await?;
    if let Ok(failed) = ripht_php_protocol::decode_versioned_frame::<WorkerStartupFailed>(&bytes) {
        failed
            .ensure_valid(expected.slot_id(), expected.generation(), expected.pid())
            .map_err(RuntimeError::from_wire_protocol)?;
        return Err(RuntimeError::WorkerStartupFailed(failed.startup_failure));
    }

    ripht_php_protocol::decode_versioned_frame(&bytes).map_err(RuntimeError::from_wire_protocol)
}

pub(crate) fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, RuntimeError> {
    serde_json::from_slice(bytes)
        .map_err(ProtocolError::from)
        .map_err(RuntimeError::from_wire_protocol)
}

#[cfg(all(test, unix))]
mod tests;
