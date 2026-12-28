//! A fatal error raised while Rust called into PHP leaves the engine usable.
//!
//! A fatal ends the script with `zend_bailout`, a `longjmp` to the nearest
//! `zend_try`. Output handlers, the header callback, an exception
//! constructor, and a user error handler all run PHP code from inside a Ripht
//! callback or native, and a host that changes a setting from a hook, a sink, a
//! compile transform or a `Drop` runs the error handler too. Each case raises a
//! fatal there, then proves the engine still serves: another thread executes,
//! this thread executes, and another thread changes a setting.
//!
//! Every case runs in its own child process; a case that wedges the engine
//! would otherwise wedge every later case.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, OwnedClass, OwnedFunction,
    PhpException, PhpValue, ReturnValue, ZvalRef,
};
use ripht_php_sapi::{
    AbortReason, CompileTransform, Compiled, Engine, ExecutionContext,
    ExecutionHooks, ExecutionMessage, ExecutionResult, ResponseHeader,
    ResponseSink, SapiConfig, SapiError, SinkResult, WebRequest,
};

const CASE_ENV: &str = "RIPHT_BAILOUT_BOUNDARY_CASE";
const DIRECTORY_ENV: &str = "RIPHT_BAILOUT_BOUNDARY_DIRECTORY";
const TEST_NAME: &str = "bailout_boundary_cases";
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

static RETURNS_NULL: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Null, 0)];
static RETURNS_MIXED: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::Mixed, 0)];
static TAKES_CLASS: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Null, 1),
    ArgInfo::required(c"class".as_ptr(), NativeType::String),
];
static CONSTRUCTS: [ArgInfo; 1] = [ArgInfo::constructor(0)];

/// `ripht_throw(string $class)`: throws `$class` from a native.
unsafe extern "C" fn zif_ripht_throw(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke_throwing` contains every panic.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            let class = call.typed_arg(1, ZvalRef::string)?;
            Err(PhpException::of_class(class, "thrown by a native"))
        })
    };
}

unsafe extern "C" fn zif_ripht_finish(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` contains every panic.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            Ok(PhpValue::Bool(call.finish_current_request()))
        })
    };
}

/// Finishes the response, then reports a missing argument.
unsafe extern "C" fn zif_ripht_finish_then_missing(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: as above, under `invoke_throwing`.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            call.finish_current_request();
            Err(PhpException::missing_argument(1))
        })
    };
}

fn owned_functions() -> Vec<OwnedFunction> {
    // SAFETY: the table is a static whose only row comes from
    // `ArgInfo::return_type`.
    unsafe {
        vec![
            OwnedFunction::throwing(
                c"owned_throw_boom",
                &RETURNS_MIXED,
                0,
                |_| Err(PhpException::of_class("Boom", "thrown by a closure")),
            )
            .expect("owned_throw_boom builds"),
            OwnedFunction::new(
                c"owned_finish",
                &RETURNS_MIXED,
                0,
                PhpValue::Null,
                |call| Ok(PhpValue::Bool(call.finish_current_request())),
            )
            .expect("owned_finish builds"),
            OwnedFunction::new(
                c"owned_change_settings",
                &RETURNS_MIXED,
                0,
                PhpValue::Null,
                |_| {
                    change_setting();
                    change_setting();
                    Ok(PhpValue::Null)
                },
            )
            .expect("owned_change_settings builds"),
        ]
    }
}

/// `ChangesOnDrop`: an object whose Rust value changes a setting when PHP frees
/// it.
fn changes_on_drop() -> OwnedClass {
    struct Value;

    impl Drop for Value {
        fn drop(&mut self) {
            change_setting();
        }
    }

    // SAFETY: the table is a static whose only row comes from
    // `ArgInfo::constructor`.
    let constructor = unsafe {
        OwnedFunction::throwing(c"__construct", &CONSTRUCTS, 0, |call| {
            call.construct_this(|| Ok(Value))?;
            Ok(PhpValue::Null)
        })
    }
    .expect("the constructor builds");

    OwnedClass::new(c"ChangesOnDrop")
        .and_then(|class| class.method(constructor))
        .expect("ChangesOnDrop builds")
}

fn functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 3] = [
        // SAFETY: the name and arginfo are process-lifetime statics, and the
        // handler uses the PHP native ABI with its own failure path.
        unsafe {
            Function::new_unchecked(
                c"ripht_throw".as_ptr(),
                zif_ripht_throw,
                TAKES_CLASS.as_ptr().cast(),
                1,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_finish".as_ptr(),
                zif_ripht_finish,
                RETURNS_NULL.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_finish_then_missing".as_ptr(),
                zif_ripht_finish_then_missing,
                RETURNS_NULL.as_ptr().cast(),
                0,
            )
        },
    ];
    &FUNCTIONS
}

