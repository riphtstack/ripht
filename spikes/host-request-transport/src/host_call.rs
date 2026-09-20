//! The spike's native, `spike_host_request(string $verb, int $timeout_ms): array`.
//!
//! It runs under the engine's ordinary inner entry (`native::invoke` takes it)
//! and holds that entry across the whole host round trip: `Call` owns the
//! `EngineEntry` until the handler returns, and the spike cannot release it
//! early. The measured consequence is in `VERDICT.txt`.

use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ripht_php_protocol::WorkerIdentity;
use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeError, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{ExecutionControl, RiphtSapi, SapiError};

use crate::frames::{SpikeWorkerFrame, WaitOutcome};
use crate::mailbox::Mailbox;
use crate::output::SharedOutput;

/// Longest wait a PHP caller may request.
pub const MAX_WAIT: Duration = Duration::from_secs(60);

/// How long the native waits for the probe thread's answer after the host
/// round trip has already ended.
const PROBE_PATIENCE: Duration = Duration::from_millis(500);

/// The request the native is running inside, published by the serve loop.
struct Current {
    request_id: u64,
    identity: WorkerIdentity,
    control: Arc<ExecutionControl>,
}

struct Port {
    output: SharedOutput,
    mailbox: Arc<Mailbox>,
    probe: Probe,
}

static PORT: OnceLock<Port> = OnceLock::new();
static CURRENT: Mutex<Option<Current>> = Mutex::new(None);
static CALLS: AtomicU64 = AtomicU64::new(0);

/// A thread that tries to enter the engine on demand.
///
/// It stands in for any other thread of a host (a watchdog, a coroutine
/// carrier). It makes two attempts and reports both, because they separate
/// the engine's two occupied states:
///
/// - an outer entry (`RiphtSapi::try_instance`) is refused in `InRipht` and in
///   `InPhp` alike, so it only proves the engine is occupied;
/// - an inner entry (the entry every native callback takes) is admitted from
///   any thread in `InPhp` and refused in `InRipht`, so it says which of the
///   two the engine is in.
struct Probe {
    requests: Mutex<Sender<Duration>>,
    result: Arc<(Mutex<Option<String>>, Condvar)>,
}

fn inner_entry_attempt() -> &'static str {
    let mut slot = MaybeUninit::<ReturnValue>::zeroed();

    // SAFETY: `slot` is a live, zeroed value slot, which is a valid `zval`
    // (`IS_UNDEF`) that the fallback overwrites with null. `execute_data` is
    // null, so `invoke` never reads a call frame and never runs the closure;
    // it only claims the inner entry, writes the fallback, and releases.
    let result = unsafe {
        native::invoke(
            ptr::null_mut(),
            slot.as_mut_ptr(),
            PhpValue::Null,
            |_call| Ok(PhpValue::Null),
        )
    };

    match result {
        Err(NativeError::MissingCallFrame) => "admitted",
        Err(NativeError::EngineUnavailable) => "refused",
        _ => "unexpected",
    }
}

impl Probe {
    fn start() -> std::io::Result<Self> {
        let (requests, wake) = mpsc::channel::<Duration>();
        let result = Arc::new((Mutex::new(None), Condvar::new()));
        let shared = Arc::clone(&result);

        thread::Builder::new()
            .name("spike-probe".to_string())
            .spawn(move || {
                while let Ok(delay) = wake.recv() {
                    thread::sleep(delay);

                    let started = Instant::now();
                    let outer = match RiphtSapi::try_instance() {
                        Ok(_) => "admitted".to_string(),
                        Err(SapiError::WrongThread) => "wrong_thread".to_string(),
                        Err(other) => format!("other:{other}"),
                    };
                    let inner = inner_entry_attempt();
                    let text = format!(
                        "outer={outer};inner={inner};micros={}",
                        started.elapsed().as_micros()
                    );

                    *shared.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(text);
                    shared.1.notify_all();
                }
            })?;

        Ok(Self {
            requests: Mutex::new(requests),
            result,
        })
    }

    fn ask(&self, delay: Duration) {
        *self.result.0.lock().unwrap_or_else(PoisonError::into_inner) = None;

        let _ = self
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(delay);
    }

