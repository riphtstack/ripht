//! The runtime floor's engine entry, fork, preamble, and shutdown, end to end.
//!
//! The cases fork the engine process, so they run on Linux and macOS; on other
//! platforms the binary has no case to run and exits successfully.

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "engine_floor/cases.rs"]
mod cases;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use cases::main;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {}
