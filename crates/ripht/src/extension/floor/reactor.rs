//! The floor's fd-readiness reactor.
//!
//! The process-events capability layer has no fd registration and does not expose
//! its waiter fd, so this is a SEPARATE reactor: a `polling::Poller` (epoll,
//! kqueue, or IOCP) plus Rust-minted socket pairs. PHP holds only opaque integer
//! handles — never a raw fd — matching the reified-value discipline. Every socket
//! and descriptor call goes through the platform seam ([`sys`]); a handle owns a
//! [`sys::Owned`].
//!
//! # One reactor per floor
//!
//! A [`Reactor`] is a `Mutex<Option<Handles>>` the floor owns and its natives share
//! through an `Arc`. Every field is `Send` (`Poller`, [`sys::Owned`], plain
//! collections), so no `unsafe impl` is needed. It is shared rather than
//! thread-local because `reset` and `reset_before` wake a parked poll from off the
//! PHP thread at shutdown, and successive requests may run on different threads,
//! where a handle minted on one must stay valid on the next.
//!
//! The lock is held for exactly one native call's reactor operation. Occupancy
//! guarantees PHP never runs on two threads at once, so two natives never contend
//! for it; the only other code that could reach the reactor — duplex handler and
//! offload threads — never does (each owns its socket end outright).
//! [`poll`](Reactor::poll) still releases the lock before it blocks: it clones the
//! shared `Poller` out and waits on the clone, so no future caller outside PHP can be
//! starved by a parked wait.
//!
//! # Request-scoped reset
//!
//! [`reset`](Reactor::reset) closes every handle and restores the standard
//! descriptors' original open-file flags ([`sys::std_reset`]). Handle ids are never reused across a
//! reset — the counter keeps climbing — so an id a request held before a reset is
//! `unknown_handle` afterwards, never an alias of a newer handle. The reset also
//! drops the record of each standard stream's handle, so the next request's
//! [`adopt_std`](Reactor::adopt_std) duplicates the stream afresh.

use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::sync::TryLockError;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use polling::{Event, Events, PollMode, Poller};

use super::endpoint::DuplexSocket;
#[cfg(unix)]
use super::sys::unix::{set_cloexec, suppress_sigpipe};
use super::sys::{self, Owned};

/// The floor's fd reactor: one per [`Floor`](super::Floor), shared by the natives
/// that reach it and by the reset paths.
///
/// Cross-fork invariant: a forked child MUST NOT touch this reactor and must
/// `_exit`/be SIGKILLed rather than unwind. Never run the `OwnedFd` destructors on
/// fds inherited by the child — closing them would corrupt the parent's
/// connections. The parent's fd table and this memory stay consistent across the
/// fork because of copy-on-write and the child's separate fd table; the child
/// simply abandons both.
pub(crate) struct Reactor {
    handles: Mutex<Option<Handles>>,
}

/// An open reactor's poller and handle table.
struct Handles {
    /// Shared so [`Reactor::poll`] can wait on it without holding the reactor lock.
    poller: Arc<Poller>,
    fds: HashMap<u64, Owned>,
    armed: HashSet<u64>,
    /// Handles whose descriptor is NOT a socket (a std-stream pipe/tty adopted by
    /// [`Reactor::adopt_std`]). [`Reactor::read`] and [`Reactor::write`] pass this to
    /// [`sys::recv`] and [`sys::send`], which choose the call a standard stream needs.
    non_socket: HashSet<u64>,
    /// The request's handle for stdin, stdout, and stderr (indexed by `which`) while
    /// it stays open. [`Reactor::close`] and [`close_all`] drop the record, so the
    /// next [`Reactor::adopt_std`] duplicates the stream again.
    std_handles: [Option<u64>; 3],
    next: u64,
}

/// One readiness fact returned by [`Reactor::poll`].
pub struct Readiness {
    pub id: u64,
    pub readable: bool,
    pub writable: bool,
}

/// Locks a floor mutex. A poisoned lock is recovered, not propagated: every
/// critical section leaves its state consistent before any call that could panic,
/// and a native must answer with a value rather than unwind.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The most bytes one [`Reactor::read`] allocates, whatever `max` the caller passes.
pub const READ_CAP: usize = 1 << 20;

/// Wakes any parked [`Reactor::poll`] and closes every handle; see
/// [`Reactor::reset`].
fn close_all(slot: &mut Option<Handles>) {
    if let Some(reactor) = slot.as_mut() {
        let _ = reactor.poller.notify();

        for id in reactor.armed.drain() {
            if let Some(fd) = reactor.fds.get(&id) {
                let _ = reactor.poller.delete(fd);
            }
        }

        reactor.fds.clear();
        reactor.non_socket.clear();
        reactor.std_handles = [None; 3];
    }
}

impl Reactor {
    /// A reactor that is not open yet: [`open`](Self::open) creates its poller.
    pub(crate) fn new() -> Self {
        Self {
            handles: Mutex::new(None),
        }
    }

