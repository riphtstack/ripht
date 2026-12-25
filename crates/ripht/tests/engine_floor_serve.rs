//! The runtime floor inside a real `serve` worker.
//!
//! This binary is its own PHP worker and its own fork child: the runtime bundle
//! copies the test executable, a worker start re-enters `main`, and a
//! `ripht_process_run` inside a worker re-executes the worker. It runs without the
//! libtest harness, so the process exit code is the result.
//!
//! ```text
//! main
//! -> EngineProcess::enter(set)      a fork child boots here and never returns
//! -> is_worker_process()            worker: fork boot, SIGPIPE default, serve
//! -> otherwise                      driver: one server, every case in order
//! ```
//!
//! `enter` runs before the worker check because a fork child inherits the
//! worker's environment, including the token that marks a worker.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod support;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "engine_floor_serve/unix.rs"]
mod unix;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> std::process::ExitCode {
    unix::main()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {}
