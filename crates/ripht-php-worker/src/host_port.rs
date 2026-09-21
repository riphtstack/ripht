//! The request-scoped port a native function uses to ask the host for something.
//!
//! [`HostPort`] is the public surface; the guarantees and limits are on its
//! documentation. The rest is the transport it writes through
//! ([`HostRequestWriter`]) and the constants and outcomes that bound a call.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ripht_php_protocol::{HostDecision, HostRequestKind, WorkerIdentity};
use ripht_php_sapi::ExecutionControl;

use crate::host_mailbox::Mailbox;
use crate::worker_response::WorkerResponseError;

/// Timeout a native uses for a host request when the caller names none.
///
/// Longer than the host's own bound for answering a request (one second), so a
/// host that is merely slow answers with its own deferral instead of the
/// worker giving up first.
pub const DEFAULT_HOST_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest wait [`HostPort::request`] honors; a longer `timeout` is clamped to
/// this.
pub const MAX_HOST_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How one [`HostPort::request`] ended.
///
/// The set is exhaustive on purpose: a caller that maps outcomes to what PHP
/// sees should fail to compile when an outcome is added, not fall into a
/// catch-all arm. The crate is a private workspace dependency, so nothing
/// downstream needs the room `#[non_exhaustive]` would leave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostCallOutcome {
    /// The host answered.
    Reply(HostDecision),
    /// No reply arrived within the call's timeout.
    TimedOut,
    /// The host canceled the request while the call was blocked.
    HostAbort,
    /// The client disconnected while the call was blocked.
    ClientClosed,
    /// The request's deadline passed while the call was blocked.
    DeadlineExceeded,
    /// The host's stream to this worker ended or failed; no reply can arrive.
    Shutdown,
    /// The request frame could not be written, or the request has used every
    /// call id the protocol allows.
    ///
    /// A failed write may have left part of a frame on the transport, so it
    /// poisons the response session: the response sink stops writing, the
    /// request's completion reports the failure, and every later call reports
    /// `WriteFailed` without writing. Running out of ids takes 2^48 calls on one
    /// request and is not reachable in practice.
    WriteFailed,
    /// Another call on this request is still waiting.
    Busy,
    /// The request has ended, so nothing can be asked on its behalf.
    Unavailable,
}

impl HostCallOutcome {
    /// Returns the stable name a native reports to PHP.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Reply(_) => "reply",
            Self::TimedOut => "timeout",
            Self::HostAbort => "host_abort",
            Self::ClientClosed => "client_closed",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::Shutdown => "shutdown",
            Self::WriteFailed => "write_failed",
            Self::Busy => "busy",
            Self::Unavailable => "unavailable",
        }
    }
}

/// What writing one host request frame did.
pub(crate) enum HostFrameWrite {
    /// The whole frame is on the response transport.
    Written,
    /// The request ended first, so nothing was written.
    RequestEnded,
}

/// A response transport that accepts host request frames.
///
/// Implemented by the response session's shared state, which is generic over
/// its writer. The trait exists so [`HostPort`] can hold that state without
/// being generic itself: a native looks the port up by concrete type.
pub(crate) trait HostFrameWriter: Send + Sync {
    /// Writes one host request as a single buffer under the response writer's
    /// lock, unless `still_active` reports the request over.
    ///
    /// `still_active` is evaluated while the lock is held. The request's
    /// `RequestDone` frame is written under the same lock after the request
    /// ends, so a request frame that passes the check is on the wire before
    /// `RequestDone` and never after it.
    fn write_host_request(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        call_id: u64,
        request: HostRequestKind,
        still_active: &dyn Fn() -> bool,
    ) -> Result<HostFrameWrite, WorkerResponseError>;
}

/// The response transport a request's host requests are written to.
///
/// Taken from the request's [`WorkerResponseSession`](crate::WorkerResponseSession)
/// so both write through the same lock.
#[derive(Clone)]
pub struct HostRequestWriter {
    transport: Arc<dyn HostFrameWriter>,
}

impl HostRequestWriter {
    pub(crate) fn new(transport: Arc<dyn HostFrameWriter>) -> Self {
        Self { transport }
    }
}

impl fmt::Debug for HostRequestWriter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostRequestWriter")
            .finish_non_exhaustive()
    }
}

