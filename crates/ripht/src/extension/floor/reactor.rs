//! The floor's fd-readiness reactor.
//!
//! The process-events capability layer has no fd registration and does not expose
//! its waiter fd, so this is a SEPARATE reactor: a `polling::Poller`
//! (epoll/kqueue) plus Rust-minted socketpairs. PHP holds only opaque integer
//! handles — never a raw fd — matching the reified-value discipline.
//!
//! # One process-global reactor
//!
//! The reactor is a process-global `Mutex<Option<Reactor>>`. Every field is `Send`
//! (`Poller`, `OwnedFd`, plain collections), so no `unsafe impl` is needed. It is
//! global rather than thread-local because PHP runs on several OS threads under
//! the engine's occupancy state machine (a Swoole coroutine runs its PHP on its own
//! thread), and a handle minted on one of them must stay valid on the next.
//!
//! The lock is held for exactly one native call's reactor operation. Occupancy
//! guarantees PHP never runs on two threads at once, so two natives never contend
//! for it; the only other code that could reach the reactor — duplex handler and
//! offload threads — never does (each owns its socket end outright). [`poll`] still
//! releases the lock before it blocks: it clones the shared `Poller` out and waits on
//! the clone, so no future caller outside PHP can be starved by a parked wait.
//!
//! # Request-scoped reset
//!
//! [`reset`] closes every handle and restores the standard descriptors' original
//! open-file flags ([`restore_std_flags`]). Handle ids are never reused across a
//! reset — the counter keeps climbing — so an id a request held before a reset is
//! `unknown_handle` afterwards, never an alias of a newer handle.

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use polling::{Event, Events, PollMode, Poller};

/// Cross-fork invariant: a forked child MUST NOT touch this reactor and must
/// `_exit`/be SIGKILLed rather than unwind. Never run the `OwnedFd` destructors on
/// fds inherited by the child — closing them would corrupt the parent's
/// connections. The parent's fd table and this memory stay consistent across the
/// fork because of copy-on-write and the child's separate fd table; the child
/// simply abandons both.
static REACTOR: Mutex<Option<Reactor>> = Mutex::new(None);

/// The ORIGINAL `F_GETFL` flags of each standard descriptor an [`adopt_std`] made
/// non-blocking, keyed by descriptor number and recorded before the first change.
/// A `dup` shares the open-file description, so the `O_NONBLOCK` an adoption sets
/// also lands on the terminal or pipe the process inherited; [`restore_std_flags`]
/// puts every recorded original back so it never outlives the floor.
static STD_FLAGS: Mutex<Vec<(RawFd, i32)>> = Mutex::new(Vec::new());

struct Reactor {
    /// Shared so [`poll`] can wait on it without holding the reactor lock.
    poller: Arc<Poller>,
    fds: HashMap<u64, OwnedFd>,
    armed: HashSet<u64>,
    /// Handles whose descriptor is NOT a socket (a std-stream pipe/tty adopted by
    /// [`adopt_std`]). [`write`] uses `write` for these — a `send` returns
    /// `ENOTSOCK` on a pipe — while every socket handle keeps the `send` path with
    /// its SIGPIPE-suppressing flags.
    non_socket: HashSet<u64>,
    next: u64,
}

/// One readiness fact returned by [`poll`].
pub struct Readiness {
    pub id: u64,
    pub readable: bool,
    pub writable: bool,
}

/// Locks a floor global. A poisoned lock is recovered, not propagated: every
/// critical section leaves its state consistent before any call that could panic,
/// and a native must answer with a value rather than unwind.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Opens the process-global reactor if it is not already open. Idempotent.
pub fn open() -> Result<(), String> {
    let mut slot = lock(&REACTOR);

    if slot.is_none() {
        let poller = Poller::new().map_err(|error| format!("poller_new: {error}"))?;
        *slot = Some(Reactor {
            poller: Arc::new(poller),
            fds: HashMap::new(),
            armed: HashSet::new(),
            non_socket: HashSet::new(),
            next: 1,
        });
    }

    Ok(())
}

fn with_reactor<R>(body: impl FnOnce(&mut Reactor) -> Result<R, String>) -> Result<R, String> {
    let mut slot = lock(&REACTOR);
    let reactor = slot
        .as_mut()
        .ok_or_else(|| "reactor_not_open".to_string())?;

    body(reactor)
}

