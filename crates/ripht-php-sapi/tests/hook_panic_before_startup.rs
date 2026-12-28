//! A hook that panics before PHP's request startup leaves the engine usable.
//!
//! The request never started, so its teardown must not run PHP's request
//! shutdown.

mod support;

use std::panic::{AssertUnwindSafe, catch_unwind};

use ripht_php_sapi::{Engine, ExecutionHooks, WebRequest};
use support::php_script_path;

struct PanicsBeforeStartup;

impl ExecutionHooks for PanicsBeforeStartup {
    fn on_request_starting(&mut self) {
        panic!("hook panicked before request startup");
    }
}

#[test]
fn a_panic_before_request_startup_skips_request_shutdown() {
    Engine::start().expect("the engine starts");
    let hello = php_script_path("hello.php");

    let panicked = catch_unwind(AssertUnwindSafe(|| {
        Engine::execute_with_hooks(
            WebRequest::get()
                .build(&hello)
                .unwrap(),
            PanicsBeforeStartup,
        )
    }));
    assert!(panicked.is_err(), "the hook's panic reaches the caller");

    for _ in 0..3 {
        let result = Engine::execute(
            WebRequest::get()
                .build(&hello)
                .unwrap(),
        )
        .expect("a later request runs");
        assert_eq!(result.status(), 200);
        assert!(
            result
                .text()
                .contains("Hello"),
            "{}",
            result.text()
        );
    }
}
