//! PHP code a native runs cannot switch fibers.
//!
//! Converting a native's arguments, finishing the response and changing a
//! setting from one all run PHP code while the native's call is open. The
//! engine's entries end in the reverse order they began, so a switch there
//! throws PHP's `FiberError`. Fibers switch again once the call has ended.

use std::path::Path;
use std::sync::Once;
use std::thread;
use std::time::{Duration, Instant};

use ripht_php_sapi::native::{
    self, ArgInfo, NativeType, OwnedFunction, PhpValue, ZvalRef,
};
use ripht_php_sapi::{Engine, SapiConfig, SapiError, WebRequest};

const BLOCKED: &str = "Cannot switch fibers in current execution context\n";

static TAKES_TEXT: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Int, 1),
    ArgInfo::required(c"text".as_ptr(), NativeType::String),
];
static RETURNS_BOOL: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Bool, 0)];
static TAKES_NAME: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Bool, 1),
    ArgInfo::required(c"name".as_ptr(), NativeType::String),
];

/// `take_text(string $text): int` returns the length of `$text`,
/// `finish(): bool` finishes the response, and
/// `change_time_zone(string $name): bool` sets `date.timezone`, which warns
/// about a name PHP does not know.
fn start() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        // SAFETY: each table is a static whose first row comes from
        // `ArgInfo::return_type` and whose other rows name static parameters.
        let owned = unsafe {
            [
                OwnedFunction::throwing_parsed(
                    c"take_text",
                    &TAKES_TEXT,
                    1,
                    |call| {
                        let text = call.typed_arg(1, ZvalRef::string)?;
                        Ok(PhpValue::Int(text.len() as i64))
                    },
                ),
                OwnedFunction::throwing_parsed(
                    c"finish",
                    &RETURNS_BOOL,
                    0,
                    |call| Ok(PhpValue::Bool(call.finish_current_request())),
                ),
                OwnedFunction::throwing_parsed(
                    c"change_time_zone",
                    &TAKES_NAME,
                    1,
                    |call| {
                        let name = call.typed_arg(1, ZvalRef::string)?;
                        let changed = Engine::set_ini("date.timezone", name);
                        Ok(PhpValue::Bool(changed.is_ok()))
                    },
                ),
            ]
        };
        native::Registrations::new()
            .owned_functions(
                owned
                    .into_iter()
                    .collect::<Result<_, _>>()
                    .expect("the natives build"),
            )
            .configure(SapiConfig::new())
            .expect("configure precedes start");
        Engine::start().expect("the engine starts");
    });
}

/// Runs `source` as a web request in `directory` and returns its output.
fn run(directory: &Path, source: &str) -> String {
    let script = directory.join("index.php");
    std::fs::write(&script, format!("<?php {source}")).unwrap();

    Engine::execute(
        WebRequest::get()
            .build(&script)
            .unwrap(),
    )
    .expect("the script runs")
    .text()
}

fn directory() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("ripht-fiber-switches-")
        .tempdir()
        .unwrap()
}

