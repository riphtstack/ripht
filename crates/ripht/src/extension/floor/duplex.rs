//! The duplex runtime: what `ripht_duplex_open(endpoint)` does.
//!
//! It mints a connected pair ([`Reactor::duplex_pair`]), registers the PHP end as an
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
//! built. The engine entry fills the floor's [`DuplexEndpoints`] with it once, before
//! any PHP runs ([`DuplexEndpoints::fill`]); until then every open is refused
//! `unknown_endpoint`.
//!
//! Each opened handler runs inside `catch_unwind`, so a panicking handler ends only
//! its own thread: its socket end drops and the PHP side reads EOF. That containment
//! holds under `panic = "unwind"`; a binary built with `panic = "abort"` loses it.
//!
//! Every handler thread's `JoinHandle` is kept, so shutdown can wait a bounded grace
//! for handlers to finish ([`DuplexEndpoints::join_handlers`]) instead of abandoning
//! them mid-frame.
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

use std::collections::BTreeMap;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
#[cfg(any(test, unix))]
use std::time::Duration;
use std::time::Instant;

use super::endpoint::DuplexSocket;
use super::protocol::UNKNOWN_ENDPOINT;
use super::reactor::Reactor;
use super::sys;
use crate::extension::duplex::DuplexHandler;

/// The named endpoints an extension set registered, by name.
pub(crate) type EndpointTable = BTreeMap<String, DuplexHandler>;

/// The floor's duplex endpoints: the endpoint table and every handler thread spawned
/// and not yet joined.
pub(crate) struct DuplexEndpoints {
    /// Filled once by the engine entry, not at construction: the floor's natives
    /// capture these endpoints while their own extension registers, before the
    /// extensions after it have registered their endpoints, and a process that never
    /// entered keeps refusing `unknown_endpoint`.
    endpoints: OnceLock<EndpointTable>,
    handlers: Mutex<Handlers>,
    exits: Arc<Exits>,
}

/// Every handler thread spawned and not yet joined, and the id the next one gets.
struct Handlers {
    running: Vec<(u64, JoinHandle<()>)>,
    next: u64,
}

/// The ids of handler threads whose body has ended and that are not joined yet,
/// and the condition a join waits on for one more.
struct Exits {
    ended: Mutex<Vec<u64>>,
    changed: Condvar,
}

/// Records its handler thread's end when dropped, at the end of the thread body,
/// whether the body returned or unwound.
struct ExitSignal {
    exits: Arc<Exits>,
    id: u64,
}

