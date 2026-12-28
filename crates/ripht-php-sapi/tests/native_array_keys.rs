//! Array keys cross between Rust and PHP as the keys PHP itself uses.
//!
//! Its own test binary: natives are configured before the engine starts.

use ripht_php_sapi::native::{
    ArgInfo, NativeType, OwnedFunction, PhpValue, Registrations,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig};

static NO_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Array, 0)];

const SCRIPT: &str = r#"<?php
$made = make_array();
echo json_encode([
    'integer strings are read by index' =>
        isset($made['42'], $made['-7']) && $made[42] === 'a' && $made[-7] === 'b',
    'other strings stay strings' => array_slice(array_keys($made), 2) === ['042', '-0', '1.0', ' 1', ''],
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
    Registrations::new()
        .owned_functions(vec![make_array])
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
        r#"{"integer strings are read by index":true,"other strings stay strings":true}"#
    );
}
