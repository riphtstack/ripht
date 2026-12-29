//! `ripht run` with nobody reading its output ends as `php` does. Under
//! `| head -1` that is exit status 255 and nothing on stderr.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::io::{BufRead, BufReader, pipe};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use support::{exit_within, finish_within, isolated_command, stock_php};

const DEADLINE: Duration = Duration::from_secs(30);

/// Runs `script` with stdout on a pipe whose reader takes one line, closes, and
/// then creates the file `closed` beside the script. Returns the line, the exit code, and stderr.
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
    let closed = root.path().join("closed");
    let (sender, first) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        // The reader is dropped here: every later write fails with EPIPE.
        let _ = BufReader::new(reader).read_line(&mut line);
        std::fs::write(closed, "").expect("say that the reader is closed");
        let _ = sender.send(line);
    });
    let Ok(first_line) = first.recv_timeout(DEADLINE) else {
        child.kill().expect("stop the silent script");
        child.wait().expect("reap the silent script");
        panic!("ripht run wrote no line within {DEADLINE:?}");
    };
    let output = finish_within(child, DEADLINE);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    (first_line, output.status.code(), stderr)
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
        "<?php ignore_user_abort(true); echo \"first\\n\"; \
         while (!file_exists(__DIR__ . '/closed')) { usleep(5000); clearstatcache(); } \
         for ($i = 0; $i < 64; $i++) { echo str_repeat('x', 1024), \"\\n\"; } exit(3);",
    );

    assert_eq!(first_line, "first\n");
    assert_eq!(code, Some(3));
    assert_eq!(stderr, "");
}

/// What `ripht run` prints itself ends as php's own text does.
#[test]
fn text_nobody_reads_ends_with_php_s_status() {
    for arguments in [
        &["-h"][..],
        &["-x"],
        &["-r", "1;", "-f", "main.php"],
        &["-a"],
        &["-S", "nonsense"],
        &["-S", "127.0.0.1:0", "-t", "missing"],
    ] {
        let stock = run_unread(&stock_php(), arguments);
        let ripht = run_unread(
            Path::new(env!("CARGO_BIN_EXE_ripht")),
            &[&["run"], arguments].concat(),
        );

        assert_eq!(ripht, stock, "{arguments:?}");
    }
}

/// `program`'s exit code when nobody reads its stdout or its stderr.
fn run_unread(program: &Path, arguments: &[&str]) -> Option<i32> {
    let root = tempfile::tempdir().expect("working directory");
    let unread = || pipe().expect("a pipe without its reader").1;
    let mut child = isolated_command(program, &root.path().join("home"))
        .args(arguments)
        .current_dir(root.path())
        .stdin(Stdio::null())
        .stdout(unread())
        .stderr(unread())
        .spawn()
        .expect("the command starts");

    exit_within(&mut child, DEADLINE).code()
}