struct PortInner {
    request_id: u64,
    identity: WorkerIdentity,
    mailbox: Arc<Mailbox>,
    control: Arc<ExecutionControl>,
    writer: HostRequestWriter,
}

/// A request's channel to the host, held by the natives that run inside it.
///
/// A native runs on the engine thread, in the middle of a request, and may need
/// an answer the worker cannot give itself: the host's status, a graceful
/// shutdown, a recycled worker. [`request`](Self::request) writes one
/// [`WorkerResponseFrame::HostRequest`](crate::WorkerResponseFrame::HostRequest)
/// to the response transport, blocks the calling thread until the host's
/// [`WorkerInputFrame::HostReply`](crate::WorkerInputFrame::HostReply) arrives,
/// and reports how the wait ended as a [`HostCallOutcome`].
///
/// Attached to the request through `ExecutionOptions::with_request_state` and
/// read back by a native with `Call::request_state::<HostPort>()`. It is cheap
/// to clone and belongs to one request: once the request completes, every clone
/// reports [`HostCallOutcome::Unavailable`].
///
/// # What the port guarantees
///
/// - **The wait is bounded.** Every call carries a timeout, clamped to
///   [`MAX_HOST_CALL_TIMEOUT`], and every wait also ends at the request's own
///   deadline, on a client close, on a host abort, and when the host's stream
///   ends. There is no unbounded path.
/// - **A control signal wakes the wait.** The input reader notifies the wait
///   after it applies each control frame, so a blocked native learns of an
///   abort or a deadline in the time it takes a thread to wake, not on a poll
///   interval.
/// - **One call at a time.** A native runs on the engine thread, so a second
///   concurrent call is refused with [`HostCallOutcome::Busy`], never queued.
/// - **The request frame is written whole.** It is encoded into one buffer and
///   written with one `write_all` while holding the lock the response frames
///   use, so it falls between two response frames and never inside one, and it
///   is written before the request's `RequestDone`, never after.
/// - **A reply is never mistaken for another call's.** Each call carries an id,
///   counting up from 1 within the request, and a reply for any other id,
///   request, or worker generation is dropped.
///
/// # What the port does not do
///
/// It does not clamp the call to PHP's `max_execution_time`. PHP keeps counting
/// while a native waits, and a worker whose native waits past
/// `max_execution_time` plus the hard timeout is terminated by the engine with
/// status 124. A caller therefore passes a `timeout` already reduced by the
/// remaining execution time, which `Call::execution_time_remaining` in
/// `ripht_php_sapi::native` reports. The port honors the `timeout` it is given.
///
/// It does not retry, and it cannot tell whether the host acted on a request
/// whose wait ended without a reply: a timed-out `Drain` may still have been
/// taken.
#[derive(Clone)]
pub struct HostPort {
    inner: Arc<PortInner>,
}

impl HostPort {
    pub(crate) fn new(
        request_id: u64,
        identity: WorkerIdentity,
        mailbox: Arc<Mailbox>,
        control: Arc<ExecutionControl>,
        writer: HostRequestWriter,
    ) -> Self {
        Self {
            inner: Arc::new(PortInner {
                request_id,
                identity,
                mailbox,
                control,
                writer,
            }),
        }
    }