/// Wakes any thread parked in [`poll`], then closes every handle — deregistering
/// each armed one from the poller, then dropping every `OwnedFd` — and restores
/// the standard descriptors' original flags. The poller and the id counter
/// survive, so handle ids are never reused. The wake comes first so no wait is
/// left parked on descriptors the reset is about to close; a notify that lands
/// before any wait begins stays pending and ends the next wait at once with
/// nothing ready, an empty return every caller already loops over. Idempotent,
/// and safe before the reactor was ever opened.
pub(crate) fn reset() {
    close_all(&mut lock(&REACTOR));
    restore_std_flags();
}

/// [`reset`] for a caller that must not wait on the thread running PHP: it
/// retries the reactor lock every `retry` for at most `wait`, and when the lock
/// stays busy it leaves the handles open. The standard descriptors' flags are
/// restored either way. Returns whether the handles were closed.
pub(crate) fn reset_within(wait: Duration, retry: Duration) -> bool {
    let deadline = Instant::now() + wait;
    let closed = loop {
        match REACTOR.try_lock() {
            Ok(mut slot) => {
                close_all(&mut slot);

                break true;
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                close_all(&mut poisoned.into_inner());

                break true;
            }
            Err(TryLockError::WouldBlock) => {
                let now = Instant::now();

                if now >= deadline {
                    break false;
                }

                std::thread::sleep(retry.min(deadline - now));
            }
        }
    };

    restore_std_flags();

    closed
}

/// Wakes any parked [`poll`] and closes every handle; see [`reset`].
fn close_all(slot: &mut Option<Reactor>) {
    if let Some(reactor) = slot.as_mut() {
        let _ = reactor.poller.notify();

        for id in reactor.armed.drain() {
            if let Some(fd) = reactor.fds.get(&id) {
                let _ = reactor.poller.delete(fd);
            }
        }

        reactor.fds.clear();
        reactor.non_socket.clear();
    }
}

/// Runs `body` while holding the reactor lock.
#[cfg(test)]
pub(crate) fn hold_lock_while(body: impl FnOnce()) {
    let _held = lock(&REACTOR);

    body();
}

/// Adopts `source` the way [`adopt_std`] adopts a standard descriptor, so a
/// test can use a pipe in place of fd 0, 1, or 2.
#[cfg(test)]
pub(crate) fn adopt_as_std(source: RawFd) -> Result<u64, String> {
    adopt_descriptor(source)
}

/// Restores the original `F_GETFL` flags of every standard descriptor an
/// [`adopt_std`] made non-blocking. Each record is consumed, so a second call is a
/// no-op; a later adoption records the (restored) flags afresh. The lock is held
/// until every descriptor is restored, so a concurrent call returns only once the
/// flags are back.
pub(crate) fn restore_std_flags() {
    let mut recorded = lock(&STD_FLAGS);

    for (fd, flags) in recorded.drain(..) {
        // SAFETY: F_SETFL only rewrites the open-file flags of descriptor `fd`; it
        // touches no memory. A descriptor closed since adoption fails with EBADF,
        // which is ignored — there is then nothing left to restore.
        unsafe {
            libc::fcntl(fd, libc::F_SETFL, flags);
        }
    }
}

/// Records `fd`'s current open-file flags as its original, unless an earlier
/// adoption already recorded them (that earlier value is the true original).
fn record_original_flags(fd: RawFd) -> Result<(), String> {
    let mut recorded = lock(&STD_FLAGS);

    if recorded.iter().any(|(known, _)| *known == fd) {
        return Ok(());
    }

    // SAFETY: F_GETFL only reads the open-file flags of descriptor `fd`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(format!("fcntl_getfl: {}", std::io::Error::last_os_error()));
    }

    recorded.push((fd, flags));

    Ok(())
}

/// Suppresses `SIGPIPE` for writes to a SOCKET `fd` so a closed peer can never kill
/// the process (Swoole may reinstall the default disposition). On macOS this sets
/// `SO_NOSIGPIPE` — nix exposes no wrapper for it, so it goes through `libc`
/// directly. On Linux the same guarantee comes from `MSG_NOSIGNAL` on each `send`,
/// so this is a deliberate no-op there. A non-socket std-stream handle
/// ([`adopt_std`]) is NOT covered here — `SO_NOSIGPIPE` is socket-only — and relies
/// instead on the host ignoring SIGPIPE process-wide.
fn suppress_sigpipe(fd: &OwnedFd) {
    #[cfg(target_os = "macos")]
    {
        let on: libc::c_int = 1;
        // SAFETY: `fd` is owned and valid; SO_NOSIGPIPE expects a 4-byte int.
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const on).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = fd;
}