/// One fatal error raised under a Ripht call. Triggers run in a shutdown
/// function: there PHP runs with no hand-off, so an engine entry the bailout
/// skipped stays claimed and the probes see it.
struct Case {
    name: &'static str,
    config: fn() -> SapiConfig,
    files: &'static [(&'static str, &'static str)],
    headers: &'static [(&'static str, &'static str)],
    /// Runs the request and returns its output and messages.
    execute: fn(ExecutionContext) -> String,
    fatal: &'static str,
    /// Output that must follow the fatal error.
    after: &'static str,
}

fn plainly(request: ExecutionContext) -> String {
    text(&Engine::execute(request).expect("the fatal request returns"))
}

/// Sets a time zone PHP doesn't know, whose warning runs the script's error
/// handler.
fn change_setting() {
    let changed = Engine::set_ini("date.timezone", "Nowhere/Land");
    assert!(
        matches!(changed, Err(SapiError::IniSetFailed(_))),
        "{changed:?}"
    );
}

fn with_a_hook_changing_a_setting(request: ExecutionContext) -> String {
    struct Hook;

    impl ExecutionHooks for Hook {
        fn on_script_executed(&mut self, _success: bool) {
            change_setting();
        }
    }

    text(
        &Engine::execute_with_hooks(request, Hook)
            .expect("the fatal request returns"),
    )
}

/// The sink call that changes a setting.
#[derive(Clone, Copy, Eq, PartialEq)]
enum SinkCall {
    /// The sink panics after the change.
    SendHeaders,
    Write,
    Flush,
    Finish,
}

fn with_a_sink_changing_a_setting(
    request: ExecutionContext,
    changing: SinkCall,
) -> String {
    struct Sink {
        changing: SinkCall,
        finished: bool,
    }

    impl Sink {
        fn receive(&self, call: SinkCall) -> SinkResult {
            if call == self.changing {
                change_setting();
            }
            SinkResult::Continue
        }
    }

    impl ResponseSink for Sink {
        fn send_headers(
            &mut self,
            _status: u16,
            _headers: &[ResponseHeader],
        ) -> SinkResult {
            let result = self.receive(SinkCall::SendHeaders);
            assert!(self.changing != SinkCall::SendHeaders, "after the change");
            result
        }

        fn write(&mut self, _bytes: &[u8]) -> SinkResult {
            self.receive(SinkCall::Write)
        }

        fn flush(&mut self) -> SinkResult {
            self.receive(SinkCall::Flush)
        }

        fn finish(&mut self) -> SinkResult {
            self.finished = true;
            self.receive(SinkCall::Finish)
        }

        fn abort(&mut self, _reason: AbortReason) {}

        fn is_finished(&self) -> bool {
            self.finished
        }
    }

    let sink = Sink {
        changing,
        finished: false,
    };
    let report = Engine::execute_with_sink(request, sink)
        .expect("the fatal request returns");
    let panics: &[&str] = match changing {
        SinkCall::SendHeaders => &["ripht_sapi_send_headers"],
        SinkCall::Write | SinkCall::Flush | SinkCall::Finish => &[],
    };
    assert_eq!(report.callback_panics, panics);

    with_messages(String::new(), &report.messages)
}

/// Changes a setting for `unchanged.php` and `rewritten.php`, and rewrites the
/// second.
struct ChangesASetting;

impl CompileTransform for ChangesASetting {
    fn name(&self) -> &str {
        "changes-a-setting"
    }

    fn cache_key(&self) -> String {
        "1".into()
    }

    fn transform(&self, path: &Path, source: &[u8]) -> Compiled {
        if path.ends_with("unchanged.php") {
            change_setting();
        }
        if path.ends_with("rewritten.php") {
            change_setting();
            return Compiled::Source([source, b" "].concat());
        }
        Compiled::Unchanged
    }
}

fn plain() -> SapiConfig {
    SapiConfig::new()
}

fn with_a_transform() -> SapiConfig {
    SapiConfig::new().compile_transform(ChangesASetting)
}

fn small_memory() -> SapiConfig {
    SapiConfig::new().ini_entry("memory_limit", "8M")
}

fn shallow_input() -> SapiConfig {
    SapiConfig::new().ini_entry("max_input_nesting_level", "0")
}

