//! Worker process lifecycle: descriptor setup, handshake, request loop, and
//! clean shutdown.
//!
//! A PHP worker is a child process launched by the host. It reads framed
//! requests, runs each one through the embedded PHP engine, and writes framed
//! responses back.
//!
//! # Descriptor separation
//!
//! On Unix, the host launches the worker with:
//! - `fd 0` (`stdin`) carrying incoming request frames,
//! - `fd 1` (`stdout`) carrying outgoing response frames,
//! - `fd 2` (`stderr`) carrying application stderr, and
//! - `fd 3` ([`WORKER_APPLICATION_STDOUT_FD`]) carrying application stdout.
//!
//! Before starting PHP, [`PhpWorker::serve`] duplicates `fd 0` and `fd 1` onto
//! private close-on-exec descriptors, replaces `fd 0` with `/dev/null`, and
//! moves `fd 3` onto `fd 1`. PHP and any child processes it spawns therefore
//! see normal `STDIN`/`STDOUT`/`STDERR` and can never write stray bytes into
//! the protocol pipe.
//!
//! On Windows, the host passes dedicated named-pipe handles via
//! `WORKER_CHANNEL_ENV`, leaving `stdin`, `stdout`, and `stderr` untouched.
//!
//! # Template mode vs. standalone workers
//!
//! On Unix, when the host starts the process with `WORKER_TEMPLATE_ENV=1`,
//! [`PhpWorker::serve`] enters template mode: it runs the bootstrap callback
//! once to start PHP (initializing shared OPcache memory), then forks each
//! worker on demand from that single-threaded template. Each forked child
//! enters the same request loop with its own request/response pipes.
//!
//! # What the caller supplies
//!
//! Callers customize [`PhpWorker`] with:
//! - an **init payload** type deserialized from the host's startup frame,
//! - a **bootstrap** closure that configures `php.ini`, starts [`Engine`],
//!   registers native functions/extensions, and returns a [`WorkerEngine`],
//! - optional **response buffer limit**, **extension fingerprint**,
//!   **on-ready**, **request scope**, and **after-request** hooks.

use std::any::Any;
use std::error::Error as StdError;
use std::fmt;
use std::io::{self, Write};
use std::marker::PhantomData;
use std::num::NonZeroU32;
#[cfg(unix)]
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use ripht_php_sapi::{Engine, ResponseHeader, ResponseSink, SinkResult, TraceError};
#[cfg(unix)]
use ripht_php_sapi::{ExecutionError, ExecutionReport};
use serde::de::DeserializeOwned;

use crate::worker_input::WorkerInputError;
use crate::worker_response::{DEFAULT_RESPONSE_BUFFER_LIMIT, WorkerResponseError};
use crate::{
    RequestMapErrorClass, TraceUpdate, WorkerInput, WorkerResponseSession, WorkerResponseSink,
    execution_context,
};
use ripht_php_protocol::PhpRequestFrame;
use ripht_php_protocol::{
    PROTOCOL_VERSION, ProtocolError, WorkerExecutionReport, WorkerIdentity, WorkerInit,
    WorkerReady, WorkerResponseFrame, WorkerRuntimeIdentity, WorkerStartupFailed,
    read_versioned_frame, write_frame, write_versioned_frame,
};

/// Environment variable that marks a process as a Ripht worker.
///
/// The host re-runs the same executable with this variable set rather than
/// shipping a separate worker binary. Using an environment variable instead of
/// a CLI flag keeps it out of the executable's normal argument parsing.
pub use ripht_php_protocol::WORKER_ENV;

/// The value a host gives [`WORKER_ENV`]: `worker-v` and its protocol version.
pub use ripht_php_protocol::WORKER_TOKEN;

/// Reports whether the host asked this worker to register PHP's function
/// trace observer at engine startup.
///
/// Call this inside your bootstrap closure before [`Engine::start`] and pass
/// the result to [`ripht_php_sapi::SapiConfig::function_tracing`].
#[must_use]
pub fn is_trace_observer_requested() -> bool {
    std::env::var_os(ripht_php_protocol::WORKER_TRACE_ENV)
        .is_some_and(|value| value == ripht_php_protocol::WORKER_TRACE_TOKEN)
}

/// Fixed Unix file descriptor (`fd 3`) that carries application stdout into a
/// worker process.
///
/// Before PHP starts, [`PhpWorker::serve`] duplicates inherited `fd 1` to a
/// private descriptor for protocol frames and moves this descriptor onto
/// `fd 1` so PHP's `STDOUT` writes go to the application stream instead of
/// corrupting the protocol pipe.
pub use ripht_php_protocol::WORKER_APPLICATION_STDOUT_FD;

/// Reports whether this process was launched by a Ripht host as a worker.
///
/// Call this at the very start of `main`, before parsing CLI arguments. When
/// it returns `true`, run [`PhpWorker::serve`] and exit.
///
/// It is `true` for a host of any protocol version. [`PhpWorker::serve`]
/// refuses a version other than its own and names both.
#[must_use]
pub fn is_worker_process() -> bool {
    std::env::var_os(WORKER_ENV)
        .is_some_and(|value| value.as_encoded_bytes().starts_with(b"worker-v"))
}

/// Runtime identity returned by a worker's bootstrap closure after starting
/// PHP via [`Engine::start`].
///
/// The worker sends [`runtime`](Self::runtime) in its [`WorkerReady`]
/// handshake so the host can verify that the worker's PHP build and extensions
/// match what the host expects.
#[non_exhaustive]
pub struct WorkerEngine {
    /// What this worker reports about the runtime it is running.
    pub runtime: WorkerRuntimeIdentity,
}

impl WorkerEngine {
    /// Creates a [`WorkerEngine`] announcing the given `runtime` identity.
    #[must_use]
    pub fn new(runtime: WorkerRuntimeIdentity) -> Self {
        Self { runtime }
    }
}

