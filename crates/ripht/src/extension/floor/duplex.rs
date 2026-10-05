//! The duplex runtime: what `ripht_duplex_open(endpoint)` does.
//!
//! It mints a connected pair ([`reactor::duplex_pair`]), registers the PHP end as an
//! opaque reactor handle, and hands the OTHER end, a
//! [`DuplexSocket`](super::DuplexSocket), to the NAMED endpoint's handler on its own
//! OS thread. The pair is an AF_UNIX socketpair on Unix and a loopback TCP connection
//! on Windows.
//!
//! Endpoints carry OPAQUE `[u32-BE len][body]` frame bytes: ripht never interprets a
//! frame's schema and never names a real endpoint. The handler runs OFF the PHP
//! thread and never enters the PHP engine, so the occupancy model is untouched —
//! exactly like the offload worker.
//!
//! The endpoint table is the one the extensions registered through
//! [`DuplexRegistry`](crate::extension::duplex::DuplexRegistry) while their set was
//! built. The engine entry installs the built set once, before any PHP runs
//! ([`super::install`]); until then every open is refused `unknown_endpoint`.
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
//! read frame. On Windows a blocked `recv` sees the half-close, and a socket timeout
//! is never set: a send it interrupts has already delivered its buffer. A handler
//! there that needs a tick goes non-blocking and waits in `WSAPoll`, or uses
//! `into_tokio`.

use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::endpoint::DuplexSocket;
use super::protocol::UNKNOWN_ENDPOINT;
use super::reactor;
use crate::extension::duplex::DuplexHandler;

/// How long [`join_handlers`] sleeps between checks for finished handlers.
const JOIN_POLL: Duration = Duration::from_millis(5);

/// Every handler thread spawned and not yet joined.
static HANDLERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn handlers() -> MutexGuard<'static, Vec<JoinHandle<()>>> {
    HANDLERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Opens a duplex channel to `endpoint`: registers the PHP end as an opaque reactor
/// handle and spawns the endpoint's handler on its own thread with the other end.
/// Returns the handle, or a refusal reason — `unknown_endpoint` when no table is
/// installed or the name is not in it, a socketpair failure reason, or a
/// thread-spawn failure reason.
pub(crate) fn open(endpoint: &str) -> Result<u64, String> {
    let Some(handler) = super::installed()
        .and_then(|extensions| extensions.duplex_registrations().endpoint(endpoint))
    else {
        return Err(UNKNOWN_ENDPOINT.to_string());
    };

    open_handler(handler)
}

