//! `test-host --signals` observes SIGINT and SIGTERM the way `ripht run` does.
//! A signal sent as `$main` starts unwinds the run cooperatively, since
//! `Runtime::run` holds the subscription's acknowledgement before `$main` runs;
//! `--signals-subscribe-delay` holds that acknowledgement back past the moment
//! PHP opens the endpoint, so a `$main` that ran without it would meet no
//! subscriber and force the exit.
//! Its `echo` endpoint can hold its end open after EOF, which keeps a cancelled
//! duplex channel draining for the whole drain bound: a second signal ends the
//! process without waiting on that drain.
//! `--signals-stop-bound` sets how long a shield parked after the first signal
//! may run before the exit is forced; the default is 2 s.
//! `--signals-cleanup-bound` gives cleanup its own absolute budget after admitted
//! work ends, without donating unused stop time.
//!
//! Run serially: `cargo test -p ripht-php-test-host -- --test-threads=1`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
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

struct TestScript(PathBuf);

impl TestScript {
    fn create(contents: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);

        let path = std::env::temp_dir().join(format!(
            "ripht-stop-deadline-{}-{}.php",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));

        fs::write(&path, contents).expect("write deadline test script");

        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestScript {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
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
fn a_cooperative_exit_joins_handlers_only_until_the_signal_deadline() {
    let script = TestScript::create(
        r#"<?php

declare(strict_types=1);

spl_autoload_register(static function (string $class): void {
    if (str_starts_with($class, 'Ripht\\')) {
        require getenv('RIPHT_PHP_SOURCES') . '/' . str_replace('\\', '/', substr($class, 6)) . '.php';
    }
});

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Runtime\Runtime;
use Ripht\Time;

new Runtime()->run(static function (Context $c): void {
    $ready = false;
    $duplex = Duplex::open($c, 'echo', Policy::lossless());
    $duplex->onEvent(static function (string $frame) use (&$ready): void {
        $ready = $ready || $frame === 'RDY';
    });
    $duplex->emit('events=0 drain_us=0 hold_on_eof=1');
    while (!$ready) {
        Time::sleep(0.002);
    }
    $c->onReap(static function () use ($duplex): void {
        $duplex->close();
        fwrite(STDERR, "REAPED\n");
    });
    fwrite(STDERR, "READY\n");
    Time::sleep(30.0);
});
"#,
    );
    let sources = ripht_php_sources();
    let mut child = Command::new(env!("CARGO_BIN_EXE_test-host"))
        .arg(script.path())
        .arg(format!(
            "RIPHT_PHP_SOURCES={}",
            sources
                .to_str()
                .expect("the ripht-php sources path is UTF-8")
        ))
        .arg("--signals-stop-bound=2000")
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
            "test-host did not open the lingering endpoint: {status:?}; stderr {}",
            drain.join().expect("stderr reader")
        );
    }

    send(&child, libc::SIGTERM);
    let signalled = Instant::now();
    let status = wait_bounded(&mut child);
    let elapsed = signalled.elapsed();
    let stderr = drain.join().expect("stderr reader");

    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}; {stderr}");
    assert!(stderr.lines().any(|line| line == REAPED_LINE), "{stderr}");
    assert!(!stderr.contains(FORCED_EXIT_LINE), "{stderr}");
    assert!(
        elapsed >= Duration::from_millis(1_500) && elapsed < Duration::from_millis(2_700),
        "the 2 s absolute deadline ended after {elapsed:?}"
    );
}