/// Errors that terminate a [`PhpWorker`] process.
///
/// Malformed HTTP requests do not produce a `WorkerError`: the worker responds
/// to them with an HTTP `400` or `500` response and keeps serving.
///
/// Its text holds the underlying error, so
/// [`source`](std::error::Error::source) returns only what the text of an
/// application's own error leaves out.
#[non_exhaustive]
#[derive(Debug)]
pub enum WorkerError {
    /// Installing shutdown signal or console handlers failed.
    ShutdownSignals(io::Error),
    /// Reading the init frame failed, or it carried something unreadable.
    Init(ProtocolError),
    /// Announcing readiness failed.
    Ready(ProtocolError),
    /// The stream ended before the init frame.
    MissingInit,
    /// The parent speaks a different protocol version.
    ProtocolVersion {
        /// What this worker was built against.
        expected: u32,
        /// What the parent announced.
        actual: u32,
    },
    /// The process reported an unusable id.
    ProcessIdentity,
    /// The frame channel could not be separated from diagnostic output.
    ProtocolStream(io::Error),
    /// The request channel could not be taken off descriptor 0.
    RequestStream(io::Error),
    /// The worker template could not read its host's commands or report to it.
    #[cfg(unix)]
    Template(ProtocolError),
    /// The consumer's bootstrap failed.
    Bootstrap(Box<dyn StdError + Send + Sync>),
    /// Reading a request, or releasing it after execution, failed.
    Input(WorkerInputError),
    /// The input reader did not shut down cleanly.
    ReaderShutdown(WorkerInputError),
    /// Emitting or completing a response failed.
    Response(WorkerResponseError),
    /// PHP execution failed outright, as distinct from returning an error page.
    Execution(ripht_php_sapi::ExecutionError),
    /// The response to an unmappable request could not be sent.
    ///
    /// Names the limit because that is almost always the cause: a response
    /// buffer smaller than a short plain-text body.
    MappingResponse {
        /// The status the response would have carried.
        status: u16,
        /// The configured limit.
        limit: usize,
    },
    /// The consumer's after-request hook panicked.
    ///
    /// The hook resets state the next request must not see, so a hook that did
    /// not finish leaves that state unknown. The worker stops rather than run
    /// another request on it; the host responds to the request that was in flight
    /// as a worker failure and starts a replacement.
    AfterRequestPanic(String),
    /// Opening the consumer's execution scope failed before PHP entered.
    RequestScope(Box<dyn StdError + Send + Sync>),
    /// The consumer's execution-scope factory panicked before PHP entered.
    RequestScopePanic(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShutdownSignals(error) => {
                write!(
                    formatter,
                    "installing worker shutdown signal handlers: {error}"
                )
            }
            Self::Init(error) => write!(formatter, "reading the worker init frame: {error}"),
            Self::Ready(error) => write!(formatter, "announcing worker readiness: {error}"),
            Self::MissingInit => formatter.write_str("worker input ended before the init frame"),
            Self::ProtocolVersion { expected, actual } => write!(
                formatter,
                "worker speaks protocol {expected}, parent sent {actual}"
            ),
            Self::ProcessIdentity => formatter.write_str("process id must be nonzero"),
            Self::ProtocolStream(error) => {
                write!(formatter, "reserving stdout for protocol frames: {error}")
            }
            Self::RequestStream(error) => {
                write!(formatter, "reserving stdin for request frames: {error}")
            }
            #[cfg(unix)]
            Self::Template(error) => write!(formatter, "running the worker template: {error}"),
            Self::Bootstrap(error) => write!(formatter, "worker bootstrap failed: {error}"),
            Self::Input(error) => {
                write!(formatter, "reading or completing a request: {error}")
            }
            Self::ReaderShutdown(error) => {
                write!(formatter, "shutting down the request reader: {error}")
            }
            Self::Response(error) => {
                write!(formatter, "emitting or completing a response: {error}")
            }
            Self::Execution(error) => write!(formatter, "PHP execution failed: {error}"),
            Self::MappingResponse { status, limit } => write!(
                formatter,
                "could not send the {status} response for an unmappable request; the response \
                 buffer limit is {limit} bytes"
            ),
            Self::AfterRequestPanic(message) => {
                write!(formatter, "the after-request hook panicked: {message}")
            }
            Self::RequestScope(error) => {
                write!(formatter, "opening the request execution scope: {error}")
            }
            Self::RequestScopePanic(message) => write!(
                formatter,
                "the request execution-scope factory panicked: {message}"
            ),
        }
    }
}

impl StdError for WorkerError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::ShutdownSignals(error)
            | Self::ProtocolStream(error)
            | Self::RequestStream(error) => error.source(),
            Self::Init(error) | Self::Ready(error) => error.source(),
            #[cfg(unix)]
            Self::Template(error) => error.source(),
            Self::Bootstrap(error) | Self::RequestScope(error) => error.source(),
            Self::Input(error) | Self::ReaderShutdown(error) => error.source(),
            Self::Response(error) => error.source(),
            Self::Execution(error) => error.source(),
            Self::MissingInit
            | Self::ProtocolVersion { .. }
            | Self::ProcessIdentity
            | Self::MappingResponse { .. }
            | Self::AfterRequestPanic(_)
            | Self::RequestScopePanic(_) => None,
        }
    }
}

impl From<WorkerResponseError> for WorkerError {
    fn from(error: WorkerResponseError) -> Self {
        Self::Response(error)
    }
}

/// Runs a single PHP worker process from startup handshake to clean EOF.
///
/// Configure the worker with its builder methods and call [`serve`](Self::serve)
/// when [`is_worker_process`] returns `true`.
pub struct PhpWorker<I, B> {
    bootstrap: B,
    drain_on_signal: bool,
    requests: RequestLoop,
    payload: PhantomData<fn() -> I>,
}

/// What every request a started worker serves runs with.
struct RequestLoop {
    buffer_limit: usize,
    extension_fingerprint: String,
    request_scope: Option<RequestScopeFactory>,
    on_ready: Option<Box<dyn FnOnce(WorkerReporter) + Send + Sync>>,
    after_request: Option<AfterRequest>,
}

type RequestScope = Box<dyn Any>;

type RequestScopeFactory =
    Box<dyn Fn() -> Result<RequestScope, Box<dyn StdError + Send + Sync>> + Send + Sync>;

type AfterRequest = Box<dyn Fn() + Send + Sync>;

impl<I, B, E> PhpWorker<I, B>
where
    I: DeserializeOwned,
    B: FnOnce(I) -> Result<WorkerEngine, E>,
    E: std::error::Error + Send + Sync + 'static,
{
    /// Creates a worker that initializes PHP by calling `bootstrap` with the
    /// host's startup payload.
    pub fn new(bootstrap: B) -> Self {
        Self {
            bootstrap,
            drain_on_signal: false,
            requests: RequestLoop {
                buffer_limit: DEFAULT_RESPONSE_BUFFER_LIMIT,
                extension_fingerprint: String::new(),
                request_scope: None,
                on_ready: None,
                after_request: None,
            },
            payload: PhantomData,
        }
    }

    /// Ignores shutdown signals in the worker so the host can drain in-flight
    /// requests first.
    ///
    /// On Unix, installs no-op handlers for `SIGINT`, `SIGTERM` and, unless the
    /// worker starts with it ignored, `SIGHUP`; on Windows, intercepts `Ctrl-C`
    /// and `Ctrl-Break`, and holds a closing console for a host that listens for
    /// it. Without such a host, the close ends the worker at once.
    #[must_use]
    pub fn drain_on_signal(mut self, enabled: bool) -> Self {
        self.drain_on_signal = enabled;
        self
    }

    /// Sets the maximum byte size buffered for an ordinary (non-streaming)
    /// response body before it is sent to the host.
    ///
    /// Match this to the host's HTTP response limit, which is at most
    /// [`MAX_BODY_BYTES`](ripht_php_protocol::MAX_BODY_BYTES). If a worker buffers
    /// more than the host accepts, the host rejects the response as a worker fault.
    #[must_use]
    pub fn response_buffer_limit(mut self, bytes: usize) -> Self {
        self.requests.buffer_limit = bytes;
        self
    }

    /// Sets the opaque fingerprint of Rust extensions registered in this worker.
    ///
    /// Sent verbatim in [`WorkerReady::extension_fingerprint`] so the host can confirm
    /// the worker matches its own extension set. Defaults to an empty string.
    #[must_use]
    pub fn extension_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.requests.extension_fingerprint = fingerprint.into();
        self
    }

    /// Registers a callback that runs once after the worker sends its
    /// [`WorkerReady`] frame and before it handles its first request. The
    /// [`WorkerReporter`] it gets may be kept and used from any thread.
    ///
    /// Never runs in the parent template process—only in each serving worker.
    #[must_use]
    pub fn on_ready(mut self, hook: impl FnOnce(WorkerReporter) + Send + Sync + 'static) -> Self {
        self.requests.on_ready = Some(Box::new(hook));
        self
    }

    /// Registers a cleanup hook that runs after every request and before the
    /// worker sends `RequestDone` to the host.
    ///
    /// Runs regardless of how the request ended (normal completion, PHP fatal,
    /// timeout, host abort, client disconnect, or unmappable request), so state
    /// cleared by `hook` never leaks into the next request. If `hook` panics,
    /// the worker stops with [`WorkerError::AfterRequestPanic`].
    #[must_use]
    pub fn after_request(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.requests.after_request = Some(Box::new(hook));
        self
    }

    /// Opens a caller-owned scope guard immediately before each PHP execution.
    ///
    /// The returned value stays alive through PHP request shutdown and the
    /// [`after_request`](Self::after_request) hook, then drops before the
    /// worker accepts the next request. If `factory` returns an error or
    /// panics, the worker stops before entering PHP.
    #[must_use]
    pub fn request_scope<F, S, ScopeError>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<S, ScopeError> + Send + Sync + 'static,
        S: 'static,
        ScopeError: StdError + Send + Sync + 'static,
    {
        self.requests.request_scope = Some(Box::new(move || {
            factory()
                .map(|scope| Box::new(scope) as RequestScope)
                .map_err(|error| Box::new(error) as Box<dyn StdError + Send + Sync>)
        }));
        self
    }

    /// Runs the worker (or Unix template process) until the host closes the
    /// request stream.
    ///
    /// In template mode (`WORKER_TEMPLATE_ENV=1` on Unix), starts PHP once via
    /// `bootstrap` and forks a worker whenever the host asks; each forked child
    /// serves requests here while the template returns `Ok(())` once the host
    /// closes the control socket.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] on signal-handler setup, descriptor separation,
    /// handshake, bootstrap, protocol, hook, or PHP engine failures. Individual
    /// malformed HTTP requests return a `400` or `500` response
    /// instead of returning an error.
    pub fn serve(self) -> Result<(), WorkerError> {
        #[cfg(unix)]
        if self.drain_on_signal {
            defer_shutdown_to(std::os::unix::process::parent_id())
                .map_err(WorkerError::ShutdownSignals)?;
        }
        #[cfg(unix)]
        if crate::template::requested()? {
            return match crate::template::serve(self.bootstrap)? {
                Some(forked) => {
                    // This worker inherited the handler, which still names the
                    // template.
                    DEFERRED_SHUTDOWN_PID.store(std::process::id(), Ordering::Relaxed);
                    self.requests.run(
                        forked.requests,
                        Arc::new(Mutex::new(forked.responses)),
                        forked.identity,
                        forked.runtime,
                    )
                }
                None => Ok(()),
            };
        }
        #[cfg(windows)]
        let (mut requests, responses) = take_frame_pipes().map_err(WorkerError::RequestStream)?;
        #[cfg(windows)]
        if self.drain_on_signal {
            pipe_server(&requests)
                .and_then(defer_shutdown_to)
                .map_err(WorkerError::ShutdownSignals)?;
        }
        #[cfg(unix)]
        let mut requests = request_stream().map_err(WorkerError::RequestStream)?;
        let init: WorkerInit<I> = read_init_frame(&mut requests)?;

        let pid = NonZeroU32::new(std::process::id()).ok_or(WorkerError::ProcessIdentity)?;
        let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
        #[cfg(unix)]
        let responses = protocol_stream().map_err(WorkerError::ProtocolStream)?;

        // Everything that can fail happens before the ready frame. A worker
        // that announces readiness and then fails to start has already told the
        // pool it can serve, and the pool has already counted the slot.
        let engine = match (self.bootstrap)(init.payload) {
            Ok(engine) => engine,
            Err(error) => {
                // The worker exits on the bootstrap error either way; the frame
                // only lets the host name it.
                let _ = write_versioned_frame(
                    &mut &responses,
                    &WorkerStartupFailed {
                        protocol: PROTOCOL_VERSION,
                        identity,
                        startup_failure: error.to_string(),
                    },
                );
                return Err(WorkerError::Bootstrap(Box::new(error)));
            }
        };
        self.requests.run(
            requests,
            Arc::new(Mutex::new(responses)),
            identity,
            engine.runtime,
        )
    }
}

