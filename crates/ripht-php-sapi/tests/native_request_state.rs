//! Request-scoped host state and the remaining execution time, read from
//! inside a native.
//!
//! Its own test binary with one `#[test]`: registering host natives requires
//! `SapiConfig` before the first `start()`, and PHP boots once per process.
//!
//! The timer cases park a native, which is the one thing that can kill this
//! process: once `max_execution_time` plus `hard_timeout` (default 2 s) have
//! passed with a native still blocked, PHP calls `_exit(124)`. Every wait here
//! is clamped to the reading under test and to [`WAIT_CEILING`], which sits
//! below that sum for the 2 s limit the cases use.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    AbortReason, Engine, ExecutionOptions, ExecutionReport, ResponseHeader,
    ResponseSink, SapiConfig, ScriptRouter, SinkResult, WebRequest,
};

/// Drops of [`Marker`] since the last reset.
static MARKER_DROPS: AtomicUsize = AtomicUsize::new(0);

/// Kept clear of the limit so a parked native ends before PHP's timer does.
const WAIT_MARGIN: Duration = Duration::from_millis(500);

/// No native in this file waits longer than this, whatever it is asked for:
/// 2 s limit + 2 s `hard_timeout` is the point where PHP `_exit`s.
const WAIT_CEILING: Duration = Duration::from_secs(3);

/// Whether the platform arms `max_execution_time` against the wall clock, so
/// that a sleeping native visibly consumes it. Mirrors the ladder in
/// `zend_set_timeout_ex`.
const WALL_CLOCK_TIMER: bool = cfg!(any(
    all(target_os = "macos", target_arch = "aarch64"),
    windows
));

fn assert_armed(
    reading: i64,
    range: std::ops::RangeInclusive<i64>,
    what: &str,
) {
    assert!(range.contains(&reading), "{what}: {reading} us");
}

struct Marker {
    label: &'static str,
}

impl Drop for Marker {
    fn drop(&mut self) {
        MARKER_DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

/// Never attached unless a case says so.
struct Unrelated;

#[derive(Clone, Default)]
struct CollectingSink {
    body: Arc<Mutex<Vec<u8>>>,
    finished: Arc<AtomicBool>,
}

impl ResponseSink for CollectingSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        self.body
            .lock()
            .expect("body lock")
            .extend_from_slice(bytes);

        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished
            .store(true, Ordering::SeqCst);

        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {}

    fn is_finished(&self) -> bool {
        self.finished
            .load(Ordering::SeqCst)
    }
}

unsafe extern "C" fn zif_ripht_state_label(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;

            Ok(PhpValue::string(
                call.request_state::<Marker>()
                    .map_or("none", |marker| marker.label),
            ))
        })
    };
}

unsafe extern "C" fn zif_ripht_state_unrelated(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;

            Ok(PhpValue::string(
                if call
                    .request_state::<Unrelated>()
                    .is_some()
                {
                    "present"
                } else {
                    "none"
                },
            ))
        })
    };
}

unsafe extern "C" fn zif_ripht_state_drops(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;

            Ok(PhpValue::from(
                i64::try_from(MARKER_DROPS.load(Ordering::SeqCst))
                    .unwrap_or(i64::MAX),
            ))
        })
    };
}

unsafe extern "C" fn zif_ripht_state_panic(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            PhpValue::string("panicked"),
            |call| {
                call.expect_argc(0)?;
                let label = call
                    .request_state::<Marker>()
                    .map(|marker| marker.label);

                panic!("native panic while holding state {label:?}");
            },
        )
    };
}

unsafe extern "C" fn zif_ripht_time_remaining_us(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;

            let microseconds = call
                .execution_time_remaining()
                .map_or(-1, |remaining| {
                    i64::try_from(remaining.as_micros()).unwrap_or(i64::MAX)
                });

            Ok(PhpValue::from(microseconds))
        })
    };
}

