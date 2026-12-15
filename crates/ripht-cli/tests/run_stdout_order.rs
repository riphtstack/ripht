//! `ripht run` writes each PHP output chunk to fd 1 before PHP continues, so
//! output reaches a pipe in the order the script produced it, even when another
//! writer shares fd 1 or the descriptor is non-blocking.
//!
//! Every case runs `ripht run` with stdout on a pipe the test reads, and asserts
//! the exact bytes that arrive.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::fs;
use std::io::{Read, pipe};
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use support::isolated_command;
use tempfile::TempDir;

const CASE_DEADLINE: Duration = Duration::from_secs(60);

/// Payload size for the backpressure case: many times any pipe's capacity.
const LARGE_PAYLOAD: usize = 4 << 20;

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn application(script: &str) -> TempDir {
    let root = tempfile::tempdir().expect("temporary application directory");

    fs::write(root.path().join("main.php"), script).expect("write main.php");

    root
}

/// Runs `main.php` with stdout on a pipe drained by `read_stdout`.
fn run(application: &Path, read_stdout: fn(&mut dyn Read) -> Vec<u8>) -> Output {
    let (mut reader, writer) = pipe().expect("stdout pipe");
    let mut child = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &application.join(".ripht-test-home"),
    )
    .arg("run")
    .arg(application.join("main.php"))
    .stdin(Stdio::null())
    .stdout(writer)
    .stderr(Stdio::piped())
    .spawn()
    .expect("ripht run starts");
    let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
    let stdout = thread::spawn(move || read_stdout(&mut reader));
    let stderr = thread::spawn(move || {
        let mut bytes = Vec::new();

        stderr_pipe.read_to_end(&mut bytes).expect("read stderr");

        bytes
    });
    let status = wait_bounded(&mut child);

    Output {
        status,
        stdout: stdout.join().expect("stdout reader"),
        stderr: stderr.join().expect("stderr reader"),
    }
}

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

fn read_all(source: &mut dyn Read) -> Vec<u8> {
    let mut bytes = Vec::new();

    source.read_to_end(&mut bytes).expect("read stdout");

    bytes
}

/// Reads in small pieces with a pause between them, so the writer keeps finding
/// the pipe full.
fn read_slowly(source: &mut dyn Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut piece = [0_u8; 16 * 1024];

    loop {
        match source.read(&mut piece).expect("read stdout") {
            0 => return bytes,
            read => bytes.extend_from_slice(&piece[..read]),
        }

        thread::sleep(Duration::from_millis(1));
    }
}

fn assert_stdout(output: &Output, expected: &[u8]) {
    assert!(
        output.status.success(),
        "ripht run failed: {:?}; stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(expected),
    );
}

#[test]
fn partial_line_precedes_a_direct_fd1_write() {
    let application = application(
        r"<?php
            echo 'A';
            flush();
            $handle = ripht_std_stream(1)['handle'];
            ripht_fd_write($handle, 'B');
        ",
    );

    assert_stdout(&run(application.path(), read_all), b"AB");
}

#[test]
fn partial_line_precedes_a_direct_fd1_write_without_flush() {
    let application = application(
        r"<?php
            echo 'A';
            $handle = ripht_std_stream(1)['handle'];
            ripht_fd_write($handle, 'B');
        ",
    );

    assert_stdout(&run(application.path(), read_all), b"AB");
}

/// `proc_open` with an empty descriptor spec leaves the child on the inherited
/// fd 1, so the child's write bypasses PHP's output entirely.
#[test]
fn partial_line_precedes_a_child_process_write() {
    let application = application(
        r"<?php
            echo 'A';
            $child = proc_open(['printf', 'B'], [], $pipes);
            proc_close($child);
        ",
    );

    assert_stdout(&run(application.path(), read_all), b"AB");
}

/// Adopting fd 1 makes its shared open file description non-blocking, so every
/// PHP output write after that meets `EAGAIN` whenever the slow reader leaves
/// the pipe full.
#[test]
fn nonblocking_stdout_survives_backpressure() {
    let application = application(&format!(
        r"<?php
            ripht_std_stream(1);
            $unit = '';
            for ($byte = 0; $byte < 251; $byte++) {{
                $unit .= chr($byte);
            }}
            echo substr(str_repeat($unit, intdiv({LARGE_PAYLOAD}, 251) + 1), 0, {LARGE_PAYLOAD});
        "
    ));
    let expected: Vec<u8> = (0..LARGE_PAYLOAD)
        .map(|index| (index % 251) as u8)
        .collect();
    let output = run(application.path(), read_slowly);

    assert!(
        output.status.success(),
        "ripht run failed: {:?}; stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.len(), expected.len(), "every byte arrives");
    assert!(output.stdout == expected, "byte-exact, no gaps, no repeats");
}