impl RequestLoop {
    /// Announces readiness, then serves requests until the host closes the
    /// request stream.
    fn run(
        self,
        requests: std::fs::File,
        output: SharedOutput,
        identity: WorkerIdentity,
        runtime: WorkerRuntimeIdentity,
    ) -> Result<(), WorkerError> {
        let input = WorkerInput::<PhpRequestFrame>::spawn(requests, identity)
            .map_err(WorkerError::Input)?;

        write_versioned_frame(
            &mut *lock(&output),
            &WorkerReady {
                protocol: PROTOCOL_VERSION,
                identity,
                runtime,
                extension_fingerprint: self.extension_fingerprint,
            },
        )
        .map_err(WorkerError::Ready)?;
        if let Some(ready) = self.on_ready {
            ready(WorkerReporter {
                output: Arc::clone(&output),
                identity,
            });
        }

        #[cfg(unix)]
        let worker = std::process::id();

        while let Some(request) = input.next_request().map_err(WorkerError::Input)? {
            // Before the request, because the engine re-reads its selection at
            // every request boundary and not within one.
            //
            // A refusal is host input, not worker corruption: a malformed
            // pattern, one pattern too many, or a worker whose bootstrap never
            // registered the tracer — the last of which cannot be repaired in
            // this process and would therefore refuse every selection forever.
            // Ending the worker over any of them responds to its whole queue
            // with `WorkerUnavailable`, and the host resends the same selection to
            // the replacement, so the second worker dies the same way. The
            // rejected selection is cleared and tracing is disarmed. This
            // matches the SAPI's all-or-nothing pattern contract without
            // pretending that the refused revision took effect.
            //
            // The refusal frame belongs to this request boundary but not its
            // response lifecycle. The host validates and consumes it before
            // forwarding response frames, so the request and worker continue.
            if let Some(update) = input.take_trace_update().map_err(WorkerError::Input)? {
                let revision = update.revision;

                if let Err(error) = apply_trace_update(&update) {
                    write_frame(
                        &mut *lock(&output),
                        &WorkerResponseFrame::TraceSelectionRefused {
                            request_id: request.request_id(),
                            identity: request.identity(),
                            revision,
                            refusal: trace_selection_refusal(error),
                        },
                    )
                    .map_err(|error| WorkerError::Response(error.into()))?;
                }
            }

            let request_id = request.request_id();
            let request_identity = request.identity();
            let mut session = WorkerResponseSession::with_shared_writer(
                Arc::clone(&output),
                request_id,
                request_identity,
                self.buffer_limit,
            );

            // The port writes through the session's writer, so it is attached
            // once the session is fully configured. The request drops it when
            // it ends; a native that kept a clone finds the request over.
            let request = request.with_host_writer(session.host_writer());
            let (payload, options) = request.into_payload_and_options();
            let sink = session.take_sink()?;

            match execution_context(payload) {
                Ok(context) => {
                    let _request_scope = open_request_scope(self.request_scope.as_deref())?;
                    let context = context
                        .var("RIPHT_REQUEST_ID", request_id.to_string())
                        .var("RIPHT_WORKER_ID", request_identity.slot_id().to_string())
                        .var(
                            "RIPHT_WORKER_GENERATION",
                            request_identity.generation().get().to_string(),
                        );
                    let executed = Engine::execute_with_sink_and_options(context, sink, options);
                    #[cfg(unix)]
                    if std::process::id() != worker {
                        end_forked_copy(executed, self.after_request.as_deref());
                    }
                    let report = executed.map_err(WorkerError::Execution)?;

                    run_after_request(self.after_request.as_deref())?;

                    let completed = input
                        .complete(request_id, request_identity)
                        .map_err(WorkerError::Input)?;

                    session.complete(report, completed)?;
                }
                Err(error) => {
                    let status = mapping_status(error.classification());
                    let _ = writeln!(
                        io::stderr(),
                        "ripht worker: request {request_id} returned {status}: {error}"
                    );

                    let mut sink = sink;

                    if !emit_mapping_response(&mut sink, status) {
                        return Err(WorkerError::MappingResponse {
                            status,
                            limit: self.buffer_limit,
                        });
                    }

                    run_after_request(self.after_request.as_deref())?;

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

/// Ends a copy of the worker that `pcntl_fork` made, once PHP returned in it: the
/// request and the host's pipes are its parent's. What the copy started ends with it,
/// as at the end of a request.
#[cfg(unix)]
fn end_forked_copy(
    executed: Result<ExecutionReport, ExecutionError>,
    after_request: Option<&(dyn Fn() + Send + Sync)>,
) -> ! {
    let _ = run_after_request(after_request);
    let status = executed.map_or(255, |report| report.exit_status);

    // SAFETY: `_exit` takes no pointer. It runs none of the worker's exit handlers and
    // writes nothing that the worker had buffered.
    unsafe { libc::_exit(status) }
}

/// Runs the configured after-request hook, catching any panic so it becomes
/// [`WorkerError::AfterRequestPanic`] instead of unwinding out of [`PhpWorker::serve`].
fn run_after_request(hook: Option<&(dyn Fn() + Send + Sync)>) -> Result<(), WorkerError> {
    let Some(hook) = hook else {
        return Ok(());
    };

    // `AssertUnwindSafe`: a hook that panics ends the worker, so nothing observes
    // what it captured afterwards.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(hook)).map_err(|payload| {
        let message = payload
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a non-string panic payload".to_string());

        WorkerError::AfterRequestPanic(message)
    })
}

fn open_request_scope(
    factory: Option<
        &(dyn Fn() -> Result<RequestScope, Box<dyn StdError + Send + Sync>> + Send + Sync),
    >,
) -> Result<Option<RequestScope>, WorkerError> {
    let Some(factory) = factory else {
        return Ok(None);
    };

    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(factory)) {
        Ok(result) => result.map(Some).map_err(WorkerError::RequestScope),
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a non-string panic payload".to_string());

            Err(WorkerError::RequestScopePanic(message))
        }
    }
}

/// Applies a host-sent trace selection on the engine thread, disarming tracing
/// when both `include` and `exclude` are empty.
///
/// Passing an empty include list directly to [`Engine::set_trace_patterns`]
/// would keep tracing armed and produce empty trace trees on every request, so
/// empty selections call [`Engine::clear_trace_patterns`] instead.
fn apply_trace_update(update: &TraceUpdate) -> Result<(), ripht_php_sapi::TraceError> {
    if update.patterns.includes().is_empty() && update.patterns.excludes().is_empty() {
        return Engine::clear_trace_patterns();
    }

    match Engine::set_trace_patterns(&update.patterns) {
        Ok(()) => Ok(()),
        Err(error) => {
            // The public SAPI clears a refused pattern set. Disarm as well so
            // this worker emits no empty trace for the rejected revision.
            let _ = Engine::clear_trace_patterns();
            Err(error)
        }
    }
}

fn trace_selection_refusal(error: TraceError) -> ripht_php_protocol::TraceSelectionRefusal {
    use ripht_php_protocol::TraceSelectionRefusal;

    match error {
        TraceError::NotRegistered => TraceSelectionRefusal::ObserverNotRegistered,
        TraceError::InvalidPattern(pattern) => TraceSelectionRefusal::InvalidPattern { pattern },
        TraceError::TooManyPatterns { max } => TraceSelectionRefusal::TooManyPatterns {
            maximum: u32::try_from(max).unwrap_or(u32::MAX),
        },
        error => TraceSelectionRefusal::EngineUnavailable {
            detail: error.to_string(),
        },
    }
}

/// Maps a [`RequestMapErrorClass`] to the HTTP status code sent back for an
/// unmappable request (`400` or `500`) so one bad request does not kill the
/// worker.
fn mapping_status(class: RequestMapErrorClass) -> u16 {
    // Exhaustive on purpose. `RequestMapErrorClass` is `#[non_exhaustive]`, but
    // that binds other crates rather than this one, so a variant added later is
    // a compile error here — which is where the choice of status belongs.
    match class {
        RequestMapErrorClass::BadRequest => 400,
        RequestMapErrorClass::Server => 500,
    }
}

/// Emits a plain-text `400` or `500` response for a request that failed
/// mapping before PHP ran.
///
/// Returns `false` if the sink refused the response (for example when
/// `response_buffer_limit` is smaller than the short error body).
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

/// Moves the host's request pipe off `fd 0` (`stdin`) onto a private
/// close-on-exec file descriptor and replaces `fd 0` with `/dev/null`.
///
/// Under the `embed` SAPI, PHP's `STDIN` duplicates `fd 0` without
/// `FD_CLOEXEC`. Moving the protocol stream off `fd 0` stops PHP scripts or
/// child processes from reading or inheriting the host's request pipe.
#[cfg(unix)]
pub(crate) fn request_stream() -> io::Result<std::fs::File> {
    use std::os::fd::AsFd;

    let stdin = io::stdin();
    let null = std::fs::File::open("/dev/null")?;

    separate_input_stream(stdin.as_fd(), null.as_fd())
}

#[cfg(unix)]
fn separate_input_stream(
    request_transport: std::os::fd::BorrowedFd<'_>,
    replacement: std::os::fd::BorrowedFd<'_>,
) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;

