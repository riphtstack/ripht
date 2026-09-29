//! `test-host --signals` observes SIGINT and SIGTERM the way `ripht run` does.
//! Its `echo` endpoint can hold its end open after EOF, which keeps a cancelled
//! duplex channel draining for the whole drain bound: a second signal ends the
//! process without waiting on that drain.
//!
//! Run serially: `cargo test -p ripht-php-test-host -- --test-threads=1`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const CASE_DEADLINE: Duration = Duration::from_secs(30);

const READY_DEADLINE: Duration = Duration::from_secs(20);

/// How long after `READY` the Runtime's `"signals"` subscription may take to
/// register, and the first signal's cancel to reach the channel's drain.
const SETTLE: Duration = Duration::from_millis(300);

/// The line a forced exit writes, whichever signal forced it.
const FORCED_EXIT_LINE: &str = "exiting without PHP shutdown";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// The repository's `Ripht\` library sources.
fn ripht_php_sources() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../php/ripht-php/src")
        .canonicalize()
        .expect("the ripht-php sources exist")
}

fn send(child: &Child, signal: libc::c_int) {
    let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");

    // SAFETY: `kill` only sends a signal to the child this test spawned and has
    // not yet reaped, so the pid cannot name another process.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signal test-host");
}

fn wait_bounded(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + CASE_DEADLINE;

    loop {
        if let Some(status) = child.try_wait().expect("wait for test-host") {
            return status;
        }

        if Instant::now() >= deadline {
            child.kill().expect("stop the timed-out test-host");
            child.wait().expect("reap the timed-out test-host");
            panic!("test-host exceeded {CASE_DEADLINE:?}");
        }

        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_second_signal_preempts_an_in_flight_duplex_drain() {
    let sources = ripht_php_sources();
    let mut child = Command::new(env!("CARGO_BIN_EXE_test-host"))
        .arg(fixture("signals_drain.php"))
        .arg(format!(
            "RIPHT_PHP_SOURCES={}",
            sources
                .to_str()
                .expect("the ripht-php sources path is UTF-8")
        ))
        .arg("--signals")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn test-host");
    let stderr = child.stderr.take().expect("stderr pipe");
    let (ready, readied) = mpsc::channel();
    let drain = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut text = String::new();

        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            if line.trim_end() == "READY" {
                let _ = ready.send(());
            }

            text.push_str(&line);
            line.clear();
        }

        text
    });

    if readied.recv_timeout(READY_DEADLINE).is_err() {
        let _ = child.kill();
        let status = child.wait().expect("reap test-host");

        panic!(
            "test-host did not print READY: {status:?}; stderr {}",
            drain.join().expect("stderr reader")
        );
    }

    thread::sleep(SETTLE);
    send(&child, libc::SIGTERM);
    thread::sleep(SETTLE);
    send(&child, libc::SIGTERM);

    let signalled = Instant::now();
    let status = wait_bounded(&mut child);
    let after_second = signalled.elapsed();
    let stderr = drain.join().expect("stderr reader");

    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "{status:?}; stderr {stderr}"
    );
    assert!(
        after_second < Duration::from_secs(1),
        "the second signal waited on the drain: {after_second:?}"
    );
    assert!(stderr.contains(FORCED_EXIT_LINE), "{stderr}");
}
