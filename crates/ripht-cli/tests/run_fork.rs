//! `ripht run` carries the PHP-runtime floor: it forks a PHP child with its
//! fingerprint secret handed over out of band, and leaves the standard
//! descriptors the way it found them.
//!
//! Each test builds a Composer-free application in a temporary directory: a
//! `composer.json` of `{}` and a hand-written `vendor/autoload.php` whose fake
//! `TestChild\Entry` answers one init frame. The floor exists on Linux
//! and macOS only.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::fs;
use std::io::{self, Read, pipe};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::isolated_command;
use tempfile::TempDir;

const CASE_DEADLINE: Duration = Duration::from_secs(30);

const FAKE_AUTOLOAD: &str = include_str!("fixtures/run_fork/autoload.php");

const FORK_ROUND_TRIP: &str = include_str!("fixtures/run_fork/fork_round_trip.php");

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Output {
    fn json(&self) -> Value {
        assert!(
            self.status.success(),
            "ripht run failed: {:?}; stderr {}",
            self.status,
            String::from_utf8_lossy(&self.stderr)
        );

        serde_json::from_slice(&self.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout is not JSON ({error}): {}; stderr {}",
                String::from_utf8_lossy(&self.stdout),
                String::from_utf8_lossy(&self.stderr)
            )
        })
    }
}

/// A temporary application holding `script` as `main.php`, with a Composer
/// manifest and the fake fork-child autoload file when `composer` is set.
fn application(script: &str, composer: bool) -> TempDir {
    let root = tempfile::tempdir().expect("temporary application directory");

    fs::write(root.path().join("main.php"), script).expect("write main.php");

    if composer {
        fs::create_dir(root.path().join("vendor")).expect("create vendor");
        fs::write(root.path().join("composer.json"), "{}").expect("write composer.json");
        fs::write(root.path().join("vendor/autoload.php"), FAKE_AUTOLOAD)
            .expect("write vendor/autoload.php");
    }

    root
}

fn ripht_run(options: &[&str], application: &Path) -> Command {
    let mut command = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &application.join(".ripht-test-home"),
    );

    command
        .arg("run")
        .args(options)
        .arg(application.join("main.php"))
        .stdin(Stdio::null());

    command
}

/// Waits for `child` up to [`CASE_DEADLINE`], killing and reaping it past that.
fn wait_bounded(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + CASE_DEADLINE;

    loop {
        if let Some(status) = child.try_wait().expect("wait for ripht run") {
            return status;
        }

        if Instant::now() >= deadline {
            child.kill().expect("stop the timed-out ripht run");
            child.wait().expect("reap the timed-out ripht run");
            panic!("ripht run exceeded {CASE_DEADLINE:?}");
        }

        thread::sleep(Duration::from_millis(10));
    }
}

fn run_bounded(options: &[&str], application: &Path) -> Output {
    let mut child = ripht_run(options, application)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stdout = drain(child.stdout.take().expect("stdout pipe"));
    let stderr = drain(child.stderr.take().expect("stderr pipe"));
    let status = wait_bounded(&mut child);

    Output {
        status,
        stdout: stdout.join().expect("stdout reader"),
        stderr: stderr.join().expect("stderr reader"),
    }
}

fn drain(mut source: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();

        source.read_to_end(&mut bytes).expect("read ripht output");

        bytes
    })
}

/// The child's reply, after checking the fork round trip completed.
fn child_reply(round_trip: &Value) -> &Value {
    assert_eq!(round_trip["run"]["ok"], true, "fork refused: {round_trip}");
    assert_eq!(round_trip["child_exit"], 0, "child failed: {round_trip}");
    assert!(
        round_trip["reply"].is_object(),
        "no reply frame: {round_trip}"
    );

    &round_trip["reply"]
}

#[test]
fn ripht_run_forks_a_child_with_the_secret_out_of_band() {
    let application = application(FORK_ROUND_TRIP, true);
    let round_trip = run_bounded(
        &["--child-entry", "TestChild\\Entry::main"],
        application.path(),
    )
    .json();
    let reply = child_reply(&round_trip);

    assert_eq!(
        round_trip["parent_mint"]["ok"], true,
        "the parent could not mint: {round_trip}"
    );
    assert_eq!(
        reply["verify"]["ok"], true,
        "the parent's wire does not verify in the child: {round_trip}"
    );
}

#[test]
fn a_child_starts_with_a_define_php_cannot_read_as_its_parent_does() {
    let application = application(FORK_ROUND_TRIP, true);
    let options = [
        "--child-entry",
        "TestChild\\Entry::main",
        "-d",
        "user_agent=Mozilla (x)",
    ];

    child_reply(&run_bounded(&options, application.path()).json());
}

