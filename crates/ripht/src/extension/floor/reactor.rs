//! Non-blocking fd/socket readiness reactor behind the `ripht_fd_*` PHP natives.
//!
//! Uses `polling::Poller` (epoll on Linux, kqueue on macOS, IOCP on Windows)
//! paired with Rust-owned sockets ([`sys::Owned`]) exposed to PHP exclusively
//! as opaque monotonic integer handles.
//!
//! # Locking and concurrency
//!
//! One [`Reactor`] lives per [`Floor`](super::Floor) inside a `Mutex<Option<Handles>>`.
//! PHP never executes on two threads at once, so native calls do not contend
//! for the lock, and [`Reactor::poll`] clones the `Arc<Poller>` and releases
//! the lock before blocking so off-thread resets at shutdown can wake it
//! immediately.
//!
//! # Per-request reset
//!
//! [`Reactor::end_request`] deregisters and closes every open handle, and restores
//! original open-file flags on standard streams ([`sys::std_reset`]).
//! [`Reactor::reset`] wakes any parked poll before that. Handle IDs increase
//! monotonically and are never reused, so stale IDs always fail with
//! `unknown_handle`.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
#[cfg(unix)]
use std::sync::TryLockError;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use polling::{Event, Events, PollMode, Poller};

use super::endpoint::DuplexSocket;
#[cfg(unix)]
use super::sys::unix::suppress_sigpipe;
use super::sys::{self, Owned};

/// The floor's fd reactor: one per [`Floor`](super::Floor), shared by the natives
/// that reach it and by the reset paths.
///
/// A copy of the process that `pcntl_fork` made shares every connection here with its
/// parent, and waits on them with a poller of its own ([`Handles::leave_parent`]).
/// `ripht_process_run` starts a new program, which inherits none of these handles.
pub(crate) struct Reactor {
    handles: Mutex<Option<Handles>>,
}

/// An open reactor's poller and handle table.
struct Handles {
    /// Shared so [`Reactor::poll`] can wait on it without holding the reactor lock.
    poller: Arc<Poller>,
    /// The process that opened the poller.
    process: u32,
    fds: HashMap<u64, Owned>,
    /// What each armed handle is watched for.
    armed: HashMap<u64, Event>,
    /// The handles [`Reactor::connect`] returned whose connection is not open.
    connecting: HashMap<u64, Connect>,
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

/// A TCP connection that is not open.
enum Connect {
    /// The handle's socket is connecting to `address`.
    Trying {
        address: SocketAddr,
        untried: std::vec::IntoIter<SocketAddr>,
        /// Each address that failed, with its reason.
        failures: Vec<String>,
    },
    /// No address is left; the reason names every one.
    Failed(String),
}

/// Starts connecting to the first of `untried` that a connection can be started to,
/// and adds each address before it to `failures`.
fn start_connect(
    untried: &mut std::vec::IntoIter<SocketAddr>,
    failures: &mut Vec<String>,
) -> Option<(SocketAddr, Owned)> {
    for address in untried {
        match sys::connect_tcp(address) {
            Ok(socket) => return Some((address, socket)),
            Err(reason) => failures.push(format!("{address}: {reason}")),
        }
    }

    None
}

fn connect_failed(failures: &[String]) -> String {
    format!("connect_failed: {}", failures.join("; "))
}

fn new_poller() -> Result<Arc<Poller>, String> {
    Poller::new()
        .map(Arc::new)
        .map_err(|error| format!("poller_new: {error}"))
}

impl Handles {
    /// Gives a copy of the process that `pcntl_fork` made a poller of its own, which
    /// watches what its parent's does. The copy has its parent's epoll on Linux, and
    /// none of its kqueue on macOS.
    fn leave_parent(&mut self) -> Result<(), String> {
        let process = std::process::id();
        if self.process == process {
            return Ok(());
        }

        // Dropping the parent's poller would end the parent's waits.
        std::mem::forget(std::mem::replace(&mut self.poller, new_poller()?));
        self.process = process;
        for (id, interest) in std::mem::take(&mut self.armed) {
            self.watch(id, interest)?;
        }

        Ok(())
    }