    // `try_clone_to_owned` duplicates with `F_DUPFD_CLOEXEC`, so the stream
    // this returns never crosses an exec.
    let request_stream = request_transport.try_clone_to_owned()?;

    // SAFETY: `dup2` borrows two integer descriptors for the duration of the
    // call. A successful call makes `request_transport` refer to the same open
    // file description as `replacement` without consuming either.
    if unsafe { libc::dup2(replacement.as_raw_fd(), request_transport.as_raw_fd()) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(request_stream.into())
}

/// Takes ownership of the request and response named-pipe client handles listed
/// in `WORKER_CHANNEL_ENV` on Windows and removes the environment variable.
///
/// Validates that both handles are distinct named-pipe client ends and clears
/// their inheritance flags so child processes spawned by PHP cannot inherit
/// the protocol pipes. `stdin`, `stdout`, and `stderr` stay separate for PHP.
#[cfg(windows)]
fn take_frame_pipes() -> io::Result<(std::fs::File, std::fs::File)> {
    use std::os::windows::io::FromRawHandle;

    use ripht_php_protocol::WORKER_CHANNEL_ENV;
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Pipes::{GetNamedPipeInfo, PIPE_SERVER_END};

    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{WORKER_CHANNEL_ENV}: {reason}"),
        )
    };
    let value = std::env::var(WORKER_CHANNEL_ENV).map_err(|_| invalid("not set"))?;
    let handles: Vec<usize> = value
        .split(',')
        .map(|part| part.parse::<usize>().ok().filter(|&raw| raw != 0))
        .collect::<Option<_>>()
        .ok_or_else(|| invalid("expected two nonzero handle values"))?;
    let [requests, responses] = handles[..] else {
        return Err(invalid("expected two nonzero handle values"));
    };
    if requests == responses {
        return Err(invalid("the request and response handles are the same"));
    }

    for raw in [requests, responses] {
        let handle = raw as HANDLE;

        // SAFETY: `GetFileType` only inspects the handle; an invalid one fails.
        if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            return Err(invalid("a named handle is not a pipe"));
        }

        let mut flags = 0_u32;

        // SAFETY: `handle` is a pipe and `flags` a valid out pointer; the other
        // out parameters may be null.
        let read = unsafe {
            GetNamedPipeInfo(
                handle,
                &raw mut flags,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };

        if read == 0 || flags & PIPE_SERVER_END != 0 {
            return Err(invalid("a named handle is not a pipe client end"));
        }
    }

    for raw in [requests, responses] {
        // SAFETY: the handle is open in this process; this only clears its
        // inherit flag.
        if unsafe { SetHandleInformation(raw as HANDLE, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }

    remove_worker_channel_variable();

    // SAFETY: the host transfers sole ownership of each listed client end to
    // this worker, the two values differ, and each is taken once.
    Ok(unsafe {
        (
            std::fs::File::from_raw_handle(requests as HANDLE),
            std::fs::File::from_raw_handle(responses as HANDLE),
        )
    })
}

/// Removes `WORKER_CHANNEL_ENV` from both the Windows process environment and
/// the static C runtime environment that PHP reads into `$_ENV`.
#[cfg(windows)]
fn remove_worker_channel_variable() {
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "C" {
        fn _wputenv_s(name: *const u16, value: *const u16) -> i32;
    }

    let name: Vec<u16> = std::ffi::OsStr::new(ripht_php_protocol::WORKER_CHANNEL_ENV)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let empty = [0_u16];

    // SAFETY: both arguments are NUL-terminated wide strings that outlive the
    // call; the C runtime serializes its own environment updates.
    unsafe {
        _wputenv_s(name.as_ptr(), empty.as_ptr());
    }
}

/// Moves the host's response pipe off `fd 1` (`stdout`) onto a private
/// close-on-exec file descriptor and moves `fd 3`
/// ([`WORKER_APPLICATION_STDOUT_FD`]) onto `fd 1` for PHP's `STDOUT`.
///
/// Separating the streams prevents PHP `echo`, C extension `printf`, or
/// startup warnings from injecting stray bytes into the length-prefixed
/// protocol pipe.
#[cfg(unix)]
fn protocol_stream() -> io::Result<std::fs::File> {
    use std::os::fd::AsFd;

    let stdout = io::stdout();
    let application_stdout = take_application_stdout_transport()?;

    separate_output_streams(stdout.as_fd(), application_stdout)
}

#[cfg(unix)]
fn take_application_stdout_transport() -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;

    // SAFETY: `fcntl` only observes whether the host installed the protocol's
    // fixed descriptor before it is converted into an owned Rust value.
    if unsafe { libc::fcntl(WORKER_APPLICATION_STDOUT_FD, libc::F_GETFD) } < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: the successful check above proves the descriptor is open. The
    // protocol transfers its sole ownership from the host process to this
    // worker, and this is its only `from_raw_fd` conversion.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(WORKER_APPLICATION_STDOUT_FD) })
}

