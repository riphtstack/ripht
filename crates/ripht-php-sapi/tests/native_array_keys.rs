//! Array keys cross between Rust and PHP as the keys PHP itself uses.
//!
//! Its own test binary: natives are configured before the engine starts.

use std::sync::{Arc, Mutex};

use ripht_php_sapi::native::{
    ArgInfo, NativeType, OwnedFunction, PhpKey, PhpValue, Registrations,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig};

static NO_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Array, 0)];

static ONE_ARRAY: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Null, 1),
    ArgInfo::required(c"values".as_ptr(), NativeType::Array),
];

const SCRIPT: &str = r#"<?php
read_array([-1 => 0, 5 => 0, PHP_INT_MIN => 0, 'k' => 0]);
$made = make_array();
$signed = make_signed_array();
echo json_encode([
    'integer strings are read by index' =>
        isset($made['42'], $made['-7']) && $made[42] === 'a' && $made[-7] === 'b',
    'other strings stay strings' => array_slice(array_keys($made), 2) === ['042', '-0', '1.0', ' 1', ''],
    'integer keys keep their sign' => $signed === [-1 => 'c', PHP_INT_MIN => 'd'],
]);
"#;

#[test]
fn array_keys_are_the_ones_php_uses() {
    // SAFETY: the table is a static whose only row comes from
    // `ArgInfo::return_type`.
    let make_array = unsafe {
        OwnedFunction::new(c"make_array", &NO_ARGS, 0, PhpValue::Null, |_| {
            Ok(PhpValue::assoc([
                ("42", PhpValue::from("a")),
                ("-7", PhpValue::from("b")),
                ("042", PhpValue::Null),
                ("-0", PhpValue::Null),
                ("1.0", PhpValue::Null),
                (" 1", PhpValue::Null),
                ("", PhpValue::Null),
            ]))
        })
    }
    .expect("make_array builds");
    // SAFETY: as above.
    let make_signed_array = unsafe {
        OwnedFunction::new(
            c"make_signed_array",
            &NO_ARGS,
            0,
            PhpValue::Null,
            |_| {
                Ok(PhpValue::assoc([
                    (-1, PhpValue::from("c")),
                    (i64::MIN, PhpValue::from("d")),
                ]))
            },
        )
    }
    .expect("make_signed_array builds");
    let keys = Arc::new(Mutex::new(Vec::new()));
    let read_keys = Arc::clone(&keys);
    // SAFETY: the table is a static whose first row comes from
    // `ArgInfo::return_type` and whose second comes from `ArgInfo::required`
    // with a static C-string literal name.
    let read_array = unsafe {
        OwnedFunction::new(
            c"read_array",
            &ONE_ARRAY,
            1,
            PhpValue::Null,
            move |call| {
                if let PhpValue::Array(entries) = call
                    .arg_value(1)?
                    .owned_value()?
                {
                    *read_keys.lock().unwrap() = entries
                        .into_iter()
                        .map(|(key, _)| key)
                        .collect();
                }

                Ok(PhpValue::Null)
            },
        )
    }
    .expect("read_array builds");
    Registrations::new()
        .owned_functions(vec![make_array, make_signed_array, read_array])
        .configure(SapiConfig::new())
        .expect("the engine has no configuration yet");
    let directory = tempfile::tempdir().unwrap();
    let script = directory
        .path()
        .join("keys.php");
    std::fs::write(&script, SCRIPT).unwrap();

    let result = Engine::execute(
        CliRequest::new()
            .build(&script)
            .unwrap(),
    )
    .expect("the script runs");

    assert_eq!(
        result.text(),
        concat!(
            r#"{"integer strings are read by index":true,"#,
            r#""other strings stay strings":true,"#,
            r#""integer keys keep their sign":true}"#
        )
    );
    assert_eq!(
        *keys.lock().unwrap(),
        [
            PhpKey::from(-1),
            PhpKey::from(5),
            PhpKey::from(i64::MIN),
            PhpKey::from("k"),
        ]
    );
}
