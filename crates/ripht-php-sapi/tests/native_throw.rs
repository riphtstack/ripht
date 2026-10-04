//! A handler under `native::invoke_throwing` throws PHP exceptions instead of
//! returning a fallback value.
//!
//! Its own test binary: registering host natives requires `SapiConfig` before
//! the first `start()`, and PHP boots once per process.
//!
//! Each assertion compares the exact class, message and code PHP reports,
//! because the point of the API is that a native's refusal reads the way a
//! built-in function's does.

use std::mem::MaybeUninit;
use std::os::raw::{c_char, c_void};
use std::path::PathBuf;
use std::sync::Mutex;

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeError, NativeType, PhpException, PhpValue,
    ReturnValue, ZvalRef,
};
use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

unsafe extern "C" {
    /// `Zend/zend.h`; a null class entry throws `Error`.
    fn zend_throw_error(ce: *mut c_void, format: *const c_char, ...);
    /// `Zend/zend_exceptions.h`: what `exit()` throws to unwind the request.
    fn zend_throw_unwind_exit();
}

/// What each failed call reported back to Rust:
/// `raised fell_back: Display`.
static REPORTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn report(outcome: Result<(), PhpException>) {
    if let Err(exception) = outcome {
        REPORTS
            .lock()
            .expect("reports lock")
            .push(format!(
                "{} {}: {exception}",
                exception.raised(),
                exception.fell_back()
            ));
    }
}

/// `ripht_throw_slot(string $key, int $limit): bool`: true when `$key` is no
/// longer than `$limit`, which must be at least 1.
unsafe extern "C" fn zif_ripht_throw_slot(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    report(unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            call.expect_argc(2)?;
            let key = call.typed_arg(1, ZvalRef::string)?;
            let limit = call.typed_arg(2, ZvalRef::int)?;
            if limit < 1 {
                return Err(PhpException::argument_value(
                    2,
                    "must be at least 1",
                ));
            }

            Ok(PhpValue::Bool(
                i64::try_from(key.len()).unwrap_or(i64::MAX) <= limit,
            ))
        })
    });
}

/// `ripht_throw_kind(string $kind, string $class = ''): mixed`: throws the
/// exception `$kind` names; `class` throws an instance of `$class`.
unsafe extern "C" fn zif_ripht_throw_kind(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    report(unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            let kind = call.typed_arg(1, ZvalRef::string)?;
            match kind {
                "type" => Err(PhpException::type_error("not a ripht type")),
                "value" => Err(PhpException::value_error("not a ripht value")),
                "error" => Err(PhpException::error("ripht refused")),
                "class" => {
                    let class = call.typed_arg(2, ZvalRef::string)?;
                    Err(PhpException::of_class(class, "quota exceeded")
                        .with_code(7))
                }
                "pending" => {
                    // SAFETY: inside the native's frame; PHP formats the
                    // static literal.
                    zend_throw_error(
                        std::ptr::null_mut(),
                        c"pending first".as_ptr(),
                    );
                    Err(PhpException::argument_value(1, "must not be pending"))
                }
                "pending_class" => {
                    // SAFETY: as above.
                    zend_throw_error(
                        std::ptr::null_mut(),
                        c"pending first".as_ptr(),
                    );
                    Err(PhpException::of_class(
                        "App\\QuotaExceeded",
                        "after pending",
                    ))
                }
                "pending_exit" => {
                    // SAFETY: inside the native's frame; PHP formats the
                    // static literal.
                    zend_throw_error(
                        std::ptr::null_mut(),
                        c"pending first".as_ptr(),
                    );
                    Err(PhpException::of_class("App\\Exits", "quota exceeded"))
                }
                "exit" => {
                    // SAFETY: inside the native's frame, as `exit()` would be.
                    zend_throw_unwind_exit();
                    Err(PhpException::error("thrown during exit"))
                }
                "panic" => panic!("handler panicked on purpose"),
                "unwritable" => Ok((0..200)
                    .fold(PhpValue::Null, |inner, _| {
                        PhpValue::List(vec![inner])
                    })),
                _ => Ok(PhpValue::string(kind)),
            }
        })
    });
}

/// `ripht_throw_coded(string $variant): never`: throws the variant
/// `$variant` names, with a code unique to it.
unsafe extern "C" fn zif_ripht_throw_coded(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    report(unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            Err(match call.typed_arg(1, ZvalRef::string)? {
                "argument_type" => {
                    PhpException::argument_type(1, "int").with_code(11)
                }
                "argument_value" => {
                    PhpException::argument_value(1, "is coded").with_code(12)
                }
                "argument_count" => {
                    PhpException::argument_count(3).with_code(13)
                }
                "missing" => PhpException::missing_argument(3).with_code(14),
                "type" => PhpException::type_error("coded").with_code(15),
                "value" => PhpException::value_error("coded").with_code(16),
                "error" => PhpException::error("coded").with_code(17),
                "class" => PhpException::of_class("RuntimeException", "coded")
                    .with_code(18),
                _ => PhpException::of_class("App\\AbstractFailure", "coded")
                    .with_code(19),
            })
        })
    });
}

