use std::ffi::c_void;
use std::time::Duration;

use ripht_php_sapi::native::{self, ArgInfo, Call, Function, NativeType, PhpValue, ReturnValue};
use ripht_php_worker::{
    DEFAULT_HOST_CALL_TIMEOUT, HostCallOutcome, HostDecision, HostPort, HostRequestKind,
    HostStatusFacts,
};

use super::descriptor::{Capability, ExtensionDescriptor, ExtensionName, ExtensionVersion};
use super::error::ExtensionError;
use super::set::{EngineExtension, ExtensionRegistry};

/// Reason reported when the request carries no host port.
const NO_PORT: &str = "no_port";

/// Reason reported when too little PHP execution time remains to ask the host.
const EXECUTION_TIME: &str = "execution_time";

/// Reason reported when the host answered with a decision the request cannot
/// take.
const UNEXPECTED_REPLY: &str = "unexpected_reply";

/// Reason reported when the native failed before it produced an answer.
const INTERNAL_ERROR: &str = "internal_error";

/// Execution time a call leaves unspent when it clamps its wait to
/// `max_execution_time`.
const EXECUTION_TIME_MARGIN: Duration = Duration::from_millis(50);

/// Gives PHP typed controls over the host that serves it.
///
/// Add it to an [`ExtensionSet`](super::ExtensionSet) in the worker to register
/// three functions. Nothing registers it implicitly. It declares
/// [`Capability::PhpNative`] and is named `ripht-host-control`, version
/// `1.0.0`, so a host that lists it in `ServeBuilder::extensions` expects a
/// worker that links it, and the handshake refuses a worker that does not.
///
/// ```text
/// ripht_host_status(): array           what the host reports about itself
/// ripht_host_drain(): array            start a graceful, terminal shutdown
/// ripht_host_recycle_worker(): array   replace the worker serving this request
/// ```
///
/// Each function takes no arguments and returns an associative array with an
/// `outcome` key. Every integer in an answer is a count that fits in 32 bits;
/// no process id, worker generation, slot, or cursor ever reaches PHP.
///
/// A call that passes any argument is refused before anything is sent: PHP sees
/// no exception and receives `['outcome' => 'unavailable', 'reason' =>
/// 'internal_error']`, the answer every native failure leaves.
///
/// ```text
/// ['outcome' => 'status', 'phase' => 'running', 'admits_work' => true,
///  'queued' => 0,
///  'workers' => ['starting' => 0, 'idle' => 1, 'leased' => 1, 'draining' => 0,
///                'stopping' => 0, 'unavailable' => 0, 'dead' => 0],
///  'background_failures' => 0]                  status only
/// ['outcome' => 'accepted']                     drain and recycle only
/// ['outcome' => 'deferred', 'reason' => 'busy']         the host may answer later
/// ['outcome' => 'refused',  'reason' => 'shutting_down'] the host declined
/// ['outcome' => 'unavailable', 'reason' => 'no_port']    nothing was asked
/// ```
///
/// - `phase` is `running`, `draining`, `cancelling`, `forced`, or `stopped`.
/// - A deferral reason is `busy` or `timed_out`. A refusal reason is
///   `stale_identity`, `shutting_down`, `not_supported`, or `rejected`.
/// - An `unavailable` reason is `no_port` (the request has no host port),
///   `execution_time` (see below), `unexpected_reply` (the host answered a
///   request with a decision that does not belong to it), `internal_error` (the
///   native failed before it had an answer), or the code of a call that ended
///   without a reply: `timeout`, `host_abort`, `client_closed`,
///   `deadline_exceeded`, `shutdown`, `write_failed`, `busy`, or `unavailable`.
///
/// # Drain and recycle
///
/// `ripht_host_drain` starts a graceful, terminal shutdown: the listener stops
/// accepting, admitted requests (including the one that asked) finish, and the
/// host stops. A pool with a zero shutdown grace cancels immediately, the asking
/// request included. A repeat returns the first outcome instead of starting a
/// second shutdown.
///
/// Nothing authorizes a call. Once this extension is registered, any PHP request
/// in that worker can drain the host, so register it only where all PHP code that
/// runs in the worker is trusted.
///
/// `ripht_host_recycle_worker` targets only the worker running the calling
/// request, never another. The request finishes on that worker, and the pool
/// replaces it afterward, even under `RestartPolicy::Never`.
///
/// # Waiting and the PHP time limit
///
/// A call blocks the worker, with the engine held, until the host answers. It
/// waits at most 5 seconds, and never past the request's remaining
/// `max_execution_time` minus 50 milliseconds: PHP keeps counting while a
/// native waits, and a wait that outlasts the limit and `hard_timeout` ends the
/// whole worker process. When 50 milliseconds or less remains, the call returns
/// `unavailable` with reason `execution_time` **without sending anything**, so a
/// drain or a recycle never runs for a call whose answer could not be observed.
/// A request with no time limit waits the full 5 seconds.
///
/// # Registry
///
/// The extension needs no worker-start or worker-shutdown hook. Its state is
/// request-scoped: the worker attaches a `HostPort` to each request, and a
/// native reads it through `Call::request_state`. It registers natives only, so
/// it declares no other capability.
///
/// Exported from `ripht::advanced::extension`, not from the stable
/// `ripht::extension` module, because its behavior is written against the worker
/// crate's host port.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostControlExtension;

