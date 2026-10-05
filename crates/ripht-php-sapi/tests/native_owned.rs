//! Owned natives: functions whose handler is a closure, bound through one of
//! PHP's reserved function slots.
//!
//! Its own test binary: natives are configured before the first `start()`, and
//! PHP boots once per process. The engine cases run in one `#[test]` because
//! libtest gives each test its own thread, and a Swoole build keeps per-thread
//! state that only the thread that started the engine has.

use std::os::raw::c_void;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, OwnedFunction, PhpException, PhpValue,
    ReturnValue, ZvalRef,
};
use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig, SapiError};

static NO_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Mixed, 0)];

static ONE_BOOL: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Mixed, 1),
    ArgInfo::required(c"panic".as_ptr(), NativeType::Bool),
];

static ONE_STRING: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"suffix".as_ptr(), NativeType::String),
];

static CLASSIC_CALLS: AtomicUsize = AtomicUsize::new(0);

/// `owned_classic(): int`, a `Function` with a bare handler beside the owned
/// natives.
unsafe extern "C" fn zif_owned_classic(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    CLASSIC_CALLS.fetch_add(1, Ordering::Relaxed);

    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_| {
            Ok(PhpValue::Int(7))
        })
    };
}

static CLASSIC: [Function; 1] = [
    // SAFETY: the name and arginfo are immutable statics with process
    // lifetime, and the handler uses PHP's calling convention.
    unsafe {
        Function::new_unchecked(
            c"owned_classic".as_ptr(),
            zif_owned_classic,
            NO_ARGS.as_ptr() as *const c_void,
            0,
        )
    },
];

fn owned_functions(beta_calls: Arc<AtomicUsize>) -> Vec<OwnedFunction> {
    let alpha = String::from("alpha-captured");
    let beta = String::from("beta-captured");
    let prefix = String::from("prefix:");
    let survivor = String::from("survived");
    let thrower = String::from("thrower survived");

    // SAFETY: every table is a static whose row 0 comes from
    // `ArgInfo::return_type` and whose later rows come from
    // `ArgInfo::required` with static C-string literal names.
    unsafe {
        vec![
            OwnedFunction::new(
                c"owned_alpha",
                &NO_ARGS,
                0,
                PhpValue::Null,
                move |_| Ok(PhpValue::from(alpha.as_str())),
            )
            .expect("owned_alpha builds"),
            OwnedFunction::new(
                c"owned_beta",
                &NO_ARGS,
                0,
                PhpValue::Null,
                move |_| {
                    let calls = beta_calls.fetch_add(1, Ordering::Relaxed) + 1;

                    Ok(PhpValue::from(format!("{beta}#{calls}")))
                },
            )
            .expect("owned_beta builds"),
            OwnedFunction::new(
                c"owned_panics",
                &ONE_BOOL,
                1,
                PhpValue::from("fallback"),
                move |call| {
                    if call.typed_arg(1, ZvalRef::bool)? {
                        panic!("owned closure panicked on purpose");
                    }

                    Ok(PhpValue::from(survivor.as_str()))
                },
            )
            .expect("owned_panics builds"),
            OwnedFunction::throwing(
                c"owned_throwing",
                &ONE_BOOL,
                1,
                move |call| {
                    if call.typed_arg(1, ZvalRef::bool)? {
                        panic!("owned throwing closure panicked on purpose");
                    }

                    Ok(PhpValue::from(thrower.as_str()))
                },
            )
            .expect("owned_throwing builds"),
            OwnedFunction::throwing(
                c"owned_typed",
                &ONE_STRING,
                1,
                move |call| {
                    let suffix = call.typed_arg(1, ZvalRef::string)?;
                    if suffix.is_empty() {
                        return Err(PhpException::argument_value(
                            1,
                            "must not be empty",
                        ));
                    }

                    Ok(PhpValue::from(format!("{prefix}{suffix}")))
                },
            )
            .expect("owned_typed builds"),
        ]
    }
}

/// The number of `owned_beta` calls, shared with its closure.
fn engine() -> &'static Arc<AtomicUsize> {
    static BETA_CALLS: OnceLock<Arc<AtomicUsize>> = OnceLock::new();

    BETA_CALLS.get_or_init(|| {
        let beta_calls = Arc::new(AtomicUsize::new(0));

        native::configure_owned(
            SapiConfig::new(),
            &CLASSIC,
            owned_functions(Arc::clone(&beta_calls)),
        )
        .expect("configure must precede the first start() in this binary");
        RiphtSapi::start().expect("the engine starts with owned natives");

        beta_calls
    })
}

fn run(code: &str) -> serde_json::Value {
    engine();

    let result = RiphtSapi::execute_cli(CliRequest::new().build_inline(code))
        .expect("the script runs");
    let body = result.body_string();

    serde_json::from_str(body.trim())
        .unwrap_or_else(|error| panic!("no JSON ({error}): {body}"))
}

