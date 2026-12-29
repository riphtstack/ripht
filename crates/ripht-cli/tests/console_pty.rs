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
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::pty::{OpenptyResult, Winsize, openpty};
use serde_json::Value;
use support::{exit_within, isolated_command};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(30);

const PTY_DRAW: &str = include_str!("fixtures/console/pty_draw.php");
const DRAW_UNTIL_SIGNAL: &str = include_str!("fixtures/console/draw_until_signal.php");
const END_WITH_CONSOLE: &str = include_str!("fixtures/console/end_with_console.php");
const FRAMES: &str = include_str!("fixtures/frames.php");
const DUPLEX: &str = include_str!("fixtures/console/duplex.php");
const CHILD_AUTOLOAD: &str = include_str!("fixtures/console/child_autoload.php");
const SESSION_CONFIG: &str = include_str!("../../ripht-console/tests/fixtures/session-config.json");

/// Starts `ripht run main.php` on the terminal `slave` belongs to; returns everything written to it
/// and whether the run succeeded.
fn run_on_pty(application: &std::path::Path, slave: &OwnedFd, master: OwnedFd) -> (String, bool) {
    let mut command = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &application.join(".ripht-test-home"),
    );
    command
        .arg("run")
        .arg("--child-entry")
        .arg("TestChild\\Entry::main")
        .arg(application.join("main.php"));
    let mut child = on_terminal(&mut command, slave)
        .spawn()
        .expect("ripht run starts on the pty");
    let screen = drain(master);

    let status = exit_within(&mut child, DEADLINE);

    // Allow the last writes to arrive.
    let mut output = String::new();
    while let Ok(latest) = screen.recv_timeout(Duration::from_millis(500)) {
        output = latest;
    }

    (output, status.success())
}

/// `command` with the pty slave as its three standard descriptors and as its controlling terminal.
fn on_terminal<'a>(command: &'a mut Command, slave: &OwnedFd) -> &'a mut Command {
    let stdio = || Stdio::from(slave.try_clone().expect("duplicate the pty slave"));
    command.stdin(stdio()).stdout(stdio()).stderr(stdio());

    // SAFETY: runs in the forked child before exec, where only async-signal-safe calls are allowed.
    // `setsid` and `ioctl` are system calls with no allocation and no locks; fd 0 is already the pty
    // slave (std redirects the standard descriptors before this closure runs).
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

/// Reads the terminal while a command runs on it, so its writes never block on a full pty buffer.
/// Each message is everything written so far.
fn drain(master: OwnedFd) -> mpsc::Receiver<String> {
    let (sent, received) = mpsc::channel();
    thread::spawn(move || {
        let mut master = File::from(master);
        let mut output = Vec::new();
        let mut chunk = [0_u8; 4096];
        while let Ok(read @ 1..) = master.read(&mut chunk) {
            output.extend_from_slice(&chunk[..read]);
            let _ = sent.send(String::from_utf8_lossy(&output).into_owned());
        }
    });
    received
}

// Also asserts the PHP child's stdin rule, which headless `console_endpoint.rs` cannot isolate.
#[test]
fn a_console_session_draws_in_process_and_restores_the_pty() {
    let app = tempfile::tempdir().expect("temporary application directory");
    let write = |name: &str, contents: &str| {
        fs::write(app.path().join(name), contents).expect("write fixture file");
    };
    write("main.php", PTY_DRAW);
    write("frames.php", FRAMES);
    write("duplex.php", DUPLEX);
    write("session-config.json", SESSION_CONFIG);
    fs::create_dir(app.path().join("vendor")).expect("create vendor");
    write("composer.json", "{}");
    write("vendor/autoload.php", CHILD_AUTOLOAD);

    let size = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let OpenptyResult { master, slave } = openpty(Some(&size), None).expect("open a pty");

    let (text, success) = run_on_pty(app.path(), &slave, master);
    assert!(success, "ripht run failed on the pty: {text}");

    let at = |sequence: &str| {
        text.find(sequence)
            .unwrap_or_else(|| panic!("the terminal got {sequence:?}: {text:?}"))
    };
    let (enter, drawn, leave) = (at("\x1b[?1049h"), at("PTY-PROOF"), at("\x1b[?1049l"));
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

    // The PHP child shares the terminal on stdout but has stdin /dev/null: refused.
    let child = &result["child"];
    let frames = child["frames"].as_array().expect("the child's exchange");
    let refusal: Value = serde_json::from_str(frames[0].as_str().expect("frame")).expect("JSON");
    assert_eq!(
        refusal["refused"], "terminal_unavailable",
        "PHP child refused: {child}"
    );
}