impl EngineExtension for HostControlExtension {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("ripht-host-control").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.php()?.functions(&FUNCTIONS)
    }
}

/// Return-type row only: the functions take no arguments and return an array.
static ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Array, 0)];

static FUNCTIONS: [Function; 3] = [
    // SAFETY: the name and arginfo point to immutable static data, and the
    // handler uses PHP's native function calling convention.
    unsafe {
        Function::new_unchecked(
            c"ripht_host_status".as_ptr(),
            zif_ripht_host_status,
            ARGINFO.as_ptr().cast(),
            0,
        )
    },
    // SAFETY: as above.
    unsafe {
        Function::new_unchecked(
            c"ripht_host_drain".as_ptr(),
            zif_ripht_host_drain,
            ARGINFO.as_ptr().cast(),
            0,
        )
    },
    // SAFETY: as above.
    unsafe {
        Function::new_unchecked(
            c"ripht_host_recycle_worker".as_ptr(),
            zif_ripht_host_recycle_worker,
            ARGINFO.as_ptr().cast(),
            0,
        )
    },
];

unsafe extern "C" fn zif_ripht_host_status(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    unsafe { respond(execute_data, return_value, HostRequestKind::Status) }
}

unsafe extern "C" fn zif_ripht_host_drain(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    unsafe { respond(execute_data, return_value, HostRequestKind::Drain) }
}

unsafe extern "C" fn zif_ripht_host_recycle_worker(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    unsafe { respond(execute_data, return_value, HostRequestKind::RecycleWorker) }
}

/// Answers one native call with the host's decision on `kind`.
///
/// A failure or a panic inside the closure leaves the `internal_error`
/// answer in the return value.
///
/// # Safety
///
/// `execute_data` and `return_value` must be the pointers PHP supplied to the
/// active native invocation, as [`native::invoke`] requires.
unsafe fn respond(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
    kind: HostRequestKind,
) {
    // SAFETY: guaranteed by this function's caller; `invoke` validates both
    // pointers, contains Rust panics, and writes the fallback on failure.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            unavailable(INTERNAL_ERROR),
            |call| {
                call.expect_argc(0)?;

                Ok(ask(call, kind))
            },
        )
    };
}

/// Sends `kind` to the host and returns what PHP sees.
fn ask(call: &Call<'_>, kind: HostRequestKind) -> PhpValue {
    let Some(port) = call.request_state::<HostPort>() else {
        return unavailable(NO_PORT);
    };

    ask_with(port, call.execution_time_remaining(), kind)
}

/// Sends `kind` through `port`, waiting at most what `remaining` allows.
///
/// `remaining` is `Call::execution_time_remaining` for the request. The port
/// honors the timeout it is given and does not clamp it, so the bound comes from
/// here.
fn ask_with(port: &HostPort, remaining: Option<Duration>, kind: HostRequestKind) -> PhpValue {
    let Some(timeout) = call_timeout(DEFAULT_HOST_CALL_TIMEOUT, remaining) else {
        return unavailable(EXECUTION_TIME);
    };

    answer(kind, port.request(kind, timeout))
}

