//! Registering and executing a Rust native function from PHP.
//!
//! Run: `cargo run --example native_function`

use std::os::raw::c_void;

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{Engine, SapiConfig, WebRequest, native};

unsafe extern "C" fn zif_ripht_content_hash(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke_throwing` validates them and contains all Rust panics.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            let Some(value) = call.arg_string(1) else {
                return Ok(PhpValue::Null);
            };

            let hash =
                value
                    .iter()
                    .fold(0xcbf29ce484222325_u64, |hash, byte| {
                        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                    });
            let encoded = format!("{hash:016x}");

            Ok(PhpValue::string(encoded.into_bytes()))
        })
    };
}

static ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"value".as_ptr(), NativeType::String),
];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: function names and arginfo point to immutable static data, and
        // the handler uses PHP's native function calling convention.
        unsafe {
            Function::new_unchecked(
                c"ripht_content_hash".as_ptr(),
                zif_ripht_content_hash,
                ARGINFO.as_ptr() as *const c_void,
                1,
            )
        },
    ];

    &FUNCTIONS
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::Registrations::new()
        .functions(native_functions())
        .configure(SapiConfig::new())?;

    let directory = tempfile::tempdir()?;
    let script_path = directory
        .path()
        .join("hash.php");
    std::fs::write(
        &script_path,
        "<?php echo ripht_content_hash('native php bridge');",
    )?;

    let result = Engine::execute(WebRequest::get().build(&script_path)?)?;

    println!("The Rust computed hash is: {}", result.text());

    if result.text() != "4d16e7b6f7c5908f" {
        return Err("PHP received an unexpected hash".into());
    }

    Ok(())
}
