//! Background reader for frames sent from the host to a worker.
//!
//! PHP runs synchronously on the worker's main thread, so [`WorkerInput`] runs
//! a dedicated background thread to read the host's request pipe concurrently.
//! That lets cancellation, client-disconnect, and deadline control frames—as
//! well as replies to [`HostPort`] calls—reach an in-flight
//! PHP request immediately without waiting for PHP to finish.

use std::io::Read;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ripht_php_protocol::{
    ProtocolError, WorkerControlAction, WorkerIdentity, WorkerInputFrame, read_frame,
};
use ripht_php_sapi::{ExecutionControl, ExecutionOptions, TracePatterns};
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::host_mailbox::{Mailbox, Reply};
use crate::host_port::{HostPort, HostWriter};
use crate::threads::spawn_masked;

struct ActiveRequest {
    request_id: u64,
    control: Arc<ExecutionControl>,
    /// Where this request's host replies and control notifications land.
    mailbox: Arc<Mailbox>,
}

#[derive(Default)]
struct RequestRegistry {
    active: Option<ActiveRequest>,
    completed: Option<u64>,
    /// The newest trace selection received, waiting to be applied.
    ///
    /// Held rather than applied here: patterns are engine state and the engine
    /// is pinned to one thread, which is not this reader. The execution side
    /// takes it before running a request, which is also exactly the documented
    /// semantics — a selection change takes effect on the next request.
    pending_trace: Option<TraceUpdate>,
    /// The newest generation seen, whether or not it is still pending.
    ///
    /// Separate from `pending_trace` because taking the selection must not
    /// forget which one it was: a take that reset the comparison to "nothing
    /// seen" would accept a resend of an older generation and roll the
    /// selection backwards.
    ///
    /// Never cleared, unlike `completed` above, which is scoped to one request.
    /// This is a process-lifetime high-water mark over a monotonic counter from
    /// a single producer, so it cannot wrap and has nothing to reset to. The
    /// cost is that a selection, once applied, can never be re-applied at the
    /// same or a lower generation — deliberate, and invisible to the host,
    /// which sees `Ok(())` either way.
    trace_revision: Option<u64>,
}

/// Function-tracing pattern update sent by the host and applied on the PHP
/// thread before the next request starts.
#[derive(Clone, Debug, Default)]
pub struct TraceUpdate {
    /// Monotonic host revision that selected these patterns.
    pub revision: u64,
    /// Patterns selecting functions to observe.
    pub patterns: TracePatterns,
}

#[derive(Debug)]
/// One incoming request received by [`WorkerInput`] and ready to run in PHP.
///
/// Carries the decoded request payload, the request's [`ExecutionControl`]
/// (updated live by the background reader thread), and—once attached via
/// [`with_host_writer`](Self::with_host_writer)—the [`HostPort`] used by Rust
/// native functions to call back to the host.
pub struct WorkerExecution<T> {
    request_id: u64,
    identity: WorkerIdentity,
    payload: T,
    control: Arc<ExecutionControl>,
    mailbox: Arc<Mailbox>,
    host_port: Option<HostPort>,
    trace: bool,
}

/// Token proving that [`WorkerInput::complete`] released a finished request
/// before the response session emits `RequestDone`.
pub struct CompletedRequest {
    request_id: u64,
    identity: WorkerIdentity,
}

impl CompletedRequest {
    /// Returns the completed host-unique request identifier.
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Returns the exact worker generation that completed the request.
    pub fn identity(&self) -> WorkerIdentity {
        self.identity
    }
}

impl<T> WorkerExecution<T> {
    /// Returns the host-unique request identifier.
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Returns the exact worker generation assigned to the request.
    pub fn identity(&self) -> WorkerIdentity {
        self.identity
    }

    /// Returns the request-scoped control registered before handoff.
    pub fn control(&self) -> &Arc<ExecutionControl> {
        &self.control
    }

    /// Attaches the response-pipe writer so Rust native functions in this
    /// request can call back to the host through [`HostPort`].
    ///
    /// Without this call, [`host_port`](Self::host_port) returns `None` and
    /// native functions find no [`HostPort`] in request state.
    #[must_use]
    pub fn with_host_writer(mut self, writer: HostWriter) -> Self {
        self.host_port = Some(HostPort::new(
            self.request_id,
            self.identity,
            Arc::clone(&self.mailbox),
            Arc::clone(&self.control),
            writer,
        ));

        self
    }

