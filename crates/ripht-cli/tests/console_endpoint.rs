//! The `"console"` endpoint in the shipped `ripht`: present under the default `console` feature, and
//! unable to take a terminal from a process that doesn't have one.
//!
//! Each test builds a Composer-free application in a temporary directory: the fixture script as
//! `main.php`, the raw-floor helpers, and the shared session config the console crate keeps valid. The
//! scripts drive the duplex through the `ripht_*` natives only. The fork test is Unix-only: its
//! parent reaps the child with `pcntl_waitpid`.

#![cfg(feature = "console")]

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(30);

const DUPLEX: &str = include_str!("fixtures/console/duplex.php");
const OFF_TTY: &str = include_str!("fixtures/console/off_tty.php");
#[cfg(unix)]
const FORK_PARENT: &str = include_str!("fixtures/console/fork_parent.php");
const FORK_CHILD_AUTOLOAD: &str = include_str!("fixtures/console/fork_child_autoload.php");
const SESSION_CONFIG: &str = include_str!("../../ripht-console/tests/fixtures/session-config.json");

/// A temporary application running `script`, with the raw-floor helpers and the session config
/// beside it; `fork_child` also installs the stand-in fork-child entry as its Composer autoload.
fn application(script: &str, fork_child: bool) -> TempDir {
    let root = tempfile::tempdir().expect("temporary application directory");
    let write = |name: &str, contents: &str| {
        fs::write(root.path().join(name), contents).expect("write fixture file");
    };

    write("main.php", script);
    write("duplex.php", DUPLEX);
    write("session-config.json", SESSION_CONFIG);

    if fork_child {
        fs::create_dir(root.path().join("vendor")).expect("create vendor");
        write("composer.json", "{}");
        write("vendor/autoload.php", FORK_CHILD_AUTOLOAD);
    }

    root
}

/// Runs `ripht run main.php` with no terminal on any descriptor and returns its parsed stdout.
fn ripht_run(application: &Path) -> Value {
    ripht_run_with(application, &[])
}

fn ripht_run_with(application: &Path, extra: &[&str]) -> Value {
    // The `support` module is macOS and Linux only, so this file isolates the home itself.
    let mut child = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .env("RIPHT_HOME", application.join(".ripht-test-home"))
        .env_remove("RIPHT_PHP_BUILD")
        .env_remove("RIPHT_BUILD_STORE")
        .env_remove("RIPHT_LEASE_FD")
        .arg("run")
        .args(extra)
        .arg(application.join("main.php"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("ripht run is waitable") {
            break status;
        }
        if started.elapsed() > DEADLINE {
            let _ = child.kill();
            panic!("ripht run did not finish within {DEADLINE:?}");
        }
        thread::sleep(Duration::from_millis(20));
    };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    let stderr = String::from_utf8_lossy(&stderr);

    assert!(
        status.success(),
        "ripht run failed: {status:?}; stderr {stderr}"
    );
    serde_json::from_slice(&stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is exactly one JSON document ({error}): {}; stderr {stderr}",
            String::from_utf8_lossy(&stdout)
        )
    })
}

/// The one reply frame the handler sent, parsed.
fn only_reply(exchange: &Value) -> Value {
    assert_eq!(
        exchange["open"]["ok"], true,
        "the console endpoint opened: {exchange}"
    );
    assert_eq!(
        exchange["eof"], true,
        "the handler closed its end: {exchange}"
    );

    let frames = exchange["frames"].as_array().expect("frames");
    assert_eq!(
        frames.len(),
        1,
        "exactly one frame, the refusal: {exchange}"
    );

    serde_json::from_str(frames[0].as_str().expect("frame text")).expect("the frame is JSON")
}

#[test]
fn ripht_run_off_tty_refuses_terminal_unavailable() {
    let app = application(OFF_TTY, false);

    let reply = only_reply(&ripht_run(app.path()));

    assert_eq!(reply["v"], 3);
    assert_eq!(reply["refused"], "terminal_unavailable");
}

// A fork child boots with the same endpoint set and is refused off a terminal. Headless, the
// parent's stdout is a pipe too, so this can't isolate the child's stdin=/dev/null rule;
// `console_pty.rs` asserts that on a real terminal.
#[cfg(unix)]
#[test]
fn a_fork_child_reaches_the_console_endpoint_and_is_refused_off_tty() {
    let app = application(FORK_PARENT, true);

    let parent = ripht_run_with(app.path(), &["--child-entry", "TestChild\\Entry::main"]);

    assert_eq!(parent["child_exit"], 0, "the fork child ran: {parent}");
    let reply = only_reply(&parent["reply"]);
    assert_eq!(reply["refused"], "terminal_unavailable");
}
