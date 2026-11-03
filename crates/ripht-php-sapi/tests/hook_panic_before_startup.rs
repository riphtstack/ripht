//! A hook that panics before PHP's request startup leaves the engine usable.
//!
//! The request never started, so its teardown must not run PHP's request
//! shutdown.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use ripht_php_sapi::{ExecutionHooks, RiphtSapi, WebRequest};

struct PanicsBeforeStartup;

impl ExecutionHooks for PanicsBeforeStartup {
    fn on_request_starting(&mut self) {
        panic!("hook panicked before request startup");
    }
}

#[test]
fn a_panic_before_request_startup_skips_request_shutdown() {
    RiphtSapi::start().expect("the engine starts");
    let hello = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php");

    let panicked = catch_unwind(AssertUnwindSafe(|| {
        RiphtSapi::execute_with_hooks(
            WebRequest::get()
                .build(&hello)
                .unwrap(),
            PanicsBeforeStartup,
        )
    }));
    assert!(panicked.is_err(), "the hook's panic reaches the caller");

    for _ in 0..3 {
        let result = RiphtSapi::execute(
            WebRequest::get()
                .build(&hello)
                .unwrap(),
        )
        .expect("a later request runs");
        assert_eq!(result.status_code(), 200);
        assert!(
            result
                .body_string()
                .contains("Hello"),
            "{}",
            result.body_string()
        );
    }
}
