//! Who can change INI and trace settings while a script runs.
//!
//! A setting changed from another thread would race the script's own reads, so
//! it is refused. Host code PHP calls, such as a sink, changes it between two
//! steps of the script.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ripht_php_sapi::{
    Engine, SapiError, TraceError, TracePatterns, WebRequest,
};

#[test]
fn a_sink_changes_a_setting_for_the_script_it_serves() {
    let directory = tempfile::tempdir().expect("script directory");
    let script = directory
        .path()
        .join("index.php");
    std::fs::write(&script, "<?php echo 'before '; echo ini_get('precision');")
        .expect("write the script");
    let changes = Rc::new(RefCell::new(Vec::new()));
    let output = Rc::new(RefCell::new(String::new()));

    let result = Engine::execute_streaming(
        WebRequest::get()
            .build(&script)
            .expect("a request"),
        {
            let changes = Rc::clone(&changes);
            let output = Rc::clone(&output);
            move |bytes| {
                changes
                    .borrow_mut()
                    .push(Engine::set_ini("precision", "5"));
                output
                    .borrow_mut()
                    .push_str(&String::from_utf8_lossy(bytes));
            }
        },
    )
    .expect("the request runs");

    assert_eq!(result.exit_status(), 0);
    assert!(
        changes
            .borrow()
            .iter()
            .all(Result::is_ok),
        "{changes:?}"
    );
    assert_eq!(*output.borrow(), "before 5");
}

#[test]
fn another_thread_cannot_change_settings_while_a_script_runs() {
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
