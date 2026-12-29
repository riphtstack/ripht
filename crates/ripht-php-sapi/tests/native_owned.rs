//! Owned natives: functions whose handler is a closure, bound through one of
//! PHP's reserved function slots.
//!
//! Its own test binary: natives are configured before the first `start()`, and
//! PHP boots once per process. The engine cases run in one `#[test]` because
//! they share that one engine and its startup configuration.

use std::os::raw::c_void;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, OwnedFunction, PhpException, PhpValue,
    ReturnValue, ZvalRef,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig, SapiError};

static NO_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Mixed, 0)];

static ONE_BOOL: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Mixed, 1),
    ArgInfo::required(c"panic".as_ptr(), NativeType::Bool),
];

static ONE_STRING: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"suffix".as_ptr(), NativeType::String),
];

static OBJECTS_AND_ARRAY: [ArgInfo; 4] = [
    ArgInfo::return_type(NativeType::String, 2),
    ArgInfo::required(c"subject".as_ptr(), NativeType::Object),
    ArgInfo::nullable(c"items".as_ptr(), NativeType::Array, true),
    ArgInfo::nullable(c"parent".as_ptr(), NativeType::Object, true),
];

static CLASSIC_CALLS: AtomicUsize = AtomicUsize::new(0);

/// How often the closure of `owned_typed` ran.
static TYPED_CALLS: AtomicUsize = AtomicUsize::new(0);

/// `owned_classic(): int`, a `Function` with a bare handler beside the owned
/// natives.
unsafe extern "C" fn zif_owned_classic(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    CLASSIC_CALLS.fetch_add(1, Ordering::Relaxed);

    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, |_| Ok(PhpValue::Int(7)))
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

    // SAFETY: every table is a static whose row 0 comes from
    // `ArgInfo::return_type` and whose later rows come from
    // `ArgInfo::required` or `ArgInfo::nullable` with static C-string
    // literal names.
    unsafe {
        vec![
            OwnedFunction::new(c"owned_alpha", &NO_ARGS, 0, move |_| {
                Ok(PhpValue::from(alpha.as_str()))
            })
            .expect("owned_alpha builds"),
            OwnedFunction::new(c"owned_beta", &NO_ARGS, 0, move |_| {
                let calls = beta_calls.fetch_add(1, Ordering::Relaxed) + 1;

                Ok(PhpValue::from(format!("{beta}#{calls}")))
            })
            .expect("owned_beta builds"),
            OwnedFunction::new(c"owned_panics", &ONE_BOOL, 1, move |call| {
                if call.typed_arg(1, ZvalRef::bool)? {
                    panic!("owned closure panicked on purpose");
                }

                Ok(PhpValue::from(survivor.as_str()))
            })
            .expect("owned_panics builds"),
            OwnedFunction::new(c"owned_typed", &ONE_STRING, 1, move |call| {
                TYPED_CALLS.fetch_add(1, Ordering::Relaxed);

                let suffix = call.typed_arg(1, ZvalRef::string)?;
                if suffix.is_empty() {
                    return Err(PhpException::argument_value(
                        1,
                        "must not be empty",
                    ));
                }

                Ok(PhpValue::from(format!("{prefix}{suffix}")))
            })
            .expect("owned_typed builds"),
            OwnedFunction::new(c"owned_shapes", &OBJECTS_AND_ARRAY, 3, |_| {
                Ok(PhpValue::from("ran"))
            })
            .expect("owned_shapes builds"),
        ]
    }
}

/// The number of `owned_beta` calls, shared with its closure.
fn engine() -> &'static Arc<AtomicUsize> {
    static BETA_CALLS: OnceLock<Arc<AtomicUsize>> = OnceLock::new();

    BETA_CALLS.get_or_init(|| {
        let beta_calls = Arc::new(AtomicUsize::new(0));

        native::Registrations::new()
            .functions(&CLASSIC)
            .owned_functions(owned_functions(Arc::clone(&beta_calls)))
            .configure(SapiConfig::new())
            .expect("configure must precede the first start() in this binary");
        Engine::start().expect("the engine starts with owned natives");

        beta_calls
    })
}

fn run(code: &str) -> serde_json::Value {
    engine();

    let result = Engine::execute_cli(CliRequest::new().build_inline(code))
        .expect("the script runs");
    let body = result.text();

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
            owned_panics(true);
        } catch (Error $error) {
            $thrown = [get_class($error), $error->getMessage()];
        }
        echo json_encode(['thrown' => $thrown, 'after' => owned_panics(false)]);
    "#);

    assert_eq!(
        value,
        serde_json::json!({
            "thrown": ["Error", "native function panicked"],
            "after": "survived",
        })
    );

    // A later request still reaches the same closure.
    assert_eq!(run("echo json_encode(owned_panics(false));"), "survived");
}