/// Runs `call` in two fibers, resumes them in the order they started, then has
/// another thread change a setting while the script still runs. Returns the
/// `FiberError` messages the calls threw and the other thread's answer.
fn interleave(call: &str) -> (String, Result<(), SapiError>) {
    start();
    let directory = directory();
    let resumed = directory
        .path()
        .join("resumed");
    let answered = directory
        .path()
        .join("answered");

    let other = thread::spawn({
        let (resumed, answered) = (resumed.clone(), answered.clone());
        move || {
            let started = Instant::now();
            while !resumed.exists()
                && started.elapsed() < Duration::from_secs(5)
            {
                thread::sleep(Duration::from_millis(1));
            }
            let answer = Engine::set_ini("precision", "14");
            std::fs::write(answered, "").unwrap();
            answer
        }
    });
    let output = run(
        directory.path(),
        &format!(
            "$log = [];
            final class Suspends {{
                public function __toString(): string {{ Fiber::suspend(); return 'text'; }}
            }}
            $body = function () use (&$log) {{
                try {{ {call} }} catch (FiberError $error) {{
                    $log[] = $error->getMessage();
                }}
                Fiber::suspend();
            }};
            [$first, $second] = [new Fiber($body), new Fiber($body)];
            $first->start(); $second->start(); $first->resume(); $second->resume();
            touch({resumed:?});
            for ($i = 0; $i < 10000 && !is_file({answered:?}); $i++) {{ usleep(1000); }}
            file_put_contents(__DIR__ . '/log', implode(\"\\n\", $log) . \"\\n\");"
        ),
    );
    let log = std::fs::read_to_string(directory.path().join("log"))
        .unwrap_or_else(|error| panic!("{error}: {output}"));

    (log, other.join().unwrap())
}

#[test]
fn converting_an_argument_keeps_other_threads_out() {
    let (log, answer) = interleave("take_text(new Suspends);");

    assert!(matches!(answer, Err(SapiError::WrongThread)), "{answer:?}");
    assert_eq!(log, BLOCKED.repeat(2));
}

#[test]
fn finishing_the_response_keeps_other_threads_out() {
    let (log, answer) = interleave(
        "header_register_callback(function () { Fiber::suspend(); }); finish();",
    );

    assert!(matches!(answer, Err(SapiError::WrongThread)), "{answer:?}");
    // The first call sends the headers, so the second runs no callback.
    assert_eq!(log, BLOCKED);
}

#[test]
fn changing_a_setting_keeps_other_threads_out() {
    // PHP unsets an error handler while it runs, so it sets itself again.
    let (log, answer) = interleave(
        "$handler = function () use (&$handler) {
            set_error_handler($handler);
            Fiber::suspend();
        };
        set_error_handler($handler);
        change_time_zone('Nowhere/Land');",
    );

    assert!(matches!(answer, Err(SapiError::WrongThread)), "{answer:?}");
    assert_eq!(log, BLOCKED.repeat(2));
}

/// The inner call's end leaves the outer call's block in place.
#[test]
fn a_nested_call_keeps_the_outer_call_blocked() {
    start();
    let directory = directory();

    let output = run(
        directory.path(),
        "final class Nested {
            public function __toString(): string {
                take_text('inner');
                Fiber::suspend();
                return 'outer';
            }
        }
        $fiber = new Fiber(function () {
            try { take_text(new Nested); } catch (FiberError $error) { echo $error->getMessage(), \"\\n\"; }
        });
        $fiber->start();",
    );

    assert_eq!(output, BLOCKED);
}

/// However a call ends, the request's next fiber switches.
#[test]
fn fibers_switch_again_once_the_call_has_ended() {
    start();

    for (ending, call) in [
        ("returns", "take_text(new Converts(fn () => 'text'));"),
        (
            "throws",
            "take_text(new Converts(fn () => throw new RuntimeException('refused')));",
        ),
        (
            "exits",
            "take_text(new Converts(function () { exit(3); }));",
        ),
        (
            "ends in a fatal error",
            "take_text(new Converts(function () { eval('function strlen() {}'); }));",
        ),
        (
            "ends in a fatal error two calls deep",
            "take_text(new Converts(fn () => (string) take_text(new Converts(function () { eval('function strlen() {}'); }))));",
        ),
        (
            "reaches the memory limit",
            "take_text(new Converts(function () { ini_set('memory_limit', '8M'); return str_repeat('x', 32 << 20); }));",
        ),
        (
            "ends in a fatal error while changing a setting",
            "set_error_handler(function () { eval('function strlen() {}'); }); change_time_zone('Nowhere/Land');",
        ),
        (
            "finishes the response",
            "header_register_callback(function () {}); finish();",
        ),
        (
            "ends in a fatal error while finishing the response",
            "ob_start(function ($body) { ob_start(); return $body; }); echo 'body'; finish();",
        ),
    ] {
        let directory = directory();
        let output = run(
            directory.path(),
            &format!(
                "final class Converts {{
                    public function __construct(private Closure $convert) {{}}
                    public function __toString(): string {{ return ($this->convert)(); }}
                }}
                register_shutdown_function(function () {{
                    $fiber = new Fiber(fn () => Fiber::suspend('switched'));
                    file_put_contents(__DIR__ . '/after', $fiber->start());
                }});
                {call}"
            ),
        );
        let after = std::fs::read_to_string(directory.path().join("after"));

        assert_eq!(
            after.ok().as_deref(),
            Some("switched"),
            "a call that {ending}: {output}"
        );
    }
}