/// Mints a UNIX stream socketpair; returns opaque `(read_id, write_id)` handles.
/// Both ends are `CLOEXEC` so a concurrent `ripht_process_run` fork+exec never
/// inherits a live reactor handle (see [`cloexec_socketpair`]).
pub fn socketpair() -> Result<(u64, u64), String> {
    let (a, b) = cloexec_socketpair("socketpair", false)?;
    suppress_sigpipe(&a);
    suppress_sigpipe(&b);

    with_reactor(|reactor| {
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
/// returned as an opaque handle for PHP to arm with [`arm`]; the WRITE side is
/// handed back as a raw `OwnedFd` for a worker thread or forked child to signal
/// completion on. Only the read side is reactor state — the write
/// fd travels to the worker, which touches nothing in the reactor.
///
/// Both ends are `CLOEXEC` (see [`cloexec_socketpair`]): the worker is an in-process
/// thread that never `execve`s, so the flag is invisible to it and simply prevents
/// either end leaking into a concurrent `ripht_process_run` fork+exec.
pub fn offload_pair() -> Result<(u64, OwnedFd), String> {
    let (read_fd, write_fd) = cloexec_socketpair("offload_socketpair", false)?;
    suppress_sigpipe(&read_fd);
    suppress_sigpipe(&write_fd);

    with_reactor(|reactor| {
        let read_id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(read_id, read_fd);
        Ok((read_id, write_fd))
    })
}

/// Initiates a non-blocking, deadline-cancellable outbound TCP connection and
/// registers the socket as an opaque reactor handle (arm/poll/read/write/close
/// all apply). The handle returns IMMEDIATELY — the connection may still be in
/// flight — so the caller parks on WRITABLE and then calls [`connect_result`] to
/// learn the outcome; a deadline that fires first cancels the connect simply by
/// closing the handle. An immediate success (e.g. localhost returning `0`) is
/// treated as connected. TLS is not yet supported.
///
/// DNS resolution is synchronous (blocking); IP-literal fixtures never reach a
/// resolver, and async DNS is out of scope for the floor.
pub fn connect(host: &str, port: u16) -> Result<u64, String> {
    use std::net::{SocketAddr, ToSocketAddrs};

    use nix::errno::Errno;
    use nix::sys::socket::{
        AddressFamily, SockFlag, SockType, SockaddrIn, SockaddrIn6, connect as sys_connect, socket,
    };

    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("resolve: {error}"))?
        .next()
        .ok_or_else(|| "resolve: no address".to_string())?;

    let family = match addr {
        SocketAddr::V4(_) => AddressFamily::Inet,
        SocketAddr::V6(_) => AddressFamily::Inet6,
    };
    // `CLOEXEC` so an in-flight outbound connection is never inherited by a
    // concurrent `ripht_process_run` fork+exec: set atomically at creation on Linux
    // (no create→fcntl window), via `set_cloexec` on macOS/Darwin where nix cfg-gates
    // `SOCK_CLOEXEC` off.
    #[cfg(target_os = "linux")]
    let sock_flags = SockFlag::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let sock_flags = SockFlag::empty();
    let fd = socket(family, SockType::Stream, sock_flags, None)
        .map_err(|error| format!("socket: {error}"))?;
    #[cfg(not(target_os = "linux"))]
    set_cloexec(&fd)?;
    set_nonblocking(&fd)?;
    suppress_sigpipe(&fd);

    // Initiate; `EINPROGRESS` is the expected non-blocking case (still in flight),
    // an immediate `Ok` means the peer accepted synchronously (localhost).
    let initiated = match addr {
        SocketAddr::V4(v4) => sys_connect(fd.as_raw_fd(), &SockaddrIn::from(v4)),
        SocketAddr::V6(v6) => sys_connect(fd.as_raw_fd(), &SockaddrIn6::from(v6)),
    };
    match initiated {
        Ok(()) | Err(Errno::EINPROGRESS) => {}
        Err(error) => return Err(format!("connect: {error}")),
    }

    with_reactor(|reactor| {
        let id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(id, fd);
        Ok(id)
    })
}

/// Reports the outcome of a connect initiated by [`connect`], read from the
/// socket's pending `SO_ERROR`: `Ok(())` once connected, `Err(reason)` on
/// failure. Call it after a WRITABLE readiness event — before the socket is
/// writable `SO_ERROR` is still `0` and this would report success prematurely.
pub fn connect_result(id: u64) -> Result<(), String> {
    use nix::sys::socket::{getsockopt, sockopt::SocketError};

    with_reactor(|reactor| {
        let fd = reactor
            .fds
            .get(&id)
            .ok_or_else(|| "unknown_handle".to_string())?;
        let pending =
            getsockopt(fd, SocketError).map_err(|error| format!("getsockopt: {error}"))?;
        if pending == 0 {
            Ok(())
        } else {
            Err(format!(
                "connect_failed: {}",
                std::io::Error::from_raw_os_error(pending)
            ))
        }
    })
}

/// Puts an owned socket into non-blocking mode, preserving its other open-file
/// flags. Used so [`connect`] can return before the connection completes.
fn set_nonblocking(fd: &OwnedFd) -> Result<(), String> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};

    let current = fcntl(fd, FcntlArg::F_GETFL).map_err(|error| format!("fcntl_getfl: {error}"))?;
    let flags = OFlag::from_bits_retain(current) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(flags)).map_err(|error| format!("fcntl_setfl: {error}"))?;
    Ok(())
}

