//! `ripht run` under SIGINT and SIGTERM: a script that does not take the signal
//! exits by it at once, with the standard descriptors blocking again; a script
//! that takes it with `pcntl_signal` keeps it; processes the script starts keep
//! the default dispositions.
//!
//! Each case waits for the script to print `READY` on stderr before signalling,
//! so the signal lands while PHP runs. A process that exits by a signal shows
//! it as `ExitStatus::signal()`, the way a shell reports `128 + n`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::io::{self, BufRead, BufReader, Read, pipe};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::pty::openpty;
use tempfile::TempDir;

const CASE_DEADLINE: Duration = Duration::from_secs(30);

/// How long a script may take to print `READY`.
const READY_DEADLINE: Duration = Duration::from_secs(20);

/// How long `ripht run` may take to exit once it received a signal PHP does not
/// handle: the forced exit's handler join plus scheduling slack.
const FORCED_EXIT_BOUND: Duration = Duration::from_secs(3);

/// The prefix of the one line a forced exit writes to stderr.
const FORCED_EXIT_NOTICE: &str = "ripht: ";

struct Exited {
    status: ExitStatus,
    after_signal: Duration,
    stderr: Vec<u8>,
}

fn application(script: &str) -> TempDir {
    let root = tempfile::tempdir().expect("temporary application directory");

    fs::write(root.path().join("main.php"), script).expect("write main.php");

    root
}

fn ripht_run(application: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ripht"));

    command.arg("run").arg(application.join("main.php"));

    command
}

/// Reads stderr until the script's `READY` line, then keeps draining it on a
/// thread so the script never blocks on a full pipe. Returns the drain, which
/// yields everything read after `READY`.
fn await_ready(child: &mut Child, stderr: ChildStderr) -> thread::JoinHandle<Vec<u8>> {
    let (ready, readied) = mpsc::channel();
    let drain = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut before = String::new();

        loop {
            line.clear();

            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = ready.send(Err(before));

                    return Vec::new();
                }
                Ok(_) if line.trim_end() == "READY" => break,
                Ok(_) => before.push_str(&line),
            }
        }

        let _ = ready.send(Ok(()));
        let mut rest = Vec::new();

        let _ = reader.read_to_end(&mut rest);

        rest
    });

    match readied.recv_timeout(READY_DEADLINE) {
        Ok(Ok(())) => drain,
        Ok(Err(before)) => {
            let status = child.wait().expect("reap ripht run");

            panic!("ripht run exited before READY: {status:?}; stderr {before}");
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();

            panic!("ripht run did not print READY within {READY_DEADLINE:?}");
        }
    }
}

/// Sends `signal` to the running `ripht run` and waits for it to exit.
fn signal_and_wait(
    child: &mut Child,
    signal: libc::c_int,
    stderr: thread::JoinHandle<Vec<u8>>,
) -> Exited {
    let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");

    // SAFETY: `kill` only sends a signal to the child this test spawned and has
    // not yet reaped, so the pid cannot name another process.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signal ripht run");

    let signalled = Instant::now();
    let status = wait_bounded(child);
    let after_signal = signalled.elapsed();

    Exited {
        status,
        after_signal,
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

fn open_file_flags(fd: &impl AsRawFd) -> io::Result<i32> {
    // SAFETY: F_GETFL only reads the open-file flags of a descriptor `fd` keeps open
    // for the duration of the call; it touches no memory.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };

    if flags < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(flags)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Stdout is a pipe the test also holds, so the `O_NONBLOCK` the script's
/// adoption sets on the shared open-file description is visible here.
#[test]
fn a_plain_script_exits_on_the_first_signal_with_flags_restored() {
    let application = application(
        r#"<?php
            ripht_std_stream(1);
            fwrite(STDERR, "READY\n");
            sleep(30);
            echo "finished\n";
        "#,
    );
    let (_reader, writer) = pipe().expect("stdout pipe");
    let held = writer.try_clone().expect("hold the pipe's write end");
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let flags = open_file_flags(&held).expect("F_GETFL on the held write end");

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "ripht run did not exit by SIGTERM: {:?}; stderr {}",
        exited.status,
        text(&exited.stderr)
    );
    assert!(
        exited.after_signal < FORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    assert_eq!(
        flags & libc::O_NONBLOCK,
        0,
        "stdout's open-file description is still non-blocking after the signal"
    );
}

#[test]
fn a_busy_loop_under_sigterm_exits_within_the_bound() {
    let application = application(
        r#"<?php
            fwrite(STDERR, "READY\n");
            while (true) {
            }
        "#,
    );
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}",
        exited.status
    );
    assert!(
        exited.after_signal < FORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    assert!(
        text(&exited.stderr).starts_with(FORCED_EXIT_NOTICE),
        "a forced exit announces itself on stderr: {:?}",
        text(&exited.stderr)
    );
}

/// Stdin is a pty slave the test also holds; the script adopts it, which makes
/// the terminal's open-file description non-blocking until the floor restores it.
#[test]
fn a_pty_is_blocking_again_after_a_forced_signal_exit() {
    let application = application(
        r#"<?php
            ripht_std_stream(0);
            fwrite(STDERR, "READY\n");
            while (true) {
            }
        "#,
    );
    let pty = openpty(None, None).expect("open a pty");
    let slave: OwnedFd = pty.slave;
    let mut child = ripht_run(application.path())
        .stdin(Stdio::from(
            slave.try_clone().expect("duplicate the pty slave"),
        ))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let flags = open_file_flags(&slave).expect("F_GETFL on the pty slave");

    drop(pty.master);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}",
        exited.status
    );
    assert_eq!(
        flags & libc::O_NONBLOCK,
        0,
        "the terminal is still non-blocking after a forced exit"
    );
}