    fn handles(&self) -> MutexGuard<'_, Option<Handles>> {
        lock(&self.handles)
    }

    /// Opens the reactor if it is not already open. Idempotent.
    pub fn open(&self) -> Result<(), String> {
        let mut slot = self.handles();

        if slot.is_none() {
            let poller = Poller::new().map_err(|error| format!("poller_new: {error}"))?;
            *slot = Some(Handles {
                poller: Arc::new(poller),
                fds: HashMap::new(),
                armed: HashSet::new(),
                non_socket: HashSet::new(),
                std_handles: [None; 3],
                next: 1,
            });
        }

        Ok(())
    }

    fn with_handles<R>(
        &self,
        body: impl FnOnce(&mut Handles) -> Result<R, String>,
    ) -> Result<R, String> {
        let mut slot = self.handles();
        let reactor = slot
            .as_mut()
            .ok_or_else(|| "reactor_not_open".to_string())?;

        body(reactor)
    }

    /// Wakes any thread parked in [`poll`](Self::poll), then closes every handle — deregistering
    /// each armed one from the poller, then dropping every `OwnedFd` — and restores
    /// the standard descriptors' original flags. The poller and the id counter
    /// survive, so handle ids are never reused. The wake comes first so no wait is
    /// left parked on descriptors the reset is about to close; a notify that lands
    /// before any wait begins stays pending and ends the next wait at once with
    /// nothing ready, an empty return every caller already loops over. Idempotent,
    /// and safe before the reactor was ever opened.
    pub(crate) fn reset(&self) {
        close_all(&mut self.handles());
        sys::std_reset();
    }

    /// [`reset`](Self::reset) for a caller that must not wait on the thread running PHP: it
    /// retries the reactor lock every `retry` until the absolute `deadline`, and when the lock
    /// stays busy it leaves the handles open. `None` makes one non-blocking attempt. The standard
    /// descriptors' flags are restored either way. Returns whether the handles were closed.
    #[cfg(unix)]
    pub(crate) fn reset_before(&self, deadline: Option<Instant>, retry: Duration) -> bool {
        let closed = loop {
            match self.handles.try_lock() {
                Ok(mut slot) => {
                    close_all(&mut slot);

                    break true;
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    close_all(&mut poisoned.into_inner());

                    break true;
                }
                Err(TryLockError::WouldBlock) => {
                    let Some(deadline) = deadline else {
                        break false;
                    };
                    let now = Instant::now();

                    if now >= deadline {
                        break false;
                    }

                    std::thread::sleep(retry.min(deadline - now));
                }
            }
        };

        sys::std_reset();

        closed
    }

    /// Runs `body` while holding the reactor lock.
    #[cfg(all(test, unix))]
    pub(crate) fn hold_lock_while(&self, body: impl FnOnce()) {
        let _held = self.handles();

        body();
    }

    /// Adopts `source` the way [`adopt_std`](Self::adopt_std) adopts a standard descriptor, so a
    /// test can use a pipe in place of fd 0, 1, or 2.
    #[cfg(all(test, unix))]
    pub(crate) fn adopt_as_std(&self, source: std::os::fd::RawFd) -> Result<u64, String> {
        self.adopt_descriptor(source, None)
    }

    /// Mints a connected stream pair ([`sys::pair`]); returns opaque
    /// `(read_id, write_id)` handles. Both ends are `CLOEXEC` (non-inheritable on
    /// Windows) so a concurrent `ripht_process_run` fork+exec never inherits a live
    /// reactor handle.
    pub fn socketpair(&self) -> Result<(u64, u64), String> {
        let (a, b) = sys::pair("socketpair", false)?;

        self.with_handles(|reactor| {
            let id_a = reactor.next;
            reactor.next += 1;
            let id_b = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(id_a, a);
            reactor.fds.insert(id_b, b);
            Ok((id_a, id_b))
        })
    }

    /// Mints an offload socketpair: the READ side is registered in the reactor and
    /// returned as an opaque handle for PHP to arm with [`arm`](Self::arm); the WRITE side is
    /// handed back as an owned handle for a worker thread or forked child to signal
    /// completion on. Only the read side is reactor state — the write
    /// fd travels to the worker, which touches nothing in the reactor.
    ///
    /// Both ends are `CLOEXEC` (see [`sys::pair`]): the worker is an in-process
    /// thread that never `execve`s, so the flag is invisible to it and simply prevents
    /// either end leaking into a concurrent `ripht_process_run` fork+exec.
    pub fn offload_pair(&self) -> Result<(u64, Owned), String> {
        let (read_fd, write_fd) = sys::pair("offload_socketpair", false)?;

        self.with_handles(|reactor| {
            let read_id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(read_id, read_fd);
            Ok((read_id, write_fd))
        })
    }

    /// Initiates a non-blocking, deadline-cancellable outbound TCP connection and
    /// registers the socket as an opaque reactor handle (arm/poll/read/write/close
    /// all apply). The handle returns IMMEDIATELY — the connection may still be in
    /// flight — so the caller parks on WRITABLE and then calls [`connect_result`](Self::connect_result) to
    /// learn the outcome; a deadline that fires first cancels the connect simply by
    /// closing the handle. An immediate success (e.g. localhost returning `0`) is
    /// treated as connected. TLS is not yet supported.
    ///
    /// DNS resolution is synchronous (blocking); IP-literal fixtures never reach a
    /// resolver, and async DNS is out of scope for the floor.
    pub fn connect(&self, host: &str, port: u16) -> Result<u64, String> {
        use std::net::ToSocketAddrs;

        let addr = (host, port)
            .to_socket_addrs()
            .map_err(|error| format!("resolve: {error}"))?
            .next()
            .ok_or_else(|| "resolve: no address".to_string())?;
        let fd = sys::connect_tcp(addr)?;

        self.with_handles(|reactor| {
            let id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(id, fd);
            Ok(id)
        })
    }

    /// Reports the outcome of a connect initiated by [`connect`](Self::connect): `Ok(())` once
    /// connected, `Err(reason)` on failure ([`sys::connect_outcome`]). Call it after
    /// a WRITABLE readiness event.
    pub fn connect_result(&self, id: u64) -> Result<(), String> {
        self.with_handles(|reactor| {
            let fd = reactor
                .fds
                .get(&id)
                .ok_or_else(|| "unknown_handle".to_string())?;

            sys::connect_outcome(fd)
        })
    }

    /// Arms level-triggered readable/writable interest on a handle.
    pub fn arm(&self, id: u64, readable: bool, writable: bool) -> Result<(), String> {
        self.with_handles(|reactor| {
            let fd = reactor
                .fds
                .get(&id)
                .ok_or_else(|| "unknown_handle".to_string())?;
            let key = id as usize;
            let event = match (readable, writable) {
                (true, true) => Event::all(key),
                (true, false) => Event::readable(key),
                (false, true) => Event::writable(key),
                (false, false) => Event::none(key),
            };

            if reactor.armed.contains(&id) {
                reactor
                    .poller
                    .modify_with_mode(fd, event, PollMode::Level)
                    .map_err(|error| format!("modify: {error}"))?;
            } else {
                // Level mode is supported on every backend the floor builds for: epoll,
                // kqueue, and Windows IOCP (`polling` 3.11 `iocp/mod.rs`
                // `supports_level` is `true`; an undrained socket re-reports readable
                // there, measured).
                //
                // SAFETY: the fd is owned and kept alive in `fds`; it is deleted
                // before being dropped (see `disarm`/`close`).
                unsafe {
                    reactor
                        .poller
                        .add_with_mode(fd, event, PollMode::Level)
                        .map_err(|error| format!("add: {error}"))?;
                }
                reactor.armed.insert(id);
            }
            Ok(())
        })
    }

    /// Removes a handle's interest from the poller (keeps the fd open).
    pub fn disarm(&self, id: u64) -> Result<(), String> {
        self.with_handles(|reactor| {
            if reactor.armed.remove(&id)
                && let Some(fd) = reactor.fds.get(&id)
            {
                reactor
                    .poller
                    .delete(fd)
                    .map_err(|error| format!("delete: {error}"))?;
            }
            Ok(())
        })
    }

    /// Blocks until a handle is ready or the timeout elapses; `None` blocks forever.
    /// The reactor lock is released before the wait blocks (see the module docs).
    pub fn poll(&self, timeout: Option<Duration>) -> Result<Vec<Readiness>, String> {
        let poller = self.with_handles(|reactor| Ok(Arc::clone(&reactor.poller)))?;
        let mut events = Events::new();

        poller
            .wait(&mut events, timeout)
            .map_err(|error| format!("wait: {error}"))?;

        Ok(events
            .iter()
            .map(|event| Readiness {
                id: event.key as u64,
                readable: event.readable,
                writable: event.writable,
            })
            .collect())
    }

    /// Reads up to `min(max, READ_CAP)` bytes from a handle (nonblocking-safe after a
    /// readable event). A caller-supplied `max` never sizes the buffer directly: a
    /// larger `max` yields a short read, which every caller already loops over.
    pub fn read(&self, id: u64, max: usize) -> Result<Vec<u8>, String> {
        self.with_handles(|reactor| {
            let fd = reactor
                .fds
                .get(&id)
                .ok_or_else(|| "unknown_handle".to_string())?;
            let len = max.min(READ_CAP);
            let mut buffer = vec![0_u8; len];
            let read = sys::recv(fd, &mut buffer, reactor.non_socket.contains(&id))
                .map_err(|error| format!("read: {error}"))?;
            buffer.truncate(read);
            Ok(buffer)
        })
    }

    /// Writes bytes to a handle; returns the count written.
    pub fn write(&self, id: u64, bytes: &[u8]) -> Result<usize, String> {
        self.with_handles(|reactor| {
            let fd = reactor
                .fds
                .get(&id)
                .ok_or_else(|| "unknown_handle".to_string())?;

            sys::send(fd, bytes, reactor.non_socket.contains(&id))
                .map_err(|error| format!("write: {error}"))
        })
    }

    /// Mints the pair for a Rust-owned fork ([`sys::pair`]) and writes `preamble` into
    /// it.
    ///
    /// Neither end is inheritable, so neither leaks into a process anything else in
    /// this host spawns; the fork's spawn hands the CHILD end to its child alone. The
    /// PARENT end has `preamble` written to it and only then is registered in the
    /// reactor as an opaque handle for PHP, so anything PHP later writes follows the
    /// preamble in the stream. The caller drops its copy of the child end right after
    /// the spawn, leaving the child as the only holder, so a child that dies before
    /// replying reaches the parent's read as EOF (Unix) or a reset (Windows), never a
    /// hang.
    ///
    /// Both ends are blocking. The preamble is bounded well below a socket's send
    /// buffer, so the write completes without a reader.
    ///
    /// # Errors
    ///
    /// Returns a reason when the pair or the preamble write fails; nothing is
    /// registered then.
    pub fn spawn_socketpair(&self, preamble: &[u8]) -> Result<(u64, Owned), String> {
        let (parent_end, child_end) = sys::pair("spawn_socketpair", false)?;
        let mut unwritten = preamble;

        while !unwritten.is_empty() {
            match sys::send(&parent_end, unwritten, false) {
                Ok(0) => return Err("fork_preamble: write returned zero".to_string()),
                Ok(written) => unwritten = &unwritten[written..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(format!("fork_preamble: {error}")),
            }
        }

        let id = self.with_handles(|reactor| {
            let id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(id, parent_end);
            Ok(id)
        })?;
        Ok((id, child_end))
    }

    /// Mints a connected pair for a duplex endpoint ([`sys::pair`]): end A is
    /// registered in the reactor and returned as an opaque handle for PHP to
    /// arm/park/read/write; end B is handed back as the [`DuplexSocket`] the named
    /// endpoint's handler thread owns. Both ends stay in-process (the php_end in the
    /// reactor, the endpoint end on a Rust handler thread) and neither crosses an
    /// `execve` of its own — but neither is inheritable, so an unrelated concurrent
    /// `ripht_process_run` fork+exec cannot inherit them.
    pub fn duplex_pair(&self) -> Result<(u64, DuplexSocket), String> {
        // The php_end is non-blocking so the single-owner loop's one-step write
        // parks-and-resumes on a full socket instead of blocking the PHP thread
        // mid-frame (the no-HOL guarantee). The handler picks the endpoint end's mode
        // when it converts the socket, so only the php_end is set here.
        let (php_end, endpoint_end) = sys::pair("duplex_socketpair", true)?;

        self.with_handles(|reactor| {
            let id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(id, php_end);
            Ok((id, DuplexSocket(endpoint_end)))
        })
    }

    /// Adopts the socket a fork child inherited and returns its opaque handle, so the
    /// child's PHP reads the init frame and writes its reply through the same
    /// `ripht_fd_*` surface every other handle uses. No process this child spawns in
    /// turn inherits it: on Unix the end is made `CLOEXEC` here, and on Windows the
    /// child's socket check already made it non-inheritable. Called once, on the
    /// PHP thread, after the child consumed its preamble.
    ///
    /// # Errors
    ///
    /// Returns a reason when the reactor is not open or the `CLOEXEC` change fails.
    pub fn adopt(&self, socket: Owned) -> Result<u64, String> {
        #[cfg(unix)]
        {
            set_cloexec(&socket)?;
            suppress_sigpipe(&socket);
        }

        self.with_handles(|reactor| {
            let id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(id, socket);
            Ok(id)
        })
    }

    /// Returns the request's handle for a standard descriptor — `0`=stdin, `1`=stdout,
    /// `2`=stderr — adopting a DUPLICATE of it first when none is open. The handle is
    /// recorded per stream, so a repeated ask returns it again until it is closed
    /// ([`close`](Self::close)) or the request ends ([`reset`](Self::reset)); the next ask after either adopts a
    /// fresh duplicate. The adopted handle is an opaque reactor handle that behaves
    /// exactly like a socketpair end (`arm`/`poll`/`read`/`write`/`close` all apply).
    /// [`sys::adopt_std`] `dup`s `which` (the originals 0/1/2 are NEVER touched) and
    /// sets the duplicate non-blocking and `CLOEXEC`; the handle is recorded as a
    /// non-socket so [`write`](Self::write) uses `write` (a pipe/tty returns `ENOTSOCK` from
    /// `send`). SIGPIPE on that path is guarded process-wide by the host, not per-fd.
    /// Opens the poller first, so a std stream can be the first handle
    /// a process registers.
    ///
    /// NOTE: a `dup` shares the open-file description, so the `O_NONBLOCK` set here also
    /// applies to the original 0/1/2 — and, under a terminal, to the shell's own
    /// description. The original flags are therefore recorded BEFORE the change, and
    /// [`sys::std_reset`] (run by [`reset`](Self::reset), and so at every request end and at
    /// shutdown) puts them back. Closing the handle alone does not restore them.
    ///
    /// On Windows the handle is instead one end of a loopback pair whose other end a
    /// relay thread bridges to the stream, so no descriptor flag changes; a `write`
    /// on it takes at most one relay chunk ([`sys::adopt_std`]).
    ///
    /// While a std handle is adopted, the whole process sees that descriptor
    /// non-blocking: adopting fd 2 lets Rust panic messages, `eprintln!`, and libc
    /// diagnostics written to fd 2 fail with `EAGAIN` and be dropped under pipe
    /// pressure until the flags are restored. A caller relying on a blocking fd 0/1/2
    /// elsewhere must not do so while its stream is adopted.
    pub fn adopt_std(&self, which: i32) -> Result<u64, String> {
        self.adopt_std_from(which, which)
    }

    /// [`adopt_std`](Self::adopt_std) recording the handle as standard stream `which` while
    /// duplicating `source`; production passes `which` itself, and a test a pipe.
    fn adopt_std_from(&self, which: i32, source: i32) -> Result<u64, String> {
        let slot = usize::try_from(which)
            .ok()
            .filter(|slot| *slot < 3)
            .ok_or_else(|| "bad_which".to_string())?;

        self.open()?;
        if let Some(id) = self.with_handles(|reactor| Ok(reactor.std_handles[slot]))? {
            return Ok(id);
        }

        self.adopt_descriptor(source, Some(slot))
    }

    /// Adopts a duplicate of `source` as a non-socket handle, recording `source`'s
    /// original open-file flags first, and records the handle as standard stream
    /// `slot` in the same critical section. When `slot` already names an open handle
    /// by then, the new duplicate is closed and that handle returned, so two callers
    /// racing past [`adopt_std_from`](Self::adopt_std_from)'s lookup never orphan a duplicate. [`adopt_std`](Self::adopt_std)
    /// is the only production caller; it validates `source` as a standard descriptor.
    fn adopt_descriptor(&self, source: i32, slot: Option<usize>) -> Result<u64, String> {
        self.open()?;
        let fd = sys::adopt_std(source)?;

        self.with_handles(|reactor| {
            if let Some(existing) = slot
                .and_then(|slot| reactor.std_handles[slot])
                .filter(|existing| reactor.fds.contains_key(existing))
            {
                return Ok(existing);
            }

            let id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(id, fd);
            reactor.non_socket.insert(id);
            if let Some(slot) = slot {
                reactor.std_handles[slot] = Some(id);
            }
            Ok(id)
        })
    }

    /// Closes a handle (disarms then drops the fd).
    pub fn close(&self, id: u64) -> Result<(), String> {
        self.with_handles(|reactor| {
            if reactor.armed.remove(&id)
                && let Some(fd) = reactor.fds.get(&id)
            {
                let _ = reactor.poller.delete(fd);
            }
            reactor.fds.remove(&id);
            reactor.non_socket.remove(&id);
            for slot in &mut reactor.std_handles {
                if *slot == Some(id) {
                    *slot = None;
                }
            }
            Ok(())
        })
    }

    /// Half-closes a socket handle's write side: the peer reads EOF once it drains
    /// what was sent, while this handle keeps reading. A std-stream handle is a pipe or
    /// tty, which has no write half to shut, so it is refused with `not_socket`.
    pub(crate) fn shutdown_write(&self, id: u64) -> Result<(), String> {
        self.with_handles(|reactor| {
            let fd = reactor
                .fds
                .get(&id)
                .ok_or_else(|| "unknown_handle".to_string())?;
            if reactor.non_socket.contains(&id) {
                return Err("not_socket".to_string());
            }

            sys::shutdown_write(fd).map_err(|error| format!("shutdown: {error}"))
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};

    use super::*;
    #[cfg(unix)]
    use crate::extension::floor::sys::unix::restore_std_flags;
    use crate::extension::floor::test_globals;

    /// Puts a reactor handle's socket into non-blocking mode.
    fn set_nonblocking(reactor: &Reactor, id: u64) {
        reactor
            .with_handles(|handles| {
                nonblocking(
                    handles
                        .fds
                        .get(&id)
                        .ok_or_else(|| "unknown_handle".to_string())?,
                )
            })
            .expect("non-blocking");
    }

    #[cfg(unix)]
    fn nonblocking(fd: &Owned) -> Result<(), String> {
        crate::extension::floor::sys::unix::set_nonblocking(fd)
    }

    #[cfg(windows)]
    fn nonblocking(fd: &Owned) -> Result<(), String> {
        socket2::SockRef::from(fd)
            .set_nonblocking(true)
            .map_err(|error| error.to_string())
    }

    /// `F_GETFD` on the descriptor a reactor handle owns (the php_end lives in the
    /// reactor, so it is reached through the reactor lock, never a stored raw fd).
    #[cfg(unix)]
    fn descriptor_flags(reactor: &Reactor, id: u64) -> i32 {
        reactor
            .with_handles(|handles| {
                let fd = handles
                    .fds
                    .get(&id)
                    .ok_or_else(|| "unknown_handle".to_string())?;
                // SAFETY: `fd` is owned by the reactor and valid; F_GETFD only reads flags.
                Ok(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) })
            })
            .expect("handle present")
    }

    /// `F_GETFL` on an owned descriptor.
    #[cfg(unix)]
    fn open_file_flags(fd: &OwnedFd) -> i32 {
        // SAFETY: `fd` is owned and valid; F_GETFL only reads the open-file flags.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) }
    }

    /// `F_GETFL` on a raw descriptor number the test owns.
    #[cfg(unix)]
    fn raw_open_file_flags(fd: RawFd) -> i32 {
        // SAFETY: F_GETFL only reads the open-file flags of `fd`.
        unsafe { libc::fcntl(fd, libc::F_GETFL) }
    }

    /// Proven directly on the handle `duplex_pair` returns: the php_end
    /// carries `FD_CLOEXEC` (so `ripht_process_run`'s re-exec cannot inherit it) and
    /// is non-blocking (so the single-owner loop's one-step write never stalls the
    /// PHP thread on a full socket), and the endpoint_end carries `FD_CLOEXEC` too.
    #[cfg(unix)]
    #[test]
    fn duplex_pair_php_end_is_cloexec_and_nonblocking() {
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (php_id, endpoint_end) = reactor.duplex_pair().expect("duplex_pair");

        let php_fd_flags = descriptor_flags(&reactor, php_id);
        assert!(php_fd_flags >= 0, "F_GETFD on the php_end failed");
        assert!(
            php_fd_flags & libc::FD_CLOEXEC != 0,
            "I-1: the duplex php_end must carry FD_CLOEXEC",
        );

        let php_fl = reactor
            .with_handles(|handles| {
                let fd = handles
                    .fds
                    .get(&php_id)
                    .ok_or_else(|| "missing".to_string())?;
                Ok(open_file_flags(fd))
            })
            .expect("php_end present");
        assert!(php_fl >= 0, "F_GETFL on the php_end failed");
        assert!(
            php_fl & libc::O_NONBLOCK != 0,
            "I-2: the duplex php_end must be non-blocking",
        );

        let endpoint_fd_flags = descriptor_flags_of(&endpoint_end.0);
        assert!(endpoint_fd_flags >= 0, "F_GETFD on the endpoint_end failed");
        assert!(
            endpoint_fd_flags & libc::FD_CLOEXEC != 0,
            "I-1: the duplex endpoint_end must carry FD_CLOEXEC",
        );

        reactor.close(php_id).expect("close php_end");
    }

    /// `F_GETFD` on an owned descriptor (the endpoint_end is returned by value).
    #[cfg(unix)]
    fn descriptor_flags_of(fd: &OwnedFd) -> i32 {
        // SAFETY: `fd` is owned and valid; F_GETFD only reads the descriptor flags.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) }
    }

    /// A caller-supplied `max` never sizes the read buffer. `usize::MAX` would
    /// abort the process on allocation if it did; capped, it is a short read.
    #[test]
    fn fd_read_caps_the_buffer_whatever_max_the_caller_passes() {
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (read_id, write_id) = reactor.socketpair().expect("socketpair");

        assert_eq!(reactor.write(write_id, b"capped").expect("write"), 6);

        let bytes = reactor.read(read_id, usize::MAX).expect("read");

        assert_eq!(bytes, b"capped");
        assert!(bytes.capacity() <= READ_CAP);

        reactor.close(read_id).expect("close read end");
        reactor.close(write_id).expect("close write end");
    }

    /// An armed pair end reports readable once the other end writes, and keeps
    /// reporting it while the byte stays unread (level mode).
    #[test]
    fn an_armed_end_reports_readable_until_drained() {
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (read_id, write_id) = reactor.socketpair().expect("socketpair");
        reactor.arm(read_id, true, false).expect("arm");

        assert_eq!(reactor.write(write_id, b"x").expect("write"), 1);

        for _ in 0..2 {
            let ready = reactor.poll(Some(Duration::from_secs(5))).expect("poll");

            assert!(
                ready.iter().any(|fact| fact.id == read_id && fact.readable),
                "the unread byte keeps the end readable",
            );
        }

        assert_eq!(reactor.read(read_id, 16).expect("read"), b"x");

        reactor.close(read_id).expect("close read end");
        reactor.close(write_id).expect("close write end");
    }

    /// Adopting a descriptor sets `O_NONBLOCK` on the shared open-file
    /// description; the restore puts the ORIGINAL flags back. A pipe stands in for
    /// fd 0/1/2 so the test never flips the test runner's own terminal.
    #[cfg(unix)]
    #[test]
    fn adopting_a_std_fd_then_restore_leaves_the_original_flags() {
        let _globals = test_globals();
        let reactor = Reactor::new();

        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(write_end);
        let original = raw_open_file_flags(source.as_raw_fd());

        assert_eq!(original & libc::O_NONBLOCK, 0, "a fresh pipe is blocking");

        let id = reactor
            .adopt_descriptor(source.as_raw_fd(), None)
            .expect("adopt");

        assert_ne!(
            raw_open_file_flags(source.as_raw_fd()) & libc::O_NONBLOCK,
            0,
            "adoption makes the shared description non-blocking",
        );

        reactor.close(id).expect("close adopted handle");
        restore_std_flags();

        assert_eq!(raw_open_file_flags(source.as_raw_fd()), original);

        restore_std_flags();

        assert_eq!(
            raw_open_file_flags(source.as_raw_fd()),
            original,
            "a second restore changes nothing",
        );

        drop(read_end);
    }

    /// A reset never strands a wait. A thread parked in [`poll`] with a
    /// long timeout on a reactor with nothing ready returns promptly once another
    /// thread resets. The join is bounded, so a missing wake fails rather than hangs.
    #[test]
    fn reset_wakes_a_thread_blocked_in_poll() {
        let _globals = test_globals();
        let reactor = Arc::new(Reactor::new());

        reactor.open().expect("open reactor");

        let (done, finished) = std::sync::mpsc::channel();
        let parked = Arc::clone(&reactor);
        std::thread::spawn(move || {
            let _ = done.send(
                parked
                    .poll(Some(Duration::from_secs(10)))
                    .map(|ready| ready.len()),
            );
        });
        std::thread::sleep(Duration::from_millis(100));

        let started = std::time::Instant::now();
        reactor.reset();
        let polled = finished
            .recv_timeout(Duration::from_secs(1))
            .expect("the reset must wake the parked poll within 1 s");

        assert_eq!(polled, Ok(0), "a woken poll reports nothing ready");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn bounded_reset_does_not_restart_an_expired_absolute_deadline() {
        let _globals = test_globals();
        let reactor = Reactor::new();
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("the monotonic clock has advanced");

        reactor.hold_lock_while(|| {
            assert!(
                !reactor.reset_before(Some(expired), Duration::from_secs(1)),
                "the busy lock was reported as taken after the deadline"
            );
        });
    }

    /// A handle id opened before a reset is unknown afterwards — including one
    /// that was armed — and later handles never reuse it.
    #[test]
    fn reset_closes_every_handle() {
        let _globals = test_globals();
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (armed_id, plain_id) = reactor.socketpair().expect("socketpair");
        reactor.arm(armed_id, true, false).expect("arm");

        reactor.reset();

        for id in [armed_id, plain_id] {
            assert_eq!(
                reactor.write(id, b"x").err().as_deref(),
                Some("unknown_handle"),
                "handle {id} must be closed by the reset",
            );
        }

        let (after_a, after_b) = reactor.socketpair().expect("socketpair after reset");
        assert!(after_a > plain_id && after_b > plain_id);

        reactor.close(after_a).expect("close");
        reactor.close(after_b).expect("close");
    }

    /// A reset closes an adopted standard-stream handle too, restores its flags,
    /// and later handles never reuse its id.
    #[cfg(unix)]
    #[test]
    fn reset_closes_an_adopted_handle_and_restores_its_flags() {
        let _globals = test_globals();
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = write_end.into_raw_fd();
        let original = raw_open_file_flags(source);
        let adopted_id = reactor.adopt_descriptor(source, None).expect("adopt");

        reactor.reset();

        assert_eq!(
            reactor.write(adopted_id, b"x").err().as_deref(),
            Some("unknown_handle"),
            "the adopted handle must be closed by the reset",
        );
        assert_eq!(
            raw_open_file_flags(source),
            original,
            "the reset restores adopted flags too",
        );

        let (after_a, after_b) = reactor.socketpair().expect("socketpair after reset");
        assert!(after_a > adopted_id && after_b > adopted_id);

        reactor.close(after_a).expect("close");
        reactor.close(after_b).expect("close");
        // SAFETY: `source` came from `into_raw_fd` above and is closed exactly once.
        drop(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(source) });
        drop(read_end);
    }

    /// After a write half-close on end A, end B reads EOF, yet B can still write
    /// to A and A still reads it.
    #[test]
    fn shutdown_write_half_closes_a_socketpair() {
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (a, b) = reactor.socketpair().expect("socketpair");
        // Non-blocking, so a missing half-close fails the EOF read instead of hanging it.
        set_nonblocking(&reactor, b);

        reactor.shutdown_write(a).expect("shutdown_write");

        assert_eq!(reactor.read(b, 16).expect("read on b"), b"", "b reads EOF");
        assert_eq!(reactor.write(b, b"back").expect("write on b"), 4);
        assert_eq!(reactor.read(a, 16).expect("read on a"), b"back");

        reactor.close(a).expect("close a");
        reactor.close(b).expect("close b");
    }

    /// Repeated asks for one standard stream return the request's one handle; closing
    /// it lets the next ask adopt a new working handle; a reset drops the record, so
    /// the next ask never names the closed id. A pipe stands in for fd 1.
    #[cfg(unix)]
    #[test]
    fn a_std_stream_is_adopted_once_until_closed_or_reset() {
        let _globals = test_globals();
        let reactor = Reactor::new();

        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(write_end);
        let stdout = || {
            reactor
                .adopt_std_from(1, source.as_raw_fd())
                .expect("adopt")
        };

        let first = stdout();
        assert_eq!(stdout(), first, "a repeated ask returns the same handle");

        reactor.close(first).expect("close");
        let reopened = stdout();
        assert_ne!(reopened, first, "a closed handle is not handed out again");
        assert_eq!(
            reactor
                .write(reopened, b"x")
                .expect("the new handle writes"),
            1
        );
        assert_eq!(stdout(), reopened);

        reactor.reset();
        let after_reset = stdout();
        assert!(after_reset > reopened, "a reset leaves no record behind");
        assert_eq!(
            reactor
                .write(after_reset, b"y")
                .expect("writes after reset"),
            1
        );

        let mut read_end = read_end;
        let mut seen = [0_u8; 2];
        std::io::Read::read_exact(&mut read_end, &mut seen).expect("read");
        assert_eq!(&seen, b"xy");

        reactor.reset();
    }

    /// Recording a second duplicate for a stream that already has an open handle
    /// keeps the first: the second duplicate is closed, not left in the table.
    #[cfg(unix)]
    #[test]
    fn a_second_record_for_one_stream_keeps_the_first_handle() {
        let _globals = test_globals();
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(write_end);
        let handles = || {
            reactor
                .with_handles(|handles| Ok(handles.fds.len()))
                .expect("reactor")
        };

        let first = reactor
            .adopt_descriptor(source.as_raw_fd(), Some(1))
            .expect("first record");
        let held = handles();
        let second = reactor
            .adopt_descriptor(source.as_raw_fd(), Some(1))
            .expect("second record");

        assert_eq!(second, first, "the slot keeps its open handle");
        assert_eq!(handles(), held, "the second duplicate is not orphaned");

        reactor.reset();
        drop(read_end);
    }

    /// A std-stream handle is a pipe or tty; a pipe stands in for it here.
    #[cfg(unix)]
    #[test]
    fn shutdown_write_refuses_a_pipe_handle() {
        let _globals = test_globals();
        let reactor = Reactor::new();

        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(write_end);
        let id = reactor
            .adopt_descriptor(source.as_raw_fd(), None)
            .expect("adopt");

        assert_eq!(
            reactor.shutdown_write(id).err().as_deref(),
            Some("not_socket")
        );

        reactor.close(id).expect("close adopted handle");
        restore_std_flags();
        drop(read_end);
    }

    #[test]
    fn shutdown_write_refuses_an_unknown_handle() {
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");

        assert_eq!(
            reactor.shutdown_write(u64::MAX).err().as_deref(),
            Some("unknown_handle"),
        );
    }

    #[test]
    fn changing_interest_keeps_partial_reads_ready() {
        use std::io::Write;

        let reactor = Reactor::new();
        reactor.open().expect("open");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let id = reactor
            .connect("127.0.0.1", listener.local_addr().unwrap().port())
            .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let wait = || reactor.poll(Some(Duration::from_secs(1))).unwrap();
        reactor.arm(id, false, true).unwrap();
        assert!(wait().iter().any(|event| event.id == id && event.writable));
        reactor.arm(id, true, false).unwrap();
        peer.write_all(b"ab").unwrap();
        for byte in b"ab" {
            assert!(wait().iter().any(|event| event.id == id && event.readable));
            assert_eq!(reactor.read(id, 1).unwrap(), [*byte]);
        }
        reactor.close(id).unwrap();
    }

    /// A connect to a local listener reports writable and then connected.
    #[test]
    fn connect_to_a_loopback_listener_is_connected() {
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("address").port();
        let id = reactor
            .connect("127.0.0.1", port)
            .expect("the connect starts");
        reactor.arm(id, false, true).expect("arm");

        let ready = reactor.poll(Some(Duration::from_secs(5))).expect("poll");

        assert!(ready.iter().any(|fact| fact.id == id && fact.writable));
        assert_eq!(reactor.connect_result(id), Ok(()));

        reactor.close(id).expect("close");
    }
}
