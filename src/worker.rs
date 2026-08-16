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
use std::sync::Arc;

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
pub const WORKER_TOKEN: &str = concat!("worker-v", 4);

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
    /// Reading the init frame failed, or it carried something unreadable.
    #[error("reading the worker init frame")]
    Init(#[source] crate::protocol::ProtocolError),
    /// Announcing readiness failed.
    #[error("announcing worker readiness")]
    Ready(#[source] crate::protocol::ProtocolError),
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
    /// Reading a request, or releasing it after execution, failed.
    #[error("reading or completing a request")]
    Input(#[source] crate::worker_input::WorkerInputError),
    /// The input reader did not shut down cleanly.
    #[error("shutting down the request reader")]
    ReaderShutdown(#[source] crate::worker_input::WorkerInputError),
    /// Emitting or completing a response failed.
    #[error("emitting or completing a response")]
    Response(#[from] crate::worker_response::WorkerResponseError),
    /// PHP execution failed outright, as distinct from returning an error page.
    #[error("PHP execution failed")]
    Execution(#[source] ripht_php_sapi::ExecutionError),
    /// The response to an unmappable request could not be sent.
    ///
    /// Names the limit because that is almost always the cause: a response
    /// buffer smaller than a short plain-text body.
    #[error(
        "could not send the {status} response for an unmappable request; the \
         response buffer limit is {limit} bytes"
    )]
    MappingResponse {
        /// The status the response would have carried.
        status: u16,
        /// The configured limit.
        limit: usize,
    },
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
        let init: WorkerInit<I> = read_frame(&mut stdin)
            .map_err(WorkerError::Init)?
            .ok_or(WorkerError::MissingInit)?;

        if init.protocol != PROTOCOL_VERSION {
            return Err(WorkerError::ProtocolVersion {
                expected: PROTOCOL_VERSION,
                actual: init.protocol,
            });
        }

        let pid = NonZeroU32::new(std::process::id()).ok_or(WorkerError::ProcessIdentity)?;
        let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
        let mut output = SharedOutput::new(protocol_stream().map_err(WorkerError::ProtocolStream)?);

        // Everything that can fail happens before the ready frame. A worker
        // that announces readiness and then fails to start has already told the
        // pool it can serve, and the pool has already counted the slot.
        let engine = (self.bootstrap)(init.payload)
            .map_err(|error| WorkerError::Bootstrap(Box::new(error)))?;
        let input =
            WorkerInput::<PhpRequestFrame>::spawn(stdin, identity).map_err(WorkerError::Input)?;

        write_frame(
            &mut output,
            &WorkerReady {
                protocol: PROTOCOL_VERSION,
                identity,
                runtime: engine.runtime,
            },
        )
        .map_err(WorkerError::Ready)?;

        while let Some(request) = input.next_request().map_err(WorkerError::Input)? {
            // Before the request, because the engine re-reads its selection at
            // every request boundary and not within one.
            //
            // A refusal is host input, not worker corruption: a malformed
            // pattern, one pattern too many, or a worker whose bootstrap never
            // registered the tracer — the last of which cannot be repaired in
            // this process and would therefore refuse every selection forever.
            // Ending the worker over any of them answers its whole queue
            // `WorkerUnavailable`, and the host resends the same selection to
            // the replacement, so the second worker dies the same way. The
            // previous selection stays in force instead.
            //
            // The protocol carries no frame for a worker to tell a host that a
            // selection was refused, and that gap is real. It is not a reason
            // to stay silent: this worker put its diagnostic stream on fd 1
            // precisely so anything it says reaches the host, so a refusal is
            // written there. An operator watching traces that never appear can
            // then find out why instead of inferring it.
            if let Some(selection) = input.take_trace_selection().map_err(WorkerError::Input)? {
                if let Err(refused) = apply_trace_selection(&engine.sapi, selection) {
                    eprintln!(
                        "[ripht-worker] trace selection refused, previous selection still in \
                         force: {refused}"
                    );
                }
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
                        .map_err(WorkerError::Execution)?;
                    let completed = input
                        .complete(request_id, request_identity)
                        .map_err(WorkerError::Input)?;

                    session.complete(report, completed)?;
                }
                Err(error) => {
                    let status = mapping_status(error.classification());

                    let mut sink = sink;

                    if !emit_mapping_response(&mut sink, status) {
                        return Err(WorkerError::MappingResponse {
                            status,
                            limit: self.buffer_limit,
                        });
                    }

                    let completed = input
                        .complete(request_id, request_identity)
                        .map_err(WorkerError::Input)?;

                    session.complete_without_execution(
                        WorkerExecutionReport::failure(status),
                        completed,
                    )?;
                }
            }
        }

        input.join().map_err(WorkerError::ReaderShutdown)?;

        Ok(())
    }
}

/// Applies a host-sent selection, treating an empty one as "stop tracing".
///
/// Empty is not the same as absent: handing an empty include list to the engine
/// arms recording that then matches nothing, which costs the per-request
/// selection work and reports an empty tree rather than no tree.
fn apply_trace_selection(
    sapi: &RiphtSapi,
    selection: TraceSelection,
) -> Result<(), ripht_php_sapi::TraceError> {
    if selection.include.is_empty() && selection.exclude.is_empty() {
        return sapi.clear_trace_patterns();
    }

    let mut patterns = TracePatterns::new();
    for pattern in selection.include {
        patterns = patterns.include(pattern);
    }
    for pattern in selection.exclude {
        patterns = patterns.exclude(pattern);
    }

    sapi.set_trace_patterns(&patterns)
}

/// A request the worker could not turn into an execution is answered, not fatal.
///
/// The alternative — propagating — kills the process over one bad request and
/// takes every subsequent request in that worker's queue with it.
fn mapping_status(class: RequestMapErrorClass) -> u16 {
    // Exhaustive on purpose. `RequestMapErrorClass` is `#[non_exhaustive]`, but
    // that binds other crates rather than this one, so a variant added later is
    // a compile error here — which is where the choice of status belongs.
    match class {
        RequestMapErrorClass::BadRequest => 400,
        RequestMapErrorClass::Server => 500,
    }
}

/// Answers a request that could not be mapped, without running PHP.
///
/// Reports whether the response reached the sink. The likely refusal is a
/// buffer limit smaller than the body, which the sink does not record as a
/// failure — so without this the response stays open and completion reports a
/// protocol fault naming neither the limit nor the body.
fn emit_mapping_response<W>(sink: &mut WorkerResponseSink<W>, status: u16) -> bool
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

    sink.send_headers(status, &headers) == SinkResult::Continue
        && sink.write(body) == SinkResult::Continue
        && sink.finish() == SinkResult::Continue
}