#[cfg(unix)]
fn separate_output_streams(
    response_transport: std::os::fd::BorrowedFd<'_>,
    application_stdout: std::os::fd::OwnedFd,
) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;

    let response_transport_fd = response_transport.as_raw_fd();
    let application_stdout_fd = application_stdout.as_raw_fd();
    if response_transport_fd == application_stdout_fd {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "application stdout descriptor must differ from the response transport",
        ));
    }

    let response_stream = response_transport.try_clone_to_owned()?;

    // SAFETY: `dup2` borrows two integer descriptors for the duration of the
    // call. A successful call makes `response_transport_fd` refer to the same
    // open file description as `application_stdout_fd` without consuming it.
    if unsafe { libc::dup2(application_stdout_fd, response_transport_fd) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(response_stream.into())
}

/// The worker's response pipe, shared by each [`WorkerResponseSession`] and the
/// [`WorkerReporter`]. A frame takes two writes, so whoever writes one keeps the
/// lock for both.
type SharedOutput = Arc<Mutex<std::fs::File>>;

fn lock(output: &SharedOutput) -> MutexGuard<'_, std::fs::File> {
    output.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reports to the host what this worker has ready, outside any request.
///
/// Passed to the [`PhpWorker::on_ready`] hook.
#[derive(Debug)]
pub struct WorkerReporter {
    output: SharedOutput,
    identity: WorkerIdentity,
}

impl WorkerReporter {
    /// Reports that every PHP child this worker starts ahead of requests has
    /// booted, `count` of them. The host shows the number in the worker's
    /// status.
    ///
    /// Waits while another thread writes a frame, so the caller holds no lock
    /// that PHP's thread takes.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::Io`] when the host has closed the response pipe.
    pub fn children_ready(&self, count: u32) -> Result<(), ProtocolError> {
        write_frame(
            &mut *lock(&self.output),
            &WorkerResponseFrame::ChildrenReady {
                identity: self.identity,
                count,
            },
        )
    }
}

/// The host this process leaves its shutdown to. It mirrors the process's one set
/// of signal or console handlers.
static SHUTDOWN_HOST: OnceLock<u32> = OnceLock::new();

/// The process id [`defer_shutdown_to`] got, or `None` when a shutdown signal ends
/// this process.
#[must_use]
pub fn shutdown_host() -> Option<u32> {
    SHUTDOWN_HOST.get().copied()
}

/// Leaves Ctrl-C, `SIGTERM`, Ctrl-Break and a closing console to `host`, the
/// process that ends this one once its work is done.
///
/// [`PhpWorker::drain_on_signal`] calls this in a worker. The same signals reach
/// the processes a worker starts, so one that works for a request calls it too,
/// with the worker's [`shutdown_host`]. Call it before PHP starts.
///
/// # Errors
///
/// The error the system reported for the signal or console handler.
pub fn defer_shutdown_to(host: u32) -> io::Result<()> {
    #[cfg(windows)]
    report_console_closing(host);
    handle_shutdown_signals()?;
    let _ = SHUTDOWN_HOST.set(host);

    Ok(())
}

/// The process that leaves shutdown signals to the host. It mirrors the process's
/// one set of signal handlers, which take no argument; a fork inherits both.
#[cfg(unix)]
static DEFERRED_SHUTDOWN_PID: AtomicU32 = AtomicU32::new(0);

#[cfg(unix)]
fn handle_shutdown_signals() -> io::Result<()> {
    /// Leaves the signal to the host, in [`DEFERRED_SHUTDOWN_PID`] and in a process it
    /// forked, for as long as it runs. The host does not know any other fork, such
    /// as a fork of a fork, so the signal ends that one.
    extern "C" fn defer(signal: libc::c_int) {
        let deferring = DEFERRED_SHUTDOWN_PID.load(Ordering::Relaxed);

        if std::process::id() != deferring && std::os::unix::process::parent_id() != deferring {
            // SAFETY: both calls are async-signal-safe. The signal is blocked while
            // this handler runs, so the raised one arrives when it returns.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
        }
    }

    DEFERRED_SHUTDOWN_PID.store(std::process::id(), Ordering::Relaxed);

    // Under `nohup` every program ignores SIGHUP, those PHP starts too.
    let inherited = ripht_php_sapi::signal_action(libc::SIGHUP)?;
    let hangup = (inherited.sa_sigaction != libc::SIG_IGN).then_some(libc::SIGHUP);

    // Caught dispositions let exec'd application programs use their own handlers.
    // SAFETY: zeroes are a valid action, and every sigaction call reads an
    // initialized one.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = libc::SA_RESTART;
        action.sa_sigaction = defer as *const () as usize;
        for signal in [libc::SIGINT, libc::SIGTERM].into_iter().chain(hangup) {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// The host's [`console_closing_event`](ripht_php_protocol::console_closing_event),
/// once this process has opened it. It mirrors the process's one console, whose
/// handler takes no argument.
#[cfg(windows)]
static CONSOLE_CLOSING: OnceLock<std::os::windows::io::OwnedHandle> = OnceLock::new();

/// The process at the other end of `requests`.
#[cfg(windows)]
fn pipe_server(requests: &std::fs::File) -> io::Result<u32> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

    let mut server = 0_u32;

    // SAFETY: `requests` is an open pipe client end and `server` a valid out
    // pointer.
    if unsafe { GetNamedPipeServerProcessId(requests.as_raw_handle(), &raw mut server) } == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(server)
}

/// Has the console handler tell `host` that the console is closing. A host that
/// does not listen has no such event, and then the close ends this process at once.
#[cfg(windows)]
fn report_console_closing(host: u32) {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};

    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW};

    let name: Vec<u16> = std::ffi::OsStr::new(&ripht_php_protocol::console_closing_event(host))
        .encode_wide()
        .chain(Some(0))
        .collect();

    // SAFETY: `name` is NUL-terminated and outlives the call.
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };

    if !event.is_null() {
        // SAFETY: `OpenEventW` succeeded, so `event` is open and owned here.
        let _ = CONSOLE_CLOSING.set(unsafe { OwnedHandle::from_raw_handle(event) });
    }
}

