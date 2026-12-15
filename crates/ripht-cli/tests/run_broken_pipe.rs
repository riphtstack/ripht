//! `ripht run` stops when its stdout reader goes away, as `php` does under
//! `| head -1`: exit status 255 and nothing on stderr.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::io::{BufRead, BufReader, Read, pipe};
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use support::isolated_command;

const DEADLINE: Duration = Duration::from_secs(30);

/// Runs `script` with stdout on a pipe whose reader takes one line and closes.
/// Returns the line, the exit code, and stderr.
fn run_until_the_reader_closes(script: &str) -> (String, Option<i32>, String) {
    let root = tempfile::tempdir().expect("temporary application directory");
    let path = root.path().join("main.php");
    std::fs::write(&path, script).expect("write main.php");

    let (reader, writer) = pipe().expect("stdout pipe");
    let mut child = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &root.path().join(".ripht-test-home"),
    )
    .arg("run")
    .arg(&path)
    .stdin(Stdio::null())
    .stdout(writer)
    .stderr(Stdio::piped())
    .spawn()
    .expect("ripht run starts");
    let (sender, first) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        // The reader is dropped here: every later write fails with EPIPE.
        let _ = BufReader::new(reader).read_line(&mut line);
        let _ = sender.send(line);
    });
    let Ok(first_line) = first.recv_timeout(DEADLINE) else {
        child.kill().expect("stop the silent script");
        child.wait().expect("reap the silent script");
        panic!("ripht run wrote no line within {DEADLINE:?}");
    };
    let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
    let stderr = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr_pipe.read_to_end(&mut bytes).expect("read stderr");
        bytes
    });

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for ripht run") {
            break status;
        }
        if started.elapsed() >= DEADLINE {
            child.kill().expect("stop the runaway script");
            child.wait().expect("reap the runaway script");
            panic!("ripht run kept running {DEADLINE:?} after its reader closed");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stderr = String::from_utf8_lossy(&stderr.join().expect("stderr reader")).into_owned();

    (first_line, status.code(), stderr)
}

#[test]
fn a_closed_stdout_reader_ends_the_script_with_255() {
    let (first_line, code, stderr) =
        run_until_the_reader_closes("<?php while (true) { echo str_repeat('x', 1024), \"\\n\"; }");

    assert_eq!(first_line.len(), 1025);
    assert_eq!(code, Some(255));
    assert_eq!(stderr, "");
}

/// With `ignore_user_abort`, the script's own exit status stands, as in php.
#[test]
fn a_script_ignoring_the_abort_exits_with_its_own_status() {
    let (first_line, code, stderr) = run_until_the_reader_closes(
        "<?php ignore_user_abort(true); echo \"first\\n\"; usleep(300000); \
         for ($i = 0; $i < 64; $i++) { echo str_repeat('x', 1024), \"\\n\"; } exit(3);",
    );

    assert_eq!(first_line, "first\n");
    assert_eq!(code, Some(3));
    assert_eq!(stderr, "");
}