    /// Returns the request's [`HostPort`] after
    /// [`with_host_writer`](Self::with_host_writer) has attached one.
    pub fn host_port(&self) -> Option<&HostPort> {
        self.host_port.as_ref()
    }

    /// Splits this execution into its raw payload and [`ExecutionOptions`] for
    /// [`ripht_php_sapi::Engine::execute_with_sink_and_options`].
    ///
    /// Stores a `Weak<ExecutionControl>` in request state for native waits, and
    /// also stores the request's [`HostPort`] when a host writer was attached.
    pub fn into_payload_and_options(self) -> (T, ExecutionOptions) {
        let options = ExecutionOptions::default()
            .request_state(Arc::new(Arc::downgrade(&self.control)))
            .control(self.control)
            .trace_session(self.trace);
        let options = match self.host_port {
            Some(port) => options.request_state(Arc::new(port)),
            None => options,
        };

        (self.payload, options)
    }
}

/// Background reader for the host-to-worker pipe.
///
/// Reads request frames, live control frames (client close, host abort,
/// deadline exceeded), trace pattern updates, and host call replies on a
/// signal-masked thread, handing requests one at a time to the PHP execution
/// thread via [`next_request`](Self::next_request).
pub struct WorkerInput<T> {
    identity: WorkerIdentity,
    registry: Arc<Mutex<RequestRegistry>>,
    requests: Receiver<Result<WorkerExecution<T>, WorkerInputError>>,
    reader: Option<JoinHandle<()>>,
}

impl<T> WorkerInput<T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Starts the background reader thread for this worker's host input pipe.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerInputError::ReaderStart`] if the OS cannot spawn the
    /// thread.
    pub fn spawn<R>(reader: R, identity: WorkerIdentity) -> Result<Self, WorkerInputError>
    where
        R: Read + Send + 'static,
    {
        let registry = Arc::new(Mutex::new(RequestRegistry::default()));
        let reader_registry = Arc::clone(&registry);
        let (requests, receiver) = mpsc::sync_channel(1);
        let reader = spawn_masked(
            thread::Builder::new().name("ripht-worker-input".to_string()),
            move || read_inputs(reader, identity, reader_registry, requests),
        )?;

        Ok(Self {
            identity,
            registry,
            requests: receiver,
            reader: Some(reader),
        })
    }

    /// Blocks until the next request arrives, the pipe closes cleanly
    /// (`Ok(None)`), or a protocol error occurs.
    pub fn next_request(&self) -> Result<Option<WorkerExecution<T>>, WorkerInputError> {
        match self.requests.recv() {
            Ok(Ok(request)) => Ok(Some(request)),
            Ok(Err(error)) => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// Returns and clears the newest trace pattern selection received from the
    /// host, if one has arrived since the last call.
    ///
    /// Call on the PHP execution thread right before running a request.
    /// Returning `Ok(None)` means no update arrived and the engine's current
    /// trace patterns stay unchanged.
    pub fn take_trace_update(&self) -> Result<Option<TraceUpdate>, WorkerInputError> {
        let mut registry = lock_registry(&self.registry)?;

        Ok(registry.pending_trace.take())
    }

    /// Marks the active request as finished, ends its [`HostPort`] mailbox, and
    /// returns a [`CompletedRequest`] token for
    /// [`WorkerResponseSession::complete`](crate::WorkerResponseSession::complete).
    ///
    /// # Errors
    ///
    /// Returns an error if `identity` or `request_id` does not match the
    /// currently active request or if no request is active.
    pub fn complete(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
    ) -> Result<CompletedRequest, WorkerInputError> {
        ensure_identity(self.identity, identity)?;

        let mut registry = lock_registry(&self.registry)?;
        let current = registry
            .active
            .as_ref()
            .ok_or(WorkerInputError::NoActiveRequest { actual: request_id })?;

        if current.request_id != request_id {
            return Err(ProtocolError::RequestIdentity {
                expected: current.request_id,
                actual: request_id,
            }
            .into());
        }

        let ended = registry.active.take();

        registry.completed = Some(request_id);
        drop(registry);

        // Ended after the registry lock is released and before the caller can
        // emit `RequestDone`, so any host request that reaches the response
        // writer after this point finds the request over and writes nothing.
        if let Some(active) = ended {
            active.mailbox.end();
        }

        Ok(CompletedRequest {
            request_id,
            identity,
        })
    }

    /// Waits for the background reader thread to exit after the input pipe
    /// reaches EOF or fails.
    pub fn join(mut self) -> Result<(), WorkerInputError> {
        let reader = self
            .reader
            .take()
            .expect("worker input reader is joined at most once");
        reader.join().map_err(|_| WorkerInputError::ReaderPanicked)
    }
}

fn read_inputs<R, T>(
    mut reader: R,
    identity: WorkerIdentity,
    registry: Arc<Mutex<RequestRegistry>>,
    requests: SyncSender<Result<WorkerExecution<T>, WorkerInputError>>,
) where
    R: Read,
    T: DeserializeOwned,
{
    // Held for the life of the thread so a blocked native never waits on a
    // reader that no longer exists, whichever way the thread ends.
    let _closes_on_exit = ClosesMailboxOnExit(Arc::clone(&registry));

    loop {
        let frame = match read_frame::<WorkerInputFrame<T>>(&mut reader) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if has_active_request(&registry) {
                    fail_reader(&registry, &requests, WorkerInputError::UnexpectedEof);
                }

                return;
            }
            Err(error) => {
                fail_reader(&registry, &requests, error.into());

                return;
            }
        };

        if let Err(error) = apply_frame(frame, identity, &registry, &requests) {
            fail_reader(&registry, &requests, error);

            return;
        }
    }
}

