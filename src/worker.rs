//! The worker process: handshake, request loop, and response completion.
//!
//! A PHP worker is a child process that reads framed requests on stdin, runs
//! each through the embedded engine, and writes framed responses back. Every
//! consumer that spawns one needs the same loop, and the parts that differ
//! between consumers are few enough to pass in.
//!
//! # What a consumer supplies
//!
//! Four things, because four things genuinely cannot be decided here:
//!
//! - the **init payload** type, which the host defines and the worker only
//!   forwards
//! - the **bootstrap**, which owns engine startup — see below
//! - the **shutdown relay source**, which reads the consumer's own shutdown
//!   state
//! - the **response buffer limit**, which has to agree with whatever limit the
//!   consumer's HTTP layer enforces
//!
//! # Why bootstrap owns startup rather than being called around it
//!
//! Engine startup is not a single call a caller can be scheduled around. A real
//! consumer renders a `php.ini` before it, masks `PHPRC` and `PHP_INI_SCAN_DIR`
//! *across* it, and then — after the engine is live — applies ini overrides,
//! replaces the process environment, and publishes host facts the engine's
//! native functions will read. So the bootstrap is handed the moment, not
//! placed beside it: it receives the payload and returns a started engine.
//!
//! It also returns the [`WorkerRuntimeIdentity`], because every input to that
//! identity — build fingerprint, PHP version, extension manifest — is a
//! consumer fact.

use std::io::{self, Write};
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use ripht_php_sapi::{ResponseHeader, ResponseSink, RiphtSapi, SinkResult, TracePatterns};
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::protocol::{
    PROTOCOL_VERSION, ShutdownRelay, WorkerExecutionReport, WorkerIdentity, WorkerInit,
    WorkerReady, WorkerRuntimeIdentity, read_frame, write_frame,
};
use crate::request::PhpRequestFrame;
use crate::worker_response::DEFAULT_RESPONSE_BUFFER_LIMIT;
use crate::{
    RequestMapErrorClass, TraceSelection, WorkerInput, WorkerResponseSession, WorkerResponseSink,
    execution_context,
};

/// Environment variable naming a process as a Ripht worker.
///
/// A worker is the same executable re-run with this set, rather than a separate
/// binary, so a host ships one artifact. Gating on the environment rather than
/// on `argv` keeps the signal invisible to whatever argument parsing the
/// consumer already does.
pub const WORKER_ENV: &str = "RIPHT_WORKER";

/// The value [`WORKER_ENV`] carries, versioned with the wire protocol.
///
/// Versioned so a host and a worker from different builds refuse each other at
/// the environment rather than midway through a handshake.
pub const WORKER_TOKEN: &str = "worker-v4";

/// Whether this process was spawned to serve requests.
///
/// Check this before any argument parsing and return straight into
/// [`PhpWorker::serve`] when it holds.
#[must_use]
pub fn is_worker_process() -> bool {
    std::env::var_os(WORKER_ENV).is_some_and(|value| value == WORKER_TOKEN)
}

/// A started engine and the identity to announce for it.
///
/// Returned by the bootstrap. The engine handle is `!Send`, which pins the
/// whole worker to the thread that built it.
pub struct WorkerEngine {
    /// The started engine.
    pub sapi: RiphtSapi,
    /// What this worker reports about the runtime it is running.
    pub runtime: WorkerRuntimeIdentity,
}