#[test]
fn child_environment_has_no_secret_and_no_markers() {
    let application = application(FORK_ROUND_TRIP, true);
    let round_trip = run_bounded(
        &["--child-entry", "TestChild\\Entry::main"],
        application.path(),
    )
    .json();
    let reply = child_reply(&round_trip);

    for field in ["secret_env_absent", "marker_absent", "fd_absent"] {
        assert_eq!(reply[field], true, "{field} is false: {round_trip}");
    }

    assert_eq!(
        round_trip["parent_secret_env_absent"], true,
        "the parent sees a secret variable: {round_trip}"
    );
}

/// `ripht run`'s stdout is the write end of a pipe this test also holds, so both
/// share one open-file description: the `O_NONBLOCK` PHP's adoption set is seen
/// here, and so is its restoration when the process exits.
#[test]
fn std_flags_are_blocking_again_after_exit() {
    let application = application(
        r#"<?php
            $stream = ripht_std_stream(1);
            $written = ripht_fd_write($stream['handle'] ?? 0, 'adopted');
            fwrite(STDERR, json_encode(['stream' => $stream, 'write' => $written]));
        "#,
        false,
    );
    let (mut reader, writer) = pipe().expect("stdout pipe");
    let held = writer.try_clone().expect("hold the pipe's write end");
    let mut child = ripht_run(&[], application.path())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = drain(child.stderr.take().expect("stderr pipe"));
    let status = wait_bounded(&mut child);
    let flags = open_file_flags(&held).expect("F_GETFL on the held write end");

    drop(held);

    let mut stdout = Vec::new();

    reader.read_to_end(&mut stdout).expect("read stdout");

    let stderr = stderr.join().expect("stderr reader");
    let report: Value = serde_json::from_slice(&stderr).unwrap_or_else(|error| {
        panic!(
            "stderr is not JSON ({error}): {}",
            String::from_utf8_lossy(&stderr)
        )
    });

    assert!(status.success(), "ripht run failed: {status:?}; {report}");
    assert_eq!(report["stream"]["ok"], true, "adoption refused: {report}");
    assert_eq!(report["write"]["ok"], true, "write refused: {report}");
    assert_eq!(stdout, b"adopted");
    assert_eq!(
        flags & libc::O_NONBLOCK,
        0,
        "stdout's open-file description is still non-blocking after exit"
    );
}

#[test]
fn shipped_ripht_refuses_echo_as_unknown_endpoint() {
    let application = application("<?php echo json_encode(ripht_duplex_open('echo'));", false);
    let opened = run_bounded(&[], application.path()).json();

    assert_eq!(opened["kind"], "refused", "echo opened: {opened}");
    assert_eq!(opened["reason"], "unknown_endpoint", "{opened}");
}

#[test]
fn a_script_without_composer_refuses_child_boot_unavailable() {
    let application = application("<?php echo json_encode(ripht_process_run());", false);
    let run = run_bounded(&[], application.path()).json();

    assert_eq!(run["kind"], "refused", "the fork ran: {run}");
    assert_eq!(run["reason"], "child_boot_unavailable", "{run}");
}

#[test]
fn a_malformed_composer_json_still_runs_and_refuses_child_boot_unavailable() {
    let application = application("<?php echo json_encode(ripht_process_run());", false);

    fs::write(application.path().join("composer.json"), "{ not json")
        .expect("write a malformed composer.json");

    let run = run_bounded(&[], application.path()).json();

    assert_eq!(run["kind"], "refused", "the fork ran: {run}");
    assert_eq!(run["reason"], "child_boot_unavailable", "{run}");
}

#[test]
fn a_project_without_its_autoload_file_refuses_child_boot_unavailable() {
    let application = application("<?php echo json_encode(ripht_process_run());", false);

    fs::write(application.path().join("composer.json"), "{}").expect("write composer.json");

    let run = run_bounded(&[], application.path()).json();

    assert_eq!(run["kind"], "refused", "the fork ran: {run}");
    assert_eq!(run["reason"], "child_boot_unavailable", "{run}");
}

#[test]
fn invalid_child_entry_is_refused_before_php_starts() {
    let application = application("<?php echo 'should not run';", true);
    let output = run_bounded(&["--child-entry", "not-a-method"], application.path());
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success(), "stdout: {:?}", output.stdout);
    assert!(output.stdout.is_empty(), "PHP ran before validating entry");
    assert!(stderr.contains("Class::method"), "stderr: {stderr}");
}

#[test]
fn child_entry_without_autoload_is_refused_with_composer_install() {
    let application = application("<?php echo 'should not run';", false);
    let output = run_bounded(
        &["--child-entry", "TestChild\\Entry::main"],
        application.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success(), "stdout: {:?}", output.stdout);
    assert!(output.stdout.is_empty(), "PHP ran without autoload");
    assert!(stderr.contains("composer install"), "stderr: {stderr}");
}

fn open_file_flags(fd: &impl AsRawFd) -> io::Result<i32> {
    // SAFETY: F_GETFL only reads the open-file flags of a descriptor `fd` keeps open
    // for the duration of the call; it touches no memory.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };

    if flags < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(flags)
}