    /// Asks the host to act and blocks until the call is over.
    ///
    /// `timeout` is honored exactly, from the moment of the call, up to
    /// [`MAX_HOST_CALL_TIMEOUT`]. A call that is already over when made (a
    /// zero timeout, a control signal that arrived earlier, a closed stream)
    /// writes nothing and reports why at once.
    ///
    /// The wait ends with the first of these, highest precedence first: a
    /// reply that has arrived ([`HostCallOutcome::Reply`]); the request having
    /// ended ([`HostCallOutcome::Unavailable`]); the host's stream having
    /// closed ([`HostCallOutcome::Shutdown`]); the request deadline
    /// ([`HostCallOutcome::DeadlineExceeded`]); a client close
    /// ([`HostCallOutcome::ClientClosed`]); a host abort
    /// ([`HostCallOutcome::HostAbort`]); the timeout
    /// ([`HostCallOutcome::TimedOut`]).
    ///
    /// A call made while another is waiting returns [`HostCallOutcome::Busy`]
    /// without writing anything, and a call whose frame cannot be written
    /// returns [`HostCallOutcome::WriteFailed`] and poisons the response
    /// session.
    ///
    /// The calling thread holds the engine while it waits. A native that waits
    /// must bound its wait by `Call::execution_time_remaining` in
    /// `ripht_php_sapi::native`: PHP calls `_exit(124)` at `max_execution_time`
    /// plus `hard_timeout`, and the port does not clamp. See [`HostPort`].
    pub fn request(&self, kind: HostRequestKind, timeout: Duration) -> HostCallOutcome {
        let inner = &*self.inner;
        let limit = call_limit(Instant::now(), timeout);
        let call = match inner.mailbox.begin_call() {
            Ok(call) => call,
            Err(outcome) => return outcome,
        };

        if let Some(outcome) = call.settled(limit, &inner.control) {
            return outcome;
        }

        let written = inner.writer.transport.write_host_request(
            inner.request_id,
            inner.identity,
            call.call_id(),
            kind,
            &|| !inner.mailbox.is_ended(),
        );

        match written {
            Ok(HostFrameWrite::Written) => call.wait(limit, &inner.control),
            Ok(HostFrameWrite::RequestEnded) => HostCallOutcome::Unavailable,
            Err(_) => HostCallOutcome::WriteFailed,
        }
    }
}

impl fmt::Debug for HostPort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostPort")
            .field("request_id", &self.inner.request_id)
            .field("identity", &self.inner.identity)
            .finish_non_exhaustive()
    }
}