fn apply_frame<T>(
    frame: WorkerInputFrame<T>,
    identity: WorkerIdentity,
    registry: &Arc<Mutex<RequestRegistry>>,
    requests: &SyncSender<Result<WorkerExecution<T>, WorkerInputError>>,
) -> Result<(), WorkerInputError> {
    // A host reply is the one kind of frame whose identity is not checked
    // here. A reply that names another generation is a late answer to a call
    // that already ended, which the reply arms drop; failing the reader over it
    // would cancel a healthy request.
    if !matches!(
        frame,
        WorkerInputFrame::HostReply { .. } | WorkerInputFrame::HostCallReply { .. }
    ) {
        ensure_identity(identity, frame.identity())?;
    }

    match frame {
        WorkerInputFrame::Request {
            request_id,
            identity,
            deadline_remaining_ns,
            traced: trace,
            payload,
        } => {
            let control = request_control(deadline_remaining_ns)?;
            let mailbox = Arc::new(Mailbox::default());
            let mut registry = lock_registry(registry)?;

            if let Some(current) = registry.active.as_ref() {
                return Err(WorkerInputError::RequestAlreadyActive {
                    active: current.request_id,
                    actual: request_id,
                });
            }

            registry.completed = None;
            registry.active = Some(ActiveRequest {
                request_id,
                control: Arc::clone(&control),
                mailbox: Arc::clone(&mailbox),
            });
            drop(registry);

            requests
                .send(Ok(WorkerExecution {
                    request_id,
                    identity,
                    payload,
                    control,
                    mailbox,
                    host_port: None,
                    trace,
                }))
                .map_err(|_| WorkerInputError::ExecutionReceiverClosed)
        }
        WorkerInputFrame::ConfigureTrace {
            revision: generation,
            include,
            exclude,
            capture_types,
            ..
        } => {
            let mut registry = lock_registry(registry)?;

            // Older or repeated generations are ignored, so a resend cannot
            // roll the selection backwards. Compared against the watermark, not
            // against what is still pending: an applied selection is no longer
            // pending, and forgetting it would make every generation look new.
            if registry.trace_revision.is_none_or(|seen| generation > seen) {
                let mut patterns = TracePatterns::new().capture_types(capture_types);
                for pattern in include {
                    patterns = patterns.include(pattern);
                }
                for pattern in exclude {
                    patterns = patterns.exclude(pattern);
                }
                registry.trace_revision = Some(generation);
                registry.pending_trace = Some(TraceUpdate {
                    revision: generation,
                    patterns,
                });
            }
            Ok(())
        }
        WorkerInputFrame::Control {
            request_id, action, ..
        } => {
            let registry = lock_registry(registry)?;

            if registry.completed == Some(request_id) {
                return Ok(());
            }

            let current = registry
                .active
                .as_ref()
                .ok_or(WorkerInputError::NoActiveRequest { actual: request_id })?;

            if current.request_id != request_id {
                return Err(ProtocolError::RequestIdentity {
                    expected: current.request_id,
                    actual: request_id,
                }
                .into());
            }

            let mailbox = Arc::clone(&current.mailbox);

            apply_control(&current.control, action);
            drop(registry);

            // After the atomics are written, so the call that wakes reads the
            // new state; the control state itself carries no wake-up.
            mailbox.notify();

            Ok(())
        }
        // Delivered to the active request's mailbox, and dropped in every
        // other case without failing the reader: a reply for a request that
        // completed, for a request other than the active one, for another
        // worker generation, or for a call that is not the one pending is a
        // late answer, and a timeout on the worker side makes late answers
        // routine.
        WorkerInputFrame::HostReply {
            request_id,
            identity: reply_identity,
            call_id,
            decision,
        } => deliver_reply(
            registry,
            request_id,
            reply_identity == identity,
            call_id,
            Reply::Decision(decision),
        ),
        WorkerInputFrame::HostCallReply {
            request_id,
            identity: reply_identity,
            call_id,
            result,
        } => deliver_reply(
            registry,
            request_id,
            reply_identity == identity,
            call_id,
            Reply::Call(result),
        ),
    }
}

