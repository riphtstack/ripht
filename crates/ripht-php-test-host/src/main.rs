//! `test-host`: runs one ripht-php test script with the runtime floor, the
//! test-only duplex endpoints, and the test-only offload jobs.
//!
//! ```text
//! test-host <script> [KEY=VALUE…] [--no-fp-secret] [--signals]
//!           [--signals-subscribe-delay=<ms>] [--signals-stop-bound=<ms>]
//! -> EngineProcess::enter(floor, echo, offload jobs)
//!                                        a fork child boots here and exits
//!    with --signals, the "signals" endpoint too
//!    with a subscribe delay, "signals" sleeps <ms> before registering
//!    with a stop bound, "signals" too
//! -> fork boot from the script's Composer project, if any
//! -> ephemeral fingerprint secret, unless --no-fp-secret
//! -> start: sapi_name cli, max_execution_time 0
//! -> with any signals flag, observe SIGINT and SIGTERM, within the
//!    stop bound when one is given
//! -> run the script, KEY=VALUE pairs as its environment
//! -> print the buffered body, exit with the script's status,
//!    or by the signal once one was observed
//! ```
//!
//! On Windows there is no fork boot and no signal observation: `--signals`,
//! `--signals-subscribe-delay` and `--signals-stop-bound` refuse, and a script
//! runs with the floor, `echo`, and the offload jobs alone.
//!
//! Test policy only: this binary stands in for `ripht run` wherever a test script
//! needs an endpoint or a startup choice the real host never offers.

use std::process::ExitCode;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod delayed_signals;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod echo;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod host;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod offload;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn main() -> ExitCode {
    host::main()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn main() -> ExitCode {
    eprintln!("test-host requires linux, macos, or windows");

    ExitCode::from(1)
}