#[test]
fn a_script_pcntl_handler_owns_sigterm() {
    let application = application(
        r#"<?php
            pcntl_async_signals(true);
            pcntl_signal(SIGTERM, function (): void {
                exit(7);
            });
            fwrite(STDERR, "READY\n");
            while (true) {
                usleep(1000);
            }
        "#,
    );
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);

    assert_eq!(
        exited.status.code(),
        Some(7),
        "the script's handler chose the exit: {:?}; stderr {}",
        exited.status,
        text(&exited.stderr)
    );
    assert!(
        !text(&exited.stderr).contains(FORCED_EXIT_NOTICE),
        "ripht observed a signal the script owns: {}",
        text(&exited.stderr)
    );
}

#[test]
fn an_exec_child_gets_default_sigint() {
    let application = application(
        r#"<?php
            echo exec("sh -c 'kill -INT $$; echo survived'");
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert!(
        output.status.success(),
        "{:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        "",
        "the child survived its own SIGINT"
    );
}

#[test]
fn a_pcntl_fork_child_signal_does_not_force_the_parent() {
    let application = application(
        r#"<?php
            $pid = pcntl_fork();
            if ($pid === 0) {
                posix_kill(posix_getpid(), SIGINT);
                sleep(5);
                exit(0);
            }
            pcntl_waitpid($pid, $status);
            usleep(200000);
            echo pcntl_wifsignaled($status) ? 'child-signalled:' . pcntl_wtermsig($status) : 'child-exited';
            echo "\nparent-done";
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert_eq!(
        output.status.code(),
        Some(0),
        "the parent was forced out: {:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        format!("child-signalled:{}\nparent-done", libc::SIGINT)
    );
}

/// Opens the `"signals"` endpoint and prints `READY`; `$signals` is its handle.
const SUBSCRIBE: &str = r#"<?php
    $signals = ripht_duplex_open('signals')['handle'];
    ripht_fd_arm($signals, true, false);
    fwrite(STDERR, "READY\n");
"#;

fn subscribed(rest: &str) -> TempDir {
    application(&format!("{SUBSCRIBE}{rest}"))
}

fn spawn_quiet_stdout(application: &Path) -> (Child, thread::JoinHandle<Vec<u8>>) {
    let mut child = ripht_run(application)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let stdout = thread::spawn(move || {
        let mut bytes = Vec::new();

        let _ = stdout.read_to_end(&mut bytes);

        bytes
    });

    (child, stdout)
}

/// The subscriber reads the frame and returns normally; the exit is still the
/// signal's, and nothing is forced.
#[test]
fn a_subscriber_reads_the_frame_and_the_run_exits_by_the_signal() {
    let application = subscribed(
        r#"
        ripht_fd_poll(10_000_000_000);
        $frame = ripht_fd_read($signals, 4096)['data'];
        echo substr($frame, 4);
        "#,
    );
    let (mut child, stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let stdout = stdout.join().expect("stdout reader");

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {}",
        exited.status,
        text(&exited.stderr)
    );
    assert_eq!(text(&stdout), r#"{"kind":"signal","signal":"terminate"}"#);
    assert!(
        !text(&exited.stderr).contains(FORCED_EXIT_NOTICE),
        "a cooperative exit was forced: {}",
        text(&exited.stderr)
    );
}

#[test]
fn a_subscriber_that_ignores_the_frame_is_forced_after_the_bound() {
    let application = subscribed("while (true) {}\n");
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGINT, stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGINT),
        "{:?}",
        exited.status
    );
    assert!(
        exited.after_signal >= Duration::from_millis(1900),
        "forced before the bound: {:?}",
        exited.after_signal
    );
    assert!(
        exited.after_signal < Duration::from_millis(1900) + FORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    assert!(
        text(&exited.stderr).starts_with(FORCED_EXIT_NOTICE),
        "{:?}",
        text(&exited.stderr)
    );
}

#[test]
fn a_second_signal_forces_at_once() {
    let application = subscribed("while (true) {}\n");
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");

    // SAFETY: `kill` only signals the child this test spawned and has not reaped.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    thread::sleep(Duration::from_millis(200));

    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}",
        exited.status
    );
    assert!(
        exited.after_signal < Duration::from_millis(1500),
        "the second signal waited for the bound: {:?}",
        exited.after_signal
    );
}

