//! Workers forked from one template share the OPcache it created, end when it
//! ends, and are killed by their exact process.
//!
//! This binary is its own PHP worker. `--worker <0|1>` starts PHP with
//! `opcache.validate_timestamps` set to the argument; `--threaded-worker`
//! leaves a second thread running after PHP starts. A worker whose command
//! sets `FAIL_WHILE_ENV` refuses to start while that file exists; one that sets
//! `SLOW_WHILE_ENV` writes its pid beside that file and waits while it exists.

#[cfg(unix)]
#[path = "forked_workers/unix.rs"]
mod unix;

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    unix::main()
}

#[cfg(not(unix))]
fn main() {}
