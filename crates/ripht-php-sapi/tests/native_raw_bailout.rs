//! A fatal error raised under a raw native handler ends the script after the
//! handler returns: its locals drop, and no `longjmp` crosses its frame.

use std::ffi::c_void;
use std::path::Path;
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::native::{
    self, ArgInfo, Class, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{Engine, ExecutionResult, SapiConfig, WebRequest};

static RETURNS_MIXED: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::Mixed, 0)];

static DROPPED: AtomicUsize = AtomicUsize::new(0);

struct Held;

impl Drop for Held {
    fn drop(&mut self) {
        DROPPED.fetch_add(1, Ordering::SeqCst);
    }
}

/// Finishes the response while holding a value that counts its drop.
unsafe extern "C" fn zif_ripht_held_finish(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    let held = Held;
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke_throwing` contains every panic.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            Ok(PhpValue::Bool(call.finish_current_request()))
        })
    };
    drop(held);
}

fn functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo are process-lifetime statics.
        unsafe {
            Function::new_unchecked(
                c"ripht_held_finish".as_ptr(),
                zif_ripht_held_finish,
                RETURNS_MIXED.as_ptr().cast(),
                0,
            )
        },
    ];
    &FUNCTIONS
}

fn classes() -> &'static [Class] {
    static METHODS: [Function; 2] = [
        // SAFETY: as above.
        unsafe {
            Function::static_method_unchecked(
                c"finish".as_ptr(),
                zif_ripht_held_finish,
                RETURNS_MIXED.as_ptr().cast(),
                0,
            )
        },
        Function::end(),
    ];
    static CLASSES: [Class; 1] = [Class {
        name: c"Held\\Response",
        methods: &METHODS,
    }];
    &CLASSES
}

fn start() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        native::Registrations::new()
            .classes(classes())
            .functions(functions())
            .configure(SapiConfig::new())
            .expect("configure precedes start");
        Engine::start().expect("the engine starts");
    });
}

/// Runs `call` from a shutdown function whose output handler raises a fatal
/// error, then writes a marker the fatal must keep from being written.
fn run_fatal(directory: &Path, call: &str) -> (ExecutionResult, bool) {
    let script = directory.join("index.php");
    let marker = directory.join("marker");
    std::fs::write(
        &script,
        format!(
            "<?php register_shutdown_function(function () {{ ob_start(function ($b) {{ ob_start(); return $b; }}); echo 'body'; {call}; file_put_contents({marker:?}, 'ran'); }});",
            marker = marker.display().to_string(),
        ),
    )
    .expect("script written");

    let result = Engine::execute(
        WebRequest::get()
            .build(&script)
            .expect("request"),
    )
    .expect("the fatal request returns");
    (result, marker.exists())
}

fn output(result: &ExecutionResult) -> String {
    let mut output = result.text();
    for message in result.messages() {
        output.push('\n');
        output.push_str(&message.message);
    }
    output
}

fn serves_next(directory: &Path) {
    let script = directory.join("next.php");
    std::fs::write(&script, "<?php echo 'next';").expect("script written");
    let next = Engine::execute(
        WebRequest::get()
            .build(&script)
            .expect("request"),
    )
    .expect("the engine serves the next request");
    assert_eq!(next.text(), "next");
}

#[test]
fn a_raw_function_drops_its_locals_and_ends_the_script_on_a_fatal() {
    start();
    let directory = tempfile::tempdir().expect("temporary directory");
    let before = DROPPED.load(Ordering::SeqCst);

    let (result, ran_on) = run_fatal(directory.path(), "ripht_held_finish()");

    let output = output(&result);
    assert!(output.contains("Cannot use output buffering"), "{output}");
    assert!(!ran_on, "the script ran past the fatal error: {output}");
    assert_eq!(DROPPED.load(Ordering::SeqCst), before + 1, "{output}");
    serves_next(directory.path());
}

#[test]
fn a_raw_static_method_drops_its_locals_and_ends_the_script_on_a_fatal() {
    start();
    let directory = tempfile::tempdir().expect("temporary directory");
    let before = DROPPED.load(Ordering::SeqCst);

    let (result, ran_on) =
        run_fatal(directory.path(), "\\Held\\Response::finish()");

    let output = output(&result);
    assert!(output.contains("Cannot use output buffering"), "{output}");
    assert!(!ran_on, "the script ran past the fatal error: {output}");
    assert_eq!(DROPPED.load(Ordering::SeqCst), before + 1, "{output}");
    serves_next(directory.path());
}