/// Reserves stdout for protocol frames and points fd 1 at stderr.
///
/// PHP writes to stdout — `echo` before headers, an extension's `printf`, a
/// startup warning — and the frame stream is length-prefixed, so one stray byte
/// desynchronises it permanently with no way to resynchronise. Duplicating the
/// descriptor first means frames keep a private channel while everything that
/// still writes to fd 1 lands on stderr, where a host reads it as diagnostics.
#[cfg(not(unix))]
fn protocol_stream() -> io::Result<std::fs::File> {
    Err(io::Error::other(
        "reserving a private frame channel needs descriptor duplication, which \
         this platform does not provide; without it a worker cannot keep PHP \
         output out of the protocol stream",
    ))
}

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
/// Shared rather than handed over because each session needs it and `File` is
/// not `Clone`. No lock of its own: [`ResponseSink`] carries no `Send` bound,
/// so a sink cannot leave the thread that made it, and each session already
/// holds its writer behind a mutex. A second lock here would guard a thread
/// that cannot exist — and would not guard what matters anyway, since one
/// frame is three writes and this would release between them.
#[derive(Clone)]
struct SharedOutput(Arc<std::fs::File>);

impl SharedOutput {
    fn new(output: std::fs::File) -> Self {
        Self(Arc::new(output))
    }
}

impl Write for SharedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (&*self.0).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The re-exec token names the protocol it belongs to.
    ///
    /// Two constants that must agree, in two files: a host and a worker from
    /// different builds should refuse each other at the environment rather than
    /// midway through a handshake, which only works if the token moves when the
    /// protocol does.
    #[test]
    fn the_worker_token_names_the_protocol_version() {
        assert_eq!(WORKER_TOKEN, format!("worker-v{PROTOCOL_VERSION}"));
    }

    /// Absence of the variable is not a worker, and neither is a wrong value.
    #[test]
    fn only_the_exact_token_marks_a_worker_process() {
        // SAFETY: single-threaded test, and the variable is read by nothing
        // else in this process.
        unsafe {
            std::env::remove_var(WORKER_ENV);
        }
        assert!(!is_worker_process());

        // SAFETY: as above.
        unsafe {
            std::env::set_var(WORKER_ENV, "worker-v3");
        }
        assert!(
            !is_worker_process(),
            "a token from another protocol is not this worker"
        );

        // SAFETY: as above.
        unsafe {
            std::env::set_var(WORKER_ENV, WORKER_TOKEN);
        }
        assert!(is_worker_process());

        // SAFETY: as above.
        unsafe {
            std::env::remove_var(WORKER_ENV);
        }
    }

    /// Each class maps to the status a host would send for it.
    ///
    /// The match is exhaustive rather than defaulted, so a class added later
    /// stops the build here instead of silently reporting 500.
    #[test]
    fn each_mapping_failure_reports_its_own_status() {
        assert_eq!(mapping_status(RequestMapErrorClass::BadRequest), 400);
        assert_eq!(mapping_status(RequestMapErrorClass::Server), 500);
    }

    /// A response answered without PHP says so, without claiming an abort.
    ///
    /// `aborted` would tell a host the client received a partial response. The
    /// client received all of it; PHP simply never produced it.
    #[test]
    fn a_report_for_an_unmappable_request_is_not_an_abort() {
        let report = WorkerExecutionReport::failure(400);

        assert_eq!(report.status_code, 400);
        assert_eq!(report.exit_status, 1);
        assert!(!report.php_success);
        assert!(!report.aborted, "the response was delivered in full");
        assert!(report.abort_reason.is_none());
    }
}