const CASES: &[Case] = &[
    Case {
        name: "fatal in script code",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { echo 'body'; eval('function strlen() {}'); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "output handler fatal under fastcgi_finish_request",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { ob_start(function ($b) { ob_start(); return $b; }); echo 'body'; fastcgi_finish_request(); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot use output buffering",
        after: "",
    },
    Case {
        name: "output handler fatal under fastcgi_finish_request in the main script",
        config: plain,
        files: &[(
            "index.php",
            "<?php ob_start(function ($b) { ob_start(); return $b; }); echo 'body'; fastcgi_finish_request(); echo 'after';",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot use output buffering",
        after: "",
    },
    Case {
        name: "memory limit in an output handler",
        config: small_memory,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { ob_start(function ($b) { $hold = str_repeat('x', 32 * 1024 * 1024); return $b . strlen($hold); }); echo 'body'; fastcgi_finish_request(); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Allowed memory size",
        after: "",
    },
    Case {
        name: "exception constructor fatal under a native",
        config: plain,
        files: &[
            (
                "boom.php",
                "<?php class Boom extends Exception { public function __construct(string $m = '', int $c = 0) { eval('function strlen() {}'); } }",
            ),
            (
                "index.php",
                "<?php require __DIR__ . '/boom.php'; register_shutdown_function(function () { ripht_throw('Boom'); });",
            ),
        ],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "exception constructor fatal under an owned native",
        config: plain,
        files: &[
            (
                "boom.php",
                "<?php class Boom extends Exception { public function __construct(string $m = '', int $c = 0) { eval('function strlen() {}'); } }",
            ),
            (
                "index.php",
                "<?php require __DIR__ . '/boom.php'; register_shutdown_function(function () { owned_throw_boom(); });",
            ),
        ],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "nested exception constructors leave fibers switchable",
        config: plain,
        files: &[(
            "index.php",
            "<?php class Nest extends Exception { public static int $depth = 0; public function __construct(string $m = '', int $c = 0) { if (++self::$depth === 1) { try { ripht_throw('Nest'); } catch (Nest) {} eval('function strlen() {}'); } } } register_shutdown_function(function () { $fiber = new Fiber(function () { Fiber::suspend(); }); $fiber->start(); echo 'fiber-ok'; }); ripht_throw('Nest');",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "fiber-ok",
    },
    Case {
        name: "output handler fatal under a native finishing its response",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { ob_start(function ($b) { ob_start(); return $b; }); echo 'body'; ripht_finish(); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot use output buffering",
        after: "",
    },
    Case {
        name: "argument error after a fatal under a throwing native",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { ob_start(function ($b) { ob_start(); return $b; }); echo 'body'; ripht_finish_then_missing(); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot use output buffering",
        after: "",
    },
    Case {
        name: "output handler fatal under an owned native finishing its response",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { ob_start(function ($b) { ob_start(); return $b; }); echo 'body'; owned_finish(); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot use output buffering",
        after: "",
    },
    Case {
        name: "header callback fatal on flush",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { header_register_callback(function () { eval('function strlen() {}'); }); flush(); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "header callback fatal on the first write",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { header_register_callback(function () { eval('function strlen() {}'); }); echo 'body'; });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal while registering server variables",
        config: shallow_input,
        files: &[
            (
                "index.php",
                // PHP warns about nesting only while errors are not displayed.
                "<?php register_shutdown_function(function () { ini_set('display_errors', '0'); set_error_handler(function () { eval('function strlen() {}'); return true; }); include __DIR__ . '/server.php'; });",
            ),
            ("server.php", "<?php echo count($_SERVER);"),
        ],
        headers: &[("Nested[a]", "value")],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a hook changing a setting",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { try { ripht_throw('Exception'); } catch (Exception) { echo 'shut down'; } }); set_error_handler(function () { eval('function strlen() {}'); });",
        )],
        headers: &[],
        execute: with_a_hook_changing_a_setting,
        fatal: "Cannot redeclare",
        after: "shut down",
    },
    Case {
        name: "error handler fatal under a sink write changing a setting",
        config: plain,
        files: &[(
            "index.php",
            "<?php ini_set('display_errors', '0'); set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { echo 'body'; error_log('the script went on'); });",
        )],
        headers: &[],
        execute: |request| {
            with_a_sink_changing_a_setting(request, SinkCall::Write)
        },
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a sink finish changing a setting",
        config: plain,
        files: &[(
            "index.php",
            "<?php ini_set('display_errors', '0'); set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { fastcgi_finish_request(); error_log('the script went on'); });",
        )],
        headers: &[],
        execute: |request| {
            with_a_sink_changing_a_setting(request, SinkCall::Finish)
        },
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a sink flush changing a setting",
        config: plain,
        files: &[(
            "index.php",
            "<?php ini_set('display_errors', '0'); set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { flush(); error_log('the script went on'); });",
        )],
        headers: &[],
        execute: |request| {
            with_a_sink_changing_a_setting(request, SinkCall::Flush)
        },
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a sink sending headers, which then panics",
        config: plain,
        files: &[(
            "index.php",
            "<?php ini_set('display_errors', '0'); set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { echo 'body'; error_log('the script went on'); });",
        )],
        headers: &[],
        execute: |request| {
            with_a_sink_changing_a_setting(request, SinkCall::SendHeaders)
        },
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a transform changing a setting",
        config: with_a_transform,
        files: &[
            (
                "index.php",
                "<?php set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { include __DIR__ . '/unchanged.php'; error_log('the script went on'); });",
            ),
            ("unchanged.php", "<?php"),
        ],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a transform changing a setting and the source",
        config: with_a_transform,
        files: &[
            (
                "index.php",
                "<?php set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { include __DIR__ . '/rewritten.php'; error_log('the script went on'); });",
            ),
            ("rewritten.php", "<?php"),
        ],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under an unset object changing a setting",
        config: plain,
        files: &[(
            "index.php",
            "<?php set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { $object = new ChangesOnDrop; unset($object); error_log('the script went on'); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a collected object changing a setting",
        config: plain,
        files: &[(
            "index.php",
            "<?php set_error_handler(function () { eval('function strlen() {}'); }); register_shutdown_function(function () { foreach (range(1, 9) as $_) { $cycle = new stdClass; $cycle->self = $cycle; $cycle->object = new ChangesOnDrop; } unset($cycle); gc_collect_cycles(); error_log('the script went on'); });",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under a destructor's object changing a setting",
        config: plain,
        files: &[(
            "index.php",
            "<?php class Holds { public function __construct(private ?ChangesOnDrop $object) {} public function __destruct() { $this->object = null; error_log('the script went on'); } } set_error_handler(function () { eval('function strlen() {}'); }); $holds = new Holds(new ChangesOnDrop);",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    Case {
        name: "error handler fatal under an object changing a setting at the request's end",
        config: plain,
        files: &[(
            "index.php",
            "<?php set_error_handler(function () { eval('function strlen() {}'); }); $object = new ChangesOnDrop;",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "",
    },
    // The object is among the collector's possible roots, and PHP code runs
    // again after the fatal error.
    Case {
        name: "objects work after an error handler fatal while one was freed",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { gc_collect_cycles(); $objects = array_map(fn ($n) => new ArrayObject([$n]), range(1, 99)); $cycle = new stdClass; $cycle->self = $cycle; unset($cycle); gc_collect_cycles(); if ($GLOBALS['weak']->get() === null) { error_log('shut down with ' . count($objects)); } }); set_error_handler(function () { eval('function strlen() {}'); }); $object = new ChangesOnDrop; $weak = WeakReference::create($object); $root = [$object]; unset($root); ob_start(function ($b) { unset($GLOBALS['object']); return $b; }); ripht_finish(); error_log('the script went on');",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "shut down with 99",
    },
    Case {
        name: "objects work after an error handler fatal while some were collected",
        config: plain,
        files: &[(
            "index.php",
            "<?php register_shutdown_function(function () { gc_collect_cycles(); $objects = array_map(fn ($n) => new ArrayObject([$n]), range(1, 99)); error_log('shut down with ' . count($objects)); }); set_error_handler(function () { eval('function strlen() {}'); }); foreach (range(1, 9) as $_) { $cycle = new stdClass; $cycle->self = $cycle; $cycle->list = [$cycle, new ChangesOnDrop]; } unset($cycle); ob_start(function ($b) { gc_collect_cycles(); return $b; }); ripht_finish(); error_log('the script went on');",
        )],
        headers: &[],
        execute: plainly,
        fatal: "Cannot redeclare",
        after: "shut down with 99",
    },
    // PHP unsets the handler while it runs, so it sets itself again.
    Case {
        name: "error handler runs once for a native changing a setting twice",
        config: plain,
        files: &[(
            "index.php",
            "<?php ini_set('display_errors', '0'); $handler = function () { set_error_handler($GLOBALS['handler']); error_log('handled'); eval('function strlen() {}'); }; set_error_handler($handler); register_shutdown_function(function () { owned_change_settings(); error_log('the script went on'); });",
        )],
        headers: &[],
        execute: |request| {
            let output = plainly(request);
            assert_eq!(
                output
                    .matches("handled")
                    .count(),
                1,
                "{output}"
            );
            output
        },
        fatal: "Cannot redeclare",
        after: "",
    },
];

fn hello() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php")
}

fn text(result: &ExecutionResult) -> String {
    with_messages(result.text(), result.messages())
}

fn with_messages<'a>(
    mut text: String,
    messages: impl IntoIterator<Item = &'a ExecutionMessage>,
) -> String {
    for message in messages {
        text.push('\n');
        text.push_str(&message.message);
    }
    text
}

fn serves(label: &str, result: Result<ExecutionResult, impl std::fmt::Debug>) {
    let result = result.unwrap_or_else(|error| panic!("{label}: {error:?}"));
    assert!(
        result
            .text()
            .contains("Hello"),
        "{label}: {}",
        text(&result)
    );
}

/// Runs `case` from files written to `directory`, which the parent owns so it
/// outlives this process however the case ends.
fn run_case(case: &Case, directory: &Path) {
    native::configure_owned_classes(
        (case.config)(),
        functions(),
        owned_functions(),
        vec![changes_on_drop()],
    )
    .expect("configure precedes start");
    Engine::start().expect("the engine starts");

    for (name, source) in case.files {
        std::fs::write(directory.join(name), source).unwrap();
    }
    let script = directory.join("index.php");
    let request = case
        .headers
        .iter()
        .fold(WebRequest::get(), |request, (name, value)| {
            request.header(*name, *value)
        })
        .build(&script)
        .unwrap();

    let output = (case.execute)(request);
    let fatal_at = output
        .find(case.fatal)
        .unwrap_or_else(|| {
            panic!("{}: the fatal did not happen:\n{output}", case.name)
        });
    assert!(
        output[fatal_at..].contains(case.after),
        "{}: {:?} did not follow the fatal:\n{output}",
        case.name,
        case.after,
    );
    assert!(
        !output.contains("the script went on"),
        "{}:\n{output}",
        case.name
    );

    probe(case.name, &hello());
}

/// The engine serves after the fatal: from another thread, from this thread,
/// and for a setting from another thread.
fn probe(name: &str, hello: &Path) {
    let elsewhere = thread::spawn({
        let hello = hello.to_path_buf();
        move || {
            Engine::execute(
                WebRequest::get()
                    .build(&hello)
                    .unwrap(),
            )
        }
    })
    .join()
    .unwrap();
    serves(&format!("{name}: another thread"), elsewhere);

    serves(
        &format!("{name}: this thread"),
        Engine::execute(
            WebRequest::get()
                .build(hello)
                .unwrap(),
        ),
    );

    let setting = thread::spawn(|| Engine::set_ini("precision", "5"))
        .join()
        .unwrap();
    assert!(setting.is_ok(), "{name}: a setting: {setting:?}");
}

fn run_child(case: &Case) {
    let directory = tempfile::Builder::new()
        .prefix("ripht-bailout-")
        .tempdir()
        .unwrap();
    let mut child = Command::new(
        std::env::current_exe()
            .expect("test executable path should be available"),
    )
    .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
    .env(CASE_ENV, case.name)
    .env(DIRECTORY_ENV, directory.path())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("bailout child should start");
    let started = Instant::now();

    while child
        .try_wait()
        .expect("bailout child status should be readable")
        .is_none()
    {
        if started.elapsed() >= CHILD_TIMEOUT {
            child
                .kill()
                .expect("timed-out bailout child should stop");
            let output = child
                .wait_with_output()
                .expect("timed-out bailout child should be reaped");
            panic!(
                "{} exceeded {CHILD_TIMEOUT:?}\nstdout:\n{}\nstderr:\n{}",
                case.name,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        thread::sleep(Duration::from_millis(10));
    }

    let output = child
        .wait_with_output()
        .expect("bailout child output should be readable");
    assert!(
        output.status.success(),
        "{} failed with {}\nstdout:\n{}\nstderr:\n{}",
        case.name,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn bailout_boundary_cases() {
    if let Some(name) = std::env::var_os(CASE_ENV) {
        let case = CASES
            .iter()
            .find(|case| name == case.name)
            .unwrap_or_else(|| panic!("unknown bailout case {name:?}"));
        let directory = std::env::var_os(DIRECTORY_ENV)
            .expect("the parent names the case directory");
        run_case(case, Path::new(&directory));
        return;
    }

    let mut failures = Vec::new();
    for case in CASES {
        if let Err(panic) = std::panic::catch_unwind(|| run_child(case)) {
            failures.push(
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_else(|| case.name.to_string()),
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
