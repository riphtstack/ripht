//! The console on a real terminal: `ripht run` on a pseudo-terminal draws a session in-process, leaves
//! the alternate screen, and restores the terminal's modes before it exits.
//!
//! The child gets its own session with the pty as its controlling terminal, so it is the terminal's
//! foreground process group — the state an interactive shell leaves a command in.

#![cfg(all(feature = "console", any(target_os = "linux", target_os = "macos")))]

mod support;

use std::fs;
use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::pty::{OpenptyResult, Winsize, openpty};
use serde_json::Value;
use support::isolated_command;

const DEADLINE: Duration = Duration::from_secs(30);

const PTY_DRAW: &str = include_str!("fixtures/console/pty_draw.php");
const DUPLEX: &str = include_str!("fixtures/console/duplex.php");
const FORK_CHILD_AUTOLOAD: &str = include_str!("fixtures/console/fork_child_autoload.php");
const SESSION_CONFIG: &str = include_str!("../../ripht-console/tests/fixtures/session-config.json");

const ENTER_ALT: &[u8] = b"\x1b[?1049h";
const LEAVE_ALT: &[u8] = b"\x1b[?1049l";

fn position(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Starts `ripht run main.php` with the pty slave as all three standard descriptors and as its
/// controlling terminal; returns everything written to the terminal and the child's exit status.
fn run_on_pty(application: &std::path::Path, slave: &OwnedFd, master: OwnedFd) -> (Vec<u8>, bool) {
    let stdio = || Stdio::from(slave.try_clone().expect("duplicate the pty slave"));
    let mut command = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &application.join(".ripht-test-home"),
    );
    command
        .arg("run")
        .arg("--child-entry")
        .arg("TestChild\\Entry::main")
        .arg(application.join("main.php"))
        .stdin(stdio())
        .stdout(stdio())
        .stderr(stdio());

    // SAFETY: runs in the forked child before exec, where only async-signal-safe calls are allowed.
    // `setsid` and `ioctl` are system calls with no allocation and no locks; fd 0 is already the pty
    // slave (std redirects the standard descriptors before this closure runs).
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = command.spawn().expect("ripht run starts on the pty");

    // Drain the terminal while the child runs, so its writes never block on a full pty buffer.
    let (sent, received) = mpsc::channel();
    thread::spawn(move || {
        let mut master = File::from(master);
        let mut output = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match master.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    output.extend_from_slice(&chunk[..read]);
                    let _ = sent.send(output.clone());
                }
            }
        }
    });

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

    // Collect what the drain has seen so far, allowing the last writes to arrive.
    let mut output = Vec::new();
    while let Ok(latest) = received.recv_timeout(Duration::from_millis(500)) {
        output = latest;
    }

    (output, status.success())
}

// Also asserts the fork-child stdin rule, which headless `console_endpoint.rs` can't isolate.
#[test]
fn a_console_session_draws_in_process_and_restores_the_pty() {
    let app = tempfile::tempdir().expect("temporary application directory");
    let write = |name: &str, contents: &str| {
        fs::write(app.path().join(name), contents).expect("write fixture file");
    };
    write("main.php", PTY_DRAW);
    write("duplex.php", DUPLEX);
    write("session-config.json", SESSION_CONFIG);
    fs::create_dir(app.path().join("vendor")).expect("create vendor");
    write("composer.json", "{}");
    write("vendor/autoload.php", FORK_CHILD_AUTOLOAD);

    let size = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let OpenptyResult { master, slave } = openpty(Some(&size), None).expect("open a pty");

    let (output, success) = run_on_pty(app.path(), &slave, master);
    let text = String::from_utf8_lossy(&output);
    assert!(success, "ripht run failed on the pty: {text}");

    let enter = position(&output, ENTER_ALT).expect("the session entered the alternate screen");
    let drawn = position(&output, b"PTY-PROOF")
        .unwrap_or_else(|| panic!("the render was drawn on the terminal: {text:?}"));
    let leave = position(&output, LEAVE_ALT).expect("the session left the alternate screen");
    assert!(
        enter < drawn && drawn < leave,
        "enter, draw, leave in order: {text:?}"
    );

    // Escape sequences can precede it on the same terminal line, so find the marker anywhere.
    let result_line = text
        .find("RESULT:")
        .map(|at| {
            text[at + "RESULT:".len()..]
                .lines()
                .next()
                .unwrap_or_default()
        })
        .unwrap_or_else(|| panic!("the script printed its result: {text:?}"));
    let result: Value = serde_json::from_str(result_line.trim_end()).expect("the result is JSON");
    let ready: Value =
        serde_json::from_str(result["ready"].as_str().expect("a ready frame")).expect("JSON");
    assert_eq!(
        ready["ready"], true,
        "the handler took the terminal: {result}"
    );

    // The terminal's local modes as `stty -a` on the script's own terminal saw them: raw while the
    // handler held it, cooked again once the session closed. (The pty itself is revoked when the
    // session leader exits on macOS, so the modes are read from inside the run.)
    let flags = |key: &str| -> Vec<String> {
        let modes = result[key]
            .as_str()
            .unwrap_or_else(|| panic!("stty output {key}: {result}"));
        modes.split_whitespace().map(str::to_string).collect()
    };
    let during = flags("during");
    assert!(
        during.iter().any(|flag| flag == "-icanon") && during.iter().any(|flag| flag == "-echo"),
        "the handler held the terminal raw: {during:?}"
    );
    let after = flags("modes");
    assert!(
        after.iter().any(|flag| flag == "icanon") && after.iter().any(|flag| flag == "echo"),
        "raw mode was restored when the session closed: {after:?}"
    );

    // The fork child shares the terminal on stdout but has stdin /dev/null: refused.
    let child = &result["child"];
    let frames = child["frames"].as_array().expect("the child's exchange");
    let refusal: Value = serde_json::from_str(frames[0].as_str().expect("frame")).expect("JSON");
    assert_eq!(
        refusal["refused"], "terminal_unavailable",
        "fork child refused: {child}"
    );
}
