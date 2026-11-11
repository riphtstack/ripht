//! An engine call made from inside an engine call on the same thread is refused.
//!
//! The non-ZTS engine runs one request at a time. A hook, a native, or a
//! startup hook that calls `start`, `execute`, or `shutdown` would nest a
//! second request inside the first; each is refused with `ReentrantCall`, and
//! the outer call completes.
//!
//! Its own binary: the startup hook is configured before the first `start()`.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    ExecutionError, ExecutionHooks, RiphtSapi, SapiError, WebRequest, native,
};

static STARTUP_START: Mutex<Option<String>> = Mutex::new(None);
static HOOK_RESULTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static RETURNS_STRING: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::String, 0)];

fn hello() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php")
}

fn describe<T>(result: Result<T, impl std::fmt::Debug>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

extern "C" fn start_from_startup() {
    *STARTUP_START.lock().unwrap() = Some(describe(RiphtSapi::start()));
}

unsafe extern "C" fn zif_ripht_reenter(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` contains every panic.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_| {
            let nested = RiphtSapi::execute(
                WebRequest::get()
                    .build(hello())
                    .unwrap(),
            );
            Ok(PhpValue::from(describe(nested).as_str()))
        })
    };
}

fn functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo are process-lifetime statics, and the
        // handler uses the PHP native ABI with its own failure path.
        unsafe {
            Function::new_unchecked(
                c"ripht_reenter".as_ptr(),
                zif_ripht_reenter,
                RETURNS_STRING.as_ptr().cast(),
                0,
            )
        },
    ];
    &FUNCTIONS
}

struct ReentersFromHooks;

impl ExecutionHooks for ReentersFromHooks {
    fn on_request_started(&mut self) {
        let mut results = HOOK_RESULTS.lock().unwrap();
        results.push(describe(RiphtSapi::execute(
            WebRequest::get()
                .build(hello())
                .unwrap(),
        )));
        results.push(describe(RiphtSapi::start()));
        RiphtSapi::shutdown();
        results.push(RiphtSapi::is_initialized().to_string());
    }
}

#[test]
fn engine_calls_from_inside_an_engine_call_are_refused() {
    native::configure_startup(start_from_startup)
        .expect("startup hook before start");
    native::configure(ripht_php_sapi::SapiConfig::new(), functions())
        .expect("natives before start");
    RiphtSapi::start().expect("the engine starts");
    assert_eq!(
        STARTUP_START
            .lock()
            .unwrap()
            .as_deref(),
        Some(format!("{:?}", SapiError::ReentrantCall).as_str()),
        "start() from a startup hook"
    );

    let hooked = RiphtSapi::execute_with_hooks(
        WebRequest::get()
            .build(hello())
            .unwrap(),
        ReentersFromHooks,
    )
    .expect("the outer request completes");
    assert!(
        hooked
            .body_string()
            .contains("Hello"),
        "{}",
        hooked.body_string()
    );
    assert_eq!(
        *HOOK_RESULTS.lock().unwrap(),
        [
            format!("{:?}", ExecutionError::ReentrantCall),
            "ok".to_string(),
            "true".to_string(),
        ]
    );

    let directory = tempfile::Builder::new()
        .prefix("ripht-reenter-")
        .tempdir()
        .unwrap();
    let script = directory
        .path()
        .join("reenter.php");
    std::fs::write(&script, "<?php echo ripht_reenter();").unwrap();
    let from_native = RiphtSapi::execute(
        WebRequest::get()
            .build(&script)
            .unwrap(),
    )
    .expect("the outer request completes");
    assert_eq!(
        from_native.body_string(),
        format!("{:?}", ExecutionError::ReentrantCall)
    );

    let after = RiphtSapi::execute(
        WebRequest::get()
            .build(hello())
            .unwrap(),
    )
    .expect("the engine still serves");
    assert!(
        after
            .body_string()
            .contains("Hello")
    );
}