    /// Watches a handle for `interest`, in place of what it was watched for.
    fn watch(&mut self, id: u64, interest: Event) -> Result<(), String> {
        let fd = self
            .fds
            .get(&id)
            .ok_or_else(|| "unknown_handle".to_string())?;

        if self.armed.contains_key(&id) {
            self.poller
                .modify_with_mode(fd, interest, PollMode::Level)
                .map_err(|error| format!("modify: {error}"))?;
        } else {
            // Level mode is supported on every backend the floor builds for: epoll,
            // kqueue, and Windows IOCP (`polling` 3.11 `iocp/mod.rs`
            // `supports_level` is `true`; an undrained socket re-reports readable
            // there, measured).
            //
            // SAFETY: the fd is owned and kept alive in `fds`; it is deleted before
            // being dropped (see `replace`, `Reactor::disarm` and `Reactor::close`).
            unsafe {
                self.poller
                    .add_with_mode(fd, interest, PollMode::Level)
                    .map_err(|error| format!("add: {error}"))?;
            }
        }
        self.armed.insert(id, interest);

        Ok(())
    }

    /// Moves a connecting handle on after its socket reported readiness: to an open
    /// connection, to the next address, or to a failure once every address was
    /// tried. Returns whether PHP should see the event, which is always so for a
    /// handle that is not connecting.
    fn settle(&mut self, id: u64) -> Result<bool, String> {
        let Some(Connect::Trying {
            address,
            untried,
            failures,
        }) = self.connecting.get_mut(&id)
        else {
            return Ok(true);
        };
        let Some(socket) = self.fds.get(&id) else {
            return Ok(true);
        };
        let Err(reason) = sys::connect_outcome(socket) else {
            self.connecting.remove(&id);
            return Ok(true);
        };

        failures.push(format!("{address}: {reason}"));
        let Some((next, socket)) = start_connect(untried, failures) else {
            let failed = Connect::Failed(connect_failed(failures));
            self.connecting.insert(id, failed);
            return Ok(true);
        };
        *address = next;
        self.replace(id, socket)?;

        Ok(false)
    }