/// A signal that ends `ripht run` leaves the terminal as it was, and the shell sees php's status.
#[test]
fn a_signal_gives_the_terminal_back() {
    for (signal, status) in [
        (libc::SIGTERM, 143),
        (libc::SIGINT, 130),
        (libc::SIGHUP, 129),
        (libc::SIGQUIT, 131),
    ] {
        let screen = signal_while_drawing(signal, DRAW_UNTIL_SIGNAL, &[]);

        assert_eq!(screen.status, status, "{signal}: {:?}", screen.output);
        assert_restored(&screen);
    }
}

/// A signal ends the call PHP waits in, so PHP ends while the signal does its own part.
/// The status is the signal's, never the script's.
#[test]
fn a_signal_during_a_wait_gives_the_terminal_back() {
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        for wait in ["sleep", "stream_select", "usleep"].repeat(8) {
            let screen = signal_while_drawing(signal, END_WITH_CONSOLE, &[wait]);

            assert_eq!(
                screen.status,
                128 + signal,
                "{signal} in {wait}: {:?}",
                screen.output
            );
            assert_restored(&screen);
        }
    }
}

/// A system call that can go on after a signal does, so PHP sees no failure before it ends.
#[test]
fn a_signal_fails_no_call_php_waits_in() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT].repeat(3) {
        let screen = signal_while_drawing(signal, END_WITH_CONSOLE, &["flock"]);

        assert_eq!(screen.status, 128 + signal, "{:?}", screen.output);
        assert!(!screen.was_interrupted, "{signal}: {:?}", screen.output);
        assert_restored(&screen);
    }
}

/// A `pcntl_fork` child holds a copy of the console's socket and outlives `ripht run`.
#[test]
fn a_living_child_never_keeps_the_terminal() {
    for (signal, status) in [
        (libc::SIGTERM, 143),
        (libc::SIGINT, 130),
        (libc::SIGHUP, 129),
        (libc::SIGQUIT, 131),
    ] {
        let screen = signal_while_drawing(signal, END_WITH_CONSOLE, &["sleep", "child"]);

        assert_eq!(screen.status, status, "{signal}: {:?}", screen.output);
        assert_restored(&screen);
    }

    for end in ["exit", "close"] {
        let screen = run_with_console(END_WITH_CONSOLE, &[end, "child"], None);

        assert_eq!(screen.status, 4, "{end}: {:?}", screen.output);
        assert!(screen.output.contains("drawn by "), "{:?}", screen.output);
        assert_restored(&screen);
    }
}

/// A `pcntl_fork` child has none of the threads of its parent's console: a signal ends the child
/// alone, and the child's own end waits for no console but its own.
#[test]
fn a_child_ends_without_its_parents_console() {
    for end in ["hang_up_child", "wait_for_children", "in_child"] {
        let screen = run_with_console(END_WITH_CONSOLE, &[end], None);

        assert_eq!(screen.status, 4, "{end}: {:?}", screen.output);
        assert_restored(&screen);
    }
}

#[test]
fn php_goes_on_catching_signals_with_a_console_open() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let screen = signal_while_drawing(signal, DRAW_UNTIL_SIGNAL, &[&signal.to_string()]);

        assert_eq!(screen.status, 7, "{signal}: {:?}", screen.output);
        assert_restored(&screen);
    }
}

/// A console that cannot give the terminal back delays the end by a bounded time, and a second
/// signal in that time changes nothing.
#[test]
fn a_terminal_nobody_reads_delays_a_signal_briefly() {
    let end = |signals: &[libc::c_int]| {
        let app = application(DRAW_UNTIL_SIGNAL);
        let OpenptyResult { master, slave } = openpty(None, None).expect("open a pty");
        let mut shell = ripht_in_a_shell(
            &app,
            "exec 2> shell.log; \"$@\"; echo $? > status.new; mv status.new status",
        );
        let mut shell = on_terminal(shell.arg("stuck"), &slave)
            .spawn()
            .expect("the shell starts");
        let pid = wait_for_file(&app.path().join("stuck"));

        let signaled = Instant::now();
        for signal in signals {
            send(&pid, *signal);
            thread::sleep(Duration::from_millis(100));
        }
        let status = wait_for_file(&app.path().join("status"));
        let delay = signaled.elapsed();

        assert_eq!(status.trim(), (128 + signals[0]).to_string(), "{signals:?}");
        assert!(delay < Duration::from_secs(10), "{signals:?}: {delay:?}");

        // The shell ends once its terminal is read.
        let _screen = drain(master);
        exit_within(&mut shell, DEADLINE);
    };

    thread::scope(|ends| {
        ends.spawn(|| end(&[libc::SIGTERM]));
        ends.spawn(|| end(&[libc::SIGINT, libc::SIGINT]));
        ends.spawn(|| end(&[libc::SIGHUP]));
    });
}

