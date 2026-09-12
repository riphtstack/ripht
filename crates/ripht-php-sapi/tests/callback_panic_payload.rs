//! A caught SAPI callback panic never drops untrusted payload code across C.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::{ExecutionHooks, RiphtSapi, WebRequest};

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

fn php_script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

#[test]
fn recursively_panicking_callback_payload_is_abandoned_and_php_continues() {
    PAYLOAD_DROPS.store(0, Ordering::Relaxed);

    let php = RiphtSapi::instance();
    let request = WebRequest::get()
        .build(php_script("sink_events.php"))
        .expect("valid flush request");
    let result = php
        .execute_with_hooks(request, RecursivePanicHooks)
        .expect("PHP execution after callback panic");

    assert_eq!(result.body(), b"alphaomega");
    assert_eq!(result.callback_panics(), &["ripht_sapi_flush"]);
    assert_eq!(PAYLOAD_DROPS.load(Ordering::Relaxed), 0);

    let recovery = WebRequest::get()
        .build(php_script("hello.php"))
        .expect("valid recovery request");
    let recovery = php
        .execute(recovery)
        .expect("PHP recovery execution");

    assert!(
        recovery
            .body_string()
            .contains("Hello")
    );
    assert!(
        recovery
            .callback_panics()
            .is_empty()
    );
}