    /// Puts `socket` in the place of the handle's own, watched for the same.
    fn replace(&mut self, id: u64, socket: Owned) -> Result<(), String> {
        let interest = self.armed.remove(&id);
        if interest.is_some()
            && let Some(replaced) = self.fds.get(&id)
        {
            let _ = self.poller.delete(replaced);
        }
        self.fds.insert(id, socket);

        interest.map_or(Ok(()), |interest| self.watch(id, interest))
    }
}

/// One readiness event returned by [`Reactor::poll`].
pub struct Readiness {
    /// Opaque handle ID that became ready.
    pub id: u64,
    /// `true` when the handle is ready for reading (or reached EOF).
    pub readable: bool,
    /// `true` when the handle is ready for writing (or finished connecting).
    pub writable: bool,
}

/// Locks a floor mutex. A poisoned lock is recovered, not propagated: every
/// critical section leaves its state consistent before any call that could panic,
/// and a native must return a value rather than unwind.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The most bytes one [`Reactor::read`] allocates, whatever `max` the caller passes.
pub const READ_CAP: usize = 1 << 20;

/// Wakes any parked [`Reactor::poll`] and closes every handle; see
/// [`Reactor::reset`].
fn wake_and_close(slot: &mut Option<Handles>) {
    close_inherited(slot);
    if let Some(reactor) = slot.as_ref() {
        let _ = reactor.poller.notify();
    }

    close_all(slot);
}

/// In a copy of the process that `pcntl_fork` made, closes the copy's descriptors and
/// leaves the parent's poller as it is.
fn close_inherited(slot: &mut Option<Handles>) {
    if let Some(inherited) = slot.take_if(|reactor| reactor.process != std::process::id()) {
        std::mem::forget(inherited.poller);
    }
}

fn close_all(slot: &mut Option<Handles>) {
    if let Some(reactor) = slot.as_mut() {
        for (id, _) in reactor.armed.drain() {
            if let Some(fd) = reactor.fds.get(&id) {
                let _ = reactor.poller.delete(fd);
            }
        }

        reactor.fds.clear();
        reactor.connecting.clear();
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
            *slot = Some(Handles {
                poller: new_poller()?,
                process: std::process::id(),
                fds: HashMap::new(),
                armed: HashMap::new(),
                connecting: HashMap::new(),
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
        reactor.leave_parent()?;

        body(reactor)
    }

    /// Closes every handle — deregistering each armed one from the poller, then
    /// dropping every `OwnedFd` — and restores the standard descriptors' original
    /// flags. The poller and the id counter survive, so handle ids are never reused.
    /// Runs on the thread that ran PHP, so no wait is parked. Idempotent, and safe
    /// before the reactor was ever opened.
    #[cfg(feature = "serve")]
    pub(crate) fn end_request(&self) {
        let mut slot = self.handles();
        close_inherited(&mut slot);
        close_all(&mut slot);
        drop(slot);
        sys::std_reset();
    }

    /// Wakes any thread parked in [`poll`](Self::poll), then closes every handle and
    /// restores the standard descriptors' original flags. The wake comes first so no
    /// wait is left parked on descriptors the reset is about to close. A wake that
    /// lands before any wait begins ends the next wait at once with nothing ready, so
    /// the reset is for a process that is about to end. Idempotent, and safe before
    /// the reactor was ever opened.
    pub(crate) fn reset(&self) {
        wake_and_close(&mut self.handles());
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
                    wake_and_close(&mut slot);

                    break true;
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    wake_and_close(&mut poisoned.into_inner());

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
    /// Windows) so a concurrent `ripht_process_run` child never inherits a live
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
    /// handed back as an owned handle for a worker thread to signal
    /// completion on. Only the read side is reactor state — the write
    /// fd travels to the worker, which touches nothing in the reactor.
    ///
    /// Both ends are `CLOEXEC` (see [`sys::pair`]): the worker is an in-process
    /// thread that never `execve`s, so the flag is invisible to it and simply prevents
    /// either end leaking into a concurrent `ripht_process_run` child.
    pub fn offload_pair(&self) -> Result<(u64, Owned), String> {
        let (read_fd, write_fd) = sys::pair("offload_socketpair", false)?;

        self.with_handles(|reactor| {
            let read_id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(read_id, read_fd);
            Ok((read_id, write_fd))
        })
    }

    /// Starts a non-blocking outbound TCP connection and registers the socket
    /// under an opaque reactor handle.
    ///
    /// Returns immediately while the handshake may still be in flight: arm the
    /// handle for writable readiness and call [`connect_result`](Self::connect_result)
    /// once ready. The addresses of `host` are tried one after another, in the
    /// order the system returned them: when one fails, [`poll`](Self::poll) goes on to
    /// the next, and reports the handle once it is connected or every address
    /// failed. Closing the handle cancels an in-flight connect. DNS resolution is
    /// synchronous; TLS is not supported.
    pub fn connect(&self, host: &str, port: u16) -> Result<u64, String> {
        use std::net::ToSocketAddrs;

        let addresses = (host, port)
            .to_socket_addrs()
            .map_err(|error| format!("resolve: {error}"))?;

        self.connect_to(addresses)
    }

    fn connect_to(&self, mut untried: std::vec::IntoIter<SocketAddr>) -> Result<u64, String> {
        if untried.as_slice().is_empty() {
            return Err("resolve: no address".to_string());
        }
        let mut failures = Vec::new();
        let (address, socket) =
            start_connect(&mut untried, &mut failures).ok_or_else(|| connect_failed(&failures))?;

        self.with_handles(|reactor| {
            let id = reactor.next;
            reactor.next += 1;
            reactor.fds.insert(id, socket);
            reactor.connecting.insert(
                id,
                Connect::Trying {
                    address,
                    untried,
                    failures,
                },
            );
            Ok(id)
        })
    }

    /// Reports the outcome of a connect initiated by [`connect`](Self::connect): `Ok(())` once
    /// connected, and `Err(reason)` with every address and why it failed. Call it
    /// after [`poll`](Self::poll) reported the handle writable; before that it returns
    /// `connect_pending`.
    pub fn connect_result(&self, id: u64) -> Result<(), String> {
        self.with_handles(|reactor| match reactor.connecting.get(&id) {
            Some(Connect::Trying { .. }) => Err("connect_pending".to_string()),
            Some(Connect::Failed(reason)) => Err(reason.clone()),
            None if reactor.fds.contains_key(&id) => Ok(()),
            None => Err("unknown_handle".to_string()),
        })
    }

    /// Arms level-triggered readable/writable interest on a handle.
    pub fn arm(&self, id: u64, readable: bool, writable: bool) -> Result<(), String> {
        let key = id as usize;
        let interest = match (readable, writable) {
            (true, true) => Event::all(key),
            (true, false) => Event::readable(key),
            (false, true) => Event::writable(key),
            (false, false) => Event::none(key),
        };

        self.with_handles(|reactor| reactor.watch(id, interest))
    }

    /// Removes a handle's interest from the poller (keeps the fd open).
    pub fn disarm(&self, id: u64) -> Result<(), String> {
        self.with_handles(|reactor| {
            if reactor.armed.remove(&id).is_some()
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
    /// A connection that goes on to its next address is not ready, so the wait
    /// continues for the time left.
    pub fn poll(&self, timeout: Option<Duration>) -> Result<Vec<Readiness>, String> {
        let poller = self.with_handles(|reactor| Ok(Arc::clone(&reactor.poller)))?;
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        let mut events = Events::new();

        loop {
            events.clear();
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            poller
                .wait(&mut events, left)
                .map_err(|error| format!("wait: {error}"))?;

            let mut ready = Vec::new();
            // kqueue reports reading and writing apart, so a handle that went on to its
            // next address can have a second event here, from the socket it left.
            let mut moved_on = HashSet::new();
            self.with_handles(|reactor| {
                for event in events.iter() {
                    let id = event.key as u64;
                    if moved_on.contains(&id) {
                        continue;
                    }
                    if reactor.settle(id)? {
                        ready.push(Readiness {
                            id,
                            readable: event.readable,
                            writable: event.writable,
                        });
                    } else {
                        moved_on.insert(id);
                    }
                }
                Ok(())
            })?;

            if !ready.is_empty() || events.is_empty() {
                return Ok(ready);
            }
        }
    }

    /// Reads up to `min(max, READ_CAP)` bytes from a handle (nonblocking-safe after a
    /// readable event). A caller-supplied `max` never sizes the buffer directly: a
    /// larger `max` yields a short read, which every caller already loops over.
    ///
    /// On macOS a blocking socket waits for its data in `poll`, for at most `limit`;
    /// elsewhere it waits in the read itself, without a limit.
    pub fn read(&self, id: u64, max: usize, limit: Option<Duration>) -> Result<Vec<u8>, String> {
        #[cfg(not(target_os = "macos"))]
        let _ = limit;

        self.with_handles(|reactor| {
            let fd = reactor
                .fds
                .get(&id)
                .ok_or_else(|| "unknown_handle".to_string())?;
            if max == 0 {
                return Ok(Vec::new());
            }
            #[cfg(target_os = "macos")]
            if !reactor.non_socket.contains(&id) {
                sys::unix::wait_for_data(fd, limit).map_err(|error| format!("read: {error}"))?;
            }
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

    /// Mints the pair for a PHP child ([`sys::pair`]) and writes `preamble` into
    /// it.
    ///
    /// Neither end is inheritable, so neither leaks into a process anything else in
    /// this host spawns; [`spawn_child`](super::children::spawn_child) hands the CHILD end to its child alone. The
    /// parent end receives `preamble` before the caller can register it in the
    /// reactor as a handle for PHP, so anything PHP later writes follows the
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
    pub fn child_sockets(preamble: &[u8]) -> Result<(Owned, Owned), String> {
        let (parent_end, child_end) = sys::pair("spawn_socketpair", false)?;
        let mut unwritten = preamble;

        while !unwritten.is_empty() {
            match sys::send(&parent_end, unwritten, false) {
                Ok(0) => return Err("child_preamble: write returned zero".to_string()),
                Ok(written) => unwritten = &unwritten[written..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(format!("child_preamble: {error}")),
            }
        }

        Ok((parent_end, child_end))
    }

    /// Mints a connected pair for a duplex endpoint ([`sys::pair`]): end A is
    /// registered in the reactor and returned as an opaque handle for PHP to
    /// arm/park/read/write; end B is handed back as the [`DuplexSocket`] the named
    /// endpoint's handler thread owns. Both ends stay in-process (the php_end in the
    /// reactor, the endpoint end on a Rust handler thread) and neither crosses an
    /// `execve` of its own — but neither is inheritable, so an unrelated concurrent
    /// `ripht_process_run` child cannot inherit them.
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

    /// Adopts the socket a PHP child inherited and returns its opaque handle, so the
    /// child's PHP reads the init frame and writes its reply through the same
    /// `ripht_fd_*` surface every other handle uses. No process this child spawns in
    /// turn inherits it, since the child's socket check made it `CLOEXEC`
    /// (non-inheritable on Windows). Called once, on the PHP thread, after the child
    /// consumed its preamble.
    ///
    /// # Errors
    ///
    /// Returns a reason when the reactor is not open.
    pub fn adopt(&self, socket: Owned) -> Result<u64, String> {
        #[cfg(unix)]
        suppress_sigpipe(&socket);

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
    /// [`sys::std_reset`] puts them back when the request ends and at shutdown. Closing the
    /// handle alone does not restore them.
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
            if reactor.armed.remove(&id).is_some()
                && let Some(fd) = reactor.fds.get(&id)
            {
                let _ = reactor.poller.delete(fd);
            }
            reactor.fds.remove(&id);
            reactor.connecting.remove(&id);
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
    use std::net::{IpAddr, Ipv4Addr};
    #[cfg(unix)]
    use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};

    use super::*;
    #[cfg(unix)]
    use crate::extension::floor::holds_in_a_forked_copy;
    #[cfg(unix)]
    use crate::extension::floor::sys::unix::restore_std_flags;
    use crate::extension::floor::test_globals;

    /// Only a hang takes this long.
    const LIMIT: Duration = Duration::from_secs(20);

    /// Nothing listens on these reserved ports, and the system gives them to no program.
    const CLOSED: [SocketAddr; 2] = [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 2),
    ];

    /// Connects through `addresses` as PHP does: arm for writing, and for reading too
    /// when `readable`, poll until the handle is reported, ask for the result.
    fn connect_through(
        reactor: &Reactor,
        addresses: &[SocketAddr],
        readable: bool,
    ) -> (u64, Result<(), String>) {
        reactor.open().expect("open");
        let id = reactor
            .connect_to(Vec::from(addresses).into_iter())
            .expect("an attempt");
        assert_eq!(reactor.connect_result(id), Err("connect_pending".into()));
        reactor.arm(id, readable, true).expect("arm");
        let ready = reactor.poll(Some(LIMIT)).expect("poll");

        assert!(!ready.is_empty() && ready.iter().all(|one| one.id == id));
        (id, reactor.connect_result(id))
    }

    #[test]
    fn a_connect_goes_on_to_the_next_address_under_the_same_handle() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let open = listener.local_addr().expect("address");

        for readable in [false, true] {
            let reactor = Reactor::new();
            let (id, result) = connect_through(&reactor, &[CLOSED[0], CLOSED[1], open], readable);

            assert_eq!(result, Ok(()));
            assert_eq!(
                reactor.write(id, b"ping"),
                Ok(4),
                "watched for reading: {readable}"
            );
            let (mut accepted, _) = listener.accept().expect("accept");
            let mut received = [0; 4];
            std::io::Read::read_exact(&mut accepted, &mut received).expect("read");
            assert_eq!(&received, b"ping");
        }
    }

    #[test]
    fn a_failed_connect_names_every_address_with_its_reason() {
        let reactor = Reactor::new();
        let (_, result) = connect_through(&reactor, &CLOSED, true);
        let reason = result.expect_err("nothing listens");

        assert!(reason.starts_with("connect_failed: "), "{reason}");
        for address in CLOSED {
            assert!(reason.contains(&format!("{address}: ")), "{reason}");
        }
    }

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
            "the duplex php_end must carry FD_CLOEXEC",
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
            "the duplex php_end must be non-blocking",
        );

        let endpoint_fd_flags = descriptor_flags_of(&endpoint_end.0);
        assert!(endpoint_fd_flags >= 0, "F_GETFD on the endpoint_end failed");
        assert!(
            endpoint_fd_flags & libc::FD_CLOEXEC != 0,
            "the duplex endpoint_end must carry FD_CLOEXEC",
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

        let bytes = reactor.read(read_id, usize::MAX, None).expect("read");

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
            let ready = reactor.poll(Some(LIMIT)).expect("poll");

            assert!(
                ready.iter().any(|fact| fact.id == read_id && fact.readable),
                "the unread byte keeps the end readable",
            );
        }

        assert_eq!(reactor.read(read_id, 16, None).expect("read"), b"x");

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

        let (parking, parks) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let parked = Arc::clone(&reactor);
        std::thread::spawn(move || {
            let _ = parking.send(());
            let _ = done.send(parked.poll(Some(LIMIT * 3)).map(|ready| ready.len()));
        });
        parks.recv().expect("the thread runs");
        std::thread::sleep(Duration::from_millis(100));

        reactor.reset();
        let polled = finished
            .recv_timeout(LIMIT)
            .expect("the reset wakes the parked poll");

        assert_eq!(polled, Ok(0), "a woken poll reports nothing ready");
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

    /// The flags are the stream's, which a forked copy shares with its parent.
    #[cfg(unix)]
    #[test]
    fn a_reset_in_a_forked_copy_keeps_the_flags_its_parent_set() {
        let _globals = test_globals();
        let reactor = Reactor::new();
        let (_read_end, write_end) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(write_end);
        reactor
            .adopt_descriptor(source.as_raw_fd(), None)
            .expect("adopt");
        let adopted = raw_open_file_flags(source.as_raw_fd());

        assert!(holds_in_a_forked_copy(|| {
            reactor.reset();
            true
        }));

        assert_eq!(raw_open_file_flags(source.as_raw_fd()), adopted);
        reactor.reset();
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

        assert_eq!(
            reactor.read(b, 16, None).expect("read on b"),
            b"",
            "b reads EOF"
        );
        assert_eq!(reactor.write(b, b"back").expect("write on b"), 4);
        assert_eq!(reactor.read(a, 16, None).expect("read on a"), b"back");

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
        let wait = || reactor.poll(Some(LIMIT)).unwrap();
        reactor.arm(id, false, true).unwrap();
        assert!(wait().iter().any(|event| event.id == id && event.writable));
        reactor.arm(id, true, false).unwrap();
        peer.write_all(b"ab").unwrap();
        for byte in b"ab" {
            assert!(wait().iter().any(|event| event.id == id && event.readable));
            assert_eq!(reactor.read(id, 1, None).unwrap(), [*byte]);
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

        let ready = reactor.poll(Some(LIMIT)).expect("poll");

        assert!(ready.iter().any(|fact| fact.id == id && fact.writable));
        assert_eq!(reactor.connect_result(id), Ok(()));

        reactor.close(id).expect("close");
    }
}
