//! INI and trace settings cannot change under a running script.
//!
//! A setting changed from another thread while PHP runs would race the
//! script's own reads; each setter claims the engine and is refused instead.

use std::time::{Duration, Instant};

use ripht_php_sapi::{
    Engine, SapiError, TraceError, TracePatterns, WebRequest,
};

#[test]
fn settings_are_refused_while_a_script_runs() {
    Engine::start().expect("the engine starts");
    let directory = tempfile::Builder::new()
        .prefix("ripht-settings-")
        .tempdir()
        .unwrap();
    let running = directory
        .path()
        .join("running");
    let release = directory
        .path()
        .join("release");
    let script = directory
        .path()
        .join("spin.php");
    std::fs::write(
        &script,
        format!(
            "<?php touch({running:?}); $deadline = microtime(true) + 10; \
             while (!file_exists({release:?}) && microtime(true) < $deadline) {{ usleep(1000); }} \
             echo ini_get('precision');"
        ),
    )
    .unwrap();

    let worker = std::thread::spawn({
        let script = script.clone();
        move || {
            Engine::execute(
                WebRequest::get()
                    .build(&script)
                    .unwrap(),
            )
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !running.exists() {
        assert!(Instant::now() < deadline, "the script never started");
        std::thread::sleep(Duration::from_millis(1));
    }

    let set = Engine::set_ini("precision", "3");
    let get = Engine::get_ini("precision");
    let trace = Engine::set_trace_patterns(&TracePatterns::new());
    let cleared = Engine::clear_trace_patterns();
    let enabled = Engine::set_trace_enabled(false);
    std::fs::write(&release, b"").unwrap();
    let result = worker
        .join()
        .unwrap()
        .expect("the script completes");

    assert!(matches!(set, Err(SapiError::WrongThread)), "{set:?}");
    assert_eq!(get, None);
    for refused in [trace, cleared, enabled] {
        assert!(
            matches!(refused, Err(TraceError::Engine(SapiError::WrongThread))),
            "{refused:?}"
        );
    }
    assert_eq!(result.text(), "14", "the script's precision was changed");

    Engine::set_ini("precision", "3")
        .expect("a setting between requests applies");
    assert_eq!(Engine::get_ini("precision").as_deref(), Some("3"));
}
