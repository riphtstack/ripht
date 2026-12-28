//! An internal class registered by the host: `Host\Registry`, whose static methods
//! are Rust handlers.
//!
//! Its own test binary: classes are configured before the first `start()`,
//! and PHP boots once per process.

mod support;

use std::collections::HashMap;
use std::os::raw::c_void;
use std::sync::Mutex;

use ripht_php_sapi::native::{
    ArgInfo, Class, Function, NativeType, PhpException, PhpValue, ReturnValue,
    ZvalRef,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig, SapiError, native};
use support::php_script_path;

/// Slots held per key. In a real host this lives in the host process and is
/// shared by every worker.
static SLOTS: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);

fn with_slots<T>(f: impl FnOnce(&mut HashMap<String, i64>) -> T) -> T {
    let mut slots = SLOTS
        .lock()
        .expect("slots lock");
    f(slots.get_or_insert_with(HashMap::new))
}

/// `Host\Registry::slot(string $key, int $limit): bool`: takes a slot if fewer than
/// `$limit` are held.
unsafe extern "C" fn zim_host_slot(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            call.ensure_arg_count(2)?;
            let key = call.typed_arg(1, ZvalRef::string)?;
            let limit = call.typed_arg(2, ZvalRef::int)?;
            if limit < 1 {
                return Err(PhpException::argument_value(
                    2,
                    "must be at least 1",
                ));
            }

            Ok(PhpValue::Bool(with_slots(|slots| {
                let held = slots
                    .entry(key.to_owned())
                    .or_insert(0);
                (*held < limit)
                    .then(|| *held += 1)
                    .is_some()
            })))
        })
    };
}

/// `Host\Registry::release(string $key): int`: gives a slot back; returns how many are
/// still held.
unsafe extern "C" fn zim_host_release(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            call.ensure_arg_count(1)?;
            let key = call.typed_arg(1, ZvalRef::string)?;

            Ok(PhpValue::Int(with_slots(|slots| {
                let held = slots
                    .entry(key.to_owned())
                    .or_insert(0);
                *held = (*held - 1).max(0);
                *held
            })))
        })
    };
}

static SLOT_ARGS: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Bool, 2),
    ArgInfo::required(c"key".as_ptr(), NativeType::String),
    ArgInfo::required(c"limit".as_ptr(), NativeType::Int),
];

static RELEASE_ARGS: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Int, 1),
    ArgInfo::required(c"key".as_ptr(), NativeType::String),
];

static HOST_METHODS: [Function; 3] = [
    // SAFETY: names and arginfo point to immutable static data with process
    // lifetime, and the handlers use PHP's calling convention.
    unsafe {
        Function::static_method_unchecked(
            c"slot".as_ptr(),
            zim_host_slot,
            SLOT_ARGS.as_ptr() as *const c_void,
            2,
        )
    },
    // SAFETY: as above.
    unsafe {
        Function::static_method_unchecked(
            c"release".as_ptr(),
            zim_host_release,
            RELEASE_ARGS.as_ptr() as *const c_void,
            1,
        )
    },
    Function::end(),
];

static CLASSES: [Class; 1] = [Class {
    name: c"Host\\Registry",
    methods: &HOST_METHODS,
}];

#[test]
fn php_calls_static_methods_on_a_class_the_host_registered() {
    native::Registrations::new()
        .classes(&CLASSES)
        .configure(SapiConfig::new())
        .expect("classes configured before start");
    assert!(matches!(
        native::Registrations::new()
            .classes(&CLASSES)
            .configure(SapiConfig::new()),
        Err(SapiError::AlreadyConfigured)
    ));

    let script = php_script_path("native_class_static.php");
    let result = Engine::execute(
        CliRequest::new()
            .build(&script)
            .expect("request"),
    )
    .expect("script ran");
    let body = result.text();

    let parsed: serde_json::Value = serde_json::from_str(body.trim())
        .unwrap_or_else(|error| panic!("not JSON ({error}): {body}"));
    assert_eq!(
        parsed["slots"],
        serde_json::json!([true, true, false]),
        "{body}"
    );
    assert_eq!(
        parsed["after_release"],
        serde_json::json!({"held": 1, "slot": true}),
        "{body}"
    );
    assert_eq!(parsed["internal"], true, "{body}");
    assert_eq!(parsed["final"], true, "{body}");
    assert_eq!(parsed["abstract"], true, "{body}");
    assert_eq!(parsed["instantiable"], false, "{body}");
    assert_eq!(parsed["static"], true, "{body}");
    assert_eq!(
        parsed["new"],
        "Error: Cannot instantiate abstract class Host\\Registry",
        "{body}"
    );
    assert_eq!(
        parsed["static_after_new"], 1,
        "static calls still work: {body}"
    );
    assert_eq!(parsed["extension"], "ripht", "{body}");
    assert_eq!(
        parsed["type_error"],
        "TypeError: Host\\Registry::slot(): Argument #2 ($limit) must be of type int, string given",
        "{body}"
    );
    assert_eq!(
        parsed["value_error"],
        "ValueError: Host\\Registry::slot(): Argument #2 ($limit) must be at least 1",
        "{body}"
    );

    assert!(matches!(
        native::Registrations::new()
            .classes(&CLASSES)
            .configure(SapiConfig::new()),
        Err(SapiError::AlreadyInitialized)
    ));
}