#[test]
fn cleanup_gets_its_own_budget_without_borrowing_unused_stop_time() {
    let script = TestScript::create(
        r#"<?php

declare(strict_types=1);

spl_autoload_register(static function (string $class): void {
    if (str_starts_with($class, 'Ripht\\')) {
        require getenv('RIPHT_PHP_SOURCES') . '/' . str_replace('\\', '/', substr($class, 6)) . '.php';
    }
});

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Runtime\Runtime;
use Ripht\Time;

new Runtime()->run(static function (Context $c): void {
    $ready = false;
    $duplex = Duplex::open($c, 'echo', Policy::lossless());
    $duplex->onEvent(static function (string $frame) use (&$ready): void {
        $ready = $ready || $frame === 'RDY';
    });
    $duplex->emit('events=0 drain_us=0 hold_on_eof=1');
    while (!$ready) {
        Time::sleep(0.002);
    }
    $duplex->close();
    $c->onReap(static function (): void {
        fwrite(STDERR, "REAPED\n");
    });
    fwrite(STDERR, "READY\n");
    Time::sleep(30.0);
});
"#,
    );
    let sources = ripht_php_sources();
    let mut child = Command::new(env!("CARGO_BIN_EXE_test-host"))
        .arg(script.path())
        .arg(format!(
            "RIPHT_PHP_SOURCES={}",
            sources
                .to_str()
                .expect("the ripht-php sources path is UTF-8")
        ))
        .arg("--signals-stop-bound=2000")
        .arg("--signals-cleanup-bound=400")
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
            "test-host did not open the lingering endpoint: {status:?}; stderr {}",
            drain.join().expect("stderr reader")
        );
    }

    send(&child, libc::SIGTERM);
    let signalled = Instant::now();
    let status = wait_bounded(&mut child);
    let elapsed = signalled.elapsed();
    let stderr = drain.join().expect("stderr reader");

    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}; {stderr}");
    assert!(stderr.lines().any(|line| line == REAPED_LINE), "{stderr}");
    assert!(
        elapsed >= Duration::from_millis(300) && elapsed < Duration::from_millis(1_200),
        "the 400 ms cleanup budget ended after {elapsed:?}"
    );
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

/// The line the shielded fixture prints once its shield runs.
const PARKED_LINE: &str = "PARKED";

/// The line the shielded fixture prints when its shield's work ends.
const UNIT_DONE_LINE: &str = "UNIT_DONE";

/// How a shielded run ended after its first SIGTERM.
struct Stopped {
    status: ExitStatus,
    stderr: String,
    /// From the first SIGTERM to the exit.
    elapsed: Duration,
}

impl Stopped {
    fn forced(&self) -> bool {
        self.stderr.contains(FORCED_EXIT_LINE)
    }

    fn unit_done(&self) -> bool {
        self.stderr.lines().any(|line| line == UNIT_DONE_LINE)
    }
}

/// Runs `signals_shielded_stop.php` with a shield of `shield_ms` under `flags`, sends SIGTERM once
/// the shield runs, and again after `second` when it is given.
fn stop_shielded(flags: &[&str], shield_ms: u64, second: Option<Duration>) -> Stopped {
    let sources = ripht_php_sources();
    let mut child = Command::new(env!("CARGO_BIN_EXE_test-host"))
        .arg(fixture("signals_shielded_stop.php"))
        .arg(format!(
            "RIPHT_PHP_SOURCES={}",
            sources
                .to_str()
                .expect("the ripht-php sources path is UTF-8")
        ))
        .arg(format!("SHIELD_MS={shield_ms}"))
        .args(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn test-host");
    let stderr = child.stderr.take().expect("stderr pipe");
    let (parked, readied) = mpsc::channel();
    let drain = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut text = String::new();

        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            if line.trim_end() == PARKED_LINE {
                let _ = parked.send(());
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
            "{flags:?}: test-host did not park in its shield: {status:?}; stderr {}",
            drain.join().expect("stderr reader")
        );
    }

    send(&child, libc::SIGTERM);
    let signalled = Instant::now();

    if let Some(second) = second {
        thread::sleep(second);
        send(&child, libc::SIGTERM);
    }

    let status = wait_bounded(&mut child);
    let elapsed = signalled.elapsed();
    let stderr = drain.join().expect("stderr reader");

    eprintln!("[stop bound] {flags:?}, shield {shield_ms} ms, second {second:?}: {elapsed:?}");

    Stopped {
        status,
        stderr,
        elapsed,
    }
}

#[test]
fn a_longer_stop_bound_lets_the_shield_finish() {
    let stopped = stop_shielded(&["--signals-stop-bound=4000"], 3_000, None);

    assert_eq!(
        stopped.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {}",
        stopped.status,
        stopped.stderr
    );
    assert!(
        !stopped.forced() && stopped.unit_done(),
        "the shield did not finish inside a 4 s bound: {:?}; stderr {}",
        stopped.elapsed,
        stopped.stderr
    );
    assert!(
        stopped.elapsed >= Duration::from_millis(2_000),
        "the run ended within the 2 s default bound: {:?}",
        stopped.elapsed
    );
}