/// Leaves Ctrl-C, Ctrl-Break and console close to the host: this process shares
/// the host's console, so all three reach it as well.
///
/// Returning from a console close ends the process, so the handler tells the
/// host and sleeps; the host ends this process once its request is done, and
/// Windows does after 5 s. Without a host to tell, the close ends it at once.
#[cfg(windows)]
fn handle_shutdown_signals() -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{INFINITE, SetEvent, Sleep};

    /// Nothing here can panic: an unwind out of an `extern "system"` function aborts.
    unsafe extern "system" fn defer(event: u32) -> windows_sys::core::BOOL {
        if event == CTRL_CLOSE_EVENT
            && let Some(closing) = CONSOLE_CLOSING.get()
        {
            // SAFETY: the static keeps the event open. Windows runs this
            // handler on a thread of its own, so PHP's keeps running.
            unsafe {
                SetEvent(closing.as_raw_handle());
                Sleep(INFINITE);
            }
        }

        i32::from(event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT)
    }

    // SAFETY: `defer` is a valid handler for the life of the process.
    if unsafe { SetConsoleCtrlHandler(Some(defer), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Reads a versioned init frame for a worker or a template, turning a protocol
/// mismatch into [`WorkerError::ProtocolVersion`].
pub(crate) fn read_init_frame<T: DeserializeOwned>(
    reader: &mut impl io::Read,
) -> Result<T, WorkerError> {
    read_versioned_frame(reader)
        .map_err(|error| match error {
            ProtocolError::Version { expected, actual } => {
                WorkerError::ProtocolVersion { expected, actual }
            }
            other => WorkerError::Init(other),
        })?
        .ok_or(WorkerError::MissingInit)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker or a template built for another protocol refuses the init frame
    /// and names both versions.
    #[test]
    fn an_init_from_the_previous_protocol_is_refused() {
        let wrong = PROTOCOL_VERSION - 1;
        let body = serde_json::json!({
            "protocol": wrong,
            "slot_id": 0,
            "generation": 1,
            "payload": null,
        })
        .to_string();
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());

        let error = read_init_frame::<WorkerInit<()>>(&mut io::Cursor::new(frame))
            .expect_err("wrong protocol version must be refused");

        assert!(matches!(
            error,
            WorkerError::ProtocolVersion { expected, actual }
                if expected == PROTOCOL_VERSION && actual == wrong
        ));
        let rendered = error.to_string();
        assert!(
            rendered.contains(&PROTOCOL_VERSION.to_string()),
            "{rendered}"
        );
        assert!(rendered.contains(&wrong.to_string()), "{rendered}");
    }

    #[cfg(unix)]
    use std::io::Read;
    #[cfg(unix)]
    use std::os::fd::{AsFd, AsRawFd};

    fn unstarted_worker() -> PhpWorker<(), impl FnOnce(()) -> Result<WorkerEngine, io::Error>> {
        PhpWorker::new(|()| Err(io::Error::other("engine is not started in this test")))
    }

    /// A worker that never set a fingerprint announces none, and a fingerprint
    /// is carried verbatim: the worker does not interpret it.
    #[test]
    fn the_extension_fingerprint_defaults_to_empty_and_is_kept_verbatim() {
        assert_eq!(unstarted_worker().requests.extension_fingerprint, "");
        assert_eq!(
            unstarted_worker()
                .extension_fingerprint("host-control@1;metrics@0.3.1")
                .requests
                .extension_fingerprint,
            "host-control@1;metrics@0.3.1"
        );
    }

    /// The output is full before the request arrives, so the refusal stays in
    /// its write, where it has to hold the lock.
    #[cfg(unix)]
    #[test]
    fn a_trace_refusal_is_written_under_the_output_lock() {
        use std::num::NonZeroU64;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::path::Path;
        use std::time::{Duration, Instant};

        use ripht_php_protocol::WorkerInputFrame;

        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        let runtime = WorkerRuntimeIdentity::try_new("fixture", "fixture", Vec::new())
            .expect("runtime identity");
        let (requests, mut to_worker) = UnixStream::pair().expect("requests");
        let (responses, mut from_worker) = UnixStream::pair().expect("responses");
        let filler = responses.try_clone().expect("responses clone");
        let output = Arc::new(Mutex::new(std::fs::File::from(OwnedFd::from(responses))));
        let request_loop = unstarted_worker().requests;
        let worker = std::thread::spawn({
            let output = Arc::clone(&output);
            let requests = std::fs::File::from(OwnedFd::from(requests));

            move || request_loop.run(requests, output, identity, runtime)
        });
        read_versioned_frame::<WorkerReady>(&mut from_worker)
            .expect("read readiness")
            .expect("readiness");

        let writer = lock(&output);
        filler.set_nonblocking(true).expect("nonblocking");
        while (&filler).write(&[0]).is_ok() {}
        filler.set_nonblocking(false).expect("blocking");
        drop(writer);

        write_frame(
            &mut to_worker,
            &WorkerInputFrame::<()>::ConfigureTrace {
                revision: 1,
                identity,
                include: vec!["App\\*".to_string()],
                exclude: Vec::new(),
                capture_types: false,
            },
        )
        .expect("trace configuration");
        let request = crate::tests::frame(Path::new("/app"), Path::new("/app/index.php"));
        write_frame(
            &mut to_worker,
            &WorkerInputFrame::request(1, identity, None, request),
        )
        .expect("request");

        let deadline = Instant::now() + Duration::from_secs(10);
        while output.try_lock().is_ok() {
            assert!(Instant::now() < deadline, "nothing holds the lock");
            std::thread::yield_now();
        }

        drop(from_worker);
        assert!(worker.join().expect("worker thread").is_err());
    }

    static HOOK_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn after_request_hook() {
        HOOK_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// A worker runs no hook until one is set, and runs the one it is given.
    #[test]
    fn the_after_request_hook_defaults_to_none_and_is_kept() {
        assert!(unstarted_worker().requests.after_request.is_none());

        let hook = unstarted_worker()
            .after_request(after_request_hook)
            .requests
            .after_request
            .expect("the hook is kept");
        let before = HOOK_CALLS.load(std::sync::atomic::Ordering::SeqCst);

        hook();

        assert_eq!(
            HOOK_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            before + 1
        );
    }

    #[test]
    fn the_request_scope_lives_through_after_request_and_then_drops() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Guard(Arc<AtomicBool>);

        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }

        let live = Arc::new(AtomicBool::new(false));
        let factory_live = Arc::clone(&live);
        let worker = unstarted_worker().request_scope(move || -> Result<Guard, io::Error> {
            factory_live.store(true, Ordering::SeqCst);
            Ok(Guard(Arc::clone(&factory_live)))
        });
        let scope = open_request_scope(worker.requests.request_scope.as_deref())
            .expect("open request scope")
            .expect("scope configured");

        assert!(live.load(Ordering::SeqCst));
        run_after_request(Some(&|| assert!(live.load(Ordering::SeqCst))))
            .expect("after-request hook");
        drop(scope);
        assert!(!live.load(Ordering::SeqCst));
    }

    #[test]
    fn request_scope_failure_and_panic_are_worker_errors() {
        let failed = unstarted_worker()
            .request_scope(|| Err::<(), io::Error>(io::Error::other("scope refused")));
        assert!(matches!(
            open_request_scope(failed.requests.request_scope.as_deref()),
            Err(WorkerError::RequestScope(error)) if error.to_string() == "scope refused"
        ));

        let panicked = unstarted_worker()
            .request_scope(|| -> Result<(), io::Error> { panic!("scope panicked") });
        assert!(matches!(
            open_request_scope(panicked.requests.request_scope.as_deref()),
            Err(WorkerError::RequestScopePanic(message)) if message == "scope panicked"
        ));
    }

    fn panicking_hook() {
        panic!("reset failed");
    }

    /// A hook that panics becomes a worker failure naming the panic, not an
    /// unwind out of the request loop.
    #[test]
    fn a_panicking_after_request_hook_is_a_worker_failure() {
        assert!(run_after_request(None).is_ok());
        assert!(run_after_request(Some(&after_request_hook)).is_ok());
        assert!(matches!(
            run_after_request(Some(&panicking_hook)),
            Err(WorkerError::AfterRequestPanic(message)) if message == "reset failed"
        ));
    }

    /// A worker that ends logs its error alone, so the error has to name what
    /// caused it.
    #[test]
    fn a_worker_error_prints_its_cause_once() {
        let too_large = || ProtocolError::FrameTooLarge {
            length: 9,
            limit: 8,
        };
        let refused = || io::Error::other("refused");
        let refusals = [
            WorkerError::ShutdownSignals(refused()),
            WorkerError::Init(refused().into()),
            WorkerError::Ready(refused().into()),
            WorkerError::ProtocolStream(refused()),
            WorkerError::RequestStream(refused()),
            #[cfg(unix)]
            WorkerError::Template(refused().into()),
            WorkerError::Bootstrap(refused().into()),
            WorkerError::Input(WorkerInputError::ReaderStart(refused())),
            WorkerError::ReaderShutdown(ProtocolError::Io(refused()).into()),
            WorkerError::Response(WorkerResponseError::Io(refused())),
            WorkerError::RequestScope(refused().into()),
        ];
        let failed = ripht_php_sapi::ExecutionError::StartupFailed;
        let others = [
            (failed.to_string(), WorkerError::Execution(failed)),
            (too_large().to_string(), WorkerError::Init(too_large())),
            (
                too_large().to_string(),
                WorkerError::Response(too_large().into()),
            ),
        ];

        for (cause, error) in refusals
            .into_iter()
            .map(|error| ("refused".to_owned(), error))
            .chain(others)
        {
            assert!(
                error.to_string().ends_with(&format!(": {cause}")),
                "{error}"
            );
            assert!(error.source().is_none(), "{error}");
        }
    }

    /// The application's error need not hold its cause in its text.
    #[test]
    fn the_cause_an_application_error_leaves_out_is_the_source() {
        #[derive(Debug, thiserror::Error)]
        #[error("the settings are unreadable")]
        struct Unreadable(#[source] io::Error);

        let unreadable = || Box::new(Unreadable(io::Error::other("refused")));

        for error in [
            WorkerError::Bootstrap(unreadable()),
            WorkerError::RequestScope(unreadable()),
        ] {
            assert!(
                error.to_string().ends_with(": the settings are unreadable"),
                "{error}"
            );
            assert_eq!(error.source().expect("the cause").to_string(), "refused");
        }
    }

    /// A worker of another version has to start, because only its handshake
    /// can name both versions.
    #[test]
    fn the_token_of_every_version_marks_a_worker_process() {
        // SAFETY: sound while the suite runs one test at a time
        // (`--test-threads=1`, as every gate runs it): libtest's main thread
        // only waits, so nothing else reads the environment meanwhile.
        unsafe {
            std::env::remove_var(WORKER_ENV);
        }
        assert!(!is_worker_process());

        for (value, worker) in [
            (WORKER_TOKEN, true),
            ("worker-v11", true),
            ("worker-v13", true),
            ("", false),
            ("1", false),
            ("worker", false),
        ] {
            // SAFETY: as above.
            unsafe {
                std::env::set_var(WORKER_ENV, value);
            }
            assert_eq!(is_worker_process(), worker, "{value:?}");
        }

        // SAFETY: as above.
        unsafe {
            std::env::remove_var(WORKER_ENV);
        }
    }

    #[test]
    fn only_the_exact_trace_token_requests_observer_registration() {
        // The value is a constant capability request in the host's hermetic
        // worker environment. It may remain present after this read: exposing
        // it to PHP grants no authority, and avoiding process-environment
        // mutation keeps this safe if a consumer starts helper threads before
        // its engine bootstrap.
        // SAFETY: as in `the_token_of_every_version_marks_a_worker_process`.
        unsafe {
            std::env::remove_var(ripht_php_protocol::WORKER_TRACE_ENV);
        }
        assert!(!is_trace_observer_requested());

        // SAFETY: as above.
        unsafe {
            std::env::set_var(ripht_php_protocol::WORKER_TRACE_ENV, "yes");
        }
        assert!(!is_trace_observer_requested());

        // SAFETY: as above.
        unsafe {
            std::env::set_var(
                ripht_php_protocol::WORKER_TRACE_ENV,
                ripht_php_protocol::WORKER_TRACE_TOKEN,
            );
        }
        assert!(is_trace_observer_requested());

        // SAFETY: as above.
        unsafe {
            std::env::remove_var(ripht_php_protocol::WORKER_TRACE_ENV);
        }
    }

    #[test]
    fn trace_refusals_keep_stable_wire_classes() {
        assert_eq!(
            trace_selection_refusal(TraceError::NotRegistered),
            ripht_php_protocol::TraceSelectionRefusal::ObserverNotRegistered
        );
        assert_eq!(
            trace_selection_refusal(TraceError::InvalidPattern("bad".to_string())),
            ripht_php_protocol::TraceSelectionRefusal::InvalidPattern {
                pattern: "bad".to_string(),
            }
        );
        assert_eq!(
            trace_selection_refusal(TraceError::TooManyPatterns { max: 64 }),
            ripht_php_protocol::TraceSelectionRefusal::TooManyPatterns { maximum: 64 }
        );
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

    /// A response returned without PHP says so, without claiming an abort.
    ///
    /// `aborted` would tell a host the client received a partial response. The
    /// client received all of it; PHP simply never produced it.
    #[test]
    fn a_report_for_an_unmappable_request_is_not_an_abort() {
        let report = WorkerExecutionReport::failure(400);

        assert_eq!(report.status_code, 400);
        assert_eq!(report.exit_status, 1);
        assert!(!report.succeeded);
        assert!(!report.aborted, "the response was delivered in full");
        assert!(report.abort_reason.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn response_frames_and_application_stdout_use_distinct_pipes() {
        let (mut response_reader, mut response_transport) = io::pipe().expect("create a pipe");
        let (mut application_reader, application_transport) = io::pipe().expect("create a pipe");

        let mut response_stream =
            separate_output_streams(response_transport.as_fd(), application_transport.into())
                .expect("separate output streams");

        response_stream
            .write_all(b"response-frame")
            .expect("write response frame");
        response_transport
            .write_all(b"application-stdout")
            .expect("write application stdout");
        drop(response_stream);
        drop(response_transport);

        let mut response = Vec::new();
        response_reader
            .read_to_end(&mut response)
            .expect("read response pipe");
        let mut application = Vec::new();
        application_reader
            .read_to_end(&mut application)
            .expect("read application pipe");

        assert_eq!(response, b"response-frame");
        assert_eq!(application, b"application-stdout");
    }

    /// A response frame that has bytes takes two writes, and another thread's
    /// report never comes between them.
    #[cfg(unix)]
    #[test]
    fn a_report_never_splits_a_response_frame() {
        let (mut reader, transport) = io::pipe().expect("create a pipe");
        let output: SharedOutput =
            Arc::new(Mutex::new(std::os::fd::OwnedFd::from(transport).into()));
        let identity = WorkerIdentity::new(0, std::num::NonZeroU64::MIN, NonZeroU32::MIN);
        let reporter = WorkerReporter {
            output: Arc::clone(&output),
            identity,
        };
        let reports = std::thread::spawn(move || {
            for count in 0..2_000 {
                reporter.children_ready(count).expect("report children");
            }
        });
        let responses = std::thread::spawn(move || {
            let mut session = WorkerResponseSession::with_shared_writer(output, 1, identity, 0);
            let mut sink = session.take_sink().expect("response sink");
            let headers = [ResponseHeader::new("content-type", "text/event-stream")];

            assert_eq!(sink.send_headers(200, &headers), SinkResult::Continue);
            for _ in 0..2_000 {
                assert_eq!(sink.write(&[b'x'; 20_000]), SinkResult::Continue);
            }
        });

        let (mut bodies, mut counts) = (0, 0);
        while let Some(frame) = ripht_php_protocol::read_frame(&mut reader).expect("a whole frame")
        {
            match frame {
                WorkerResponseFrame::Head { .. } => {}
                WorkerResponseFrame::Body { bytes, .. } => {
                    assert_eq!(bytes, [b'x'; 20_000]);
                    bodies += 1;
                }
                WorkerResponseFrame::ChildrenReady { count, .. } => {
                    assert_eq!(count, counts);
                    counts += 1;
                }
                other => panic!("unexpected {} frame", other.kind()),
            }
        }

        assert_eq!((bodies, counts), (2_000, 2_000));
        reports.join().expect("reports");
        responses.join().expect("responses");
    }

    /// The request frames move to a private close-on-exec stream, and the
    /// descriptor they arrived on reads the replacement instead.
    #[cfg(unix)]
    #[test]
    fn request_frames_move_off_the_inherited_descriptor() {
        let (mut request_reader, mut request_writer) = io::pipe().expect("create a pipe");
        let (replacement_reader, mut replacement_writer) = io::pipe().expect("create a pipe");
        let request_reader_fd = request_reader.as_raw_fd();

        let mut request_stream =
            separate_input_stream(request_reader.as_fd(), replacement_reader.as_fd())
                .expect("separate input stream");

        request_writer
            .write_all(b"request-frame")
            .expect("write request frame");
        replacement_writer
            .write_all(b"replacement")
            .expect("write replacement");
        drop(request_writer);
        drop(replacement_writer);
        drop(replacement_reader);

        let mut request = Vec::new();
        request_stream
            .read_to_end(&mut request)
            .expect("read request stream");
        let mut replaced = Vec::new();
        request_reader
            .read_to_end(&mut replaced)
            .expect("read the replaced descriptor");

        assert_eq!(request, b"request-frame");
        assert_eq!(replaced, b"replacement");
        assert!(
            close_on_exec(request_stream.as_raw_fd()),
            "the request stream must not cross an exec"
        );
        assert_ne!(request_stream.as_raw_fd(), request_reader_fd);
    }

    /// Neither transport stream a worker keeps crosses an exec, so a process
    /// a request spawns cannot read request frames or write response frames.
    #[cfg(unix)]
    #[test]
    fn response_frames_use_a_close_on_exec_stream() {
        let (_response_reader, response_transport) = io::pipe().expect("create a pipe");
        let (_application_reader, application_transport) = io::pipe().expect("create a pipe");

        let response_stream =
            separate_output_streams(response_transport.as_fd(), application_transport.into())
                .expect("separate output streams");

        assert!(close_on_exec(response_stream.as_raw_fd()));
    }

    #[cfg(unix)]
    fn close_on_exec(descriptor: std::os::fd::RawFd) -> bool {
        // SAFETY: `fcntl` with `F_GETFD` only reads the descriptor flags.
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };

        assert!(flags >= 0, "F_GETFD: {}", io::Error::last_os_error());

        flags & libc::FD_CLOEXEC != 0
    }

    #[cfg(unix)]
    #[test]
    fn application_stdout_transport_is_closed_after_installation() {
        let (_response_reader, response_transport) = io::pipe().expect("create a pipe");
        let (_application_reader, application_transport) = io::pipe().expect("create a pipe");
        let application_transport_fd = application_transport.as_raw_fd();

        let response_stream =
            separate_output_streams(response_transport.as_fd(), application_transport.into())
                .expect("separate output streams");

        // SAFETY: `fcntl` only observes whether the descriptor remains open.
        let result = unsafe { libc::fcntl(application_transport_fd, libc::F_GETFD) };

        assert_eq!(result, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));

        drop(response_stream);
    }

    #[cfg(windows)]
    #[test]
    fn take_frame_pipes_takes_two_client_ends_and_removes_the_variable() {
        use std::io::{Read, Write};
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::{AsRawHandle, FromRawHandle};

        use ripht_php_protocol::WORKER_CHANNEL_ENV;
        use windows_sys::Win32::Foundation::{
            GENERIC_READ, GENERIC_WRITE, GetHandleInformation, HANDLE_FLAG_INHERIT,
            INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
        };
        use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW};

        let wide = |name: &str| -> Vec<u16> {
            std::ffi::OsStr::new(name)
                .encode_wide()
                .chain(Some(0))
                .collect()
        };
        // A connected pipe: the server end this test keeps and the client end a
        // worker would inherit, marked inheritable as the handle list leaves it.
        let pipe = |name: &str, server_access: u32, client_access: u32| {
            let name = wide(&format!(
                r"\\.\pipe\ripht-worker-test-{}-{name}",
                std::process::id()
            ));
            // SAFETY: `name` is NUL-terminated; the call creates a new pipe.
            let server = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    server_access,
                    0,
                    1,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                )
            };
            assert_ne!(server, INVALID_HANDLE_VALUE, "create pipe");
            // SAFETY: as above; this opens the pipe's client end.
            let client = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    client_access,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(client, INVALID_HANDLE_VALUE, "open client");
            // SAFETY: both handles are open; a connected client makes this return at once.
            unsafe {
                ConnectNamedPipe(server, std::ptr::null_mut());
                SetHandleInformation(client, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
            // SAFETY: `server` is open and owned here.
            (unsafe { std::fs::File::from_raw_handle(server) }, client)
        };
        let (mut requests_server, requests_client) = pipe("in", PIPE_ACCESS_OUTBOUND, GENERIC_READ);
        let (mut responses_server, responses_client) =
            pipe("out", PIPE_ACCESS_INBOUND, GENERIC_WRITE);
        let set_channel = |value: String| {
            // SAFETY: sound while the suite runs one test at a time, as above.
            unsafe { std::env::set_var(WORKER_CHANNEL_ENV, value) };
        };

        set_channel(format!(
            "{},{}",
            requests_server.as_raw_handle() as usize,
            responses_client as usize
        ));
        assert!(take_frame_pipes().is_err(), "a server end is refused");
        set_channel(format!(
            "{},{}",
            requests_client as usize, requests_client as usize
        ));
        assert!(
            take_frame_pipes().is_err(),
            "one handle named twice is refused"
        );
        set_channel("0,0".to_string());
        assert!(take_frame_pipes().is_err(), "a zero handle is refused");

        set_channel(format!(
            "{},{}",
            requests_client as usize, responses_client as usize
        ));
        let (mut requests, mut responses) = take_frame_pipes().expect("frame pipes");

        assert!(
            std::env::var_os(WORKER_CHANNEL_ENV).is_none(),
            "removed from the process environment"
        );
        unsafe extern "C" {
            fn _wgetenv(name: *const u16) -> *const u16;
        }
        let name = wide(WORKER_CHANNEL_ENV);
        // SAFETY: `name` is NUL-terminated; this only reads the C runtime's environment.
        assert!(
            unsafe { _wgetenv(name.as_ptr()) }.is_null(),
            "removed from the C runtime's environment"
        );

        for end in [&requests, &responses] {
            let mut flags = 0_u32;
            // SAFETY: the handle is open; `flags` is a valid out pointer.
            assert_ne!(
                unsafe { GetHandleInformation(end.as_raw_handle(), &raw mut flags) },
                0
            );
            assert_eq!(
                flags & HANDLE_FLAG_INHERIT,
                0,
                "taken ends are not inheritable"
            );
        }

        requests_server
            .write_all(b"frame")
            .expect("host writes a request");
        let mut request = [0_u8; 5];
        requests.read_exact(&mut request).expect("worker reads it");
        assert_eq!(&request, b"frame");
        responses
            .write_all(b"reply")
            .expect("worker writes a response");
        let mut response = [0_u8; 5];
        responses_server
            .read_exact(&mut response)
            .expect("host reads it");
        assert_eq!(&response, b"reply");
        assert!(take_frame_pipes().is_err(), "an unset channel is refused");
    }
}
