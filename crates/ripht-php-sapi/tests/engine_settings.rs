//! INI and trace settings cannot change under a running script.
//!
//! A setting changed from another thread while PHP runs would race the
//! script's own reads; each setter claims the engine and is refused instead.

use std::time::{Duration, Instant};

use ripht_php_sapi::{
    RiphtSapi, SapiError, TraceError, TracePatterns, WebRequest,
};

#[test]
fn settings_are_refused_while_a_script_runs() {
    RiphtSapi::start().expect("the engine starts");
    let directory = std::env::temp_dir()
        .join(format!("ripht-settings-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let running = directory.join("running");
    let release = directory.join("release");
    let script = directory.join("spin.php");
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
            RiphtSapi::execute(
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

    let set = RiphtSapi::set_ini("precision", "3");
    let get = RiphtSapi::get_ini("precision");
    let trace = RiphtSapi::set_trace_patterns(&TracePatterns::new());
    let cleared = RiphtSapi::clear_trace_patterns();
    let enabled = RiphtSapi::set_trace_enabled(false);
    std::fs::write(&release, b"").unwrap();
    let result = worker
        .join()
        .unwrap()
        .expect("the script completes");
    let _ = std::fs::remove_dir_all(&directory);

    assert!(matches!(set, Err(SapiError::WrongThread)), "{set:?}");
    assert_eq!(get, None);
    for refused in [trace, cleared, enabled] {
        assert!(
            matches!(refused, Err(TraceError::Engine(SapiError::WrongThread))),
            "{refused:?}"
        );
    }
    assert_eq!(
        result.body_string(),
        "14",
        "the script's precision was changed"
    );

    RiphtSapi::set_ini("precision", "3")
        .expect("a setting between requests applies");
    assert_eq!(RiphtSapi::get_ini("precision").as_deref(), Some("3"));
}
