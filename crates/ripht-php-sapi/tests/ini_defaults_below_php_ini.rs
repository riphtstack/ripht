//! The SAPI's INI defaults sit below php.ini: a php.ini value wins over
//! them, and a default applies where php.ini says nothing.
//!
//! Its own binary: configuration happens once per process.

use ripht_php_sapi::{RiphtSapi, SapiConfig, WebRequest};

#[test]
fn php_ini_wins_over_the_sapi_defaults() {
    let directory = std::env::temp_dir()
        .join(format!("ripht-ini-defaults-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let ini = directory.join("php.ini");
    std::fs::write(&ini, "variables_order=GPCS\nexpose_php=1\n").unwrap();
    let script = directory.join("index.php");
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
    let _ = std::fs::remove_dir_all(&directory);

    assert_eq!(result.body_string(), "GPCS|1|GP|5");
}
