//! `test-host --signals` observes SIGINT and SIGTERM the way `ripht run` does.
//! A signal sent as `$main` starts unwinds the run cooperatively, since
//! `Runtime::run` holds the subscription's acknowledgement before `$main` runs;
//! `--signals-subscribe-delay` holds that acknowledgement back past the moment
//! PHP opens the endpoint, so a `$main` that ran without it would meet no
//! subscriber and force the exit.
//! Its `echo` endpoint can hold its end open after EOF, which keeps a cancelled
//! duplex channel draining for the whole drain bound: a second signal ends the
//! process without waiting on that drain.
//!
//! Run serially: `cargo test -p ripht-php-test-host -- --test-threads=1`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const CASE_DEADLINE: Duration = Duration::from_secs(30);

const READY_DEADLINE: Duration = Duration::from_secs(20);

/// How long the first signal's cancel may take to reach the channel's drain.
const SETTLE: Duration = Duration::from_millis(300);

/// How many runs signal themselves as `$main` starts.
const SELF_SIGNAL_RUNS: usize = 50;

/// The subscribe delay the self-signalling runs are repeated with, below the
/// 250 ms `Runtime::run` waits for the acknowledgement.
const SUBSCRIBE_DELAY: &str = "--signals-subscribe-delay=200";

/// The line the self-signalling fixture's `onReap` prints.
const REAPED_LINE: &str = "REAPED";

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

#[test]
fn a_signal_as_main_starts_is_cooperative() {
    self_signal_runs(SUBSCRIBE_DELAY);
    self_signal_runs("--signals");
}

/// Runs the self-signalling fixture [`SELF_SIGNAL_RUNS`] times with `flag`, and
/// asserts every run exits by SIGTERM after its `onReap` ran, never forced.
fn self_signal_runs(flag: &str) {
    let sources = ripht_php_sources();
    let sources = sources
        .to_str()
        .expect("the ripht-php sources path is UTF-8");

    for run in 1..=SELF_SIGNAL_RUNS {
        let mut child = Command::new(env!("CARGO_BIN_EXE_test-host"))
            .arg(fixture("signals_self_term.php"))
            .arg(format!("RIPHT_PHP_SOURCES={sources}"))
            .arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn test-host");
        let mut stderr = child.stderr.take().expect("stderr pipe");
        let drain = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);

            text
        });
        let status = wait_bounded(&mut child);
        let stderr = drain.join().expect("stderr reader");

        assert_eq!(
            status.signal(),
            Some(libc::SIGTERM),
            "{flag} run {run}: {status:?}; stderr {stderr}"
        );
        assert!(
            !stderr.contains(FORCED_EXIT_LINE),
            "{flag} run {run}: the signal forced the exit; stderr {stderr}"
        );
        assert!(
            stderr.lines().any(|line| line == REAPED_LINE),
            "{flag} run {run}: onReap did not run; stderr {stderr}"
        );
    }
}
