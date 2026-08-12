//! Exercising the typed native PHP value bridge.
//!
//! Run: `cargo run --example native_bridge`

use std::os::raw::c_void;

use ripht_php_sapi::native::{
    self, ArgInfo, Call, Function, NativeResult, NativeType, PhpValue,
    ReturnValue,
};
use ripht_php_sapi::{RiphtSapi, SapiConfig, WebRequest};

unsafe extern "C" fn zif_ripht_bridge_echo(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplied `return_value` for this active native call.
    unsafe {
        native::respond_with_value(
            return_value,
            error_value("echo fallback"),
            || {
                let call = Call::try_from_execute_data(execute_data)?;
                call.arg_value(1)?
                    .owned_value()
            },
        );
    }
}

unsafe extern "C" fn zif_ripht_bridge_nul(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplied `return_value` for this active native call.
    unsafe {
        native::respond_with_value(
            return_value,
            error_value("nul fallback"),
            || {
                let call = Call::try_from_execute_data(execute_data)?;
                let bytes = call.arg_value(1)?.bytes()?;

                Ok(PhpValue::assoc([
                    ("ok", PhpValue::Bool(true)),
                    ("len", PhpValue::Int(bytes.len() as i64)),
                    ("contains_nul", PhpValue::Bool(bytes.contains(&0))),
                ]))
            },
        );
    }
}

unsafe extern "C" fn zif_ripht_bridge_expect_int(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplied `return_value` for this active native call.
    unsafe {
        native::respond_with_value(
            return_value,
            error_value("int fallback"),
            || {
                let call = Call::try_from_execute_data(execute_data)?;
                let value = call.arg_value(1)?.int()?;

                Ok(PhpValue::assoc([
                    ("ok", PhpValue::Bool(true)),
                    ("value", PhpValue::Int(value)),
                ]))
            },
        );
    }
}

unsafe extern "C" fn zif_ripht_bridge_panic(
    _execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplied `return_value` for this active native call.
    unsafe {
        native::respond_with_value(
            return_value,
            error_value("panic fallback"),
            || -> NativeResult<PhpValue> {
                panic!("bridge example panic");
            },
        );
    }
}

unsafe extern "C" fn zif_ripht_bridge_deep(
    _execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplied `return_value` for this active native call.
    unsafe {
        native::respond_with_value(
            return_value,
            error_value("deep fallback"),
            || Ok(deep_value()),
        );
    }
}

fn error_value(message: &'static str) -> PhpValue {
    PhpValue::assoc([
        ("ok", PhpValue::Bool(false)),
        ("error", PhpValue::String(message.as_bytes().to_vec())),
    ])
}

fn deep_value() -> PhpValue {
    let mut value = PhpValue::Null;

    for _ in 0..=128 {
        value = PhpValue::List(vec![value]);
    }

    value
}

static ARGINFO_MIXED: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Mixed, 1),
    ArgInfo::required(c"value".as_ptr(), NativeType::Mixed),
];

static ARGINFO_STRING: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"value".as_ptr(), NativeType::String),
];

static ARGINFO_INT: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"value".as_ptr(), NativeType::Mixed),
];

// Takes nothing, so it requires nothing. Before the row-0 count was explicit
// this declared one required argument, and PHP would have refused the very
// call the example demonstrates.
static ARGINFO_ARRAY_RETURN: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::Array, 0)];

macro_rules! entry {
    ($name:expr, $handler:expr, $arginfo:expr) => {
        // SAFETY: function names and arginfo point to immutable static data, and
        // handlers use PHP's native function calling convention.
        unsafe {
            Function::new_unchecked(
                $name.as_ptr(),
                $handler,
                $arginfo.as_ptr().cast::<c_void>(),
                ($arginfo.len() - 1) as u32,
            )
        }
    };
}

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 5] = [
        entry!(c"ripht_bridge_echo", zif_ripht_bridge_echo, ARGINFO_MIXED),
        entry!(c"ripht_bridge_nul", zif_ripht_bridge_nul, ARGINFO_STRING),
        entry!(
            c"ripht_bridge_expect_int",
            zif_ripht_bridge_expect_int,
            ARGINFO_INT
        ),
        entry!(
            c"ripht_bridge_panic",
            zif_ripht_bridge_panic,
            ARGINFO_ARRAY_RETURN
        ),
        entry!(
            c"ripht_bridge_deep",
            zif_ripht_bridge_deep,
            ARGINFO_ARRAY_RETURN
        ),
    ];

    &FUNCTIONS
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    RiphtSapi::configure(
        SapiConfig::new()
            .sapi_name("cli")
            .native_functions(native_functions()),
    )?;

    let script_path = std::env::temp_dir()
        .join(format!("ripht-native-bridge-{}.php", std::process::id()));
    std::fs::write(
        &script_path,
        r#"<?php
$nul = "a\0b";
$echoed = ripht_bridge_echo($nul);

echo json_encode([
    'echo' => ripht_bridge_echo(['text' => 'ok', 'items' => [1, true, null]]),
    'nul' => ripht_bridge_nul($nul),
    'nulEchoLen' => strlen($echoed),
    'nulEchoHex' => bin2hex($echoed),
    'wrong' => ripht_bridge_expect_int('not-int'),
    'panic' => ripht_bridge_panic(),
    'deep' => ripht_bridge_deep(),
], JSON_THROW_ON_ERROR);
"#,
    )?;

    let previous_panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));

    let result =
        RiphtSapi::instance().execute(WebRequest::get().build(&script_path)?);

    std::panic::set_hook(previous_panic_hook);

    let result = result?;
    let body = result.body_string();

    std::fs::remove_file(script_path).ok();

    let value: serde_json::Value = serde_json::from_str(&body)?;

    assert_eq!(value["echo"]["text"], "ok");
    assert_eq!(value["echo"]["items"][0], 1);
    assert_eq!(value["echo"]["items"][1], true);
    assert!(value["echo"]["items"][2].is_null());
    assert_eq!(value["nul"]["len"], 3);
    assert_eq!(value["nul"]["contains_nul"], true);
    assert_eq!(value["nulEchoLen"], 3);
    assert_eq!(value["nulEchoHex"], "610062");
    assert_eq!(value["wrong"]["error"], "int fallback");
    assert_eq!(value["panic"]["error"], "panic fallback");
    assert_eq!(value["deep"]["error"], "deep fallback");

    println!("native bridge ok");

    Ok(())
}