/// Arms level-triggered readable/writable interest on a handle.
pub fn arm(id: u64, readable: bool, writable: bool) -> Result<(), String> {
    with_reactor(|reactor| {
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
                .modify(fd, event)
                .map_err(|error| format!("modify: {error}"))?;
        } else {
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
pub fn disarm(id: u64) -> Result<(), String> {
    with_reactor(|reactor| {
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
pub fn poll(timeout: Option<Duration>) -> Result<Vec<Readiness>, String> {
    let poller = with_reactor(|reactor| Ok(Arc::clone(&reactor.poller)))?;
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

/// The most bytes one [`read`] allocates, whatever `max` the caller passes.
pub const READ_CAP: usize = 1 << 20;

/// Reads up to `min(max, READ_CAP)` bytes from a handle (nonblocking-safe after a
/// readable event). A caller-supplied `max` never sizes the buffer directly: a
/// larger `max` yields a short read, which every caller already loops over.
pub fn read(id: u64, max: usize) -> Result<Vec<u8>, String> {
    with_reactor(|reactor| {
        let fd = reactor
            .fds
            .get(&id)
            .ok_or_else(|| "unknown_handle".to_string())?;
        let len = max.min(READ_CAP);
        let mut buffer = vec![0_u8; len];
        // SAFETY: fd is owned and valid; buffer has `len` bytes.
        let read = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), len) };
        if read < 0 {
            return Err(format!("read: {}", std::io::Error::last_os_error()));
        }
        buffer.truncate(read as usize);
        Ok(buffer)
    })
}

/// Writes bytes to a handle; returns the count written.
pub fn write(id: u64, bytes: &[u8]) -> Result<usize, String> {
    with_reactor(|reactor| {
        let raw = reactor
            .fds
            .get(&id)
            .ok_or_else(|| "unknown_handle".to_string())?
            .as_raw_fd();
        // A socket handle takes `send`, whose flags carry the SIGPIPE guarantee a
        // plain `write` cannot: `MSG_NOSIGNAL` on Linux, `SO_NOSIGPIPE` (set at
        // creation, see `suppress_sigpipe`) on macOS. A std-stream handle is a
        // pipe/tty where `send` returns `ENOTSOCK`, so it takes `write` — SIGPIPE
        // there is covered by the host's process-wide ignore.
        let written = if reactor.non_socket.contains(&id) {
            // SAFETY: `fd` is owned and valid; `bytes` is a valid slice of its length.
            unsafe { libc::write(raw, bytes.as_ptr().cast(), bytes.len()) }
        } else {
            #[cfg(target_os = "linux")]
            let flags = libc::MSG_NOSIGNAL;
            #[cfg(not(target_os = "linux"))]
            let flags = 0;
            // SAFETY: `fd` is owned and valid; `bytes` is a valid slice of its length.
            unsafe { libc::send(raw, bytes.as_ptr().cast(), bytes.len(), flags) }
        };
        if written < 0 {
            return Err(format!("write: {}", std::io::Error::last_os_error()));
        }
        Ok(written as usize)
    })
}

/// Mints the socketpair for a Rust-owned fork and writes `preamble` into it.
///
/// The PARENT end is made `CLOEXEC` so it never leaks into the spawned child, has
/// `preamble` written to it, and only then is registered in the reactor as an opaque
/// handle for PHP. Anything PHP later writes therefore follows the preamble in the
/// stream. The CHILD end is returned as an `OwnedFd` deliberately left inheritable
/// (no `CLOEXEC`) so it survives the child's `execve`. The caller names its fd
/// number to the child and drops its own copy right after the spawn, leaving the
/// child as the only holder, so a child that dies before replying reaches the
/// parent as EOF.
///
/// Both ends are blocking. The preamble is bounded well below a socket's send
/// buffer, so the write completes without a reader.
///
/// # Errors
///
/// Returns a reason when the socketpair, the `CLOEXEC` change, or the preamble
/// write fails; nothing is registered then.
pub fn spawn_socketpair(preamble: &[u8]) -> Result<(u64, OwnedFd), String> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};

    let (parent_end, child_end) = socketpair(
        AddressFamily::Unix,
        SockType::Stream,
        None,
        SockFlag::empty(),
    )
    .map_err(|error| format!("spawn_socketpair: {error}"))?;
    set_cloexec(&parent_end)?;
    suppress_sigpipe(&parent_end);
    suppress_sigpipe(&child_end);

    let mut parent_stream = UnixStream::from(parent_end);

    parent_stream
        .write_all(preamble)
        .map_err(|error| format!("fork_preamble: {error}"))?;

    let parent_end = OwnedFd::from(parent_stream);

    let id = with_reactor(|reactor| {
        let id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(id, parent_end);
        Ok(id)
    })?;
    Ok((id, child_end))
}

/// Mints a socketpair for a duplex endpoint: end A is registered in the reactor
/// and returned as an opaque handle for PHP to arm/park/read/write; end B is handed
/// back as a raw `OwnedFd` for the named endpoint's handler thread. Both ends are
/// full-duplex AF_UNIX stream sockets — the same socketpair every fd op already
/// applies to. Unlike [`spawn_socketpair`], both ends stay in-process (the php_end in
/// the reactor, the endpoint end on a Rust handler thread) and neither crosses an
/// `execve` of its own — but both are still made `CLOEXEC` so an unrelated concurrent
/// `ripht_process_run` fork+exec cannot inherit them (see [`cloexec_socketpair`]).
pub fn duplex_pair() -> Result<(u64, OwnedFd), String> {
    // Both ends `CLOEXEC` so a concurrent `ripht_process_run` fork+exec never
    // inherits the channel; the php_end is ALSO non-blocking so the single-owner
    // loop's one-step write parks-and-resumes on a full socket instead of blocking
    // the carrier thread mid-frame (the no-HOL guarantee). The endpoint_end sets its
    // own non-blocking mode in its handler, so only the php_end is set here.
    let (php_end, endpoint_end) = cloexec_socketpair("duplex_socketpair", true)?;
    suppress_sigpipe(&php_end);
    suppress_sigpipe(&endpoint_end);

    with_reactor(|reactor| {
        let id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(id, php_end);
        Ok((id, endpoint_end))
    })
}

/// Adopts the socketpair end a fork child inherited across its `execve` and returns
/// its opaque handle, so the child's PHP reads the init frame and writes its reply
/// through the same `ripht_fd_*` surface every other handle uses. The end is made
/// `CLOEXEC` here, so a process this child spawns in turn never inherits it. Called
/// once, on the carrier thread, after the child consumed its preamble.
///
/// # Errors
///
/// Returns a reason when the reactor is not open or the `CLOEXEC` change fails.
pub fn adopt(fd: OwnedFd) -> Result<u64, String> {
    set_cloexec(&fd)?;
    suppress_sigpipe(&fd);

    with_reactor(|reactor| {
        let id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(id, fd);
        Ok(id)
    })
}

/// Adopts a DUPLICATE of a standard descriptor — `0`=stdin, `1`=stdout, `2`=stderr
/// — into the reactor as an opaque handle that behaves exactly like a socketpair
/// end (`arm`/`poll`/`read`/`write`/`close` all apply). It `dup`s `which` (the
/// originals 0/1/2 are NEVER touched), sets the duplicate non-blocking and
/// `CLOEXEC`, and records it as a non-socket so [`write`] uses `write` (a pipe/tty
/// returns `ENOTSOCK` from `send`). SIGPIPE on that path is guarded process-wide by
/// the host, not per-fd. Opens the process-global poller first, so a std stream can
/// be the first handle a process registers.
///
/// NOTE: a `dup` shares the open-file description, so the `O_NONBLOCK` set here also
/// applies to the original 0/1/2 — and, under a terminal, to the shell's own
/// description. The original flags are therefore recorded BEFORE the change, and
/// [`restore_std_flags`] (run by [`reset`], and so at every request end and at
/// shutdown) puts them back. Closing the handle alone does not restore them.
///
/// While a std handle is adopted, the whole process sees that descriptor
/// non-blocking: adopting fd 2 lets Rust panic messages, `eprintln!`, and libc
/// diagnostics written to fd 2 fail with `EAGAIN` and be dropped under pipe
/// pressure until the flags are restored. A caller relying on a blocking fd 0/1/2
/// elsewhere must not do so while its stream is adopted.
pub fn adopt_std(which: i32) -> Result<u64, String> {
    if !(0..=2).contains(&which) {
        return Err("bad_which".to_string());
    }

    adopt_descriptor(which)
}

/// Adopts a duplicate of `source` as a non-socket handle, recording `source`'s
/// original open-file flags first. [`adopt_std`] is the only production caller;
/// it validates `source` as a standard descriptor.
fn adopt_descriptor(source: RawFd) -> Result<u64, String> {
    use std::os::fd::FromRawFd;

    open()?;
    record_original_flags(source)?;

    // SAFETY: `source` is a descriptor number; `dup` only duplicates it and never
    // touches memory. The returned fd is owned exclusively here (wrapped below).
    let raw = unsafe { libc::dup(source) };
    if raw < 0 {
        return Err(format!("dup: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `raw` is a fresh descriptor just returned by `dup`, owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_nonblocking(&fd)?;
    set_cloexec(&fd)?;

    with_reactor(|reactor| {
        let id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(id, fd);
        reactor.non_socket.insert(id);
        Ok(id)
    })
}

/// Sets `FD_CLOEXEC` on an owned descriptor (through `libc::fcntl`, the pattern the
/// build provider already uses) so it is closed automatically at the next `execve`.
fn set_cloexec(fd: &OwnedFd) -> Result<(), String> {
    // SAFETY: `fd` is owned and valid; F_GETFD/F_SETFD only read or modify the
    // descriptor flags, never memory.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err(format!("fcntl_getfd: {}", std::io::Error::last_os_error()));
    }
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!("fcntl_setfd: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Mints a `CLOEXEC` AF_UNIX stream socketpair — the one place the platform split
/// for close-on-exec lives, so every reactor socketpair inherits it identically.
///
/// `CLOEXEC` is the reason this helper exists: without it, a socketpair created here
/// is a live fd at the moment a concurrent `ripht_process_run` fork+exec runs, and
/// `execve` would carry the descriptor into the spawned child — breaking observable
/// close (the peer never sees EOF) and leaking a channel across a process boundary.
///
/// On Linux the flag is set ATOMICALLY at creation via `SOCK_CLOEXEC`, so there is no
/// window between `socketpair()` and a follow-up `fcntl` in which that fork+exec could
/// race. On macOS/Darwin nix cfg-gates `SockFlag::SOCK_CLOEXEC` OFF (it is a
/// Linux/BSD/Solaris type-flag only, verified against nix 0.31.3's `SockFlag`), so the
/// atomic form does not compile there and the flag is applied with the [`set_cloexec`]
/// fcntl right after creation — the same path [`spawn_socketpair`]'s parent end uses.
///
/// `first_nonblocking` additionally puts ONLY the first returned end into non-blocking
/// mode. Non-blocking is not a race-sensitive property (no `execve` can inherit
/// "blocking-ness"), so it is applied via [`set_nonblocking`] on both platforms rather
/// than folded into the atomic flags — which also lets it target one end alone, since
/// `socketpair()` applies its type-flags to both ends indivisibly.
fn cloexec_socketpair(label: &str, first_nonblocking: bool) -> Result<(OwnedFd, OwnedFd), String> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};

    #[cfg(target_os = "linux")]
    let flags = SockFlag::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = SockFlag::empty();

    let (a, b) = socketpair(AddressFamily::Unix, SockType::Stream, None, flags)
        .map_err(|error| format!("{label}: {error}"))?;

    #[cfg(not(target_os = "linux"))]
    {
        set_cloexec(&a)?;
        set_cloexec(&b)?;
    }
    if first_nonblocking {
        set_nonblocking(&a)?;
    }
    Ok((a, b))
}

/// Closes a handle (disarms then drops the fd).
pub fn close(id: u64) -> Result<(), String> {
    with_reactor(|reactor| {
        if reactor.armed.remove(&id)
            && let Some(fd) = reactor.fds.get(&id)
        {
            let _ = reactor.poller.delete(fd);
        }
        reactor.fds.remove(&id);
        reactor.non_socket.remove(&id);
        Ok(())
    })
}

/// Half-closes a socket handle's write side: the peer reads EOF once it drains
/// what was sent, while this handle keeps reading. A std-stream handle is a pipe or
/// tty, which has no write half to shut, so it is refused with `not_socket`.
pub(crate) fn shutdown_write(id: u64) -> Result<(), String> {
    with_reactor(|reactor| {
        let raw = reactor
            .fds
            .get(&id)
            .ok_or_else(|| "unknown_handle".to_string())?
            .as_raw_fd();
        if reactor.non_socket.contains(&id) {
            return Err("not_socket".to_string());
        }
        // SAFETY: `raw` belongs to an `OwnedFd` the reactor holds under this lock, so
        // it stays open for the call; `shutdown` touches no memory.
        if unsafe { libc::shutdown(raw, libc::SHUT_WR) } < 0 {
            return Err(format!("shutdown: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::os::fd::IntoRawFd;

    use super::*;
    use crate::extension::floor::test_globals;

    /// `F_GETFD` on the descriptor a reactor handle owns (the php_end lives in the
    /// reactor, so it is reached through the reactor lock, never a stored raw fd).
    fn descriptor_flags(id: u64) -> i32 {
        with_reactor(|reactor| {
            let fd = reactor
                .fds
                .get(&id)
                .ok_or_else(|| "unknown_handle".to_string())?;
            // SAFETY: `fd` is owned by the reactor and valid; F_GETFD only reads flags.
            Ok(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) })
        })
        .expect("handle present")
    }

    /// `F_GETFL` on an owned descriptor.
    fn open_file_flags(fd: &OwnedFd) -> i32 {
        // SAFETY: `fd` is owned and valid; F_GETFL only reads the open-file flags.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) }
    }

    /// `F_GETFL` on a raw descriptor number the test owns.
    fn raw_open_file_flags(fd: RawFd) -> i32 {
        // SAFETY: F_GETFL only reads the open-file flags of `fd`.
        unsafe { libc::fcntl(fd, libc::F_GETFL) }
    }

    /// Proven directly on the handle `duplex_pair` returns: the php_end
    /// carries `FD_CLOEXEC` (so `ripht_process_run`'s re-exec cannot inherit it) and
    /// is non-blocking (so the single-owner loop's one-step write never stalls the
    /// carrier on a full socket), and the endpoint_end carries `FD_CLOEXEC` too.
    #[test]
    fn duplex_pair_php_end_is_cloexec_and_nonblocking() {
        let _globals = test_globals();

        open().expect("open reactor");
        let (php_id, endpoint_end) = duplex_pair().expect("duplex_pair");

        let php_fd_flags = descriptor_flags(php_id);
        assert!(php_fd_flags >= 0, "F_GETFD on the php_end failed");
        assert!(
            php_fd_flags & libc::FD_CLOEXEC != 0,
            "I-1: the duplex php_end must carry FD_CLOEXEC",
        );

        let php_fl = with_reactor(|reactor| {
            let fd = reactor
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

        let endpoint_fd_flags = descriptor_flags_of(&endpoint_end);
        assert!(endpoint_fd_flags >= 0, "F_GETFD on the endpoint_end failed");
        assert!(
            endpoint_fd_flags & libc::FD_CLOEXEC != 0,
            "I-1: the duplex endpoint_end must carry FD_CLOEXEC",
        );

        close(php_id).expect("close php_end");
    }

    /// `F_GETFD` on an owned descriptor (the endpoint_end is returned by value).
    fn descriptor_flags_of(fd: &OwnedFd) -> i32 {
        // SAFETY: `fd` is owned and valid; F_GETFD only reads the descriptor flags.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) }
    }

    /// A caller-supplied `max` never sizes the read buffer. `usize::MAX` would
    /// abort the process on allocation if it did; capped, it is a short read.
    #[test]
    fn fd_read_caps_the_buffer_whatever_max_the_caller_passes() {
        let _globals = test_globals();

        open().expect("open reactor");
        let (read_id, write_id) = socketpair().expect("socketpair");

        assert_eq!(write(write_id, b"capped").expect("write"), 6);

        let bytes = read(read_id, usize::MAX).expect("read");

        assert_eq!(bytes, b"capped");
        assert!(bytes.capacity() <= READ_CAP);

        close(read_id).expect("close read end");
        close(write_id).expect("close write end");
    }

    /// Adopting a descriptor sets `O_NONBLOCK` on the shared open-file
    /// description; the restore puts the ORIGINAL flags back. A pipe stands in for
    /// fd 0/1/2 so the test never flips the test runner's own terminal.
    #[test]
    fn adopting_a_std_fd_then_restore_leaves_the_original_flags() {
        let _globals = test_globals();

        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(write_end);
        let original = raw_open_file_flags(source.as_raw_fd());

        assert_eq!(original & libc::O_NONBLOCK, 0, "a fresh pipe is blocking");

        let id = adopt_descriptor(source.as_raw_fd()).expect("adopt");

        assert_ne!(
            raw_open_file_flags(source.as_raw_fd()) & libc::O_NONBLOCK,
            0,
            "adoption makes the shared description non-blocking",
        );

        close(id).expect("close adopted handle");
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

        open().expect("open reactor");
        // A reset in an earlier test leaves its wake pending; consume it so the
        // parked poll below can only be ended by the reset under test.
        poll(Some(Duration::ZERO)).expect("drain a pending wake");

        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(poll(Some(Duration::from_secs(10))).map(|ready| ready.len()));
        });
        std::thread::sleep(Duration::from_millis(100));

        let started = std::time::Instant::now();
        reset();
        let polled = finished
            .recv_timeout(Duration::from_secs(1))
            .expect("the reset must wake the parked poll within 1 s");

        assert_eq!(polled, Ok(0), "a woken poll reports nothing ready");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// A handle id opened before a reset is unknown afterwards — including one
    /// that was armed — and later handles never reuse it.
    #[test]
    fn reset_closes_every_handle() {
        let _globals = test_globals();

        open().expect("open reactor");
        let (armed_id, plain_id) = socketpair().expect("socketpair");
        arm(armed_id, true, false).expect("arm");

        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = write_end.into_raw_fd();
        let original = raw_open_file_flags(source);
        let adopted_id = adopt_descriptor(source).expect("adopt");

        reset();

        for id in [armed_id, plain_id, adopted_id] {
            assert_eq!(
                write(id, b"x").err().as_deref(),
                Some("unknown_handle"),
                "handle {id} must be closed by the reset",
            );
        }
        assert_eq!(
            raw_open_file_flags(source),
            original,
            "the reset restores adopted flags too",
        );

        let (after_a, after_b) = socketpair().expect("socketpair after reset");
        assert!(after_a > adopted_id && after_b > adopted_id);

        close(after_a).expect("close");
        close(after_b).expect("close");
        // SAFETY: `source` came from `into_raw_fd` above and is closed exactly once.
        drop(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(source) });
        drop(read_end);
    }

    /// After a write half-close on end A, end B reads EOF, yet B can still write
    /// to A and A still reads it.
    #[test]
    fn shutdown_write_half_closes_a_socketpair() {
        let _globals = test_globals();

        open().expect("open reactor");
        let (a, b) = socketpair().expect("socketpair");
        // Non-blocking, so a missing half-close fails the EOF read instead of hanging it.
        with_reactor(|reactor| {
            set_nonblocking(
                reactor
                    .fds
                    .get(&b)
                    .ok_or_else(|| "unknown_handle".to_string())?,
            )
        })
        .expect("b non-blocking");

        shutdown_write(a).expect("shutdown_write");

        assert_eq!(read(b, 16).expect("read on b"), b"", "b reads EOF");
        assert_eq!(write(b, b"back").expect("write on b"), 4);
        assert_eq!(read(a, 16).expect("read on a"), b"back");

        close(a).expect("close a");
        close(b).expect("close b");
    }

    /// A std-stream handle is a pipe or tty; a pipe stands in for it here.
    #[test]
    fn shutdown_write_refuses_a_pipe_handle() {
        let _globals = test_globals();

        let (read_end, write_end) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(write_end);
        let id = adopt_descriptor(source.as_raw_fd()).expect("adopt");

        assert_eq!(shutdown_write(id).err().as_deref(), Some("not_socket"));

        close(id).expect("close adopted handle");
        restore_std_flags();
        drop(read_end);
    }

    #[test]
    fn shutdown_write_refuses_an_unknown_handle() {
        let _globals = test_globals();

        open().expect("open reactor");

        assert_eq!(
            shutdown_write(u64::MAX).err().as_deref(),
            Some("unknown_handle"),
        );
    }
}