/// Returns how long a call that asks to wait `wait` may wait, or `None` when it
/// must not be sent.
///
/// `remaining` is what PHP still allows the request: `None` means no limit. A
/// limit at or under the margin leaves nothing to wait with.
pub(super) fn call_timeout(wait: Duration, remaining: Option<Duration>) -> Option<Duration> {
    let Some(remaining) = remaining else {
        return Some(wait);
    };

    remaining
        .checked_sub(EXECUTION_TIME_MARGIN)
        .filter(|left| !left.is_zero())
        .map(|left| left.min(wait))
}

/// Projects how one call ended onto what PHP sees.
fn answer(kind: HostRequestKind, outcome: HostCallOutcome) -> PhpValue {
    match outcome {
        HostCallOutcome::Reply(decision) => decision_value(kind, decision),
        other => unavailable(other.code()),
    }
}

/// Projects the host's decision on `kind` onto what PHP sees.
///
/// A status answer to a drain or a recycle, and an acceptance of a status
/// request, are a host protocol violation.
fn decision_value(kind: HostRequestKind, decision: HostDecision) -> PhpValue {
    match (kind, decision) {
        (HostRequestKind::Status, HostDecision::Status(facts)) => status_value(&facts),
        (HostRequestKind::Drain | HostRequestKind::RecycleWorker, HostDecision::Accepted) => {
            PhpValue::assoc([("outcome", PhpValue::from("accepted"))])
        }
        (_, HostDecision::Deferred { reason }) => outcome_value("deferred", reason.code()),
        (_, HostDecision::Refused { reason }) => outcome_value("refused", reason.code()),
        (HostRequestKind::Status, HostDecision::Accepted)
        | (HostRequestKind::Drain | HostRequestKind::RecycleWorker, HostDecision::Status(_)) => {
            unavailable(UNEXPECTED_REPLY)
        }
    }
}

fn status_value(facts: &HostStatusFacts) -> PhpValue {
    let workers = facts.workers;

    PhpValue::assoc([
        ("outcome", PhpValue::from("status")),
        ("phase", PhpValue::from(facts.phase.code())),
        ("admits_work", PhpValue::from(facts.admits_work)),
        ("queued", PhpValue::from(facts.queued)),
        (
            "workers",
            PhpValue::assoc([
                ("starting", PhpValue::from(workers.starting)),
                ("idle", PhpValue::from(workers.idle)),
                ("leased", PhpValue::from(workers.leased)),
                ("draining", PhpValue::from(workers.draining)),
                ("stopping", PhpValue::from(workers.stopping)),
                ("unavailable", PhpValue::from(workers.unavailable)),
                ("dead", PhpValue::from(workers.dead)),
            ]),
        ),
        (
            "background_failures",
            PhpValue::from(facts.background_failures),
        ),
    ])
}

fn outcome_value(outcome: &str, reason: &str) -> PhpValue {
    PhpValue::assoc([
        ("outcome", PhpValue::from(outcome)),
        ("reason", PhpValue::from(reason)),
    ])
}

fn unavailable(reason: &str) -> PhpValue {
    outcome_value("unavailable", reason)
}

#[cfg(test)]
mod tests {
    use ripht_php_worker::{HostDeferral, HostPhase, HostRefusal, HostWorkerCounts};

    use super::*;

    const KINDS: [HostRequestKind; 3] = [
        HostRequestKind::Status,
        HostRequestKind::Drain,
        HostRequestKind::RecycleWorker,
    ];

    fn facts() -> HostStatusFacts {
        let mut workers = HostWorkerCounts::default();
        workers.starting = 1;
        workers.idle = 2;
        workers.leased = 3;
        workers.draining = 4;
        workers.stopping = 5;
        workers.unavailable = 6;
        workers.dead = 7;

        HostStatusFacts {
            phase: HostPhase::Draining,
            admits_work: false,
            queued: 3,
            workers,
            background_failures: 8,
        }
    }