unsafe extern "C" fn zif_ripht_time_park(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(1)?;

            let requested = Duration::from_millis(
                u64::try_from(call.arg_value(1)?.int()?).unwrap_or(0),
            );
            let allowed = call
                .execution_time_remaining()
                .map_or(WAIT_CEILING, |remaining| {
                    remaining.saturating_sub(WAIT_MARGIN)
                });
            let wait = requested
                .min(allowed)
                .min(WAIT_CEILING);

            std::thread::sleep(wait);

            Ok(PhpValue::from(
                i64::try_from(wait.as_millis()).unwrap_or(i64::MAX),
            ))
        })
    };
}

static ARGINFO_STRING: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::String, 0)];

static ARGINFO_INT: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];

static ARGINFO_PARK: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Int, 1),
    ArgInfo::required(c"milliseconds".as_ptr(), NativeType::Int),
];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 6] = [
        // SAFETY: names and arginfo are immutable statics with process
        // lifetime, and every handler forwards PHP's pointers to `invoke`.
        unsafe {
            Function::new_unchecked(
                c"ripht_state_label".as_ptr(),
                zif_ripht_state_label,
                ARGINFO_STRING.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: the same static metadata and callback contract applies.
        unsafe {
            Function::new_unchecked(
                c"ripht_state_unrelated".as_ptr(),
                zif_ripht_state_unrelated,
                ARGINFO_STRING.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: the same static metadata and callback contract applies.
        unsafe {
            Function::new_unchecked(
                c"ripht_state_drops".as_ptr(),
                zif_ripht_state_drops,
                ARGINFO_INT.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: the same static metadata and callback contract applies.
        unsafe {
            Function::new_unchecked(
                c"ripht_state_panic".as_ptr(),
                zif_ripht_state_panic,
                ARGINFO_STRING.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: the same static metadata and callback contract applies.
        unsafe {
            Function::new_unchecked(
                c"ripht_time_remaining_us".as_ptr(),
                zif_ripht_time_remaining_us,
                ARGINFO_INT.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: one required argument matches the two-row arginfo.
        unsafe {
            Function::new_unchecked(
                c"ripht_time_park".as_ptr(),
                zif_ripht_time_park,
                ARGINFO_PARK.as_ptr().cast(),
                1,
            )
        },
    ];

    &FUNCTIONS
}

fn script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

/// One request through the options path: the parsed body and the report.
fn run(
    script_name: &str,
    max_execution_time: Option<&str>,
    options: ExecutionOptions,
) -> (serde_json::Value, ExecutionReport) {
    let mut request = WebRequest::get();

    if let Some(seconds) = max_execution_time {
        request = request.ini("max_execution_time", seconds);
    }

    let sink = CollectingSink::default();
    let body = Arc::clone(&sink.body);
    let report = Engine::execute_with_sink_and_options(
        request
            .build(script(script_name))
            .expect("valid request"),
        sink,
        options,
    )
    .expect("execution");
    let bytes = body
        .lock()
        .expect("body lock")
        .clone();
    let text = String::from_utf8_lossy(&bytes);
    let parsed = serde_json::from_str(text.trim())
        .unwrap_or_else(|error| panic!("body is not JSON ({error}): {text}"));

    (parsed, report)
}

fn microseconds(value: &serde_json::Value, key: &str) -> i64 {
    value[key]
        .as_i64()
        .unwrap_or_else(|| panic!("{key} is not an integer in {value}"))
}

fn state_visible_and_dropped_with_the_request() {
    MARKER_DROPS.store(0, Ordering::SeqCst);

    let (body, report) = run(
        "native_request_state.php",
        None,
        ExecutionOptions::default()
            .request_state(Arc::new(Marker { label: "alpha" })),
    );

    assert!(report.php_success, "{body}");
    assert_eq!(body["label"], "alpha");
    assert_eq!(body["unrelated"], "none");
    assert_eq!(
        body["drops_during"], 0,
        "state must live until the request ends"
    );
    assert_eq!(
        body["label_after_panic"], "alpha",
        "a contained native panic leaves the state readable"
    );
    assert_eq!(body["panic"], "panicked");
    assert_eq!(MARKER_DROPS.load(Ordering::SeqCst), 1);

    let (body, report) = run(
        "native_request_state.php",
        None,
        ExecutionOptions::default()
            .request_state(Arc::new(Marker { label: "beta" })),
    );

    assert!(report.php_success, "{body}");
    assert_eq!(body["label"], "beta", "the next request gets its own state");
    assert_eq!(MARKER_DROPS.load(Ordering::SeqCst), 2);
}

fn state_is_absent_when_not_set_or_another_type() {
    MARKER_DROPS.store(0, Ordering::SeqCst);

    let (body, _) = run(
        "native_request_state.php",
        None,
        ExecutionOptions::default(),
    );

    assert_eq!(body["label"], "none");
    assert_eq!(body["unrelated"], "none");

    let (body, _) = run(
        "native_request_state.php",
        None,
        ExecutionOptions::default().request_state(Arc::new(Unrelated)),
    );

    assert_eq!(body["label"], "none");
    assert_eq!(body["unrelated"], "present");
    assert_eq!(MARKER_DROPS.load(Ordering::SeqCst), 0);

    let sink = CollectingSink::default();
    let body = Arc::clone(&sink.body);

    Engine::execute_with_sink(
        WebRequest::get()
            .build(script("native_request_state.php"))
            .expect("valid request"),
        sink,
    )
    .expect("execution without options");

    let bytes = body
        .lock()
        .expect("body lock")
        .clone();
    let parsed: serde_json::Value =
        serde_json::from_slice(&bytes).expect("JSON body");

    assert_eq!(parsed["label"], "none");
}

fn attaching_the_same_type_replaces_the_first() {
    MARKER_DROPS.store(0, Ordering::SeqCst);

    let options = ExecutionOptions::default()
        .request_state(Arc::new(Marker { label: "first" }))
        .request_state(Arc::new(Marker { label: "second" }));

    assert_eq!(
        MARKER_DROPS.load(Ordering::SeqCst),
        1,
        "the replaced value drops when it is replaced"
    );

    let (body, _) = run("native_request_state.php", None, options);

    assert_eq!(body["label"], "second");
    assert_eq!(MARKER_DROPS.load(Ordering::SeqCst), 2);
}

fn remaining_time_follows_the_limit_php_armed() {
    let (body, report) = run(
        "native_time_limit.php",
        Some("2"),
        ExecutionOptions::default(),
    );
    let before = microseconds(&body, "before");
    let after_sleep = microseconds(&body, "after_sleep");
    let after_raise = microseconds(&body, "after_raise");

    eprintln!("[timer] max_execution_time=2: {body}");

    assert!(report.php_success, "{body}");
    assert_armed(
        before,
        1_000_000..=2_000_000,
        "a 2 s limit reads at most 2 s",
    );
    assert_armed(
        after_raise,
        4_000_000..=5_000_000,
        "set_time_limit(5) restarts the limit from 5 s",
    );
    if WALL_CLOCK_TIMER {
        assert!(
            after_sleep <= before - 250_000,
            "a 300 ms sleep must consume the wall-clock limit: \
             {before} -> {after_sleep} us"
        );
        assert!(after_raise > before);
    } else {
        assert!(after_sleep <= before, "{before} -> {after_sleep} us");
        assert!(after_raise > before);
    }

    let (body, report) = run(
        "native_time_limit.php",
        Some("0"),
        ExecutionOptions::default(),
    );

    eprintln!("[timer] max_execution_time=0: {body}");

    assert!(report.php_success, "{body}");
    assert_eq!(microseconds(&body, "before"), -1, "no limit reads as None");
    assert_eq!(microseconds(&body, "after_sleep"), -1);
    assert_armed(
        microseconds(&body, "after_raise"),
        4_000_000..=5_000_000,
        "set_time_limit(5) arms a limit that was absent",
    );
}

/// Windows takes the milliseconds as an unsigned 32-bit number, 49.7 days here.
#[cfg(windows)]
fn a_negative_limit_is_the_one_windows_arms() {
    let (body, _) = run(
        "native_time_limit.php",
        Some("-1"),
        ExecutionOptions::default(),
    );

    assert_armed(
        microseconds(&body, "before"),
        4_294_900_000_000..=4_294_966_296_000,
        "-1 second",
    );
}

/// With `max_input_time` set, PHP arms the limit again before each script.
fn a_script_after_a_router_has_its_whole_limit() {
    let sink = CollectingSink::default();
    let body = Arc::clone(&sink.body);
    let mut request = WebRequest::get()
        .ini("max_execution_time", "3")
        .ini("max_input_time", "60")
        .build(script("native_time_limit.php"))
        .expect("valid request");
    request.router = Some(ScriptRouter {
        script: script("native_time_router.php"),
        then_script: true,
    });

    Engine::execute_with_sink(request, sink).expect("execution");

    let bytes = body
        .lock()
        .expect("body lock")
        .clone();
    let parsed: serde_json::Value =
        serde_json::from_slice(&bytes).expect("JSON body");

    assert_armed(
        microseconds(&parsed, "before"),
        2_500_000..=3_000_000,
        "the router's 0.8 s don't count",
    );
}

/// `EG(timeout_seconds)` keeps the INI value as written, but `setitimer` arms no
/// timer for a negative value or one above 999999999, so neither is a limit.
#[cfg(unix)]
fn a_limit_php_never_arms_reads_as_none() {
    for seconds in ["-1", "1000000000"] {
        let (body, report) = run(
            "native_time_limit.php",
            Some(seconds),
            ExecutionOptions::default(),
        );

        assert!(report.php_success, "{seconds}: {body}");
        assert_eq!(
            microseconds(&body, "before"),
            -1,
            "max_execution_time={seconds} arms no timer: {body}"
        );
        assert_eq!(microseconds(&body, "after_sleep"), -1, "{seconds}");
        assert_armed(
            microseconds(&body, "after_raise"),
            4_000_000..=5_000_000,
            "set_time_limit(5) arms a limit that was absent",
        );
    }
}

fn a_parked_native_bounded_by_the_reading_returns_before_the_limit() {
    let started = Instant::now();
    let (body, report) = run(
        "native_time_park.php",
        Some("2"),
        ExecutionOptions::default(),
    );
    let elapsed = started.elapsed();
    let slept_ms = microseconds(&body, "slept_ms");
    let after = microseconds(&body, "after");

    eprintln!("[timer] park(10000) under a 2 s limit: {body}, {elapsed:?}");

    assert!(report.php_success, "PHP must not hit its own limit: {body}");
    assert!(elapsed < WAIT_CEILING, "{elapsed:?}");
    assert!(
        (900..=1_500).contains(&slept_ms),
        "the wait clamps to the remaining time minus the margin: {slept_ms} ms"
    );
    assert!(after > 0, "the limit had not expired when the wait ended");
}

#[test]
fn natives_read_request_state_and_remaining_time() {
    native::configure(SapiConfig::new(), native_functions())
        .expect("configure must precede the first start() in this binary");

    remaining_time_follows_the_limit_php_armed();
    #[cfg(unix)]
    a_limit_php_never_arms_reads_as_none();
    #[cfg(windows)]
    a_negative_limit_is_the_one_windows_arms();
    a_script_after_a_router_has_its_whole_limit();
    a_parked_native_bounded_by_the_reading_returns_before_the_limit();
    state_visible_and_dropped_with_the_request();
    state_is_absent_when_not_set_or_another_type();
    attaching_the_same_type_replaces_the_first();
}