static SLOT_ARGS: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Bool, 2),
    ArgInfo::required(c"key".as_ptr(), NativeType::String),
    ArgInfo::required(c"limit".as_ptr(), NativeType::Int),
];

/// One required argument of two: `$class` is optional.
static KIND_ARGS: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Mixed, 1),
    ArgInfo::required(c"kind".as_ptr(), NativeType::String),
    ArgInfo::required(c"class".as_ptr(), NativeType::String),
];

static CODED_ARGS: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Mixed, 1),
    ArgInfo::required(c"variant".as_ptr(), NativeType::String),
];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 3] = [
        // SAFETY: names and arginfo point to immutable static data with
        // process lifetime, and the handlers use PHP's calling convention.
        unsafe {
            Function::new_unchecked(
                c"ripht_throw_slot".as_ptr(),
                zif_ripht_throw_slot,
                SLOT_ARGS.as_ptr() as *const c_void,
                2,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_throw_kind".as_ptr(),
                zif_ripht_throw_kind,
                KIND_ARGS.as_ptr() as *const c_void,
                2,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_throw_coded".as_ptr(),
                zif_ripht_throw_coded,
                CODED_ARGS.as_ptr() as *const c_void,
                1,
            )
        },
    ];

    &FUNCTIONS
}

/// Before the engine starts there is no PHP to throw into: the call is
/// refused, the handler never runs, and nothing is raised.
fn assert_refused_without_an_engine() {
    let mut slot = MaybeUninit::<ReturnValue>::zeroed();
    let mut ran = false;

    // SAFETY: the engine has not started, so the entry is refused before
    // either pointer is read; `execute_data` is never dereferenced.
    let outcome = unsafe {
        native::invoke_throwing(
            std::ptr::NonNull::<c_void>::dangling().as_ptr(),
            slot.as_mut_ptr(),
            |_| {
                ran = true;
                Ok(PhpValue::Null)
            },
        )
    };

    let exception = outcome.expect_err("an engine that never started refuses");
    assert!(!ran, "the handler must not run without engine authority");
    assert!(!exception.raised());
    assert!(!exception.fell_back());
    assert!(matches!(
        exception.native_error(),
        Some(NativeError::EngineUnavailable)
    ));
}