impl Drop for ExitSignal {
    fn drop(&mut self) {
        lock(&self.exits.ended).push(self.id);
        self.exits.changed.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DuplexEndpoints {
    /// Endpoints with no table and no handler threads yet.
    pub(crate) fn new() -> Self {
        Self {
            endpoints: OnceLock::new(),
            handlers: Mutex::new(Handlers {
                running: Vec::new(),
                next: 0,
            }),
            exits: Arc::new(Exits {
                ended: Mutex::new(Vec::new()),
                changed: Condvar::new(),
            }),
        }
    }

    /// Sets the endpoint table, once. Returns whether this call set it.
    pub(crate) fn fill(&self, endpoints: EndpointTable) -> bool {
        self.endpoints.set(endpoints).is_ok()
    }

    /// Opens a duplex channel to `endpoint`: registers the PHP end as an opaque
    /// reactor handle and spawns the endpoint's handler on its own thread with the
    /// other end. Returns the handle, or a refusal reason — `unknown_endpoint` when
    /// the table is not filled or the name is not in it, a socketpair failure reason,
    /// or a thread-spawn failure reason.
    pub(crate) fn open(&self, reactor: &Reactor, endpoint: &str) -> Result<u64, String> {
        let Some(handler) = self
            .endpoints
            .get()
            .and_then(|endpoints| endpoints.get(endpoint))
        else {
            return Err(UNKNOWN_ENDPOINT.to_string());
        };

        self.open_handler(reactor, handler.clone())
    }

    /// Opens a duplex channel served by `handler`, as [`open`](Self::open) does once
    /// the name resolved. Returns the PHP end's handle, a socketpair failure reason,
    /// or a thread-spawn failure reason.
    fn open_handler(&self, reactor: &Reactor, handler: DuplexHandler) -> Result<u64, String> {
        reactor.open()?;
        let (handle, endpoint_end) = reactor.duplex_pair()?;

        // A failed spawn has already dropped `endpoint_end`; closing the PHP end too
        // keeps the refused open from leaving a registered handle behind.
        if let Err(error) = self.spawn_tracked(move || serve_contained(&handler, endpoint_end)) {
            let _ = reactor.close(handle);

            return Err(format!("duplex_spawn: {error}"));
        }

        Ok(handle)
    }

    /// Runs `body` on its own tracked thread, whose end the join is told of, and
    /// joins the tracked threads that already ended.
    fn spawn_tracked(&self, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let mut handlers = lock(&self.handlers);
        let id = handlers.next;
        let signal = ExitSignal {
            exits: Arc::clone(&self.exits),
            id,
        };
        let joiner = sys::spawn_masked(thread::Builder::new(), move || {
            let _signal = signal;

            body();
        })?;

        handlers.next += 1;
        handlers.running.push((id, joiner));
        self.join_ended(&mut handlers);

        Ok(())
    }

    /// Tracks `body` as a running handler on its own thread, as [`open`](Self::open)
    /// does for the handler it spawns.
    #[cfg(all(test, unix))]
    pub(crate) fn track_handler(&self, body: impl FnOnce() + Send + 'static) {
        self.spawn_tracked(body).expect("spawn a tracked handler");
    }

    /// Joins every tracked thread whose end was signaled. Its body has ended, so
    /// the join waits only for the thread's own exit. Returns how many still run.
    fn join_ended(&self, handlers: &mut Handlers) -> usize {
        let ended = std::mem::take(&mut *lock(&self.exits.ended));
        let (finished, running): (Vec<_>, Vec<_>) = handlers
            .running
            .drain(..)
            .partition(|(id, _)| ended.contains(id));

        handlers.running = running;

        for (_, joiner) in finished {
            // A handler's panic is contained inside its body, so a join error
            // cannot occur; ignoring it keeps shutdown from unwinding either way.
            let _ = joiner.join();
        }

        handlers.running.len()
    }

    /// Joins every handler thread that finishes within `grace`, and never blocks past
    /// it: it parks until a handler signals its end or the deadline passes.
    /// Handlers still running when `grace` ends stay tracked, so a later call can
    /// join them. Returns how many are still running.
    #[cfg(any(test, unix))]
    pub(crate) fn join_handlers(&self, grace: Duration) -> usize {
        self.join_handlers_until(super::deadline_after(grace))
    }

    /// Joins every handler thread that finishes before `deadline`, and never
    /// blocks past it. Returns how many are still running.
    pub(crate) fn join_handlers_until(&self, deadline: Instant) -> usize {
        loop {
            let still_running = self.join_ended(&mut lock(&self.handlers));

            if still_running == 0 {
                return 0;
            }

            let mut ended = lock(&self.exits.ended);

            while ended.is_empty() {
                let now = Instant::now();

                if now >= deadline {
                    return still_running;
                }

                ended = self
                    .exits
                    .changed
                    .wait_timeout(ended, deadline - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }
}

/// Runs `handler` with `socket`. A panic stops at `catch_unwind` here: the
/// handler's socket end drops during the unwind, so the peer reads EOF, and the
/// panic never reaches the thread boundary or the process.
fn serve_contained(handler: &DuplexHandler, socket: DuplexSocket) {
    // `AssertUnwindSafe`: the thread owns `socket` outright. What the handler
    // captured is shared with every other endpoint it serves, so a handler must
    // leave its captured state usable after a call that panics partway; a std
    // `Mutex` it holds poisons.
    let _ = panic::catch_unwind(AssertUnwindSafe(move || handler(socket)));
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::{Arc, Weak};
    use std::time::{Duration, Instant};

    use super::{DuplexEndpoints, serve_contained};
    use crate::extension::duplex::DuplexHandler;

    /// Runs `handler` on a plain thread, contained as an opened endpoint's is.
    fn spawn_handler(
        handler: DuplexHandler,
        socket: DuplexSocket,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new().spawn(move || serve_contained(&handler, socket))
    }
    use crate::extension::floor::endpoint::DuplexSocket;
    use crate::extension::floor::reactor::Reactor;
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
    fn an_open_before_the_table_is_filled_is_an_unknown_endpoint() {
        let endpoints = DuplexEndpoints::new();

        assert_eq!(
            endpoints.open(&Reactor::new(), "anything").err().as_deref(),
            Some("unknown_endpoint")
        );
    }

    #[test]
    fn a_filled_table_opens_its_endpoint_and_refuses_another_name() {
        let endpoints = DuplexEndpoints::new();
        let reactor = Reactor::new();

        assert!(endpoints.fill(labels("first", "second").duplex_registrations().table()));
        assert!(
            !endpoints.fill(super::EndpointTable::new()),
            "the table is filled once"
        );
        assert_eq!(
            endpoints.open(&reactor, "gamma").err().as_deref(),
            Some("unknown_endpoint")
        );

        let handle = endpoints.open(&reactor, "alpha").expect("open alpha");

        assert_eq!(read_to_end(&reactor, handle), b"first");
        reactor.close(handle).expect("close the PHP end");
        assert_eq!(endpoints.join_handlers(Duration::from_secs(5)), 0);
    }

    /// Reads `handle` through the reactor, as the fd natives do, until end of stream.
    fn read_to_end(reactor: &Reactor, handle: u64) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = Vec::new();

        reactor.arm(handle, true, false).expect("arm");

        loop {
            assert!(Instant::now() < deadline, "the stream never ended");
            let ready = reactor.poll(Some(Duration::from_millis(50))).expect("poll");

            if !ready.iter().any(|fact| fact.id == handle && fact.readable) {
                continue;
            }

            let bytes = reactor.read(handle, 4096).expect("PHP read");

            if bytes.is_empty() {
                return received;
            }

            received.extend_from_slice(&bytes);
        }
    }

    /// PHP's end of an opened channel, driven through the reactor as the fd
    /// natives drive it, gets back what it wrote from the endpoint's thread.
    #[test]
    fn an_opened_endpoint_echoes_what_the_php_end_writes() {
        let endpoints = DuplexEndpoints::new();
        let reactor = Reactor::new();
        let handle = endpoints
            .open_handler(&reactor, Arc::new(echoes))
            .expect("open the echo endpoint");

        assert_eq!(
            reactor.write(handle, MESSAGE).expect("PHP write"),
            MESSAGE.len()
        );
        assert_eq!(read_to_end(&reactor, handle), MESSAGE);
        reactor.close(handle).expect("close the PHP end");
        assert_eq!(endpoints.join_handlers(Duration::from_secs(5)), 0);
    }

    #[test]
    fn join_handlers_never_blocks_past_its_deadline() {
        let endpoints = DuplexEndpoints::new();
        let (endpoint_end, _peer) = DuplexSocket::pair().expect("pair");

        endpoints
            .spawn_tracked(move || lingers(endpoint_end))
            .expect("spawn");

        let started = Instant::now();
        let deadline = started + Duration::from_millis(20);
        let still_running = endpoints.join_handlers_until(deadline);

        assert!(started.elapsed() < Duration::from_millis(300));
        assert_eq!(still_running, 1);
        assert_eq!(endpoints.join_handlers(Duration::from_secs(5)), 0);
    }

    #[test]
    fn a_past_handler_deadline_returns_without_another_grace() {
        let endpoints = DuplexEndpoints::new();
        let (endpoint_end, _peer) = DuplexSocket::pair().expect("pair");

        endpoints
            .spawn_tracked(move || lingers(endpoint_end))
            .expect("spawn");

        let started = Instant::now();
        let still_running = endpoints.join_handlers_until(started);

        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(still_running, 1);
        assert_eq!(endpoints.join_handlers(Duration::from_secs(5)), 0);
    }

    /// The join parks on the handler's end, not on a timer: a handler that ends
    /// partway through a 2 s grace lets the join return right after it.
    #[test]
    fn join_handlers_returns_as_soon_as_a_handler_ends() {
        let endpoints = DuplexEndpoints::new();
        let (ended_tx, ended_rx) = std::sync::mpsc::channel();

        endpoints
            .spawn_tracked(move || {
                std::thread::sleep(Duration::from_millis(300));
                let _ = ended_tx.send(Instant::now());
            })
            .expect("spawn");

        let still_running = endpoints.join_handlers_until(Instant::now() + Duration::from_secs(2));
        let returned = Instant::now();
        let ended = ended_rx.recv().expect("the handler ended");

        assert_eq!(still_running, 0);
        assert!(
            returned.duration_since(ended) < Duration::from_millis(50),
            "the join returned {:?} after the handler ended",
            returned.duration_since(ended)
        );
    }

    /// A panicking handler still signals its end, so the join does not wait out its
    /// grace for it.
    #[test]
    fn a_panicking_tracked_handler_still_ends_the_join() {
        let endpoints = DuplexEndpoints::new();
        let (endpoint_end, _peer) = DuplexSocket::pair().expect("pair");
        let hook = std::panic::take_hook();

        std::panic::set_hook(Box::new(|_| {}));
        endpoints
            .spawn_tracked(move || {
                serve_contained(&(Arc::new(panics) as DuplexHandler), endpoint_end)
            })
            .expect("spawn");

        let started = Instant::now();
        let still_running = endpoints.join_handlers(Duration::from_secs(2));

        std::panic::set_hook(hook);
        assert_eq!(still_running, 0);
        assert!(started.elapsed() < Duration::from_secs(1));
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
            .table()
            .remove(endpoint)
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
                .table()
                .remove("alpha")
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
