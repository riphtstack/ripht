//! A configured `error_reporting` wins over the engine's INI default.
//!
//! Its own test binary: `SapiConfig` must precede the first `start()`, and PHP
//! boots once per process.
//!
//! The engine gives `error_reporting` a default below php.ini so that a fiber
//! does not start with a level of 0. A host that sets the entry keeps its own
//! level, inside fibers as well as outside them.

use std::path::PathBuf;

use ripht_php_sapi::{CliRequest, Engine, SapiConfig};

/// `E_ALL & ~E_USER_WARNING`: the fiber's `trigger_error` warning is masked
/// and its compile fatal is not.
const ALL_BUT_USER_WARNING: &str = "30207";

#[test]
fn a_configured_error_reporting_applies_inside_fibers() {
    Engine::configure(
        SapiConfig::new()
            .ignore_php_ini(true)
            .ini_entry("error_reporting", ALL_BUT_USER_WARNING),
    )
    .expect("configure must precede the first start() in this binary");

    // One component per join: PHP prints Windows paths with `\`.
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("php_scripts")
        .join("fiber_errors.php");
    let script = script_path.to_string_lossy();
    let exec = CliRequest::new()
        .build(&script_path)
        .expect("failed to build CLI request");
    let result =
        Engine::execute(exec).expect("fiber_errors.php execution failed");
    let body = result.text();

    assert!(
        body.starts_with(&format!(
            "outside={ALL_BUT_USER_WARNING}\ninside={ALL_BUT_USER_WARNING}\n"
        )),
        "{body}"
    );
    assert!(!body.contains("fiber warning"), "{body}");
    assert!(
        body.contains(&format!(
            "Class RiphtFiberChild cannot extend final class RiphtFiberFinal \
             in {script}(15) : eval()'d code on line 1"
        )),
        "{body}"
    );
    assert_eq!(result.exit_status(), 255, "{body}");
}
