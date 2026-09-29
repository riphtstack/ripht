//! The duplex runtime: what `ripht_duplex_open(endpoint)` does.
//!
//! It mints a socketpair, registers the PHP end as an opaque reactor handle, and
//! hands the OTHER end to the NAMED endpoint's handler on its own OS thread.
//! Endpoints carry OPAQUE `[u32-BE len][body]` frame bytes: ripht never interprets a
//! frame's schema and never names a real endpoint. The handler runs OFF the PHP
//! thread and never enters the PHP engine, so the occupancy model is untouched —
//! exactly like the offload worker.
//!
//! The endpoint table is the one the extensions registered through
//! [`DuplexRegistry`](crate::extension::duplex::DuplexRegistry) while their set was
//! built. The engine entry hands the built set to [`install_endpoints`] once, before
//! any PHP runs; until then every open is refused `unknown_endpoint`.
//!
//! Each opened handler runs inside `catch_unwind`, so a panicking handler ends only
//! its own thread: its socket end drops and the PHP side reads EOF. That containment
//! holds under `panic = "unwind"`; a binary built with `panic = "abort"` loses it.
//!
//! Every handler thread's `JoinHandle` is kept, so shutdown can wait a bounded grace
//! for handlers to finish ([`join_handlers`]) instead of abandoning them mid-frame.
//!
//! A handler that waits for the PHP side to finish must not rely on one blocking
//! `recv` to report it: on macOS a thread blocked in `recv` on an AF_UNIX stream
//! socket can miss the wakeup for a half-close that lands just after the peer's last
//! bytes, although the end of stream is already readable (measured). Bound the read
//! with a receive timeout and re-read on `WouldBlock`/`TimedOut`, keeping a partly
//! read frame.

use std::io;
use std::os::fd::OwnedFd;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::reactor;
use crate::extension::RegisteredExtensions;
use crate::extension::duplex::DuplexHandler;

/// How long [`join_handlers`] sleeps between checks for finished handlers.
const JOIN_POLL: Duration = Duration::from_millis(5);

/// The registered extension set whose endpoints the process serves, set once.
static ENDPOINTS: OnceLock<&'static RegisteredExtensions> = OnceLock::new();

/// Every handler thread spawned and not yet joined.
static HANDLERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// A second [`install_endpoints`] in one process.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EndpointsInstalled;

/// Freezes `extensions` as the endpoint table this process serves. The first
/// install wins.
///
/// # Errors
///
/// Returns [`EndpointsInstalled`] when a table is already installed; the installed
/// table is unchanged.
pub(crate) fn install_endpoints(
    extensions: &'static RegisteredExtensions,
) -> Result<(), EndpointsInstalled> {
    ENDPOINTS.set(extensions).map_err(|_| EndpointsInstalled)
}

fn handlers() -> MutexGuard<'static, Vec<JoinHandle<()>>> {
    HANDLERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Opens a duplex channel to `endpoint`: registers the PHP end as an opaque reactor
/// handle and spawns the endpoint's handler on its own thread with the other end.
/// Returns the handle, or a refusal reason — `unknown_endpoint` when no table is
/// installed or the name is not in it, a socketpair failure reason, or a
/// thread-spawn failure reason.
pub(crate) fn open(endpoint: &str) -> Result<u64, String> {
    let Some(handler) = ENDPOINTS
        .get()
        .and_then(|extensions| extensions.duplex_registrations().endpoint(endpoint))
    else {
        return Err("unknown_endpoint".to_string());
    };

    reactor::open()?;
    let (handle, endpoint_end) = reactor::duplex_pair()?;

    // A failed spawn has already dropped `endpoint_end`; closing the PHP end too keeps
    // the refused open from leaving a registered handle behind.
    match spawn_handler(handler, endpoint_end) {
        Ok(joiner) => {
            let mut running = handlers();

            running.retain(|joiner| !joiner.is_finished());
            running.push(joiner);
        }
        Err(error) => {
            let _ = reactor::close(handle);

            return Err(format!("duplex_spawn: {error}"));
        }
    }

    Ok(handle)
}

/// Tracks `joiner` as a running handler, as [`open`] does for the thread it spawns.
#[cfg(test)]
pub(crate) fn track_handler(joiner: JoinHandle<()>) {
    handlers().push(joiner);
}

/// Runs `handler` on its own thread. A panic stops at `catch_unwind` inside the
/// thread body: the handler's socket end drops during the unwind, so the peer reads
/// EOF, and the panic never reaches the thread boundary or the process.
fn spawn_handler(handler: DuplexHandler, fd: OwnedFd) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().spawn(move || {
        // `AssertUnwindSafe` is sound here: the closure owns `fd` outright and shares
        // no state with any other thread, so nothing observes a half-updated value.
        let _ = panic::catch_unwind(AssertUnwindSafe(move || handler(fd)));
    })
}

/// Joins every handler thread that finishes within `grace`, and never blocks past
/// it. Handlers still running when `grace` ends stay tracked, so a later call can
/// join them. Returns how many are still running.
pub(crate) fn join_handlers(grace: Duration) -> usize {
    let deadline = Instant::now() + grace;

    loop {
        let still_running = {
            let mut running = handlers();
            let (finished, pending): (Vec<_>, Vec<_>) =
                running.drain(..).partition(|joiner| joiner.is_finished());

            *running = pending;

            for joiner in finished {
                // A handler's panic is contained inside its body, so a join error
                // cannot occur; ignoring it keeps shutdown from unwinding either way.
                let _ = joiner.join();
            }

            running.len()
        };

        let now = Instant::now();

        if still_running == 0 || now >= deadline {
            return still_running;
        }

        thread::sleep(JOIN_POLL.min(deadline - now));
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::{handlers, join_handlers, open, spawn_handler};
    use crate::extension::floor::test_globals;

    fn panics(_: OwnedFd) {
        panic!("contributed handler panicked");
    }

    fn lingers(fd: OwnedFd) {
        std::thread::sleep(Duration::from_millis(400));
        drop(fd);
    }

    #[test]
    fn panicking_handler_ends_its_thread_and_the_peer_sees_eof() {
        let (endpoint_end, mut peer) = UnixStream::pair().expect("socketpair");

        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let joined = spawn_handler(panics, OwnedFd::from(endpoint_end))
            .expect("spawn the handler thread")
            .join();
        std::panic::set_hook(hook);

        assert!(
            joined.is_ok(),
            "the handler's panic escaped its thread body"
        );

        let mut byte = [0_u8; 1];

        assert_eq!(
            peer.read(&mut byte).expect("peer read"),
            0,
            "peer must see EOF"
        );
    }

    #[test]
    fn an_open_before_any_install_is_an_unknown_endpoint() {
        assert_eq!(open("anything").err().as_deref(), Some("unknown_endpoint"));
    }

    #[test]
    fn join_handlers_never_blocks_past_its_grace() {
        let _globals = test_globals();
        let (endpoint_end, _peer) = UnixStream::pair().expect("socketpair");
        let joiner = spawn_handler(lingers, OwnedFd::from(endpoint_end)).expect("spawn");

        handlers().push(joiner);

        let started = std::time::Instant::now();
        let still_running = join_handlers(Duration::from_millis(20));

        assert!(started.elapsed() < Duration::from_millis(300));
        assert_eq!(still_running, 1);
        assert_eq!(join_handlers(Duration::from_secs(5)), 0);
    }
}
