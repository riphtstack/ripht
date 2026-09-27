//! `set_ini` and `get_ini` require a started engine. This lives in its own test
//! binary on purpose: PHP boots once per process, so the assertions below have
//! to run before any `start()`, and no other test in the process may boot the
//! engine first. A single test keeps the pre-start state guaranteed.

use ripht_php_sapi::{RiphtSapi, SapiError};

#[test]
fn ini_access_before_start_is_refused() {
    // The engine is never started in this process: the associated INI functions
    // must refuse rather than reach Zend FFI against an uninitialized engine.
    let refused = RiphtSapi::set_ini("memory_limit", "256M");
    assert!(
        matches!(refused, Err(SapiError::NotInitialized)),
        "set_ini before start() must refuse with NotInitialized, got {refused:?}"
    );

    assert_eq!(
        RiphtSapi::get_ini("memory_limit"),
        None,
        "get_ini before start() must report None"
    );
}
