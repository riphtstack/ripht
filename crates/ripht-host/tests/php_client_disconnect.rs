//! A served PHP stream whose client disconnects stops at its next output
//! attempt, and the worker serves the next request with nothing the stopped
//! script held still held: its SQLite write lock and persistent connection's
//! transaction, its `flock`, its socket, its output buffers and its
//! descriptors. Shutdown functions and destructors run, as under php-fpm.
//!
//! Any other script runs to its end when its client disconnects.
//!
//! The worker is this binary in `--worker` mode. It relays the host's input
//! frames to PHP through a pipe on its stdin and notes each `client_closed`
//! control frame once the worker has read it from the pipe, so the test lets
//! the script write again only after the close reached the worker. The relay
//! needs the worker's own stdin, so the worker is executed, not forked.

#[cfg(unix)]
#[path = "php_client_disconnect/unix.rs"]
mod unix;

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    unix::main()
}

#[cfg(not(unix))]
fn main() {}
