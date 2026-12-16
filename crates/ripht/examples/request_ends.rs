//! End one PHP request each way it can end while it holds a SQLite write
//! transaction, a persistent PDO transaction, an `flock`, a socket to a
//! listener this example owns, two output buffers, a shutdown function and a
//! destructor, then probe the same engine and print what the next request
//! finds. Exits non-zero when a value differs from what PHP defines.
//!
//! The shutdown function runs on every end. The destructor runs on every end
//! but the fatal errors that bail out of PHP, a function redeclared at run time
//! and the memory limit. A host cancel stops delivery, not the script, which
//! runs to its end.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features full --example request_ends`

use std::error::Error;
use std::io::{ErrorKind, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ripht::Engine;
use ripht::advanced::execution::{BufferedResponseSink, ExecutionControl, ExecutionOptions};
use ripht::execution::{AbortReason, ExecutionContext, ExecutionReport, WebRequest};
use serde_json::Value;

const DEADLINE: Duration = Duration::from_secs(30);
const MARKERS: [&str; 4] = ["shutdown", "destructor", "ready", "release"];
const ENDS: [&str; 6] = [
    "normal",
    "exit",
    "exception",
    "redeclare",
    "memory",
    "cancel",
];

fn main() -> Result<(), Box<dyn Error>> {
    let data = tempfile::tempdir()?;
    let dir = data.path();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();

    println!(
        "{:<10} {:<16} {:<11} {:<21} {:<14} {:<9} {:<13} destructor ran",
        "end",
        "write lock free",
        "flock free",
        "persistent PDO in tx",
        "socket closed",
        "ob level",
        "shutdown ran"
    );
    for end in ENDS {
        for marker in MARKERS {
            let _ = std::fs::remove_file(dir.join(marker));
        }

        let report = hold(end, dir, port)?;
        let socket_closed = socket_closed(&listener)?;
        let probe = probe(dir)?;
        let write_lock_free = probe["write_lock"] == "free";
        let flock_free = probe["flock"] == true;
        let persistent_in_transaction = probe["persistent_in_transaction"] == true;
        let shutdown_ran = dir.join("shutdown").exists();
        let destructor_ran = dir.join("destructor").exists();
        println!(
            "{end:<10} {:<16} {:<11} {:<21} {:<14} {:<9} {:<13} {}",
            yes(write_lock_free),
            yes(flock_free),
            yes(persistent_in_transaction),
            yes(socket_closed),
            probe["output_buffers"].to_string(),
            yes(shutdown_ran),
            yes(destructor_ran),
        );

        let context = format!("{end}: {probe} {report:?}");
        assert_ended(end, &report);
        assert!(write_lock_free, "{context}");
        assert!(flock_free, "{context}");
        assert!(!persistent_in_transaction, "{context}");
        assert!(socket_closed, "{context}");
        assert_eq!(probe["output_buffers"], 0, "{context}");
        assert!(shutdown_ran, "{context}");
        assert_eq!(
            destructor_ran,
            !matches!(end, "redeclare" | "memory"),
            "{context}"
        );
    }

    Ok(())
}

/// Runs `hold.php` to the named end. For `cancel`, a second thread cancels
/// the request once it holds everything, then lets the script finish.
fn hold(end: &'static str, dir: &Path, port: u16) -> Result<ExecutionReport, Box<dyn Error>> {
    let control = Arc::new(ExecutionControl::default());
    let options = ExecutionOptions::default().control(Arc::clone(&control));
    let canceller = (end == "cancel").then(|| {
        let dir = dir.to_path_buf();
        thread::spawn(move || -> Result<(), String> {
            wait_for(&dir.join("ready"))?;
            control.cancel();
            std::fs::write(dir.join("release"), "").map_err(|error| error.to_string())
        })
    });

    let target = format!("/hold.php?end={end}&dir={}&port={port}", dir.display());
    let report = Engine::execute_with_sink_and_options(
        request(&target, "hold.php")?,
        BufferedResponseSink::with_capacity(0),
        options,
    )?;
    if let Some(canceller) = canceller {
        canceller
            .join()
            .map_err(|_| "the cancelling thread panicked")??;
    }

    Ok(report)
}

/// Runs `probe.php` on the same engine and decodes what it found.
fn probe(dir: &Path) -> Result<Value, Box<dyn Error>> {
    let target = format!("/probe.php?dir={}", dir.display());
    let result = ripht::run(request(&target, "probe.php")?)?;

    serde_json::from_slice(result.body())
        .map_err(|error| format!("the probe is not JSON ({error}): {}", result.text()).into())
}

fn request(target: &str, script: &str) -> Result<ExecutionContext, Box<dyn Error>> {
    let public = app_root().join("public");

    Ok(WebRequest::get()
        .uri(target)
        .document_root(&public)
        .build(public.join(script))?)
}

/// Checks the hold ended the way its name says.
fn assert_ended(end: &str, report: &ExecutionReport) {
    let error = match end {
        "exception" => Some("Uncaught RuntimeException"),
        "redeclare" => Some("Cannot redeclare function"),
        "memory" => Some("Allowed memory size"),
        _ => None,
    };
    let reported = |error: &str| {
        report
            .messages
            .iter()
            .any(|message| message.message.contains(error))
    };

    assert_eq!(
        report.exit_status,
        if error.is_some() { 255 } else { 0 },
        "{end}: {report:?}"
    );
    assert!(error.is_none_or(reported), "{end}: {report:?}");
    assert_eq!(
        report.abort_reason,
        (end == "cancel").then_some(AbortReason::HostAbort),
        "{end}: {report:?}"
    );
}

/// Accepts the hold's connection and reports whether PHP closed it.
fn socket_closed(listener: &TcpListener) -> Result<bool, Box<dyn Error>> {
    let until = Instant::now() + DEADLINE;
    let mut connection = loop {
        match listener.accept() {
            Ok((connection, _)) => break connection,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < until => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(format!("the hold never connected: {error}").into()),
        }
    };
    connection.set_nonblocking(false)?;
    connection.set_read_timeout(Some(DEADLINE))?;

    let mut byte = [0_u8; 1];
    match connection.read(&mut byte) {
        Ok(read) => Ok(read == 0),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn wait_for(path: &Path) -> Result<(), String> {
    let until = Instant::now() + DEADLINE;
    while !path.exists() {
        if Instant::now() > until {
            return Err(format!("{} never appeared", path.display()));
        }
        thread::sleep(Duration::from_millis(1));
    }

    Ok(())
}

fn app_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/php/request_ends")
}

fn yes(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}