/// A script whose `pcntl_signal` handlers own both signals gets a subscription
/// that ends at once.
#[test]
fn a_script_owning_both_signals_reads_end_of_file_from_the_endpoint() {
    let application = application(
        r#"<?php
            pcntl_signal(SIGINT, function (): void {});
            pcntl_signal(SIGTERM, function (): void {});
            $signals = ripht_duplex_open('signals')['handle'];
            ripht_fd_arm($signals, true, false);
            $started = hrtime(true);
            ripht_fd_poll(5_000_000_000);
            echo json_encode([
                'data' => ripht_fd_read($signals, 4096)['data'] ?? null,
                'waited_ms' => intdiv(hrtime(true) - $started, 1_000_000),
            ]);
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout is not JSON ({error}): {}; stderr {}",
                text(&output.stdout),
                text(&output.stderr)
            )
        });

    assert!(output.status.success(), "{:?}; {report}", output.status);
    assert_eq!(report["data"], "", "the subscription did not end: {report}");
    assert!(
        report["waited_ms"]
            .as_i64()
            .is_some_and(|waited| waited < 1000),
        "{report}"
    );
}

/// Opens `"signals"`, waits up to three seconds for it, and prints what arrived
/// and how long the wait took, as JSON.
const PROBE_SUBSCRIPTION: &str = r#"
    $opened = ripht_duplex_open('signals');
    if (($opened['ok'] ?? false) !== true) {
        echo json_encode(['opened' => $opened]);
    } else {
        ripht_fd_arm($opened['handle'], true, false);
        $started = hrtime(true);
        ripht_fd_poll(3_000_000_000);
        echo json_encode([
            'data' => ripht_fd_read($opened['handle'], 4096)['data'] ?? null,
            'waited_ms' => intdiv(hrtime(true) - $started, 1_000_000),
        ]);
    }
"#;

/// The subscription a child saw: it ended at once, or was never opened.
fn assert_no_live_subscription(report: &serde_json::Value) {
    if report["opened"].is_object() {
        assert_eq!(report["opened"]["reason"], "unknown_endpoint", "{report}");

        return;
    }

    assert_eq!(
        report["data"], "",
        "the child's subscription stayed open: {report}"
    );
    assert!(
        report["waited_ms"]
            .as_i64()
            .is_some_and(|waited| waited < 1000),
        "{report}"
    );
}

fn json_line(stdout: &[u8], prefix: &str) -> serde_json::Value {
    let text = text(stdout);
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix} line in {text:?}"));

    serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("{prefix} is not JSON ({error}): {line}"))
}

#[test]
fn a_pcntl_fork_child_gets_no_live_signal_subscription() {
    let application = application(&format!(
        r#"<?php
            $pid = pcntl_fork();
            if ($pid === 0) {{
                echo "CHILD:";
                {PROBE_SUBSCRIPTION}
                echo "\n";
                exit(0);
            }}
            pcntl_waitpid($pid, $status);
            echo "PARENT:" . pcntl_wexitstatus($status) . "\n";
        "#
    ));
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert!(
        output.status.success(),
        "{:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert_no_live_subscription(&json_line(&output.stdout, "CHILD:"));
    assert!(
        text(&output.stdout).contains("PARENT:0"),
        "{}",
        text(&output.stdout)
    );
}

#[test]
fn a_process_run_child_gets_no_live_signal_subscription() {
    let application = application(
        r#"<?php
            $run = ripht_process_run();
            if (($run['ok'] ?? false) !== true) {
                echo "PARENT:" . json_encode($run) . "\n";
                return;
            }
            pcntl_waitpid($run['pid'], $status);
            echo "PARENT:" . pcntl_wexitstatus($status) . "\n";
        "#,
    );

    fs::create_dir(application.path().join("vendor")).expect("create vendor");
    fs::write(application.path().join("composer.json"), "{}").expect("write composer.json");
    fs::write(
        application.path().join("vendor/autoload.php"),
        format!(
            r#"<?php
                namespace Ripht\Runtime;

                final class ForkChild
                {{
                    public static function main(): int
                    {{
                        echo "CHILD:";
                        {PROBE_SUBSCRIPTION}
                        echo "\n";

                        return 0;
                    }}
                }}
            "#
        ),
    )
    .expect("write vendor/autoload.php");

    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert!(
        output.status.success(),
        "{:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert!(
        text(&output.stdout).contains("PARENT:0"),
        "the fork child failed: {}; stderr {}",
        text(&output.stdout),
        text(&output.stderr)
    );
    assert_no_live_subscription(&json_line(&output.stdout, "CHILD:"));
}