/// Why a worker stopped.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum WorkerError {
    /// The parent-to-worker stream failed, or carried something unreadable.
    #[error(transparent)]
    Protocol(#[from] crate::protocol::ProtocolError),
    /// The stream ended before the init frame.
    #[error("worker input ended before the init frame")]
    MissingInit,
    /// The parent speaks a different protocol version.
    #[error("worker speaks protocol {expected}, parent sent {actual}")]
    ProtocolVersion {
        /// What this worker was built against.
        expected: u32,
        /// What the parent announced.
        actual: u32,
    },
    /// The process reported an unusable id.
    #[error("process id must be nonzero")]
    ProcessIdentity,
    /// The frame channel could not be separated from diagnostic output.
    #[error("reserving stdout for protocol frames: {0}")]
    ProtocolStream(#[source] io::Error),
    /// The consumer's bootstrap failed.
    #[error("worker bootstrap failed: {0}")]
    Bootstrap(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Reading or completing a request failed.
    #[error(transparent)]
    Input(#[from] crate::worker_input::WorkerInputError),
    /// Emitting or completing a response failed.
    #[error(transparent)]
    Response(#[from] crate::worker_response::WorkerResponseError),
    /// PHP execution failed outright, as distinct from returning an error page.
    #[error("PHP execution failed: {0}")]
    Execution(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A trace selection arrived that the engine refused.
    #[error("applying the host's trace selection: {0}")]
    TraceSelection(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Drives one worker process from handshake to clean end of stream.
pub struct PhpWorker<I, B> {
    bootstrap: B,
    buffer_limit: usize,
    relay: Option<RelaySource>,
    payload: PhantomData<fn() -> I>,
}

type RelaySource = Arc<dyn Fn() -> io::Result<Option<ShutdownRelay>> + Send + Sync>;

impl<I, B, E> PhpWorker<I, B>
where
    I: DeserializeOwned,
    B: FnOnce(I) -> Result<WorkerEngine, E>,
    E: std::error::Error + Send + Sync + 'static,
{
    /// Creates a worker that starts its engine through `bootstrap`.
    pub fn new(bootstrap: B) -> Self {
        Self {
            bootstrap,
            buffer_limit: DEFAULT_RESPONSE_BUFFER_LIMIT,
            relay: None,
            payload: PhantomData,
        }
    }

    /// Sets the largest ordinary response body held before it is sent.
    ///
    /// Match this to whatever limit the consumer's HTTP layer enforces. A
    /// worker that buffers more than the host will accept produces a response
    /// the host then refuses, which reads as a worker fault rather than a
    /// configuration disagreement.
    #[must_use]
    pub fn response_buffer_limit(mut self, bytes: usize) -> Self {
        self.buffer_limit = bytes;
        self
    }

    /// Samples the consumer's shutdown state for each relay-capable frame.
    ///
    /// A host learns that PHP asked to shut down from the response frames
    /// themselves, so the sample has to be taken per frame rather than once.
    #[must_use]
    pub fn shutdown_relay_source(
        mut self,
        source: impl Fn() -> io::Result<Option<ShutdownRelay>> + Send + Sync + 'static,
    ) -> Self {
        self.relay = Some(Arc::new(source));
        self
    }

    /// Runs until the parent closes the request stream.
    ///
    /// # Errors
    ///
    /// Any handshake, bootstrap, protocol, or execution failure. A malformed
    /// *request* is not one of these — it is answered with a status and the
    /// worker stays available.
    pub fn serve(self) -> Result<(), WorkerError> {
        let mut stdin = io::stdin();
        let init: WorkerInit<I> = read_frame(&mut stdin)?.ok_or(WorkerError::MissingInit)?;

        if init.protocol != PROTOCOL_VERSION {
            return Err(WorkerError::ProtocolVersion {
                expected: PROTOCOL_VERSION,
                actual: init.protocol,
            });
        }

        let pid = NonZeroU32::new(std::process::id()).ok_or(WorkerError::ProcessIdentity)?;
        let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
        let mut output = SharedOutput::new(protocol_stream().map_err(WorkerError::ProtocolStream)?);

        // Before the ready frame: a worker that announces readiness and then
        // fails to start has already told the pool it can serve.
        let engine = (self.bootstrap)(init.payload)
            .map_err(|error| WorkerError::Bootstrap(Box::new(error)))?;

        write_frame(
            &mut output,
            &WorkerReady {
                protocol: PROTOCOL_VERSION,
                identity,
                runtime: engine.runtime,
            },
        )?;

        let input = WorkerInput::<PhpRequestFrame>::spawn(stdin, identity)?;

        while let Some(request) = input.next_request()? {
            // Before the request, because the engine re-reads its selection at
            // every request boundary and not within one.
            if let Some(selection) = input.take_trace_selection()? {
                apply_trace_selection(&engine.sapi, &selection)?;
            }

            let request_id = request.request_id();
            let request_identity = request.identity();
            let (payload, options) = request.into_payload_and_options();
            let mut session = WorkerResponseSession::with_buffer_limit(
                output.clone(),
                request_id,
                request_identity,
                self.buffer_limit,
            );

            if let Some(relay) = &self.relay {
                let relay = Arc::clone(relay);
                session = session.with_shutdown_relay_source(move || relay())?;
            }

            let sink = session.take_sink()?;

            match execution_context(&payload) {
                Ok(context) => {
                    let context = context
                        .var("RIPHT_REQUEST_ID", request_id.to_string())
                        .var("RIPHT_WORKER_ID", request_identity.slot_id().to_string())
                        .var(
                            "RIPHT_WORKER_GENERATION",
                            request_identity.generation().get().to_string(),
                        );
                    let report = engine
                        .sapi
                        .execute_with_sink_and_options(context, sink, options)
                        .map_err(|error| WorkerError::Execution(Box::new(error)))?;
                    let completed = input.complete(request_id, request_identity)?;

                    session.complete(report, completed)?;
                }
                Err(error) => {
                    let status = mapping_status(error.classification());

                    emit_mapping_response(sink, status);

                    let completed = input.complete(request_id, request_identity)?;

                    session.complete_without_execution(
                        WorkerExecutionReport::failure(status),
                        completed,
                    )?;
                }
            }
        }

        input.join()?;

        Ok(())
    }
}

/// Applies a host-sent selection, treating an empty one as "stop tracing".
///
/// Empty is not the same as absent: handing an empty include list to the engine
/// arms recording that then matches nothing, which costs the per-request
/// selection work and reports an empty tree rather than no tree.
fn apply_trace_selection(sapi: &RiphtSapi, selection: &TraceSelection) -> Result<(), WorkerError> {
    let boxed = |error: ripht_php_sapi::TraceError| WorkerError::TraceSelection(Box::new(error));

    if selection.include.is_empty() && selection.exclude.is_empty() {
        return sapi.clear_trace_patterns().map_err(boxed);
    }

    let mut patterns = TracePatterns::new();
    for pattern in &selection.include {
        patterns = patterns.include(pattern.clone());
    }
    for pattern in &selection.exclude {
        patterns = patterns.exclude(pattern.clone());
    }

    sapi.set_trace_patterns(&patterns).map_err(boxed)
}

/// A request the worker could not turn into an execution is answered, not fatal.
///
/// The alternative — propagating — kills the process over one bad request and
/// takes every subsequent request in that worker's queue with it.
fn mapping_status(class: RequestMapErrorClass) -> u16 {
    match class {
        RequestMapErrorClass::BadRequest => 400,
        // A class added later is a server-side surprise until it is classified
        // deliberately, so it reports as one.
        _ => 500,
    }
}

/// Answers a request that could not be mapped, without running PHP.
///
/// Sink failures are deliberately not surfaced here. The sink records the first
/// one and completion re-raises it ahead of every other check, so returning it
/// twice would report the same fault from two places — and the second report
/// would arrive from a function whose job was the body, not the transport.
fn emit_mapping_response<W>(mut sink: WorkerResponseSink<W>, status: u16)
where
    W: Write + 'static,
{
    let body: &[u8] = if status == 400 {
        b"bad request\n"
    } else {
        b"server error\n"
    };
    let headers = [ResponseHeader::new(
        "content-type",
        "text/plain; charset=utf-8",
    )];

    if sink.send_headers(status, &headers) == SinkResult::Continue
        && sink.write(body) == SinkResult::Continue
    {
        let _ = sink.finish();
    }
}

/// Reserves stdout for protocol frames and points fd 1 at stderr.
///
/// PHP writes to stdout — `echo` before headers, an extension's `printf`, a
/// startup warning — and the frame stream is length-prefixed, so one stray byte
/// desynchronises it permanently with no way to resynchronise. Duplicating the
/// descriptor first means frames keep a private channel while everything that
/// still writes to fd 1 lands on stderr, where a host reads it as diagnostics.
#[cfg(unix)]
fn protocol_stream() -> io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::io::AsRawFd;

    let stdout_fd = io::stdout().as_raw_fd();
    // SAFETY: `dup` returns a new owned descriptor or a negative error code.
    let frames = unsafe { libc::dup(stdout_fd) };
    if frames < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `frames` is the descriptor `dup` just returned and is owned here.
    let frames = unsafe { std::fs::File::from_raw_fd(frames) };
    let stderr_fd = io::stderr().as_raw_fd();

    // SAFETY: both are process-owned standard streams. The duplicate above
    // keeps the frame channel; fd 1 becomes the diagnostic stream before PHP
    // can write a byte to it.
    if unsafe { libc::dup2(stderr_fd, stdout_fd) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(frames)
}

/// One writer, shared between the handshake and every response session.
///
/// Frames are written from the engine thread and from sinks that outlive a
/// single call, so the descriptor is shared rather than handed over.
#[derive(Clone)]
struct SharedOutput(Arc<Mutex<std::fs::File>>);

impl SharedOutput {
    fn new(output: std::fs::File) -> Self {
        Self(Arc::new(Mutex::new(output)))
    }
}

impl Write for SharedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("worker output lock poisoned"))?
            .write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("worker output lock poisoned"))?
            .flush()
    }
}