/// Hands a reply to the active request's mailbox when it is addressed to this
/// worker generation and to that request; drops it otherwise.
fn deliver_reply(
    registry: &Mutex<RequestRegistry>,
    request_id: u64,
    this_generation: bool,
    call_id: u64,
    reply: Reply,
) -> Result<(), WorkerInputError> {
    if !this_generation {
        return Ok(());
    }

    let mailbox = {
        let registry = lock_registry(registry)?;

        match registry.active.as_ref() {
            Some(current) if current.request_id == request_id => Arc::clone(&current.mailbox),
            _ => return Ok(()),
        }
    };

    mailbox.deliver(call_id, reply);

    Ok(())
}

fn request_control(
    deadline_remaining_ns: Option<u64>,
) -> Result<Arc<ExecutionControl>, WorkerInputError> {
    let Some(remaining_ns) = deadline_remaining_ns else {
        return Ok(Arc::new(ExecutionControl::default()));
    };
    let deadline = Instant::now()
        .checked_add(Duration::from_nanos(remaining_ns))
        .ok_or(WorkerInputError::DeadlineOverflow)?;

    Ok(Arc::new(ExecutionControl::with_deadline(deadline)))
}

fn apply_control(control: &ExecutionControl, action: WorkerControlAction) {
    match action {
        WorkerControlAction::ClientClosed => control.mark_client_closed(),
        WorkerControlAction::HostAbort => control.cancel(),
        WorkerControlAction::DeadlineExceeded => {
            let now = Instant::now();
            control.set_deadline(now);
            control.deadline_exceeded(now);
        }
    }
}

fn ensure_identity(
    expected: WorkerIdentity,
    actual: WorkerIdentity,
) -> Result<(), WorkerInputError> {
    if expected != actual {
        return Err(ProtocolError::WorkerIdentity { expected, actual }.into());
    }

    Ok(())
}

fn has_active_request(registry: &Mutex<RequestRegistry>) -> bool {
    registry
        .lock()
        .map(|registry| registry.active.is_some())
        .unwrap_or(true)
}

fn fail_reader<T>(
    registry: &Mutex<RequestRegistry>,
    requests: &SyncSender<Result<WorkerExecution<T>, WorkerInputError>>,
    error: WorkerInputError,
) {
    if let Ok(registry) = registry.lock()
        && let Some(active) = registry.active.as_ref()
    {
        // Closed before canceled, so a native blocked on a host reply reports
        // that the stream ended rather than that the host aborted.
        active.mailbox.close();
        active.control.cancel();
    }

    let _ = requests.send(Err(error));
}

/// Closes the active request's mailbox when the reader thread ends.
///
/// Runs on every exit, including a panic, so a native blocked on a host reply
/// is woken by a reader that can no longer deliver one. The registry lock is
/// taken ignoring poison for the same reason.
struct ClosesMailboxOnExit(Arc<Mutex<RequestRegistry>>);

impl Drop for ClosesMailboxOnExit {
    fn drop(&mut self) {
        let registry = self.0.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some(active) = registry.active.as_ref() {
            active.mailbox.close();
        }
    }
}

