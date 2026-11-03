//! A native finishes the response through `Call::finish_current_request`.
//!
//! The first call ends the output buffers, sends the headers, and finishes the
//! response with `true`; the script keeps running, its later output is not
//! delivered, and a second call returns `false`.

use std::ffi::c_void;

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{RiphtSapi, SapiConfig, WebRequest};

static RETURNS_BOOL: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Bool, 0)];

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

fn functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo are process-lifetime statics, and the
        // handler uses the PHP native ABI with its own failure path.
        unsafe {
            Function::new_unchecked(
                c"ripht_finish".as_ptr(),
                zif_ripht_finish,
                RETURNS_BOOL.as_ptr().cast(),
                0,
            )
        },
    ];
    &FUNCTIONS
}

#[test]
fn a_native_finishes_the_response_once_while_the_script_runs_on() {
    native::configure(SapiConfig::new(), functions())
        .expect("configure precedes start");
    RiphtSapi::start().expect("the engine starts");

    let directory = std::env::temp_dir()
        .join(format!("ripht-native-finish-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let returns = directory.join("returns.json");
    let script = directory.join("index.php");
    std::fs::write(
        &script,
        format!(
            "<?php header('X-Finished: yes'); ob_start(); echo 'buffered'; \
             $first = ripht_finish(); echo 'after'; $second = ripht_finish(); \
             file_put_contents({returns:?}, json_encode([$first, $second]));"
        ),
    )
    .unwrap();

    let result = RiphtSapi::execute(
        WebRequest::get()
            .build(&script)
            .unwrap(),
    )
    .expect("the request runs");
    let recorded = std::fs::read_to_string(&returns);
    let _ = std::fs::remove_dir_all(&directory);

    assert_eq!(result.body_string(), "buffered");
    assert_eq!(result.header_val("X-Finished"), Some("yes"));
    assert_eq!(recorded.unwrap(), "[true,false]");
}