#[test]
fn a_shorter_stop_bound_forces_the_exit_at_the_bound() {
    let stopped = stop_shielded(&["--signals-stop-bound=500"], 1_500, None);

    assert_eq!(
        stopped.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {}",
        stopped.status,
        stopped.stderr
    );
    assert!(
        stopped.forced() && !stopped.unit_done(),
        "a 0.5 s bound did not force the exit: {:?}; stderr {}",
        stopped.elapsed,
        stopped.stderr
    );
    assert!(
        stopped.elapsed >= Duration::from_millis(450)
            && stopped.elapsed < Duration::from_millis(1_400),
        "a 0.5 s bound forced the exit after {:?}",
        stopped.elapsed
    );
}

#[test]
fn separate_cleanup_starts_at_the_drain_deadline_and_ends_at_the_shared_cap() {
    let stopped = stop_shielded(
        &["--signals-stop-bound=500", "--signals-cleanup-bound=500"],
        1_500,
        None,
    );

    assert_eq!(
        stopped.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {}",
        stopped.status,
        stopped.stderr
    );
    assert!(
        stopped.forced() && !stopped.unit_done(),
        "the separate cleanup cap did not force the shield: {:?}; stderr {}",
        stopped.elapsed,
        stopped.stderr
    );
    assert!(
        stopped.elapsed >= Duration::from_millis(900)
            && stopped.elapsed < Duration::from_millis(1_700),
        "the 0.5 s drain plus 0.5 s cleanup ended after {:?}",
        stopped.elapsed
    );
}

#[test]
fn a_second_signal_forces_during_separate_cleanup() {
    let stopped = stop_shielded(
        &["--signals-stop-bound=200", "--signals-cleanup-bound=2000"],
        3_000,
        Some(Duration::from_millis(500)),
    );

    assert!(
        stopped.forced() && !stopped.unit_done(),
        "the second signal did not force cleanup: {:?}; stderr {}",
        stopped.elapsed,
        stopped.stderr
    );
    assert!(
        stopped.elapsed < Duration::from_millis(1_300),
        "the second signal waited on the cleanup budget: {:?}",
        stopped.elapsed
    );
}

#[test]
fn a_second_signal_forces_at_once_whatever_the_bound() {
    let stopped = stop_shielded(
        &["--signals-stop-bound=4000"],
        3_000,
        Some(Duration::from_millis(200)),
    );

    assert_eq!(
        stopped.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {}",
        stopped.status,
        stopped.stderr
    );
    assert!(
        stopped.forced() && !stopped.unit_done(),
        "the second signal did not force the exit: {:?}; stderr {}",
        stopped.elapsed,
        stopped.stderr
    );
    assert!(
        stopped.elapsed < Duration::from_millis(1_200),
        "the second signal, 200 ms after the first, forced the exit only after {:?}",
        stopped.elapsed
    );
}

#[test]
fn the_default_stop_bound_is_two_seconds() {
    let stopped = stop_shielded(&["--signals"], 3_000, None);

    assert!(
        stopped.forced() && !stopped.unit_done(),
        "the default bound let a 3 s shield finish: {:?}; stderr {}",
        stopped.elapsed,
        stopped.stderr
    );
    assert!(
        stopped.elapsed >= Duration::from_millis(1_900)
            && stopped.elapsed < Duration::from_millis(2_900),
        "the default bound forced the exit after {:?}",
        stopped.elapsed
    );
}

#[test]
fn a_zero_stop_bound_is_refused() {
    let output = Command::new(env!("CARGO_BIN_EXE_test-host"))
        .arg(fixture("signals_shielded_stop.php"))
        .arg("--signals-stop-bound=0")
        .stdin(Stdio::null())
        .output()
        .expect("run test-host");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "{:?}; stderr {stderr}",
        output.status
    );
    assert!(stderr.contains("stop bound"), "{stderr}");
    assert!(
        !stderr.contains(PARKED_LINE),
        "a refused bound still ran the script: {stderr}"
    );
}

#[test]
fn a_zero_cleanup_bound_is_refused() {
    let output = Command::new(env!("CARGO_BIN_EXE_test-host"))
        .arg(fixture("signals_shielded_stop.php"))
        .arg("--signals-cleanup-bound=0")
        .stdin(Stdio::null())
        .output()
        .expect("run test-host");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "{:?}; stderr {stderr}",
        output.status
    );
    assert!(stderr.contains("cleanup bound"), "{stderr}");
    assert!(
        !stderr.contains(PARKED_LINE),
        "a refused cleanup bound still ran the script: {stderr}"
    );
}