/// Opens a duplex channel served by `handler`, as [`open`] does once the name
/// resolved. Returns the PHP end's handle, a socketpair failure reason, or a
/// thread-spawn failure reason.
fn open_handler(handler: DuplexHandler) -> Result<u64, String> {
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
#[cfg(all(test, unix))]
pub(crate) fn track_handler(joiner: JoinHandle<()>) {
    handlers().push(joiner);
}

/// Runs `handler` on its own thread. A panic stops at `catch_unwind` inside the
/// thread body: the handler's socket end drops during the unwind, so the peer reads
/// EOF, and the panic never reaches the thread boundary or the process.
fn spawn_handler(handler: DuplexHandler, socket: DuplexSocket) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().spawn(move || {
        // `AssertUnwindSafe`: the thread owns `socket` outright. What the handler
        // captured is shared with every other endpoint it serves, so a handler must
        // leave its captured state usable after a call that panics partway; a std
        // `Mutex` it holds poisons.
        let _ = panic::catch_unwind(AssertUnwindSafe(move || handler(socket)));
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
    use std::io::{Read, Write};
    use std::sync::{Arc, Weak};
    use std::time::{Duration, Instant};

    use super::{handlers, join_handlers, open, open_handler, spawn_handler};
    use crate::extension::floor::endpoint::DuplexSocket;
    use crate::extension::floor::{reactor, test_globals};
    use crate::extension::{
        Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
        ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
    };

    fn panics(_: DuplexSocket) {
        panic!("contributed handler panicked");
    }

    fn lingers(socket: DuplexSocket) {
        std::thread::sleep(Duration::from_millis(400));
        drop(socket);
    }

    const MESSAGE: &[u8] = b"round trip";

    /// Writes back the one [`MESSAGE`] it reads, then closes.
    fn echoes(socket: DuplexSocket) {
        let Ok(mut stream) = socket.into_std() else {
            return;
        };
        let mut message = [0_u8; MESSAGE.len()];

        if stream.read_exact(&mut message).is_ok() {
            let _ = stream.write_all(&message);
        }
    }

    #[test]
    fn panicking_handler_ends_its_thread_and_the_peer_sees_eof() {
        let (endpoint_end, peer) = DuplexSocket::pair().expect("pair");
        let mut peer = peer.into_std().expect("peer into_std");

        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let joined = spawn_handler(Arc::new(panics), endpoint_end)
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

    /// PHP's end of an opened channel, driven through the reactor as the fd
    /// natives drive it, gets back what it wrote from the endpoint's thread.
    #[test]
    fn an_opened_endpoint_echoes_what_the_php_end_writes() {
        let _globals = test_globals();
        let handle = open_handler(Arc::new(echoes)).expect("open the echo endpoint");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = Vec::new();

        assert_eq!(
            reactor::write(handle, MESSAGE).expect("PHP write"),
            MESSAGE.len()
        );
        reactor::arm(handle, true, false).expect("arm");

        loop {
            assert!(Instant::now() < deadline, "the echo never ended");
            let ready = reactor::poll(Some(Duration::from_millis(50))).expect("poll");

            if !ready.iter().any(|fact| fact.id == handle && fact.readable) {
                continue;
            }

            let bytes = reactor::read(handle, 4096).expect("PHP read");

            if bytes.is_empty() {
                break;
            }

            received.extend_from_slice(&bytes);
        }

        assert_eq!(received, MESSAGE);
        reactor::close(handle).expect("close the PHP end");
        assert_eq!(join_handlers(Duration::from_secs(5)), 0);
    }

    #[test]
    fn join_handlers_never_blocks_past_its_grace() {
        let _globals = test_globals();
        let (endpoint_end, _peer) = DuplexSocket::pair().expect("pair");
        let joiner = spawn_handler(Arc::new(lingers), endpoint_end).expect("spawn");

        handlers().push(joiner);

        let started = Instant::now();
        let still_running = join_handlers(Duration::from_millis(20));

        assert!(started.elapsed() < Duration::from_millis(300));
        assert_eq!(still_running, 1);
        assert_eq!(join_handlers(Duration::from_secs(5)), 0);
    }

    const READ_LIMIT: Duration = Duration::from_secs(5);

    /// Serves `alpha` and `beta`, each writing the label it captured.
    struct Labels {
        alpha: Arc<String>,
        beta: Arc<String>,
    }

    impl EngineExtension for Labels {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(
                ExtensionName::new("labels").expect("the extension name is valid"),
                ExtensionVersion::new(1, 0, 0),
            )
            .declares(Capability::Duplex)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            let mut duplex = registry.duplex()?;

            duplex.endpoint("alpha", says(Arc::clone(&self.alpha)))?;
            duplex.endpoint("beta", says(Arc::clone(&self.beta)))
        }
    }

    fn says(label: Arc<String>) -> impl Fn(DuplexSocket) + Send + Sync + 'static {
        move |socket: DuplexSocket| {
            if let Ok(mut stream) = socket.into_std() {
                let _ = stream.write_all(label.as_bytes());
            }
        }
    }

    fn labels(alpha: &str, beta: &str) -> RegisteredExtensions {
        ExtensionSet::default()
            .extension(Labels {
                alpha: Arc::new(alpha.to_string()),
                beta: Arc::new(beta.to_string()),
            })
            .build()
            .expect("the labels set builds")
    }

    /// Opens `endpoint` from the registered set as `open` does, on a socketpair,
    /// and returns what its handler wrote.
    fn heard(registered: &RegisteredExtensions, endpoint: &str) -> String {
        let handler = registered
            .duplex_registrations()
            .endpoint(endpoint)
            .expect("the endpoint is registered");
        let (endpoint_end, peer) = DuplexSocket::pair().expect("pair");
        let mut peer = peer.into_std().expect("peer into_std");
        peer.set_read_timeout(Some(READ_LIMIT))
            .expect("read timeout");
        let joiner = spawn_handler(handler, endpoint_end).expect("spawn");
        let mut text = String::new();

        peer.read_to_string(&mut text).expect("peer read");
        joiner.join().expect("the handler thread ends");

        text
    }

    /// A value a registered handler captured reaches every endpoint opened with
    /// it; each endpoint's thread lets go of the handler when it ends, and the
    /// value lives exactly as long as the registered set that holds the handler.
    #[test]
    fn a_captured_value_reaches_each_endpoint_and_lives_with_its_registration() {
        let registered = labels("renderer", "other");
        let watched: Weak<dyn Fn(DuplexSocket) + Send + Sync> = Arc::downgrade(
            &registered
                .duplex_registrations()
                .endpoint("alpha")
                .expect("registered"),
        );

        assert_eq!(heard(&registered, "alpha"), "renderer");
        assert_eq!(heard(&registered, "alpha"), "renderer");
        assert_eq!(
            watched.strong_count(),
            1,
            "an ended endpoint's thread still holds the handler"
        );

        drop(registered);

        assert!(
            watched.upgrade().is_none(),
            "the handler outlived the registered set that held it"
        );
    }

    /// Two endpoints registered with different captured values each see their own.
    #[test]
    fn endpoints_with_different_captured_values_each_see_their_own() {
        let registered = labels("first", "second");

        assert_eq!(heard(&registered, "alpha"), "first");
        assert_eq!(heard(&registered, "beta"), "second");
        assert_eq!(heard(&registered, "alpha"), "first");
    }
}