fn a_captured_value_reaches_php() {
    let value = run(r#"
        echo json_encode([
            'value' => owned_alpha(),
            'internal' => (new ReflectionFunction('owned_alpha'))->isInternal(),
            'typed' => owned_typed('tail'),
        ]);
    "#);

    assert_eq!(value["value"], "alpha-captured");
    assert_eq!(value["internal"], true);
    assert_eq!(value["typed"], "prefix:tail");
}

fn each_owned_native_sees_its_own_closure() {
    let before = engine().load(Ordering::Relaxed);
    let value = run(r#"
        echo json_encode([owned_beta(), owned_alpha(), OWNED_BETA(), owned_alpha()]);
    "#);

    assert_eq!(
        value,
        serde_json::json!([
            format!("beta-captured#{}", before + 1),
            "alpha-captured",
            format!("beta-captured#{}", before + 2),
            "alpha-captured",
        ])
    );
    assert_eq!(engine().load(Ordering::Relaxed), before + 2);
}

fn a_panic_is_contained_and_the_closure_stays_registered() {
    let value = run(r#"
        $thrown = null;
        try {
            owned_throwing(true);
        } catch (Error $error) {
            $thrown = [get_class($error), $error->getMessage()];
        }
        echo json_encode([
            'fallback' => owned_panics(true),
            'after_fallback' => owned_panics(false),
            'thrown' => $thrown,
            'after_thrown' => owned_throwing(false),
        ]);
    "#);

    assert_eq!(value["fallback"], "fallback");
    assert_eq!(value["after_fallback"], "survived");
    assert_eq!(
        value["thrown"],
        serde_json::json!(["Error", "native function panicked"])
    );
    assert_eq!(value["after_thrown"], "thrower survived");

    // A later request still reaches the same closures.
    assert_eq!(run("echo json_encode(owned_panics(false));"), "survived");
}

fn errors_from_a_throwing_closure_read_as_php_exceptions() {
    let value = run(r#"
        $caught = [];
        foreach ([fn () => owned_typed(''), fn () => owned_typed([])] as $call) {
            try {
                $call();
            } catch (Throwable $error) {
                $caught[] = [get_class($error), $error->getMessage()];
            }
        }
        echo json_encode($caught);
    "#);

    assert_eq!(
        value,
        serde_json::json!([
            [
                "ValueError",
                "owned_typed(): Argument #1 ($suffix) must not be empty"
            ],
            [
                "TypeError",
                "owned_typed(): Argument #1 ($suffix) must be of type string, array given"
            ],
        ])
    );
}

fn first_class_callables_and_named_arguments_reach_the_closure() {
    let value = run(r#"
        $alpha = owned_alpha(...);
        $typed = owned_typed(...);
        try {
            owned_typed(nope: 'x');
            $unknown = null;
        } catch (Error $error) {
            $unknown = [get_class($error), $error->getMessage()];
        }
        echo json_encode([
            'callable' => $alpha(),
            'inline' => owned_alpha(...)(),
            'named' => owned_typed(suffix: 'x'),
            'callable_named' => $typed(suffix: 'y'),
            'parameter' => (new ReflectionFunction('owned_typed'))->getParameters()[0]->getName(),
            'unknown' => $unknown,
        ]);
    "#);

    assert_eq!(
        value,
        serde_json::json!({
            "callable": "alpha-captured",
            "inline": "alpha-captured",
            "named": "prefix:x",
            "callable_named": "prefix:y",
            "parameter": "suffix",
            "unknown": ["Error", "Unknown named parameter $nope"],
        })
    );
}

fn a_classic_native_keeps_its_own_handler() {
    let before = CLASSIC_CALLS.load(Ordering::Relaxed);
    let value = run(
        "echo json_encode([owned_classic(), owned_alpha(), owned_classic()]);",
    );

    assert_eq!(value, serde_json::json!([7, "alpha-captured", 7]));
    assert_eq!(CLASSIC_CALLS.load(Ordering::Relaxed), before + 2);
}

#[test]
fn owned_natives_run_their_own_closures() {
    a_captured_value_reaches_php();
    each_owned_native_sees_its_own_closure();
    a_panic_is_contained_and_the_closure_stays_registered();
    errors_from_a_throwing_closure_read_as_php_exceptions();
    first_class_callables_and_named_arguments_reach_the_closure();
    a_classic_native_keeps_its_own_handler();
}

#[test]
fn malformed_arginfo_is_refused_before_startup() {
    static EMPTY: [ArgInfo; 0] = [];

    // SAFETY (each call below): the tables are statics holding only
    // `ArgInfo::return_type` rows, and the checks refuse each call before
    // anything reads them.
    let invalid = |result: Result<OwnedFunction, SapiError>| match result {
        Err(SapiError::InvalidNativeFunction { reason, .. }) => reason,
        other => panic!("expected InvalidNativeFunction, got {other:?}"),
    };

    assert_eq!(
        invalid(unsafe {
            OwnedFunction::new(c"x", &EMPTY, 0, PhpValue::Null, |_| {
                Ok(PhpValue::Null)
            })
        }),
        "arg_info has no return-type row"
    );
    assert_eq!(
        invalid(unsafe {
            OwnedFunction::throwing(c"x", &NO_ARGS, 1, |_| Ok(PhpValue::Null))
        }),
        "num_args exceeds the parameter rows arg_info holds"
    );
    assert_eq!(
        invalid(unsafe {
            OwnedFunction::throwing(c"", &NO_ARGS, 0, |_| Ok(PhpValue::Null))
        }),
        "the name is empty"
    );
}
