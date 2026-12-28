//! However a served request ends, the worker's next request finds nothing it
//! left open.
//!
//! This binary is its own PHP worker. One worker serves `request_end_hold.php`
//! and then `request_end_probe.php`, the scripts the in-process engine test
//! runs, and the shutdown function and destructor run as they do there. The
//! worker keeps its process across both, except when the request timeout
//! kills it, as php-fpm's `request_terminate_timeout` kills its child: then
//! neither the shutdown function nor the destructor runs and the probe runs in
//! the replacement. A host abort stops delivery and the script runs to its
//! end. A worker recycled after `max_requests` hands the probe to its
//! replacement.
//!
//! A script that calls `fastcgi_finish_request()` keeps the worker until it
//! ends, and a request sent meanwhile waits.

#[cfg(unix)]
#[path = "request_end_resources/unix.rs"]
mod unix;

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    unix::main()
}

#[cfg(not(unix))]
fn main() {}
