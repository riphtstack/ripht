//! The SAPI's INI defaults sit below php.ini: a php.ini value wins over
//! them, and a default applies where php.ini says nothing.
//!
//! Its own binary: configuration happens once per process.

use ripht_php_sapi::{RiphtSapi, SapiConfig, WebRequest};

#[test]
fn php_ini_wins_over_the_sapi_defaults() {
    let directory = tempfile::Builder::new()
        .prefix("ripht-ini-defaults-")
        .tempdir()
        .unwrap();
    let ini = directory
        .path()
        .join("php.ini");
    std::fs::write(&ini, "variables_order=GPCS\nexpose_php=1\n").unwrap();
    let script = directory
        .path()
        .join("index.php");
    std::fs::write(
        &script,
        "<?php echo ini_get('variables_order'), '|', ini_get('expose_php'), '|', \
         ini_get('request_order'), '|', ini_get('precision');",
    )
    .unwrap();

    RiphtSapi::configure(
        SapiConfig::new()
            .ini_path(ini.to_str().unwrap())
            .ini_default("precision", "5"),
    )
    .expect("configure precedes start");
    RiphtSapi::start().expect("the engine starts");
    let result = RiphtSapi::execute(
        WebRequest::get()
            .build(&script)
            .unwrap(),
    )
    .expect("the request runs");

    assert_eq!(result.body_string(), "GPCS|1|GP|5");
}
