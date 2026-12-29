//! A `tracing` subscriber that changes a setting while PHP logs a message.
#![cfg(feature = "tracing")]

use std::sync::atomic::{AtomicBool, Ordering};

use ripht_php_sapi::{Engine, WebRequest};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

/// Sets a time zone PHP does not know at the first message PHP logs, whose
/// warning runs the script's error handler.
struct ChangesASetting {
    changed: AtomicBool,
}

impl<S: Subscriber> Layer<S> for ChangesASetting {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        if event
            .metadata()
            .target()
            .ends_with("callbacks")
            && !self
                .changed
                .swap(true, Ordering::Relaxed)
        {
            Engine::set_ini("date.timezone", "Nowhere/Land")
                .expect_err("PHP does not know the time zone");
        }
    }
}

#[test]
fn a_fatal_error_a_subscriber_causes_ends_the_script_at_that_message() {
    let directory = tempfile::tempdir().expect("script directory");
    let script = directory
        .path()
        .join("index.php");
    std::fs::write(
        &script,
        "<?php
        set_error_handler(function () { eval('function strlen() {}'); });
        register_shutdown_function(function () { error_log('later'); });
        error_log('logged');
        file_put_contents(__DIR__ . '/after', 'the script went on');",
    )
    .expect("write the script");
    Engine::start().expect("the engine starts");
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(ChangesASetting {
            changed: AtomicBool::new(false),
        }),
    )
    .expect("the only subscriber");
    let request = || {
        WebRequest::get()
            .build(&script)
            .expect("a request")
    };

    let result = Engine::execute(request()).expect("the request returns");

    assert_eq!(result.exit_status(), 255);
    assert!(
        !directory
            .path()
            .join("after")
            .exists(),
        "the script went on after its fatal error"
    );
    assert_eq!(
        result
            .messages()
            .map(|message| message.message.as_ref())
            .collect::<Vec<&str>>(),
        ["logged", "later"]
    );
    assert_eq!(
        Engine::execute(request())
            .expect("the engine serves another request")
            .exit_status(),
        0
    );
}