#[test]
fn handler_errors_reach_php_as_exceptions() {
    assert_refused_without_an_engine();

    native::configure(SapiConfig::new(), native_functions())
        .expect("configure must precede the first start() in this binary");

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/native_throw.php");
    let result = RiphtSapi::execute(
        CliRequest::new()
            .build(&script)
            .expect("request"),
    )
    .expect("native_throw.php ran");
    let body = result.body_string();
    assert!(!body.contains("unreachable"), "exit kept unwinding: {body}");
    let parsed: serde_json::Value = serde_json::from_str(body.trim())
        .unwrap_or_else(|error| {
            panic!("native_throw.php did not emit JSON ({error}): {body}")
        });

    let expect = |case: &str, expected: serde_json::Value| {
        assert_eq!(parsed[case], expected, "{case}: {body}");
    };
    let thrown = |class: &str, message: &str, code: i64| {
        serde_json::json!([class, message, code])
    };

    expect("fits", serde_json::json!(true));
    expect("too_long", serde_json::json!(false));
    expect(
        "limit_type",
        thrown(
            "TypeError",
            "ripht_throw_slot(): Argument #2 ($limit) must be of type int, string given",
            0,
        ),
    );
    expect(
        "key_type",
        thrown(
            "TypeError",
            "ripht_throw_slot(): Argument #1 ($key) must be of type string, true given",
            0,
        ),
    );
    expect(
        "limit_value",
        thrown(
            "ValueError",
            "ripht_throw_slot(): Argument #2 ($limit) must be at least 1",
            0,
        ),
    );
    expect(
        "count",
        thrown(
            "ArgumentCountError",
            "ripht_throw_slot() expects exactly 2 arguments, 1 given",
            0,
        ),
    );
    expect("type", thrown("TypeError", "not a ripht type", 0));
    expect("value", thrown("ValueError", "not a ripht value", 0));
    expect("error", thrown("Error", "ripht refused", 0));
    expect(
        "named_builtin",
        thrown("RuntimeException", "quota exceeded", 7),
    );
    expect(
        "named_leading_slash",
        thrown("RuntimeException", "quota exceeded", 7),
    );
    expect(
        "named_user",
        serde_json::json!([
            "App\\QuotaExceeded",
            "quota exceeded",
            7,
            "constructed"
        ]),
    );
    expect(
        "named_missing",
        thrown(
            "Error",
            "No\\Such is not an instantiable Throwable class: quota exceeded",
            7,
        ),
    );
    expect(
        "named_interface",
        thrown(
            "Error",
            "Throwable is not an instantiable Throwable class: quota exceeded",
            7,
        ),
    );
    expect(
        "named_abstract",
        thrown(
            "Error",
            "App\\AbstractFailure is not an instantiable Throwable class: quota exceeded",
            7,
        ),
    );
    expect(
        "named_incompatible",
        thrown(
            "Error",
            "App\\Tagged::__construct() cannot take (string $message, int $code): quota exceeded",
            7,
        ),
    );
    expect(
        "named_constructor_throws",
        thrown("LogicException", "constructor refused", 0),
    );
    expect(
        "named_private",
        thrown(
            "Error",
            "App\\Hidden::__construct() is not public: quota exceeded",
            7,
        ),
    );
    expect(
        "named_suspends",
        thrown(
            "FiberError",
            "Cannot switch fibers in current execution context",
            0,
        ),
    );
    expect(
        "named_destructor",
        thrown("LogicException", "constructor refused", 0),
    );
    expect("named_destructor_ran", serde_json::json!([]));
    expect(
        "named_autoload_suspends",
        thrown(
            "FiberError",
            "Cannot switch fibers in current execution context",
            0,
        ),
    );
    expect(
        "missing_optional",
        thrown(
            "ArgumentCountError",
            "ripht_throw_kind(): Argument #2 ($class) not passed",
            0,
        ),
    );
    expect(
        "missing_required",
        thrown(
            "ArgumentCountError",
            "ripht_throw_kind() expects at least 1 argument, 0 given",
            0,
        ),
    );
    expect("panic", thrown("Error", "native function panicked", 0));
    expect(
        "unwritable",
        thrown(
            "Error",
            "PHP array nesting exceeds the native bridge limit",
            0,
        ),
    );
    expect(
        "pending",
        serde_json::json!([
            "ValueError",
            "ripht_throw_kind(): Argument #1 ($kind) must not be pending",
            0,
            ["Error", "pending first"]
        ]),
    );
    expect(
        "pending_class",
        serde_json::json!([
            "App\\QuotaExceeded",
            "after pending",
            0,
            ["Error", "pending first"]
        ]),
    );

    let coded = [
        (
            "argument_type",
            "TypeError",
            "ripht_throw_coded(): Argument #1 ($variant) must be of type int, string given",
        ),
        (
            "argument_value",
            "ValueError",
            "ripht_throw_coded(): Argument #1 ($variant) is coded",
        ),
        (
            "argument_count",
            "ArgumentCountError",
            "ripht_throw_coded() expects exactly 3 arguments, 1 given",
        ),
        (
            "missing",
            "ArgumentCountError",
            "ripht_throw_coded(): Argument #3 not passed",
        ),
        ("type", "TypeError", "coded"),
        ("value", "ValueError", "coded"),
        ("error", "Error", "coded"),
        ("class", "RuntimeException", "coded"),
        (
            "fallback",
            "Error",
            "App\\AbstractFailure is not an instantiable Throwable class: coded",
        ),
    ];
    for (code, (variant, class, message)) in (11..).zip(coded) {
        expect(&format!("coded_{variant}"), thrown(class, message, code));
    }
    expect("after", serde_json::json!("still running"));

    let reports = REPORTS
        .lock()
        .expect("reports lock")
        .clone();
    let has = |line: &str| {
        reports
            .iter()
            .any(|report| report == line)
    };

    assert_eq!(reports.len(), 35, "{reports:#?}");
    assert!(
        has("true false: TypeError: argument #2 must be of type int"),
        "{reports:#?}"
    );
    assert!(
        has(
            "true true: Error: App\\AbstractFailure is not an instantiable Throwable class: quota exceeded"
        ),
        "{reports:#?}"
    );
    assert!(
        has(
            "true true: Error: App\\Tagged::__construct() cannot take (string $message, int $code): quota exceeded"
        ),
        "{reports:#?}"
    );
    assert!(
        has("true true: App\\Explodes::__construct() threw its own exception"),
        "{reports:#?}"
    );
    assert!(
        has(
            "true true: Error: App\\Hidden::__construct() is not public: quota exceeded"
        ),
        "{reports:#?}"
    );
    assert_eq!(
        reports
            .last()
            .map(String::as_str),
        Some("false false: Error: thrown during exit"),
        "an exit is never replaced: {reports:#?}"
    );
    assert_eq!(
        reports
            .iter()
            .filter(|report| report.starts_with("false"))
            .count(),
        1,
        "only the exit went unraised: {reports:#?}"
    );

    assert_constructor_exit_stands();
}

/// A constructor that calls `exit(3)` ends the request with status 3: the exit
/// is not turned into a catchable `Error`, and nothing after it runs.
fn assert_constructor_exit_stands() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/native_throw_exit.php");
    let result = RiphtSapi::execute(
        CliRequest::new()
            .build(&script)
            .expect("request"),
    )
    .expect("native_throw_exit.php ran");
    let body = result.body_string();

    assert_eq!(body, "before\n", "the exit stood: {body}");
    assert_eq!(result.exit_status(), 3, "{body}");
    assert_eq!(
        REPORTS
            .lock()
            .expect("reports lock")
            .last()
            .map(String::as_str),
        Some("false false: App\\Exits: quota exceeded"),
        "an exit from the constructor raises nothing"
    );
}
