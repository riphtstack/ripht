//! G5 — a spike-owned, cross-platform fd-readiness reactor.
//!
//! The process-events capability layer (used by 0a/0b) has no fd registration and
//! does not expose its waiter fd, so this is a SEPARATE reactor that lives only in
//! the spike: a `polling::Poller` (epoll/kqueue/IOCP) plus Rust-minted
//! socketpairs. PHP holds only opaque integer handles — never a raw fd — matching
//! the reified-value discipline. It proves `onReadable`/`onWritable` end to end;
//! unifying it with the process-events wait inside `ripht-host` is productionization,
//! deferred to the owner's reactor-ownership decision.
//!
//! Thread-local, like the capability layer: PHP runs on one carrier thread, and
//! the poller/fds must be touched only from it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

use polling::{Event, Events, PollMode, Poller};

thread_local! {
    /// Cross-fork invariant: a forked child MUST NOT touch this reactor and must
    /// `_exit`/be SIGKILLed rather than unwind. Never run the `OwnedFd`
    /// destructors on fds inherited by the child — closing them would corrupt the
    /// parent's connections. The parent's fd table and this thread-local memory
    /// stay consistent across the fork because of copy-on-write and the child's
    /// separate fd table; the child simply abandons both.
    static REACTOR: RefCell<Option<Reactor>> = const { RefCell::new(None) };
}

struct Reactor {
    poller: Poller,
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

/// Opens the thread-local reactor if it is not already open. Idempotent.
pub fn open() -> Result<(), String> {
    REACTOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let poller = Poller::new().map_err(|error| format!("poller_new: {error}"))?;
            *slot = Some(Reactor {
                poller,
                fds: HashMap::new(),
                armed: HashSet::new(),
                non_socket: HashSet::new(),
                next: 1,
            });
        }
        Ok(())
    })
}

fn with_reactor<R>(body: impl FnOnce(&mut Reactor) -> Result<R, String>) -> Result<R, String> {
    REACTOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let reactor = slot
            .as_mut()
            .ok_or_else(|| "reactor_not_open".to_string())?;
        body(reactor)
    })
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
/// completion on. Only the read side is thread-local reactor state — the write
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
/// resolver, and async DNS is out of scope for the spike.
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
pub fn poll(timeout: Option<Duration>) -> Result<Vec<Readiness>, String> {
    with_reactor(|reactor| {
        let mut events = Events::new();
        reactor
            .poller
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
    })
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

/// Mints the socketpair for a Rust-owned fork: the PARENT end is registered in the
/// reactor (returned as an opaque handle for PHP to arm/park/read/write) and made
/// `CLOEXEC` so it never leaks into the spawned child; the CHILD end is returned as
/// a raw `OwnedFd` deliberately left inheritable (no `CLOEXEC`) so it survives the
/// child's `execve`. The caller passes the child end's fd number to the child via an
/// env var and closes its own copy right after the spawn — leaving the child as the
/// only holder of that end, so a child that dies pre-reply reaches the parent as EOF.
pub fn spawn_socketpair() -> Result<(u64, OwnedFd), String> {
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

    let id = with_reactor(|reactor| {
        let id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(id, parent_end);
        Ok(id)
    })?;
    Ok((id, child_end))
}

/// Mints a socketpair for a duplex endpoint (#2): end A is registered in the reactor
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

/// Adopts an already-open raw fd (a socketpair end inherited across the fork's
/// `execve`) into the child's reactor and returns its opaque handle, so the child's
/// PHP reads the init frame and writes its reply through the same `ripht_fd_*`
/// surface every other handle uses. Called once, on the carrier thread, in a
/// freshly-spawned child that owns the descriptor.
pub fn adopt(raw_fd: std::os::fd::RawFd) -> Result<u64, String> {
    use std::os::fd::FromRawFd;

    // SAFETY: `raw_fd` is the child end the parent set inheritable and named in the
    // fork-reserved env var; this child owns it exclusively after the spawn.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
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
/// the host, not per-fd. Opens the thread-local poller first, so a std stream can be
/// the first handle a process registers.
///
/// NOTE: a `dup` shares the open-file description, so the `O_NONBLOCK` set here also
/// applies to the original 0/1/2. In the sandbox that is benign — PHP echo/output is
/// SAPI-captured, not written to fd 1 — and on the real host #9 binds to the
/// worker's PRIVATE application-stdout fd, which the worker owns exclusively (see
/// CONTRACT.md § std-streaming). A caller relying on a blocking fd 0/1/2 elsewhere
/// must not do so once its stream is adopted.
///
/// Adopting fd 2 makes the whole process's stderr non-blocking: the flag lives on
/// the open-file description the duplicate shares with fd 2, so Rust panic
/// messages, `eprintln!`, and libc diagnostics written to fd 2 afterwards can fail
/// with `EAGAIN` and be dropped under pipe pressure. This is inherent to `dup` +
/// `O_NONBLOCK`; it lasts until the process exits, because closing the handle does
/// not restore the flag.
pub fn adopt_std(which: i32) -> Result<u64, String> {
    use std::os::fd::FromRawFd;

    if !(0..=2).contains(&which) {
        return Err("bad_which".to_string());
    }
    open()?;

    // SAFETY: `which` is a standard descriptor; `dup` only duplicates it and never
    // touches memory. The returned fd is owned exclusively here (wrapped below).
    let raw = unsafe { libc::dup(which) };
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `F_GETFD` on the descriptor a reactor handle owns (the php_end lives in the
    /// reactor, so it is reached through the thread-local, never a stored raw fd).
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

    /// I-1 + I-2, proven directly on the handle `duplex_pair` returns: the php_end
    /// carries `FD_CLOEXEC` (so `ripht_process_run`'s re-exec cannot inherit it) and
    /// is non-blocking (so the single-owner loop's one-step write never stalls the
    /// carrier on a full socket), and the endpoint_end carries `FD_CLOEXEC` too.
    #[test]
    fn duplex_pair_php_end_is_cloexec_and_nonblocking() {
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
}
