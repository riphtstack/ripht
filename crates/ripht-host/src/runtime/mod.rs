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
use crate::process::inheritance::{ChildDescriptors, restore_ignored_hangup};
use crate::process::{ProcessIdentity, ProcessSignal, ProcessTopology};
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
    DEFAULT_FRAME_LIMIT, FrameBytes, FrameLengths, HOST_CALL_FRAME_LIMIT, HOST_REPLY_FRAME_LIMIT,
    HOST_REQUEST_FRAME_LIMIT, HostCallFailure, HostCallResult, HostDecision, HostRefusal,
    ProtocolError, TRACE_CONFIGURATION_FRAME_LIMIT, TraceSelectionRefusal, WorkerControlAction,
    WorkerIdentity, WorkerInit, WorkerInputFrame, WorkerReady, WorkerResponseFrame,
    WorkerRuntimeIdentity, WorkerStartupFailed, encode_frame_start, is_event_stream,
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

/// Writes one handshake message.
pub(crate) async fn write_versioned_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), RuntimeError> {
    let mut message = Vec::new();
    ripht_php_protocol::write_versioned_frame(&mut message, value)
        .map_err(RuntimeError::from_wire_protocol)?;
    writer.write_all(&message).await?;
    writer.flush().await?;

    Ok(())
}

/// A frame ready to write: its lengths and JSON, and the bytes after them.
pub(crate) struct EncodedFrame {
    start: Vec<u8>,
    bytes: Vec<u8>,
}

impl EncodedFrame {
    /// Takes the bytes out of `frame`, so a request body is held once.
    fn new<T: Serialize + FrameBytes>(mut frame: T, limit: usize) -> Result<Self, RuntimeError> {
        let bytes = match frame.bytes_mut() {
            Some(bytes) => std::mem::take(bytes),
            None => frame.bytes().to_vec(),
        };
        let start = encode_frame_start(&frame, bytes.len(), limit)
            .map_err(RuntimeError::from_wire_protocol)?;

        Ok(Self { start, bytes })
    }

    async fn write<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<(), RuntimeError> {
        writer.write_all(&self.start).await?;
        writer.write_all(&self.bytes).await?;
        writer.flush().await?;

        Ok(())
    }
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
/// restarted: a read cut short after its lengths would split a frame.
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
) -> Result<EncodedFrame, RuntimeError> {
    EncodedFrame::new(
        WorkerInputFrame::<()>::host_call_reply(request_id, identity, call_id, result),
        HOST_CALL_FRAME_LIMIT,
    )
}

fn encode_host_reply(
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
    decision: HostDecision,
) -> Result<EncodedFrame, RuntimeError> {
    EncodedFrame::new(
        WorkerInputFrame::<()>::host_reply(request_id, identity, call_id, decision),
        HOST_REPLY_FRAME_LIMIT,
    )
}

pub(crate) fn encode_trace_configuration(
    revision: u64,
    identity: WorkerIdentity,
    include: &[String],
    exclude: &[String],
    capture_types: bool,
) -> Result<EncodedFrame, RuntimeError> {
    EncodedFrame::new(
        WorkerInputFrame::<()>::ConfigureTrace {
            revision,
            identity,
            include: include.to_vec(),
            exclude: exclude.to_vec(),
            capture_types,
        },
        TRACE_CONFIGURATION_FRAME_LIMIT,
    )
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
    decode_response_frame(PartialFrame::default().read(reader).await?)
}

fn decode_response_frame(parts: FrameParts) -> Result<WorkerResponseFrame, RuntimeError> {
    let length = parts.json.len() + parts.bytes.len();
    let frame = parts.decode()?;
    let limit = match frame {
        WorkerResponseFrame::HostRequest { .. } => HOST_REQUEST_FRAME_LIMIT,
        WorkerResponseFrame::HostCall { .. } => HOST_CALL_FRAME_LIMIT,
        _ => DEFAULT_FRAME_LIMIT,
    };

    if length > limit {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::FrameTooLarge { length, limit },
        ));
    }

    Ok(frame)
}

/// The JSON and the bytes of one whole frame.
pub(crate) struct FrameParts {
    json: Vec<u8>,
    bytes: Vec<u8>,
}

impl FrameParts {
    pub(crate) fn decode<T: DeserializeOwned + FrameBytes>(self) -> Result<T, RuntimeError> {
        ripht_php_protocol::decode_frame(&self.json, self.bytes)
            .map_err(RuntimeError::from_wire_protocol)
    }
}

/// The part of a frame read so far. A canceled read keeps it for the next one.
#[derive(Default)]
pub(crate) struct PartialFrame {
    lengths: Vec<u8>,
    json: Vec<u8>,
    bytes: Vec<u8>,
}

impl PartialFrame {
    /// Reads the rest of the frame.
    pub(crate) async fn read<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<FrameParts, RuntimeError> {
        read_up_to(reader, &mut self.lengths, FrameLengths::SIZE).await?;
        let start = self.lengths.first_chunk().expect("read above");
        let lengths = FrameLengths::decode(*start, DEFAULT_FRAME_LIMIT)
            .map_err(RuntimeError::from_wire_protocol)?;

        read_up_to(reader, &mut self.json, lengths.json).await?;
        read_up_to(reader, &mut self.bytes, lengths.bytes).await?;
        self.lengths.clear();

        Ok(FrameParts {
            json: std::mem::take(&mut self.json),
            bytes: std::mem::take(&mut self.bytes),
        })
    }
}

/// Reads the JSON of one handshake message.
pub(crate) async fn read_versioned_json<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, RuntimeError> {
    let mut length = Vec::new();
    read_up_to(reader, &mut length, size_of::<u32>()).await?;
    let length = u32::from_be_bytes(*length.first_chunk().expect("read above")) as usize;

    if length > DEFAULT_FRAME_LIMIT {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::FrameTooLarge {
                length,
                limit: DEFAULT_FRAME_LIMIT,
            },
        ));
    }

    let mut json = Vec::new();
    read_up_to(reader, &mut json, length).await?;

    Ok(json)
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
    let json = read_versioned_json(reader).await?;
    if let Ok(failed) = ripht_php_protocol::decode_versioned_frame::<WorkerStartupFailed>(&json) {
        failed
            .ensure_valid(expected.slot_id(), expected.generation(), expected.pid())
            .map_err(RuntimeError::from_wire_protocol)?;
        return Err(RuntimeError::WorkerStartupFailed(failed.startup_failure));
    }

    ripht_php_protocol::decode_versioned_frame(&json).map_err(RuntimeError::from_wire_protocol)
}

#[cfg(all(test, unix))]
mod tests;