/// The instant a call started at `started` must end by.
fn call_limit(started: Instant, timeout: Duration) -> Instant {
    started + timeout.min(MAX_HOST_CALL_TIMEOUT)
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::num::{NonZeroU32, NonZeroU64};
    use std::os::unix::net::UnixStream;
    use std::thread::{self, JoinHandle};

    use ripht_php_protocol::{
        HostRefusal, WorkerControlAction, WorkerExecutionReport, WorkerInputFrame,
        WorkerResponseFrame, read_frame, write_frame,
    };
    use serde::{Deserialize, Deserializer};

    use super::*;
    use crate::{WorkerInput, WorkerInputError, WorkerResponseSession};

    /// Ceiling for a host round trip, from the F.08 verdict (p99 under 20 ms).
    const ROUND_TRIP_CEILING: Duration = Duration::from_millis(20);
    /// Ceiling from a control frame's write to the blocked call's return.
    const WAKE_CEILING: Duration = Duration::from_millis(50);
    /// A call timeout no test expects to reach, so a hung wait fails the test
    /// instead of hanging the suite.
    const NEVER: Duration = Duration::from_secs(10);
    /// Ceiling for a call that has to end at once. A call that waited instead
    /// would run to [`NEVER`], so this separates the two by a wide margin
    /// without timing the machine.
    const AT_ONCE_CEILING: Duration = Duration::from_secs(1);

    fn worker() -> WorkerIdentity {
        identity(7)
    }

    fn identity(generation: u64) -> WorkerIdentity {
        WorkerIdentity::new(
            3,
            NonZeroU64::new(generation).expect("generation"),
            NonZeroU32::new(42).expect("pid"),
        )
    }

    fn refusal() -> HostDecision {
        HostDecision::Refused {
            reason: HostRefusal::Rejected,
        }
    }

    fn percentile(sorted: &[Duration], percent: usize) -> Duration {
        sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)]
    }

    /// The host side of one worker: what it writes to stdin and what it reads
    /// from the response transport.
    struct Wire {
        input: WorkerInput<String>,
        to_worker: UnixStream,
        from_worker: UnixStream,
        response: UnixStream,
    }

    /// One request in flight, as a native sees it.
    struct Active {
        request_id: u64,
        port: HostPort,
        control: Arc<ExecutionControl>,
        session: WorkerResponseSession<UnixStream>,
    }

    impl Wire {
        fn new() -> Self {
            let (stdin, to_worker) = UnixStream::pair().expect("stdin pair");
            let (response, from_worker) = UnixStream::pair().expect("response pair");

            from_worker
                .set_read_timeout(Some(NEVER))
                .expect("read timeout");

            Self {
                input: WorkerInput::spawn(stdin, worker()).expect("input reader"),
                to_worker,
                from_worker,
                response,
            }
        }

        fn start(&self, request_id: u64, deadline: Option<Duration>) -> Active {
            write_frame(
                &mut &self.to_worker,
                &WorkerInputFrame::request(request_id, worker(), deadline, "payload".to_string()),
            )
            .expect("request frame");

            let execution = self
                .input
                .next_request()
                .expect("read request")
                .expect("request");
            let session = WorkerResponseSession::new(
                self.response.try_clone().expect("response clone"),
                request_id,
                worker(),
            );
            let execution = execution.with_host_writer(session.host_request_writer());
            let port = execution.host_port().expect("port").clone();

            Active {
                request_id,
                port,
                control: Arc::clone(execution.control()),
                session,
            }
        }

        fn finish(&self, active: Active) {
            self.input
                .complete(active.request_id, worker())
                .expect("complete request");
            drop(active.session);
        }

        fn next_frame(&self) -> WorkerResponseFrame {
            read_frame(&mut &self.from_worker)
                .expect("response frame")
                .expect("open transport")
        }

        /// Reads the next frame, which must be a host request.
        fn next_host_request(&self) -> (u64, u64, HostRequestKind) {
            match self.next_frame() {
                WorkerResponseFrame::HostRequest {
                    request_id,
                    call_id,
                    request,
                    ..
                } => (request_id, call_id, request),
                other => panic!("expected a host request, read {}", other.kind()),
            }
        }

        fn assert_nothing_written(&self) {
            self.from_worker.set_nonblocking(true).expect("nonblocking");

            let mut byte = [0_u8; 1];
            let result = (&self.from_worker).read(&mut byte);

            self.from_worker.set_nonblocking(false).expect("blocking");

            assert!(
                matches!(&result, Err(error) if error.kind() == io::ErrorKind::WouldBlock),
                "a frame was written: {result:?}"
            );
        }

        fn reply(
            &self,
            request_id: u64,
            addressed: WorkerIdentity,
            call_id: u64,
            decision: HostDecision,
        ) {
            write_frame(
                &mut &self.to_worker,
                &WorkerInputFrame::<String>::host_reply(request_id, addressed, call_id, decision),
            )
            .expect("reply frame");
        }

        fn control(&self, request_id: u64, action: WorkerControlAction) {
            write_frame(
                &mut &self.to_worker,
                &WorkerInputFrame::<String>::control(request_id, worker(), action),
            )
            .expect("control frame");
        }
    }

    fn call_in_background(
        port: &HostPort,
        kind: HostRequestKind,
        timeout: Duration,
    ) -> JoinHandle<(HostCallOutcome, Instant)> {
        let port = port.clone();

        thread::spawn(move || {
            let outcome = port.request(kind, timeout);

            (outcome, Instant::now())
        })
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(1);

        while !condition() {
            assert!(Instant::now() < deadline, "control was not applied");
            thread::yield_now();
        }
    }

    /// The options a request runs with are built from an execution that carries
    /// a port; the payload comes through untouched.
    #[test]
    fn converting_an_execution_with_a_port_keeps_its_payload() {
        let wire = Wire::new();

        write_frame(
            &mut &wire.to_worker,
            &WorkerInputFrame::request(11, worker(), None, "payload".to_string()),
        )
        .expect("request frame");

        let session = WorkerResponseSession::new(
            wire.response.try_clone().expect("response clone"),
            11,
            worker(),
        );
        let execution = wire
            .input
            .next_request()
            .expect("read request")
            .expect("request")
            .with_host_writer(session.host_request_writer());
        let (payload, _options) = execution.into_payload_and_options();

        assert_eq!(payload, "payload");

        wire.input.complete(11, worker()).expect("complete request");
    }

    #[test]
    fn a_reply_is_delivered_to_the_blocked_call() {
        let wire = Wire::new();
        let active = wire.start(11, None);
        let call = call_in_background(&active.port, HostRequestKind::Status, NEVER);

        assert_eq!(wire.next_host_request(), (11, 1, HostRequestKind::Status));

        wire.reply(11, worker(), 1, HostDecision::Accepted);

        let (outcome, _) = call.join().expect("call");

        assert_eq!(outcome, HostCallOutcome::Reply(HostDecision::Accepted));

        wire.finish(active);
    }

    /// A host that replies the instant it reads a request, and a call id that
    /// counts up from one across the whole request.
    #[test]
    fn a_round_trip_stays_under_the_verdict_ceiling_and_call_ids_count_up() {
        const CALLS: u64 = 200;

        let wire = Wire::new();
        let active = wire.start(11, None);
        let host = {
            let mut from_worker = wire.from_worker.try_clone().expect("host reader");
            let mut to_worker = wire.to_worker.try_clone().expect("host writer");

            thread::spawn(move || {
                let mut call_ids = Vec::new();

                for _ in 0..CALLS {
                    let frame: WorkerResponseFrame = read_frame(&mut from_worker)
                        .expect("frame")
                        .expect("open transport");
                    let WorkerResponseFrame::HostRequest { call_id, .. } = frame else {
                        panic!("expected a host request, read {}", frame.kind());
                    };

                    write_frame(
                        &mut to_worker,
                        &WorkerInputFrame::<String>::host_reply(
                            11,
                            worker(),
                            call_id,
                            HostDecision::Accepted,
                        ),
                    )
                    .expect("reply");
                    call_ids.push(call_id);
                }

                call_ids
            })
        };
        let mut round_trips = Vec::new();

        for _ in 0..CALLS {
            let started = Instant::now();
            let outcome = active.port.request(HostRequestKind::Status, NEVER);

            round_trips.push(started.elapsed());

            assert_eq!(outcome, HostCallOutcome::Reply(HostDecision::Accepted));
        }

        round_trips.sort_unstable();

        let p99 = percentile(&round_trips, 99);

        println!(
            "host round trip over {CALLS} calls: p50 {:?}, p99 {p99:?}, max {:?}",
            percentile(&round_trips, 50),
            round_trips.last().expect("round trips"),
        );

        assert!(
            p99 < ROUND_TRIP_CEILING,
            "p99 {p99:?} exceeds {ROUND_TRIP_CEILING:?}"
        );
        assert_eq!(
            host.join().expect("host thread"),
            (1..=CALLS).collect::<Vec<_>>()
        );

        wire.finish(active);
    }

    /// The write of a control frame to the blocked call's return, over repeated
    /// requests, for one action. Returns the slowest wake and the outcome each
    /// time.
    fn control_wakes(action: WorkerControlAction) -> Vec<(HostCallOutcome, Duration)> {
        const RUNS: u64 = 10;

        let wire = Wire::new();
        let mut wakes = Vec::new();

        for run in 0..RUNS {
            let request_id = 100 + run;
            let active = wire.start(request_id, None);
            let call = call_in_background(&active.port, HostRequestKind::Status, NEVER);

            wire.next_host_request();

            let sent = Instant::now();

            wire.control(request_id, action);

            let (outcome, returned) = call.join().expect("call");

            wakes.push((outcome, returned.saturating_duration_since(sent)));
            wire.finish(active);
        }

        wakes
    }

    fn assert_control_wakes(action: WorkerControlAction, expected: HostCallOutcome) {
        let wakes = control_wakes(action);
        let mut latencies = wakes
            .iter()
            .map(|(_, latency)| *latency)
            .collect::<Vec<_>>();

        latencies.sort_unstable();

        println!(
            "control-to-wake for {action:?}: p50 {:?}, max {:?}",
            percentile(&latencies, 50),
            latencies.last().expect("latencies"),
        );

        for (outcome, latency) in wakes {
            assert_eq!(outcome, expected);
            assert!(
                latency < WAKE_CEILING,
                "{action:?} took {latency:?} to wake the call"
            );
        }
    }

    #[test]
    fn a_host_abort_wakes_the_blocked_call() {
        assert_control_wakes(WorkerControlAction::HostAbort, HostCallOutcome::HostAbort);
    }

    #[test]
    fn a_client_close_wakes_the_blocked_call() {
        assert_control_wakes(
            WorkerControlAction::ClientClosed,
            HostCallOutcome::ClientClosed,
        );
    }

    #[test]
    fn a_deadline_control_wakes_the_blocked_call() {
        assert_control_wakes(
            WorkerControlAction::DeadlineExceeded,
            HostCallOutcome::DeadlineExceeded,
        );
    }

    #[test]
    fn a_signal_that_arrived_before_the_call_ends_it_at_once_and_writes_nothing() {
        let cases = [
            (WorkerControlAction::HostAbort, HostCallOutcome::HostAbort),
            (
                WorkerControlAction::ClientClosed,
                HostCallOutcome::ClientClosed,
            ),
            (
                WorkerControlAction::DeadlineExceeded,
                HostCallOutcome::DeadlineExceeded,
            ),
        ];
        let wire = Wire::new();

        for (index, (action, expected)) in (0_u64..).zip(cases) {
            let request_id = 200 + index;
            let active = wire.start(request_id, None);

            wire.control(request_id, action);
            wait_until(|| {
                active.control.abort_reason().is_some() || active.control.is_client_closed()
            });

            let started = Instant::now();
            let outcome = active.port.request(HostRequestKind::Drain, NEVER);
            let elapsed = started.elapsed();

            assert_eq!(outcome, expected);
            assert!(
                elapsed < AT_ONCE_CEILING,
                "{action:?} took {elapsed:?} to end a call made after it"
            );

            wire.assert_nothing_written();
            wire.finish(active);
        }
    }

    #[test]
    fn the_request_deadline_ends_the_wait_without_a_control_frame() {
        let wire = Wire::new();
        let deadline = Duration::from_millis(100);
        let started = Instant::now();
        let active = wire.start(11, Some(deadline));
        let outcome = active.port.request(HostRequestKind::Status, NEVER);
        let elapsed = started.elapsed();

        assert_eq!(outcome, HostCallOutcome::DeadlineExceeded);
        assert!(
            elapsed >= deadline,
            "ended {elapsed:?} in, before {deadline:?}"
        );
        assert!(
            elapsed < AT_ONCE_CEILING + deadline,
            "ended {elapsed:?} in, so the deadline did not end the wait"
        );

        wire.finish(active);
    }

    /// The wait never returns early, and returns at the limit rather than at a
    /// tick or at the maximum.
    ///
    /// The upper bound is four times the timeout, not the port's own cost: it
    /// separates a wait that ends at the limit from one that runs to
    /// [`MAX_HOST_CALL_TIMEOUT`], and leaves the operating system's timer leeway
    /// and a loaded machine well inside it. A bare `thread::sleep(250 ms)`
    /// overshoots by up to 5.03 ms on macOS, so a bound near the timeout would
    /// test the timer instead of the port.
    #[test]
    fn a_timeout_ends_the_wait_at_the_limit() {
        const RUNS: u64 = 5;

        let wire = Wire::new();
        let timeout = Duration::from_millis(250);

        for run in 0..RUNS {
            let active = wire.start(300 + run, None);
            let started = Instant::now();
            let outcome = active.port.request(HostRequestKind::Status, timeout);
            let elapsed = started.elapsed();

            println!("250 ms timeout run {run}: ended after {elapsed:?}");

            assert_eq!(outcome, HostCallOutcome::TimedOut);
            assert!(elapsed >= timeout, "ended {elapsed:?} in");
            assert!(elapsed <= timeout * 4, "ended {elapsed:?} in");

            wire.finish(active);
        }
    }

    #[test]
    fn a_zero_timeout_times_out_without_writing() {
        let wire = Wire::new();
        let active = wire.start(11, None);

        assert_eq!(
            active.port.request(HostRequestKind::Status, Duration::ZERO),
            HostCallOutcome::TimedOut
        );

        wire.assert_nothing_written();
        wire.finish(active);
    }

    #[test]
    fn a_timeout_is_clamped_to_the_maximum() {
        let started = Instant::now();

        assert_eq!(
            call_limit(started, Duration::MAX),
            started + MAX_HOST_CALL_TIMEOUT
        );
        assert_eq!(
            call_limit(started, Duration::from_secs(1)),
            started + Duration::from_secs(1)
        );
    }

    #[test]
    fn the_default_timeout_is_within_the_maximum_and_above_the_host_answer_bound() {
        const { assert!(DEFAULT_HOST_CALL_TIMEOUT.as_secs() > 1) };
        const { assert!(DEFAULT_HOST_CALL_TIMEOUT.as_nanos() <= MAX_HOST_CALL_TIMEOUT.as_nanos()) };
    }

    #[test]
    fn the_end_of_the_host_stream_ends_the_wait_with_shutdown() {
        let wire = Wire::new();
        let active = wire.start(11, None);
        let call = call_in_background(&active.port, HostRequestKind::Status, NEVER);

        wire.next_host_request();
        wire.to_worker
            .shutdown(Shutdown::Write)
            .expect("close host stream");

        let (outcome, _) = call.join().expect("call");

        assert_eq!(outcome, HostCallOutcome::Shutdown);
        assert!(
            active.control.is_cancelled(),
            "the request is canceled after the mailbox closes"
        );
        assert!(matches!(
            wire.input.next_request(),
            Err(WorkerInputError::UnexpectedEof)
        ));
    }

    /// A payload type whose decoder panics, standing in for any way the reader
    /// thread can die without reaching its own error path.
    struct Trigger;

    impl<'de> Deserialize<'de> for Trigger {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let text = String::deserialize(deserializer)?;

            assert_ne!(text, "boom", "this payload panics on purpose");

            Ok(Self)
        }
    }

    #[test]
    fn a_dead_reader_thread_ends_the_wait_with_shutdown() {
        let (stdin, mut to_worker) = UnixStream::pair().expect("stdin pair");
        let (response, _from_worker) = UnixStream::pair().expect("response pair");
        let input = WorkerInput::<Trigger>::spawn(stdin, worker()).expect("input reader");

        write_frame(
            &mut to_worker,
            &WorkerInputFrame::request(11, worker(), None, "quiet".to_string()),
        )
        .expect("request frame");

        let execution = input
            .next_request()
            .expect("read request")
            .expect("request");
        let session = WorkerResponseSession::new(response, 11, worker());
        let execution = execution.with_host_writer(session.host_request_writer());
        let port = execution.host_port().expect("port").clone();
        let call = call_in_background(&port, HostRequestKind::Status, NEVER);

        write_frame(
            &mut to_worker,
            &WorkerInputFrame::request(12, worker(), None, "boom".to_string()),
        )
        .expect("panicking frame");

        let (outcome, _) = call.join().expect("call");

        assert_eq!(outcome, HostCallOutcome::Shutdown);
        assert!(matches!(
            input.join(),
            Err(WorkerInputError::ReaderPanicked)
        ));
    }

    #[test]
    fn replies_that_do_not_match_the_pending_call_are_dropped() {
        let wire = Wire::new();
        let active = wire.start(11, None);
        let call = call_in_background(&active.port, HostRequestKind::Status, NEVER);
        let (_, call_id, _) = wire.next_host_request();

        wire.reply(11, worker(), call_id + 1, refusal());
        wire.reply(10, worker(), call_id, refusal());
        wire.reply(11, identity(8), call_id, refusal());
        wire.reply(11, worker(), call_id, HostDecision::Accepted);

        let (outcome, _) = call.join().expect("call");

        assert_eq!(outcome, HostCallOutcome::Reply(HostDecision::Accepted));

        wire.finish(active);
    }

    #[test]
    fn a_reply_for_a_completed_request_is_dropped_and_the_reader_survives() {
        let wire = Wire::new();
        let first = wire.start(11, None);
        let call = call_in_background(
            &first.port,
            HostRequestKind::Status,
            Duration::from_millis(20),
        );

        wire.next_host_request();

        assert_eq!(call.join().expect("call").0, HostCallOutcome::TimedOut);

        wire.finish(first);
        wire.reply(11, worker(), 1, refusal());

        let second = wire.start(12, None);
        let call = call_in_background(&second.port, HostRequestKind::Status, NEVER);

        assert_eq!(wire.next_host_request(), (12, 1, HostRequestKind::Status));

        wire.reply(11, worker(), 1, refusal());
        wire.reply(12, worker(), 1, HostDecision::Accepted);

        assert_eq!(
            call.join().expect("call").0,
            HostCallOutcome::Reply(HostDecision::Accepted)
        );

        wire.finish(second);
    }

    #[test]
    fn a_late_reply_is_not_handed_to_the_next_call() {
        let wire = Wire::new();
        let active = wire.start(11, None);

        assert_eq!(
            active
                .port
                .request(HostRequestKind::Status, Duration::from_millis(20)),
            HostCallOutcome::TimedOut
        );
        assert_eq!(wire.next_host_request().1, 1);

        let call = call_in_background(&active.port, HostRequestKind::Status, NEVER);

        wire.reply(11, worker(), 1, refusal());

        assert_eq!(wire.next_host_request().1, 2);

        wire.reply(11, worker(), 2, HostDecision::Accepted);

        assert_eq!(
            call.join().expect("call").0,
            HostCallOutcome::Reply(HostDecision::Accepted)
        );

        wire.finish(active);
    }

    #[test]
    fn a_second_concurrent_call_is_busy_and_the_first_still_completes() {
        let wire = Wire::new();
        let active = wire.start(11, None);
        let call = call_in_background(&active.port, HostRequestKind::Status, NEVER);
        let (_, call_id, _) = wire.next_host_request();

        assert_eq!(
            active.port.request(HostRequestKind::Drain, NEVER),
            HostCallOutcome::Busy
        );

        wire.reply(11, worker(), call_id, HostDecision::Accepted);

        assert_eq!(
            call.join().expect("call").0,
            HostCallOutcome::Reply(HostDecision::Accepted)
        );

        wire.assert_nothing_written();
        wire.finish(active);
    }

    #[test]
    fn a_completed_request_is_unavailable_and_writes_nothing() {
        let wire = Wire::new();
        let active = wire.start(11, None);
        let port = active.port.clone();

        wire.finish(active);

        assert_eq!(
            port.request(HostRequestKind::Status, NEVER),
            HostCallOutcome::Unavailable
        );

        wire.assert_nothing_written();
    }

    #[test]
    fn a_failed_write_is_reported_and_leaves_no_call_pending() {
        struct BrokenPipe;

        impl Write for BrokenPipe {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let session = WorkerResponseSession::new(BrokenPipe, 1, worker());
        let port = HostPort::new(
            1,
            worker(),
            Arc::new(Mailbox::default()),
            Arc::new(ExecutionControl::default()),
            session.host_request_writer(),
        );

        for _ in 0..2 {
            assert_eq!(
                port.request(HostRequestKind::Status, NEVER),
                HostCallOutcome::WriteFailed,
                "a failed write must not leave the call pending"
            );
        }
    }

    /// A write that fails may have left part of a frame on the transport. The
    /// request's own completion reports it, so the host is not handed a
    /// response that follows a torn frame.
    #[test]
    fn a_failed_host_request_write_fails_the_requests_completion() {
        let wire = Wire::new();
        let active = wire.start(11, None);

        drop(wire.from_worker);

        assert_eq!(
            active.port.request(HostRequestKind::Status, NEVER),
            HostCallOutcome::WriteFailed
        );

        let completed = wire
            .input
            .complete(active.request_id, worker())
            .expect("complete request");

        assert!(matches!(
            active
                .session
                .complete_without_execution(WorkerExecutionReport::success(200), completed),
            Err(WorkerResponseError::Io(_))
        ));
    }

    #[test]
    fn every_outcome_has_a_distinct_stable_code() {
        let outcomes = [
            (HostCallOutcome::Reply(HostDecision::Accepted), "reply"),
            (HostCallOutcome::TimedOut, "timeout"),
            (HostCallOutcome::HostAbort, "host_abort"),
            (HostCallOutcome::ClientClosed, "client_closed"),
            (HostCallOutcome::DeadlineExceeded, "deadline_exceeded"),
            (HostCallOutcome::Shutdown, "shutdown"),
            (HostCallOutcome::WriteFailed, "write_failed"),
            (HostCallOutcome::Busy, "busy"),
            (HostCallOutcome::Unavailable, "unavailable"),
        ];

        for (outcome, code) in outcomes {
            assert_eq!(outcome.code(), code);
        }

        let mut codes = outcomes.map(|(outcome, _)| outcome.code());

        codes.sort_unstable();

        assert!(codes.windows(2).all(|pair| pair[0] != pair[1]));
        assert_eq!(
            HostCallOutcome::Reply(refusal()).code(),
            HostCallOutcome::Reply(HostDecision::Accepted).code(),
            "the code names the outcome, not the decision"
        );
    }
}