fn an_error_from_a_closure_reads_as_a_php_exception() {
    let value = run(r#"
        try {
            owned_typed('');
        } catch (Throwable $error) {
            echo json_encode([get_class($error), $error->getMessage()]);
        }
    "#);

    assert_eq!(
        value,
        serde_json::json!([
            "ValueError",
            "owned_typed(): Argument #1 ($suffix) must not be empty"
        ])
    );
}

fn a_wrong_argument_never_reaches_the_closure() {
    let before = TYPED_CALLS.load(Ordering::Relaxed);
    let value = run(r#"
        $caught = [];
        foreach ([[], [[]], ['x', 'y']] as $arguments) {
            try {
                owned_typed(...$arguments);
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
                "ArgumentCountError",
                "owned_typed() expects exactly 1 argument, 0 given"
            ],
            [
                "TypeError",
                "owned_typed(): Argument #1 ($suffix) must be of type string, array given"
            ],
            [
                "ArgumentCountError",
                "owned_typed() expects exactly 1 argument, 2 given"
            ],
        ])
    );
    assert_eq!(TYPED_CALLS.load(Ordering::Relaxed), before);
}

fn objects_and_arrays_are_checked() {
    let value = run(r#"
        $answers = [];
        foreach ([
            [new stdClass, null], [new stdClass, []], [null, null], [5, null], [new stdClass, 5],
            [new stdClass, null, null], [new stdClass, null, new stdClass], [new stdClass, null, 5],
        ] as $arguments) {
            try {
                $answers[] = owned_shapes(...$arguments);
            } catch (TypeError $error) {
                $answers[] = $error->getMessage();
            }
        }
        echo json_encode($answers);
    "#);

    assert_eq!(
        value,
        serde_json::json!([
            "ran",
            "ran",
            "owned_shapes(): Argument #1 ($subject) must be of type object, null given",
            "owned_shapes(): Argument #1 ($subject) must be of type object, int given",
            "owned_shapes(): Argument #2 ($items) must be of type ?array, int given",
            "ran",
            "ran",
            "owned_shapes(): Argument #3 ($parent) must be of type ?object, int given",
        ])
    );
}

/// Converting an object releases it, so its destructor runs during the check.
fn a_destructor_that_throws_ends_the_call() {
    let before = TYPED_CALLS.load(Ordering::Relaxed);
    let value = run(r#"
        try {
            owned_typed(new class {
                public function __toString(): string { return 'x'; }
                public function __destruct() { throw new LogicException('released'); }
            });
        } catch (LogicException $error) {
            echo json_encode($error->getMessage());
        }
    "#);

    assert_eq!(value, "released");
    assert_eq!(TYPED_CALLS.load(Ordering::Relaxed), before);
}

fn the_calling_file_decides_which_scalars_are_converted() {
    let value = run(r#"
        $strict = tempnam(sys_get_temp_dir(), 'strict');
        file_put_contents($strict, '<?php declare(strict_types=1);
            try { return owned_typed(5); }
            catch (TypeError $error) { return $error->getMessage(); }');
        $answer = require $strict;
        unlink($strict);
        echo json_encode(['weak' => owned_typed(5), 'strict' => $answer]);
    "#);

    assert_eq!(
        value,
        serde_json::json!({
            "weak": "prefix:5",
            "strict": "owned_typed(): Argument #1 ($suffix) must be of type string, int given",
        })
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
    an_error_from_a_closure_reads_as_a_php_exception();
    a_wrong_argument_never_reaches_the_closure();
    objects_and_arrays_are_checked();
    a_destructor_that_throws_ends_the_call();
    the_calling_file_decides_which_scalars_are_converted();
    first_class_callables_and_named_arguments_reach_the_closure();
    a_classic_native_keeps_its_own_handler();
}

#[test]
fn malformed_arginfo_is_refused_before_startup() {
    static EMPTY: [ArgInfo; 0] = [];

    let invalid = |result: Result<OwnedFunction, SapiError>| match result {
        Err(SapiError::InvalidNativeFunction { reason, .. }) => reason,
        other => panic!("expected InvalidNativeFunction, got {other:?}"),
    };

    assert_eq!(
        // SAFETY: the empty static table is refused before anything reads it.
        invalid(unsafe {
            OwnedFunction::new(c"x", &EMPTY, 0, |_| Ok(PhpValue::Null))
        }),
        "arg_info has no return-type row"
    );
    assert_eq!(
        // SAFETY: `NO_ARGS` is a static holding one `ArgInfo::return_type` row.
        invalid(unsafe {
            OwnedFunction::new(c"x", &NO_ARGS, 1, |_| Ok(PhpValue::Null))
        }),
        "num_args exceeds the parameter rows arg_info holds"
    );
    assert_eq!(
        // SAFETY: as above.
        invalid(unsafe {
            OwnedFunction::new(c"", &NO_ARGS, 0, |_| Ok(PhpValue::Null))
        }),
        "the name is empty"
    );
}
