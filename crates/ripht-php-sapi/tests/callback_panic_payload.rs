//! A caught SAPI callback panic never drops untrusted payload code across C.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::{Engine, ExecutionHooks, WebRequest};
use support::php_script_path;

static PAYLOAD_DROPS: AtomicUsize = AtomicUsize::new(0);

struct RecursivePanicPayload;

impl Drop for RecursivePanicPayload {
    fn drop(&mut self) {
        PAYLOAD_DROPS.fetch_add(1, Ordering::Relaxed);
        std::panic::panic_any(RecursivePanicPayload);
    }
}

struct RecursivePanicHooks;

impl ExecutionHooks for RecursivePanicHooks {
    fn on_flush(&mut self) {
        std::panic::panic_any(RecursivePanicPayload);
    }
}

#[test]
fn recursively_panicking_callback_payload_is_abandoned_and_php_continues() {
    PAYLOAD_DROPS.store(0, Ordering::Relaxed);

    let request = WebRequest::get()
        .build(php_script_path("sink_events.php"))
        .expect("valid flush request");
    let result = Engine::execute_with_hooks(request, RecursivePanicHooks)
        .expect("PHP execution after callback panic");

    assert_eq!(result.body(), b"alphaomega");
    assert_eq!(result.callback_panics(), &["ripht_sapi_flush"]);
    assert_eq!(PAYLOAD_DROPS.load(Ordering::Relaxed), 0);

    let recovery = WebRequest::get()
        .build(php_script_path("hello.php"))
        .expect("valid recovery request");
    let recovery = Engine::execute(recovery).expect("PHP recovery execution");

    assert!(
        recovery
            .text()
            .contains("Hello")
    );
    assert!(
        recovery
            .callback_panics()
            .is_empty()
    );
}