    fn field<'a>(value: &'a PhpValue, key: &str) -> &'a PhpValue {
        let PhpValue::Array(fields) = value else {
            panic!("{value:?} is not an array");
        };

        fields
            .iter()
            .find(|(candidate, _)| candidate == &native::PhpKey::from(key))
            .map(|(_, found)| found)
            .unwrap_or_else(|| panic!("{value:?} has no key {key}"))
    }

    fn keys(value: &PhpValue) -> Vec<String> {
        let PhpValue::Array(fields) = value else {
            panic!("{value:?} is not an array");
        };

        fields
            .iter()
            .map(|(key, _)| match key {
                native::PhpKey::String(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                native::PhpKey::Index(index) => index.to_string(),
            })
            .collect()
    }

    fn largest_integer(value: &PhpValue) -> i64 {
        match value {
            PhpValue::Int(number) => *number,
            PhpValue::Array(fields) => fields
                .iter()
                .map(|(_, inner)| largest_integer(inner))
                .max()
                .unwrap_or(0),
            _ => 0,
        }
    }

    #[test]
    fn a_limitless_request_waits_the_default_call_timeout() {
        assert_eq!(
            call_timeout(DEFAULT_HOST_CALL_TIMEOUT, None),
            Some(DEFAULT_HOST_CALL_TIMEOUT)
        );
    }

    #[test]
    fn the_wait_is_the_remaining_time_less_the_margin_up_to_the_default() {
        for (remaining, expected) in [
            (Duration::from_secs(600), DEFAULT_HOST_CALL_TIMEOUT),
            (Duration::from_millis(5_050), DEFAULT_HOST_CALL_TIMEOUT),
            (Duration::from_millis(5_049), Duration::from_millis(4_999)),
            (Duration::from_secs(1), Duration::from_millis(950)),
            (Duration::from_millis(51), Duration::from_millis(1)),
        ] {
            assert_eq!(
                call_timeout(DEFAULT_HOST_CALL_TIMEOUT, Some(remaining)),
                Some(expected),
                "{remaining:?}"
            );
        }
    }

    #[test]
    fn a_call_at_or_under_the_margin_is_not_sent() {
        for remaining in [
            Duration::from_millis(50),
            Duration::from_millis(49),
            Duration::from_micros(1),
            Duration::ZERO,
        ] {
            assert_eq!(
                call_timeout(DEFAULT_HOST_CALL_TIMEOUT, Some(remaining)),
                None,
                "{remaining:?}"
            );
        }
    }

    #[test]
    fn a_status_decision_becomes_the_typed_array() {
        let value = decision_value(HostRequestKind::Status, HostDecision::Status(facts()));

        assert_eq!(
            keys(&value),
            [
                "outcome",
                "phase",
                "admits_work",
                "queued",
                "workers",
                "background_failures"
            ]
        );
        assert_eq!(field(&value, "outcome"), &PhpValue::from("status"));
        assert_eq!(field(&value, "phase"), &PhpValue::from("draining"));
        assert_eq!(field(&value, "admits_work"), &PhpValue::Bool(false));
        assert_eq!(field(&value, "queued"), &PhpValue::Int(3));
        assert_eq!(field(&value, "background_failures"), &PhpValue::Int(8));

        let workers = field(&value, "workers");

        assert_eq!(
            keys(workers),
            [
                "starting",
                "idle",
                "leased",
                "draining",
                "stopping",
                "unavailable",
                "dead"
            ]
        );

        for (key, count) in [
            ("starting", 1),
            ("idle", 2),
            ("leased", 3),
            ("draining", 4),
            ("stopping", 5),
            ("unavailable", 6),
            ("dead", 7),
        ] {
            assert_eq!(field(workers, key), &PhpValue::Int(count), "{key}");
        }
    }

    #[test]
    fn no_identity_or_cursor_key_reaches_php() {
        let value = decision_value(HostRequestKind::Status, HostDecision::Status(facts()));
        let mut every_key = keys(&value);

        every_key.extend(keys(field(&value, "workers")));

        for key in every_key {
            for forbidden in ["pid", "generation", "slot", "cursor", "identity"] {
                assert!(!key.contains(forbidden), "{key} names {forbidden}");
            }
        }
    }

    #[test]
    fn every_integer_handed_to_php_fits_in_48_bits() {
        let mut workers = HostWorkerCounts::default();
        workers.starting = u32::MAX;
        workers.idle = u32::MAX;
        workers.leased = u32::MAX;
        workers.draining = u32::MAX;
        workers.stopping = u32::MAX;
        workers.unavailable = u32::MAX;
        workers.dead = u32::MAX;
        let saturated = HostStatusFacts {
            phase: HostPhase::Running,
            admits_work: true,
            queued: u32::MAX,
            workers,
            background_failures: u32::MAX,
        };
        let value = decision_value(HostRequestKind::Status, HostDecision::Status(saturated));

        assert_eq!(largest_integer(&value), i64::from(u32::MAX));
        assert!(largest_integer(&value) < 1 << 48);
    }

    #[test]
    fn drain_and_recycle_acceptance_is_the_bare_outcome() {
        for kind in [HostRequestKind::Drain, HostRequestKind::RecycleWorker] {
            assert_eq!(
                decision_value(kind, HostDecision::Accepted),
                PhpValue::assoc([("outcome", PhpValue::from("accepted"))]),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn deferrals_and_refusals_name_the_host_reason_for_every_kind() {
        for kind in KINDS {
            for reason in [HostDeferral::Busy, HostDeferral::TimedOut] {
                assert_eq!(
                    decision_value(kind, HostDecision::Deferred { reason }),
                    outcome_value("deferred", reason.code()),
                    "{kind:?} {reason:?}"
                );
            }

            for reason in [
                HostRefusal::StaleIdentity,
                HostRefusal::ShuttingDown,
                HostRefusal::NotSupported,
                HostRefusal::Rejected,
            ] {
                assert_eq!(
                    decision_value(kind, HostDecision::Refused { reason }),
                    outcome_value("refused", reason.code()),
                    "{kind:?} {reason:?}"
                );
            }
        }
    }

    #[test]
    fn a_decision_that_does_not_belong_to_the_request_is_unexpected() {
        let unexpected = unavailable(UNEXPECTED_REPLY);

        assert_eq!(
            decision_value(HostRequestKind::Status, HostDecision::Accepted),
            unexpected
        );

        for kind in [HostRequestKind::Drain, HostRequestKind::RecycleWorker] {
            assert_eq!(
                decision_value(kind, HostDecision::Status(facts())),
                unexpected,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_call_that_ends_without_a_reply_is_unavailable_with_its_code() {
        for outcome in [
            HostCallOutcome::TimedOut,
            HostCallOutcome::HostAbort,
            HostCallOutcome::ClientClosed,
            HostCallOutcome::DeadlineExceeded,
            HostCallOutcome::Shutdown,
            HostCallOutcome::WriteFailed,
            HostCallOutcome::Busy,
            HostCallOutcome::Unavailable,
        ] {
            for kind in KINDS {
                assert_eq!(
                    answer(kind, outcome),
                    unavailable(outcome.code()),
                    "{kind:?} {outcome:?}"
                );
            }
        }
    }

    #[test]
    fn a_reply_is_projected_through_its_decision() {
        assert_eq!(
            answer(
                HostRequestKind::Drain,
                HostCallOutcome::Reply(HostDecision::Accepted)
            ),
            decision_value(HostRequestKind::Drain, HostDecision::Accepted)
        );
    }

    /// A `HostPort` over unix sockets, with the host's end of both streams.
    #[cfg(unix)]
    struct Wire {
        identity: ripht_php_worker::WorkerIdentity,
        to_worker: std::os::unix::net::UnixStream,
        from_worker: std::os::unix::net::UnixStream,
        port: HostPort,
        _input: ripht_php_worker::WorkerInput<String>,
        _session: ripht_php_worker::WorkerResponseSession<std::os::unix::net::UnixStream>,
    }

    #[cfg(unix)]
    fn wire() -> Wire {
        use std::num::{NonZeroU32, NonZeroU64};
        use std::os::unix::net::UnixStream;

        use ripht_php_worker::{
            WorkerIdentity, WorkerInput, WorkerInputFrame, WorkerResponseSession, write_frame,
        };

        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        let (stdin, to_worker) = UnixStream::pair().expect("stdin pair");
        let (response, from_worker) = UnixStream::pair().expect("response pair");

        from_worker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("read timeout");

        let input = WorkerInput::<String>::spawn(stdin, identity).expect("input reader");

        write_frame(
            &mut &to_worker,
            &WorkerInputFrame::request(1, identity, None, "payload".to_string()),
        )
        .expect("request frame");

        let session = WorkerResponseSession::new(response, 1, identity);
        let execution = input
            .next_request()
            .expect("read request")
            .expect("request")
            .with_host_writer(session.host_request_writer());
        let port = execution.host_port().expect("port").clone();

        Wire {
            identity,
            to_worker,
            from_worker,
            port,
            _input: input,
            _session: session,
        }
    }

    /// Reads the next frame from `worker_output`, which must be a host request.
    #[cfg(unix)]
    fn read_host_request(worker_output: &std::os::unix::net::UnixStream) -> (u64, HostRequestKind) {
        use ripht_php_worker::{WorkerResponseFrame, read_frame};

        match read_frame::<WorkerResponseFrame>(&mut &*worker_output)
            .expect("response frame")
            .expect("open transport")
        {
            WorkerResponseFrame::HostRequest {
                call_id, request, ..
            } => (call_id, request),
            other => panic!("expected a host request, read {}", other.kind()),
        }
    }

    /// The port honors the timeout it is given, so the clamp to what PHP still
    /// allows lives in `ask_with`. A call that waited the default 5 seconds
    /// whatever PHP allowed would return at 5 seconds, not at 0.2.
    #[cfg(unix)]
    #[test]
    fn a_call_waits_no_longer_than_the_remaining_execution_time_allows() {
        let wire = wire();
        let remaining = EXECUTION_TIME_MARGIN + Duration::from_millis(200);
        let started = std::time::Instant::now();
        let value = ask_with(&wire.port, Some(remaining), HostRequestKind::Drain);
        let elapsed = started.elapsed();

        assert_eq!(value, unavailable("timeout"));
        assert!(
            elapsed >= Duration::from_millis(200),
            "the call ended after {elapsed:?}, before its 200 ms wait"
        );
        assert!(
            elapsed < DEFAULT_HOST_CALL_TIMEOUT / 2,
            "the call waited {elapsed:?}, so the default timeout was not clamped"
        );
        assert_eq!(
            read_host_request(&wire.from_worker).1,
            HostRequestKind::Drain
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_call_with_no_execution_time_left_sends_nothing() {
        use std::io::Read;

        let wire = wire();

        assert_eq!(
            ask_with(
                &wire.port,
                Some(EXECUTION_TIME_MARGIN),
                HostRequestKind::Drain
            ),
            unavailable(EXECUTION_TIME)
        );

        wire.from_worker.set_nonblocking(true).expect("nonblocking");

        let mut byte = [0_u8; 1];
        let read = (&wire.from_worker).read(&mut byte);

        assert!(
            matches!(&read, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "a frame was written: {read:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_call_without_a_time_limit_returns_the_hosts_typed_answer() {
        use ripht_php_worker::{WorkerInputFrame, write_frame};

        let wire = wire();
        let host = {
            let identity = wire.identity;
            let to_worker = wire.to_worker.try_clone().expect("host writer");
            let from_worker = wire.from_worker.try_clone().expect("host reader");

            std::thread::spawn(move || {
                let (call_id, kind) = read_host_request(&from_worker);

                write_frame(
                    &mut &to_worker,
                    &WorkerInputFrame::<String>::host_reply(
                        1,
                        identity,
                        call_id,
                        HostDecision::Accepted,
                    ),
                )
                .expect("reply frame");

                kind
            })
        };

        assert_eq!(
            ask_with(&wire.port, None, HostRequestKind::Drain),
            PhpValue::assoc([("outcome", PhpValue::from("accepted"))])
        );
        assert_eq!(host.join().expect("host thread"), HostRequestKind::Drain);
    }

    #[test]
    fn the_extension_names_itself_and_declares_only_native_functions() {
        let descriptor = HostControlExtension.descriptor();

        assert_eq!(descriptor.name().as_str(), "ripht-host-control");
        assert_eq!(descriptor.version(), ExtensionVersion::new(1, 0, 0));
        assert_eq!(
            descriptor.capabilities().iter().collect::<Vec<_>>(),
            [Capability::PhpNative]
        );
        assert!(descriptor.requirements().is_empty());
    }
}