fn wait_for_file(path: &std::path::Path) -> String {
    let deadline = Instant::now() + DEADLINE;
    while !path.exists() {
        assert!(Instant::now() < deadline, "{} is missing", path.display());
        thread::sleep(Duration::from_millis(5));
    }
    fs::read_to_string(path).expect("read the file")
}

fn send(pid: &str, signal: libc::c_int) {
    let pid = pid.parse().expect("a process id");
    // SAFETY: `kill` takes no pointers. The shell has not reaped this process.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

/// `script` run by a shell with `ripht run main.php` as its arguments. The shell stays when
/// `ripht` ends, so the terminal does too.
fn ripht_in_a_shell(app: &TempDir, script: &str) -> Command {
    let mut shell = isolated_command("/bin/sh", &app.path().join("home"));
    shell
        .args(["-c", script, "sh"])
        .arg(env!("CARGO_BIN_EXE_ripht"))
        .args(["run", "main.php"])
        .current_dir(app.path());
    shell
}

fn application(script: &str) -> TempDir {
    let app = tempfile::tempdir().expect("temporary application directory");
    for (name, contents) in [
        ("main.php", script),
        ("frames.php", FRAMES),
        ("session-config.json", SESSION_CONFIG),
    ] {
        fs::write(app.path().join(name), contents).expect("write the application");
    }
    app
}

/// What a terminal shows once `ripht run` ended on it.
struct Screen {
    output: String,
    status: i32,
    /// `stty -a` from the shell that ran it.
    modes: String,
    /// Whether the script saw its lock fail.
    was_interrupted: bool,
}

fn assert_restored(screen: &Screen) {
    let Screen { output, modes, .. } = screen;
    let last = |sequence: &str| output.rfind(&format!("\x1b[?{sequence}"));

    assert!(
        last("1049h").is_some(),
        "drew on the alternate screen: {output:?}"
    );
    assert!(
        last("1049h") < last("1049l"),
        "alternate screen left: {output:?}"
    );
    assert!(
        last("2004h") <= last("2004l"),
        "bracketed paste off: {output:?}"
    );
    assert!(last("25l") <= last("25h"), "cursor shown: {output:?}");
    let modes: Vec<_> = modes.split_whitespace().collect();
    assert!(
        modes.contains(&"icanon") && modes.contains(&"echo"),
        "raw mode left: {modes:?}"
    );
}

/// The terminal's content once `is_done` accepts it.
fn wait_for(screen: &mpsc::Receiver<String>, is_done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + DEADLINE;
    let mut output = String::new();
    while !is_done(&output) {
        let left = deadline.saturating_duration_since(Instant::now());
        output = screen
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("the terminal stopped at {output:?}"));
    }
    output
}

/// Sends `signal` to a `ripht run` that draws on the alternate screen of its own terminal.
fn signal_while_drawing(signal: libc::c_int, script: &str, arguments: &[&str]) -> Screen {
    run_with_console(script, arguments, Some(signal))
}

/// Runs `script` on its own terminal. A `signal` goes to it once it has drawn.
fn run_with_console(script: &str, arguments: &[&str], signal: Option<libc::c_int>) -> Screen {
    let app = application(script);
    let OpenptyResult { master, slave } = openpty(None, None).expect("open a pty");
    let mut shell = ripht_in_a_shell(&app, "\"$@\"; echo \"STATUS:$?:\"; stty -a");
    let mut shell = on_terminal(shell.args(arguments), &slave)
        .spawn()
        .expect("the shell starts");
    drop(slave);
    let screen = drain(master);

    if let Some(signal) = signal {
        let output = wait_for(&screen, |output| {
            output
                .split_once("drawn by ")
                .is_some_and(|(_, rest)| rest.contains(|end: char| !end.is_ascii_digit()))
        });
        let (_, pid) = output
            .split_once("drawn by ")
            .expect("the drawn process id");
        let pid: String = pid.chars().take_while(char::is_ascii_digit).collect();
        send(&pid, signal);
    }

    let output = wait_for(&screen, |output| {
        output.contains("STATUS:") && output.contains("echo")
    });
    fs::write(app.path().join("stop"), "").expect("end the child");
    exit_within(&mut shell, DEADLINE);
    let (output, rest) = output.split_once("STATUS:").expect("the shell's report");
    let (status, modes) = rest.split_once(':').expect("the exit status");
    Screen {
        output: output.to_owned(),
        status: status.parse().expect("an exit status"),
        modes: modes.to_owned(),
        was_interrupted: app.path().join("interrupted").exists(),
    }
}
