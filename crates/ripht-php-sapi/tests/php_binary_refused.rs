//! A location PHP refuses, here a file that does not run, leaves `PHP_BINARY`
//! empty, as PHP does; Ripht publishes only a location PHP accepted.
//!
//! Its own binary: configuration happens once per process.

#![cfg(unix)]

use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

#[test]
fn php_binary_stays_empty_for_a_location_that_does_not_run() {
    let directory = std::env::temp_dir()
        .join(format!("ripht-php-binary-refused-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let location = directory.join("php");
    std::fs::write(&location, "not a program").unwrap();

    RiphtSapi::configure(
        SapiConfig::new().executable_location(location.to_str().unwrap()),
    )
    .expect("configure precedes start");
    RiphtSapi::start().expect("the engine starts");
    let result = RiphtSapi::execute_cli(
        CliRequest::new().build_inline(r#"var_dump(PHP_BINARY);"#),
    )
    .expect("the request runs");
    let _ = std::fs::remove_dir_all(&directory);

    assert_eq!(result.body_string(), "string(0) \"\"\n");
}
