//! Engine boot with the function tracer's capability requested.
//!
//! This needs its own test binary. PHP boots once per process and cannot
//! restart, and `RiphtSapi::configure` is refused once `instance()` has run —
//! so a capability that must be decided *before* `php_module_startup` can only
//! be exercised in a binary that boots nowhere else. `tests/sapi.rs` boots with
//! defaults, which is exactly the off-path this file is the counterpart to.

use std::path::PathBuf;

use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

fn php_script_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

/// Booting with tracing requested succeeds, which is itself the proof.
///
/// A module can be refused without `php_module_startup` reporting failure, and
/// the only symptom would be a tracer that silently never records. Startup
/// therefore compares the requested capability against what actually
/// registered and fails with `InitializationFailed` when they disagree — so a
/// successful boot here means `zend_observer_fcall_register` genuinely ran
/// inside MINIT. There is no weaker reading of this passing.
#[test]
fn engine_boots_with_function_tracing_requested() {
    RiphtSapi::configure(SapiConfig::new().function_tracing(true))
        .expect("configure must precede the first instance() in this binary");

    let php = RiphtSapi::try_instance()
        .expect("engine failed to start with function tracing requested");

    // The registered-but-selecting-nothing path has to be indistinguishable
    // from an ordinary run. Nothing is selected yet, so every call declines in
    // the init handler and no handler is ever installed.
    let script_path = php_script_path("basic.php");
    let exec = CliRequest::new()
        .build(&script_path)
        .expect("failed to build CLI request");

    let result = php
        .execute(exec)
        .expect("basic.php execution failed under a registered observer");

    assert_eq!(result.status_code(), 200);
    assert!(
        !result
            .body_string()
            .is_empty(),
        "a registered observer must not change what the script produces"
    );
}