fn lock_registry(
    registry: &Mutex<RequestRegistry>,
) -> Result<std::sync::MutexGuard<'_, RequestRegistry>, WorkerInputError> {
    registry.lock().map_err(|_| WorkerInputError::StatePoisoned)
}

#[non_exhaustive]
#[derive(Debug, Error)]
/// Failure while reading or dispatching frames on a worker's input pipe.
pub enum WorkerInputError {
    /// Framing, serialization, request identity, or worker identity failed.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    /// The parent stream ended while a request was still active.
    #[error("worker input ended while a request was active")]
    UnexpectedEof,
    /// A request arrived before the active request completed cleanup.
    #[error("request {actual} arrived while request {active} was active")]
    RequestAlreadyActive {
        /// Request still executing or cleaning up.
        active: u64,
        /// Newly received request.
        actual: u64,
    },
    /// A control or completion arrived without an active request.
    #[error("request {actual} is not active")]
    NoActiveRequest {
        /// Request carried by the operation.
        actual: u64,
    },
    /// The relative deadline could not be represented on this worker clock.
    #[error("worker request deadline exceeds the monotonic clock range")]
    DeadlineOverflow,
    /// The execution receiver was dropped while the reader was active.
    #[error("worker execution receiver closed")]
    ExecutionReceiverClosed,
    /// The request registry lock was poisoned.
    #[error("worker request registry is poisoned")]
    StatePoisoned,
    /// The operating system could not start the input reader.
    #[error("worker input reader could not start: {0}")]
    ReaderStart(#[from] std::io::Error),
    /// The input reader panicked.
    #[error("worker input reader panicked")]
    ReaderPanicked,
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Write;
    use std::num::{NonZeroU32, NonZeroU64};
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::{Duration, Instant};

    use ripht_php_protocol::{HostDecision, WorkerControlAction, WorkerInputFrame, write_frame};

    use super::*;

    fn identity(generation: u64) -> WorkerIdentity {
        WorkerIdentity::new(
            3,
            NonZeroU64::new(generation).expect("generation"),
            NonZeroU32::new(42).expect("pid"),
        )
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(1);

        while !condition() {
            assert!(Instant::now() < deadline, "control was not applied");
            thread::yield_now();
        }
    }

    #[test]
    fn reader_registers_control_before_request_handoff() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(
                11,
                worker,
                Some(Duration::from_secs(1)),
                "payload".to_string(),
            ),
        )
        .expect("request");
        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::control(11, worker, WorkerControlAction::ClientClosed),
        )
        .expect("control");

        let request = input
            .next_request()
            .expect("read request")
            .expect("request");
        wait_until(|| request.control().is_client_closed());

        assert_eq!(request.request_id(), 11);
        assert_eq!(request.identity(), worker);

        input.complete(11, worker).expect("complete request");
        drop(writer);
        assert!(input.next_request().expect("clean eof").is_none());
        input.join().expect("join reader");
    }

    #[test]
    fn stale_control_cannot_target_the_active_request() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "active".to_string()),
        )
        .expect("request");
        let request = input
            .next_request()
            .expect("read request")
            .expect("request");

        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::control(10, worker, WorkerControlAction::ClientClosed),
        )
        .expect("stale control");

        let error = input
            .next_request()
            .expect_err("stale control must fail closed");

        assert!(matches!(
            error,
            WorkerInputError::Protocol(ProtocolError::RequestIdentity {
                expected: 11,
                actual: 10,
            })
        ));
        assert!(!request.control().is_client_closed());
        assert!(request.control().is_cancelled());
        drop(writer);
        input.join().expect("join reader");
    }

    /// A reply nobody is waiting for is a late answer, not a protocol fault.
    ///
    /// The frame after it proves the reader is still running: a `Control` is
    /// applied, and the request is neither failed nor canceled.
    #[test]
    fn a_host_reply_with_no_call_pending_is_dropped_and_the_reader_survives() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "active".to_string()),
        )
        .expect("request");
        let request = input
            .next_request()
            .expect("read request")
            .expect("request");

        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::host_reply(11, worker, 1, HostDecision::Accepted),
        )
        .expect("unsolicited reply");
        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::host_reply(10, worker, 1, HostDecision::Accepted),
        )
        .expect("reply for another request");
        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::host_reply(11, identity(8), 1, HostDecision::Accepted),
        )
        .expect("reply for another generation");
        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::control(11, worker, WorkerControlAction::ClientClosed),
        )
        .expect("control after the replies");
        wait_until(|| request.control().is_client_closed());

        assert!(!request.control().is_cancelled());
        assert!(request.host_port().is_none(), "no writer was attached");

        input.complete(11, worker).expect("complete request");
        drop(writer);
        assert!(input.next_request().expect("clean eof").is_none());
        input.join().expect("join reader");
    }

    #[test]
    fn wrong_generation_and_active_eof_fail_closed() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "active".to_string()),
        )
        .expect("request");
        let request = input
            .next_request()
            .expect("read request")
            .expect("request");
        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::control(11, identity(8), WorkerControlAction::HostAbort),
        )
        .expect("wrong generation");

        assert!(matches!(
            input.next_request(),
            Err(WorkerInputError::Protocol(
                ProtocolError::WorkerIdentity { .. }
            ))
        ));
        assert!(request.control().is_cancelled());
        drop(writer);
        input.join().expect("join reader");

        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");
        write_frame(
            &mut writer,
            &WorkerInputFrame::request(12, worker, None, "active".to_string()),
        )
        .expect("request");
        let request = input
            .next_request()
            .expect("read request")
            .expect("request");
        drop(writer);

        assert!(matches!(
            input.next_request(),
            Err(WorkerInputError::UnexpectedEof)
        ));
        assert!(request.control().is_cancelled());
        input.join().expect("join reader");
    }

    #[test]
    fn malformed_input_cancels_the_active_request() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "active".to_string()),
        )
        .expect("request");
        let request = input
            .next_request()
            .expect("read request")
            .expect("request");
        writer
            .write_all(&3_u32.to_be_bytes())
            .expect("invalid frame length");
        writer.write_all(b"not").expect("invalid frame");

        assert!(matches!(
            input.next_request(),
            Err(WorkerInputError::Protocol(ProtocolError::Json(_)))
        ));
        assert!(request.control().is_cancelled());
        drop(writer);
        input.join().expect("join reader");
    }

    #[test]
    fn completion_is_required_before_the_next_request() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "first".to_string()),
        )
        .expect("first request");
        let first = input
            .next_request()
            .expect("read first")
            .expect("first request");
        input
            .complete(first.request_id(), first.identity())
            .expect("complete first");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(12, worker, None, "second".to_string()),
        )
        .expect("second request");
        let second = input
            .next_request()
            .expect("read second")
            .expect("second request");

        assert_eq!(second.request_id(), 12);
        assert!(!second.control().is_cancelled());

        input.complete(12, worker).expect("complete second");
        drop(writer);
        assert!(input.next_request().expect("clean eof").is_none());
        input.join().expect("join reader");
    }

    #[test]
    fn matching_control_after_completion_is_absorbed_before_next_request() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "first".to_string()),
        )
        .expect("first request");
        let first = input
            .next_request()
            .expect("read first")
            .expect("first request");
        input
            .complete(first.request_id(), first.identity())
            .expect("complete first");
        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::control(11, worker, WorkerControlAction::ClientClosed),
        )
        .expect("late matching control");
        write_frame(
            &mut writer,
            &WorkerInputFrame::request(12, worker, None, "second".to_string()),
        )
        .expect("second request");

        let second = input
            .next_request()
            .expect("read second")
            .expect("second request");

        assert_eq!(second.request_id(), 12);
        assert!(!second.control().is_client_closed());
        assert!(!second.control().is_cancelled());

        input.complete(12, worker).expect("complete second");
        drop(writer);
        assert!(input.next_request().expect("clean eof").is_none());
        input.join().expect("join reader");
    }

    /// A resent older generation cannot roll an applied selection backwards.
    ///
    /// The generation is a watermark, so taking a selection must not forget
    /// which one it was, or the next frame — however old — would win.
    ///
    /// Every wait is a `Request` frame rather than a poll. The reader applies
    /// frames strictly in sequence and only then hands the request to the
    /// channel, so `next_request` returning is proof that the `Configure` ahead
    /// of it on the wire has already been applied.
    #[test]
    fn an_older_configure_generation_is_refused_after_the_newer_one_is_taken() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        let configure =
            |generation: u64, include: &str| WorkerInputFrame::<String>::ConfigureTrace {
                revision: generation,
                identity: worker,
                include: vec![include.to_string()],
                exclude: Vec::new(),
                capture_types: false,
            };
        let barrier = |writer: &mut UnixStream, request_id: u64| {
            write_frame(
                writer,
                &WorkerInputFrame::request(request_id, worker, None, "sync".to_string()),
            )
            .expect("barrier request");
            let request = input.next_request().expect("read").expect("request");
            input
                .complete(request.request_id(), request.identity())
                .expect("complete");
        };

        // Generation 5 arrives and is taken, so nothing is pending any more.
        write_frame(&mut writer, &configure(5, "App\\*")).expect("generation 5");
        barrier(&mut writer, 11);
        let applied = input
            .take_trace_update()
            .expect("take")
            .expect("generation 5 is pending");

        assert_eq!(applied.patterns.includes(), &["App\\*".to_string()]);

        // Generation 3 is a resend of something older. It must not win.
        write_frame(&mut writer, &configure(3, "Stale\\*")).expect("generation 3");
        barrier(&mut writer, 12);

        assert!(
            input
                .take_trace_update()
                .expect("take after the stale resend")
                .is_none(),
            "an older generation rolled the selection backwards"
        );

        // A newer one still applies.
        write_frame(&mut writer, &configure(6, "Fresh\\*")).expect("generation 6");
        barrier(&mut writer, 13);
        let fresh = input
            .take_trace_update()
            .expect("take")
            .expect("generation 6 is pending");

        assert_eq!(fresh.patterns.includes(), &["Fresh\\*".to_string()]);

        drop(writer);
        assert!(input.next_request().expect("clean eof").is_none());
        input.join().expect("join reader");
    }

    #[test]
    fn matching_control_racing_completion_preserves_reader() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let mut control_writer = writer.try_clone().expect("control writer");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");
        let barrier = Arc::new(std::sync::Barrier::new(2));

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "first".to_string()),
        )
        .expect("first request");
        let first = input
            .next_request()
            .expect("read first")
            .expect("first request");
        let control_barrier = Arc::clone(&barrier);
        let control = thread::spawn(move || {
            control_barrier.wait();
            write_frame(
                &mut control_writer,
                &WorkerInputFrame::<String>::control(11, worker, WorkerControlAction::HostAbort),
            )
            .expect("racing control");
        });

        barrier.wait();
        input
            .complete(first.request_id(), first.identity())
            .expect("complete first");
        control.join().expect("control writer");
        write_frame(
            &mut writer,
            &WorkerInputFrame::request(12, worker, None, "second".to_string()),
        )
        .expect("second request");

        let second = input
            .next_request()
            .expect("read second")
            .expect("second request");

        assert_eq!(second.request_id(), 12);
        assert!(!second.control().is_cancelled());

        input.complete(12, worker).expect("complete second");
        drop(writer);
        assert!(input.next_request().expect("clean eof").is_none());
        input.join().expect("join reader");
    }

    #[test]
    fn prior_control_after_next_request_fails_closed_without_applying_action() {
        let worker = identity(7);
        let (reader, mut writer) = UnixStream::pair().expect("worker stream");
        let input = WorkerInput::<String>::spawn(reader, worker).expect("input reader");

        write_frame(
            &mut writer,
            &WorkerInputFrame::request(11, worker, None, "first".to_string()),
        )
        .expect("first request");
        let first = input
            .next_request()
            .expect("read first")
            .expect("first request");
        input
            .complete(first.request_id(), first.identity())
            .expect("complete first");
        write_frame(
            &mut writer,
            &WorkerInputFrame::request(12, worker, None, "second".to_string()),
        )
        .expect("second request");
        let second = input
            .next_request()
            .expect("read second")
            .expect("second request");
        write_frame(
            &mut writer,
            &WorkerInputFrame::<String>::control(11, worker, WorkerControlAction::ClientClosed),
        )
        .expect("stale prior control");

        assert!(matches!(
            input.next_request(),
            Err(WorkerInputError::Protocol(ProtocolError::RequestIdentity {
                expected: 12,
                actual: 11,
            }))
        ));
        assert!(!second.control().is_client_closed());
        assert!(second.control().is_cancelled());
        drop(writer);
        input.join().expect("join reader");
    }
}
