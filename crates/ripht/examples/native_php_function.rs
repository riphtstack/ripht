//! Register and execute a Rust native function from PHP through the facade.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --example native_php_function --features native`

use std::ffi::c_void;
use std::path::PathBuf;

use ripht::Engine;
use ripht::PhpValue;
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::execution::native::{self, ArgInfo, Function, NativeType, ReturnValue};
use ripht::execution::WebRequest;

unsafe extern "C" fn zif_ripht_content_hash(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` validates them and contains Rust panics.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            let Some(value) = call.arg_string(1) else {
                return Ok(PhpValue::Null);
            };

            let hash = value.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });

            Ok(PhpValue::string(format!("{hash:016x}").into_bytes()))
        })
    };
}

static ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"value".as_ptr(), NativeType::String),
];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo point to immutable static data, and the
        // handler uses PHP's native function calling convention.
        unsafe {
            Function::new_unchecked(
                c"ripht_content_hash".as_ptr(),
                zif_ripht_content_hash,
                ARGINFO.as_ptr().cast(),
                1,
            )
        },
    ];

    &FUNCTIONS
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::Registrations::new()
        .functions(native_functions())
        .configure(SapiConfig::new().sapi_name("cli"))?;

    let result = Engine::execute(WebRequest::get().build(example_script("native_function.php"))?)?;
    let body = result.text();

    println!("{body}");
    if result.exit_status() != 0 {
        return Err(format!("PHP exited with status {}", result.exit_status()).into());
    }
    if result.has_errors() {
        return Err("PHP emitted diagnostics".into());
    }
    if body != "4d16e7b6f7c5908f" {
        return Err("native PHP function returned an unexpected hash".into());
    }

    Ok(())
}

fn example_script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/php")
        .join(name)
}
