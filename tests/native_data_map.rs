//! Exact `stdClass` data maps stay distinct from PHP arrays at the native edge.

use std::os::raw::c_void;
use std::path::PathBuf;

use ripht_php_sapi::native::{
    ArgInfo, Call, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{native, CliRequest, RiphtSapi, SapiConfig};

unsafe extern "C" fn zif_ripht_make_data_map(
    _execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplied `return_value` for this active native call;
    // `respond_with_value` contains Rust panics before returning to PHP.
    unsafe {
        native::respond_with_value(return_value, PhpValue::Null, || {
            Ok(PhpValue::Map(vec![
                (b"first".to_vec(), PhpValue::Int(1)),
                (b"a\0b".to_vec(), PhpValue::string(b"binary")),
                (b"empty".to_vec(), PhpValue::Map(Vec::new())),
                (
                    b"sequence".to_vec(),
                    PhpValue::List(vec![PhpValue::Int(2), PhpValue::Int(3)]),
                ),
                (
                    b"array".to_vec(),
                    PhpValue::assoc([("key", PhpValue::string(b"value"))]),
                ),
            ]))
        });
    }
}

unsafe extern "C" fn zif_ripht_roundtrip_data_value(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplied both pointers for this active native call;
    // neither pointer nor any borrowed zval survives the callback.
    unsafe {
        native::respond_with_value(return_value, PhpValue::Null, || {
            let call = Call::try_from_execute_data(execute_data)?;
            call.expect_argc(1)?;
            call.arg_value(1)?
                .owned_value()
        });
    }
}

static ARGINFO_MAKE: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::Mixed, 0)];

static ARGINFO_ROUNDTRIP: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Mixed, 1),
    ArgInfo::required(c"value".as_ptr(), NativeType::Mixed),
];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 2] = [
        // SAFETY: names and arginfo are immutable process-lifetime data, and
        // the handlers use PHP's calling convention with panic containment.
        unsafe {
            Function::new_unchecked(
                c"ripht_make_data_map".as_ptr(),
                zif_ripht_make_data_map,
                ARGINFO_MAKE
                    .as_ptr()
                    .cast::<c_void>(),
                (ARGINFO_MAKE.len() - 1) as u32,
            )
        },
        // SAFETY: same lifetime and handler invariants as the entry above.
        unsafe {
            Function::new_unchecked(
                c"ripht_roundtrip_data_value".as_ptr(),
                zif_ripht_roundtrip_data_value,
                ARGINFO_ROUNDTRIP
                    .as_ptr()
                    .cast::<c_void>(),
                (ARGINFO_ROUNDTRIP.len() - 1) as u32,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn exact_stdclass_maps_roundtrip_and_unsupported_values_are_refused() {
    RiphtSapi::configure(
        SapiConfig::new().native_functions(native_functions()),
    )
    .expect("configure must precede the first instance() in this binary");

    let php = RiphtSapi::try_instance().expect("engine failed to start");
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/native_data_map.php");
    let exec = CliRequest::new()
        .build(&script_path)
        .expect("failed to build CLI request");

    let result = php
        .execute(exec)
        .expect("native_data_map.php execution failed");
    assert_eq!(result.status_code(), 200);

    let body = result.body_string();
    let parsed: serde_json::Value = serde_json::from_str(body.trim())
        .unwrap_or_else(|error| {
            panic!("native_data_map.php did not emit JSON ({error}): {body}")
        });
    let checks = parsed
        .as_object()
        .unwrap_or_else(|| {
            panic!("native_data_map.php emitted no result map: {body}")
        });

    let failed = checks
        .iter()
        .filter_map(|(name, passed)| (passed != true).then_some(name.as_str()))
        .collect::<Vec<_>>();

    assert_eq!(checks.len(), 22, "unexpected proof surface: {body}");
    assert!(failed.is_empty(), "failed checks {failed:?}: {body}");
}