    fn answer(&self) -> String {
        let (slot, ready) = &*self.result;
        let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let limit = Instant::now() + PROBE_PATIENCE;

        while slot.is_none() {
            let now = Instant::now();

            if now >= limit {
                return "no_answer".to_string();
            }

            slot = ready
                .wait_timeout(slot, limit - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }

        slot.take().unwrap_or_default()
    }
}

/// Connects the native to the worker's transport. Call once, before the first
/// request and before PHP can call the native.
///
/// # Errors
///
/// The probe thread could not start, or the port was already installed.
pub fn install(output: SharedOutput, mailbox: Arc<Mailbox>) -> std::io::Result<()> {
    let port = Port {
        output,
        mailbox,
        probe: Probe::start()?,
    };

    PORT.set(port)
        .map_err(|_| std::io::Error::other("host call port already installed"))
}

/// Publishes the request about to run so the native can address its frames and
/// watch its control.
pub fn begin_request(request_id: u64, identity: WorkerIdentity, control: Arc<ExecutionControl>) {
    *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = Some(Current {
        request_id,
        identity,
        control,
    });
}

/// Withdraws the request published by [`begin_request`].
pub fn end_request() {
    *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

fn current() -> Option<(u64, WorkerIdentity, Arc<ExecutionControl>)> {
    CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|current| {
            (
                current.request_id,
                current.identity,
                Arc::clone(&current.control),
            )
        })
}

fn round_trip(verb: &str, timeout_ms: i64) -> Option<PhpValue> {
    let port = PORT.get()?;
    let (request_id, identity, control) = current()?;
    let timeout = Duration::from_millis(u64::try_from(timeout_ms).unwrap_or(0)).min(MAX_WAIT);
    let call_id = CALLS.fetch_add(1, Ordering::SeqCst) + 1;

    match verb {
        // The two probe verbs that never touch the host: one starts the
        // probe thread while PHP userland runs, the other collects its answer.
        "probe_php" => {
            port.probe.ask(Duration::from_millis(30));

            return Some(PhpValue::assoc([("outcome", PhpValue::from("asked"))]));
        }
        "probe_answer" => {
            return Some(PhpValue::assoc([
                ("outcome", PhpValue::from("answered")),
                ("probe", PhpValue::from(port.probe.answer())),
            ]));
        }
        _ => {}
    }

    port.mailbox.begin(call_id);

    match verb {
        "panic_before_send" => panic!("spike: panic before the request is written"),
        "panic_holding_lock" => port.mailbox.panic_while_locked(),
        "probe" => port.probe.ask(Duration::ZERO),
        _ => {}
    }

    let started = Instant::now();
    let written = port.output.write_private(&SpikeWorkerFrame::HostRequest {
        request_id,
        identity,
        call_id,
        verb: verb.to_string(),
    });

    if verb == "panic_after_send" {
        panic!("spike: panic after the request is written, before the wait");
    }

    let wait = if written.is_ok() {
        port.mailbox.wait(call_id, timeout, &control)
    } else {
        crate::mailbox::Wait {
            outcome: WaitOutcome::WriteFailed,
            decision: None,
        }
    };
    let waited = started.elapsed();

    let _ = port.output.write_private(&SpikeWorkerFrame::WaitEnded {
        request_id,
        identity,
        call_id,
        outcome: wait.outcome,
        waited_ns: u64::try_from(waited.as_nanos()).unwrap_or(u64::MAX),
    });

    if verb == "panic_after_reply" {
        panic!("spike: panic after the wait ended");
    }

    let probe = if verb == "probe" {
        port.probe.answer()
    } else {
        String::new()
    };

    Some(PhpValue::assoc([
        ("outcome", PhpValue::from(wait.outcome.as_str())),
        (
            "decision",
            PhpValue::from(wait.decision.unwrap_or_default()),
        ),
        (
            "waited_ns",
            PhpValue::Int(i64::try_from(waited.as_nanos()).unwrap_or(i64::MAX)),
        ),
        ("probe", PhpValue::from(probe)),
    ]))
}

fn failed(reason: &str) -> PhpValue {
    PhpValue::assoc([("outcome", PhpValue::from(reason))])
}

unsafe extern "C" fn zif_spike_host_request(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    // `invoke` validates them, holds the inner engine entry for the whole
    // closure, and contains every panic, including the deliberate ones the
    // spike raises inside `round_trip`.
    let _ = unsafe {
        native::invoke(execute_data, return_value, failed("panic"), |call| {
            call.expect_argc(2)?;

            let verb = call.arg_value(1)?.string()?;
            let timeout_ms = call.arg_value(2)?.int()?;

            round_trip(verb, timeout_ms).ok_or(NativeError::EngineUnavailable)
        })
    };
}

static ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 2),
    ArgInfo::required(c"verb".as_ptr(), NativeType::String),
    ArgInfo::required(c"timeout_ms".as_ptr(), NativeType::Int),
];

/// The native function table for `native::configure`.
pub fn functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo are process-lifetime statics, the row
        // count matches `ARGINFO` (return row plus two parameters), and the
        // handler forwards PHP's pointers straight to `native::invoke`.
        unsafe {
            Function::new_unchecked(
                c"spike_host_request".as_ptr(),
                zif_spike_host_request,
                ARGINFO.as_ptr().cast(),
                2,
            )
        },
    ];

    &FUNCTIONS
}
