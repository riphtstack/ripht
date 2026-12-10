//! The worker and the fork child remove their markers from the process
//! environment only while the process runs one thread.
//!
//! `remove_var` races any other thread reading the environment, so with a
//! second thread running the worker refuses to start and the fork child refuses
//! to boot, and the process title is not captured. Without the harness, `main`
//! is the only thread until a case spawns one; each case runs in its own
//! process.

use std::process::{Command, ExitCode};
use std::thread;

use ripht::ApplicationWorkerErrorKind;
use ripht::advanced::extension::EngineProcess;
use ripht::advanced::serve::run_application_worker;
use ripht::extension::RegisteredExtensions;

const CASE: &str = "RIPHT_ENVIRONMENT_THREADS_CASE";
const WORKER_MARKERS: [&str; 2] = ["RIPHT_WORKER", "RIPHT_WORKER_FUNCTION_TRACING"];

fn park_a_thread() {
    thread::spawn(thread::park);
}

fn set_worker_markers() {
    for marker in WORKER_MARKERS {
        // SAFETY: this process runs one thread until a case parks another.
        unsafe { std::env::set_var(marker, "left") };
    }
}

/// The worker with a second thread: refused, markers left in place. Windows
/// serializes environment access, so there the markers go and the worker
/// proceeds.
fn worker_with_another_thread(error: ripht::ApplicationWorkerError) {
    if cfg!(windows) {
        worker_got_past_the_environment(error);
        return;
    }
    assert_eq!(error.kind(), ApplicationWorkerErrorKind::Environment);
    assert!(error.to_string().contains("threads run"), "{error}");
    for marker in WORKER_MARKERS {
        assert_eq!(std::env::var(marker).as_deref(), Ok("left"));
    }
}

/// The worker removed its markers and went on to its handshake, which fails on
/// the empty standard input every case runs with.
fn worker_got_past_the_environment(error: ripht::ApplicationWorkerError) {
    assert_ne!(
        error.kind(),
        ApplicationWorkerErrorKind::Environment,
        "{error}"
    );
    for marker in WORKER_MARKERS {
        assert_eq!(std::env::var_os(marker), None, "{marker} survived");
    }
}

/// The fork child exits with its refusal status; `parked` adds a second thread.
fn fork_child(parked: bool) -> ! {
    if parked {
        park_a_thread();
    }
    let _ = EngineProcess::enter(RegisteredExtensions::default());
    unreachable!("a fork child never returns from enter");
}

fn run(case: &str, environment: &[(&str, &str)]) -> std::process::Output {
    Command::new(std::env::current_exe().expect("test executable"))
        .env(CASE, case)
        .envs(environment.iter().copied())
        .output()
        .expect("case process runs")
}

fn main() -> ExitCode {
    match std::env::var(CASE).as_deref() {
        Ok("worker") => {
            set_worker_markers();
            park_a_thread();
            worker_with_another_thread(
                run_application_worker().expect_err("the worker refuses to start"),
            );
            return ExitCode::SUCCESS;
        }
        Ok("worker-joined") => {
            // Linux and macOS count a joined thread until the kernel releases
            // it. The environment check runs first on every call, ahead of
            // the handshake that fails without a host.
            for _ in 0..500 {
                set_worker_markers();
                thread::spawn(|| {}).join().expect("the thread ends");
                worker_got_past_the_environment(
                    run_application_worker().expect_err("the worker has no host"),
                );
            }
            return ExitCode::SUCCESS;
        }
        Ok("worker-alone") => {
            set_worker_markers();
            worker_got_past_the_environment(
                run_application_worker().expect_err("the worker has no host"),
            );
            return ExitCode::SUCCESS;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Ok("worker-in") => {
            set_worker_markers();
            let process = EngineProcess::enter(RegisteredExtensions::default())
                .expect("the engine process enters");
            park_a_thread();
            worker_with_another_thread(
                ripht::advanced::serve::run_application_worker_in(&process)
                    .expect_err("the floor worker refuses to start"),
            );
            return ExitCode::SUCCESS;
        }
        Ok("title-parked") => {
            let process = EngineProcess::enter(RegisteredExtensions::default())
                .expect("the engine process enters");
            park_a_thread();
            // SAFETY: nothing reads the arguments afterwards.
            let captured = unsafe { process.capture_process_title() };
            if cfg!(windows) {
                assert!(captured.expect("Windows serializes the environment"));
            } else {
                let error = captured.expect_err("the capture is refused");
                assert!(error.to_string().contains("threads run"), "{error}");
            }
            return ExitCode::SUCCESS;
        }
        Ok("title-alone") => {
            let process = EngineProcess::enter(RegisteredExtensions::default())
                .expect("the engine process enters");
            let supported = cfg!(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ));
            for _ in 0..2 {
                // SAFETY: nothing reads the arguments afterwards.
                let captured = unsafe { process.capture_process_title() };
                assert_eq!(captured.expect("one thread runs"), supported);
            }
            // The environment moved to a copy and still reads.
            assert_eq!(std::env::var(CASE).as_deref(), Ok("title-alone"));
            return ExitCode::SUCCESS;
        }
        Ok("fork-parked") => fork_child(true),
        Ok("fork-alone") => fork_child(false),
        _ => {}
    }

    for case in [
        "worker",
        "worker-alone",
        "worker-joined",
        "title-parked",
        "title-alone",
    ] {
        let worker = run(case, &[]);
        assert!(worker.status.success(), "{case}: {worker:?}");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let worker = run("worker-in", &[]);
        assert!(worker.status.success(), "{worker:?}");
    }

    let child = [("RIPHT_FORK_CHILD", "1"), ("RIPHT_FORK_CHILD_FD", "999")];
    let parked = run("fork-parked", &child);
    let stderr = String::from_utf8_lossy(&parked.stderr);
    assert_eq!(parked.status.code(), Some(98), "{stderr}");
    assert_eq!(stderr.contains("threads run"), !cfg!(windows), "{stderr}");

    // Alone, the child gets past the environment to its own boot, which fails
    // on the descriptor this case never passed.
    let alone = run("fork-alone", &child);
    let stderr = String::from_utf8_lossy(&alone.stderr);
    assert_eq!(alone.status.code(), Some(98), "{stderr}");
    assert!(!stderr.contains("threads run"), "{stderr}");

    println!("environment_threads: cases passed");
    ExitCode::SUCCESS
}
