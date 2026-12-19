//! However a request ends, it leaves nothing open for the next request on the
//! same engine.
//!
//! `request_end_hold.php` opens a SQLite write transaction, a persistent PDO
//! transaction, an `flock`, a temp file, a TCP connection to a listener this
//! test owns, two output buffers, a shutdown function and a destructor, then
//! ends one way. `request_end_probe.php` runs next and reports what it can
//! take. The shutdown function runs on every end and the destructor on every
//! end but the two fatal errors that bail out, a function redeclared at run
//! time and the memory limit, which mark every object destructed; PHP's
//! built-in server and php-fpm do the same. Calling an undefined function
//! throws an `Error`, so it ends like an uncaught exception. A deadline and a host
//! cancel stop delivery, not the script, so it runs to its end.

#![cfg(unix)]

use std::fs;
use std::io::{ErrorKind, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ripht_php_sapi::{
    AbortReason, BufferedResponseSink, Engine, ExecutionControl,
    ExecutionOptions, ExecutionReport, WebRequest,
};
use serde_json::Value;

const CYCLES: usize = 50;
const MARKERS: [&str; 4] = ["shutdown", "destructor", "ready", "release"];

const ENDS: [&str; 9] = [
    "normal",
    "exit",
    "exception",
    "fatal",
    "redeclare",
    "memory",
    "deadline",
    "cancel",
    "finish",
];

fn script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

fn hold(end: &'static str, dir: &Path, port: u16) -> ExecutionReport {
    let ctx = WebRequest::get()
        .uri(format!(
            "/request_end_hold.php?end={end}&dir={}&port={port}",
            dir.display()
        ))
        .build(script("request_end_hold.php"))
        .expect("hold request");
    let control = Arc::new(ExecutionControl::default());
    let mut options = ExecutionOptions::default().control(Arc::clone(&control));
    let deadline = Instant::now() + Duration::from_millis(50);

    if end == "deadline" {
        options = options.deadline(deadline);
    }

    let release = matches!(end, "deadline" | "cancel").then(|| {
        let dir = dir.to_path_buf();
        thread::spawn(move || {
            wait_for(&dir.join("ready"));
            if end == "cancel" {
                control.cancel();
            }
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            fs::write(dir.join("release"), "").expect("release marker");
        })
    });

    let report = Engine::execute_with_sink_and_options(
        ctx,
        BufferedResponseSink::with_capacity(0),
        options,
    )
    .expect("hold executes");

    if let Some(release) = release {
        release
            .join()
            .expect("release thread");
    }

    report
}

fn probe(dir: &Path) -> Value {
    let ctx = WebRequest::get()
        .uri(format!("/request_end_probe.php?dir={}", dir.display()))
        .build(script("request_end_probe.php"))
        .expect("probe request");
    let result = Engine::execute(ctx).expect("probe executes");

    serde_json::from_slice(result.body()).unwrap_or_else(|error| {
        panic!(
            "probe body is not JSON ({error}): {}",
            String::from_utf8_lossy(result.body())
        )
    })
}

fn wait_for(path: &Path) {
    let until = Instant::now() + Duration::from_secs(10);

    while !path.exists() {
        assert!(Instant::now() < until, "{} never appeared", path.display());
        thread::sleep(Duration::from_millis(1));
    }
}

fn open_descriptors() -> usize {
    fs::read_dir("/dev/fd")
        .expect("/dev/fd")
        .count()
}

fn assert_socket_closed(listener: &TcpListener) {
    let until = Instant::now() + Duration::from_secs(5);
    let mut connection = loop {
        match listener.accept() {
            Ok((connection, _)) => break connection,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < until, "the hold never connected");
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("accepting the hold's socket failed: {error}"),
        }
    };
    connection
        .set_nonblocking(false)
        .expect("blocking connection");
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");

    let mut byte = [0_u8; 1];
    match connection.read(&mut byte) {
        Ok(0) => {}
        Ok(_) => panic!("the hold wrote to its socket"),
        Err(error) if error.kind() == ErrorKind::WouldBlock => {
            panic!("the hold's socket is still open")
        }
        Err(error) => panic!("reading the hold's socket failed: {error}"),
    }
}

/// Proves the hold ended the way its name says.
fn assert_hold_ended(end: &str, report: &ExecutionReport) {
    let error = match end {
        "exception" => Some("Uncaught RuntimeException"),
        "fatal" => Some("Call to undefined function"),
        "redeclare" => Some("Cannot redeclare function"),
        "memory" => Some("Allowed memory size"),
        _ => None,
    };
    let abort_reason = match end {
        "deadline" => Some(AbortReason::DeadlineExceeded),
        "cancel" => Some(AbortReason::HostAbort),
        _ => None,
    };
    let context = format!("{end}: {report:?}");

    assert_eq!(
        report.exit_status,
        if error.is_some() { 255 } else { 0 },
        "{context}"
    );
    assert!(
        error.is_none_or(|error| report
            .messages
            .iter()
            .any(|message| message
                .message
                .contains(error))),
        "{context}"
    );
    if error.is_some() {
        assert_eq!(report.status_code, 500, "{context}");
    }
    assert_eq!(report.abort_reason, abort_reason, "{context}");
    assert_eq!(report.finalized_early, end == "finish", "{context}");
}

#[test]
fn no_request_end_leaves_a_resource_for_the_next_request() {
    Engine::start().expect("engine starts");
    let work = tempfile::tempdir().expect("work directory");
    let dir = work.path();
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let port = listener
        .local_addr()
        .expect("listener address")
        .port();

    for end in ENDS {
        let mut descriptors = None;

        for cycle in 0..CYCLES {
            for marker in MARKERS {
                let _ = fs::remove_file(dir.join(marker));
            }

            let report = hold(end, dir, port);
            assert_hold_ended(end, &report);
            assert_socket_closed(&listener);
            let state = probe(dir);
            let context = format!("{end} cycle {cycle}: {state}");
            let runs_destructors = !matches!(end, "memory" | "redeclare");

            assert_eq!(state["write_lock"], "free", "{context}");
            assert_eq!(state["cedar_rows"], 0, "{context}");
            assert_eq!(state["flock"], true, "{context}");
            assert_eq!(state["persistent_in_transaction"], false, "{context}");
            assert_eq!(state["persistent_reused"], true, "{context}");
            assert_eq!(state["pine_rows"], 0, "{context}");
            assert_eq!(state["output_buffers"], 0, "{context}");
            assert!(dir.join("shutdown").exists(), "{context}");
            assert_eq!(
                dir.join("destructor")
                    .exists(),
                runs_destructors,
                "{context}"
            );
            let open = open_descriptors();
            assert_eq!(*descriptors.get_or_insert(open), open, "{context}");
        }
    }

    Engine::shutdown();
}
