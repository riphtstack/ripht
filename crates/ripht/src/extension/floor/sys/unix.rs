//! The Unix arm of the floor's platform seam: AF_UNIX socketpairs, `nix`
//! sockets, and `libc` descriptor calls. Every reason string here is part of the
//! refusal values PHP reads.

use std::io;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Mutex;
use std::thread;

use nix::sys::signal::{SigSet, SigmaskHow, Signal};

use super::super::reactor::lock;

/// The ORIGINAL `F_GETFL` flags of each standard descriptor an [`adopt_std`] made
/// non-blocking, keyed by descriptor number and recorded before the first change.
/// A `dup` shares the open-file description, so the `O_NONBLOCK` an adoption sets
/// also lands on the terminal or pipe the process inherited; [`restore_std_flags`]
/// puts every recorded original back so it never outlives the floor.
/// It mirrors the process's one set of standard descriptors.
static STD_FLAGS: Mutex<Vec<(RawFd, i32)>> = Mutex::new(Vec::new());

/// Starts a thread that blocks every signal except the synchronous faults. The
/// kernel gives a signal sent to the process to any thread that accepts it, so a
/// script that blocks one to read it from a signalfd would lose it to a thread
/// that does not.
///
/// A thread inherits its creator's mask, so the caller's is replaced for the spawn
/// and put back before this returns. A process the new thread starts inherits the
/// mask too.
pub(crate) fn spawn_masked(
    builder: thread::Builder,
    body: impl FnOnce() + Send + 'static,
) -> io::Result<thread::JoinHandle<()>> {
    let mut blocked = SigSet::all();

    for fault in [
        Signal::SIGBUS,
        Signal::SIGFPE,
        Signal::SIGILL,
        Signal::SIGSEGV,
        Signal::SIGSYS,
        Signal::SIGTRAP,
    ] {
        blocked.remove(fault);
    }

    let prior = blocked.thread_swap_mask(SigmaskHow::SIG_SETMASK)?;
    let spawned = builder.spawn(body);

    // `pthread_sigmask` fails only for an unknown `how`.
    let _ = prior.thread_set_mask();

    spawned
}

/// Mints a connected stream pair, both ends `CLOEXEC` and guarded against
/// `SIGPIPE`; `first_nonblocking` also makes the first end non-blocking.
pub(crate) fn pair(label: &str, first_nonblocking: bool) -> Result<(OwnedFd, OwnedFd), String> {
    let (a, b) = cloexec_socketpair(label, first_nonblocking)?;
    suppress_sigpipe(&a);
    suppress_sigpipe(&b);

    Ok((a, b))
}

/// Opens a non-blocking, `CLOEXEC` TCP socket and starts connecting it to `addr`.
/// The connection may still be in flight when this returns.
pub(crate) fn connect_tcp(addr: SocketAddr) -> Result<OwnedFd, String> {
    use nix::errno::Errno;
    use nix::sys::socket::{
        AddressFamily, SockFlag, SockType, SockaddrIn, SockaddrIn6, connect as sys_connect, socket,
    };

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

    Ok(fd)
}

/// How a connect started by [`connect_tcp`] ended, read from the socket's pending
/// `SO_ERROR`. Call it after a WRITABLE readiness event — before the socket is
/// writable `SO_ERROR` is still `0` and this would report success prematurely.
pub(crate) fn connect_outcome(fd: &OwnedFd) -> Result<(), String> {
    use nix::sys::socket::{getsockopt, sockopt::SocketError};

    let pending = getsockopt(fd, SocketError).map_err(|error| format!("getsockopt: {error}"))?;
    if pending == 0 {
        Ok(())
    } else {
        Err(format!(
            "connect_failed: {}",
            std::io::Error::from_raw_os_error(pending)
        ))
    }
}

/// Reads into `buffer` once. A socket and a standard-stream descriptor both take
/// `read`, so `std` changes nothing here.
pub(crate) fn recv(fd: &OwnedFd, buffer: &mut [u8], _std: bool) -> io::Result<usize> {
    // SAFETY: fd is owned and valid; buffer has `buffer.len()` bytes.
    let read = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(read as usize)
}

/// Writes `bytes` once; returns the count written.
pub(crate) fn send(fd: &OwnedFd, bytes: &[u8], std: bool) -> io::Result<usize> {
    let raw = fd.as_raw_fd();
    // A socket handle takes `send`, whose flags carry the SIGPIPE guarantee a
    // plain `write` cannot: `MSG_NOSIGNAL` on Linux, `SO_NOSIGPIPE` (set at
    // creation, see `suppress_sigpipe`) on macOS. A std-stream handle is a
    // pipe/tty where `send` returns `ENOTSOCK`, so it takes `write` — SIGPIPE
    // there is covered by the host's process-wide ignore.
    let written = if std {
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
        return Err(io::Error::last_os_error());
    }
    Ok(written as usize)
}

/// Half-closes a socket's write side: the peer reads EOF once it drains what was
/// sent, while this end keeps reading.
pub(crate) fn shutdown_write(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: `fd` is an `OwnedFd` the caller keeps open for the call; `shutdown`
    // touches no memory.
    if unsafe { libc::shutdown(fd.as_raw_fd(), libc::SHUT_WR) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reports whether the other end of the socket `fd` is closed, without blocking.
pub(crate) fn peer_closed(fd: &OwnedFd) -> bool {
    let mut probe = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };

    // SAFETY: `probe` is one valid `pollfd` naming a descriptor `fd` keeps open
    // for the call, and a zero timeout never blocks.
    let ready = unsafe { libc::poll(&raw mut probe, 1, 0) };

    ready > 0 && probe.revents & libc::POLLHUP != 0
}

/// A non-blocking, `CLOEXEC` duplicate of `source`, recording `source`'s original
/// open-file flags first so [`std_reset`] can put them back. The descriptor
/// `source` itself is never closed.
pub(crate) fn adopt_std(source: RawFd) -> Result<OwnedFd, String> {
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

    Ok(fd)
}

/// Puts every adopted standard descriptor's original open-file flags back; see
/// [`restore_std_flags`].
pub(crate) fn std_reset() {
    restore_std_flags();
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
/// the process (PHP code can restore the default disposition with
/// `pcntl_signal(SIGPIPE, SIG_DFL)`). On macOS this sets
/// `SO_NOSIGPIPE` — nix exposes no wrapper for it, so it goes through `libc`
/// directly. On Linux the same guarantee comes from `MSG_NOSIGNAL` on each `send`,
/// so this is a deliberate no-op there. A non-socket std-stream handle
/// ([`adopt_std`]) is NOT covered here — `SO_NOSIGPIPE` is socket-only — and relies
/// instead on the host ignoring SIGPIPE process-wide.
pub(crate) fn suppress_sigpipe(fd: &OwnedFd) {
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

/// Puts an owned socket into non-blocking mode, preserving its other open-file
/// flags. Used so [`connect`] can return before the connection completes.
pub(crate) fn set_nonblocking(fd: &OwnedFd) -> Result<(), String> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};

    let current = fcntl(fd, FcntlArg::F_GETFL).map_err(|error| format!("fcntl_getfl: {error}"))?;
    let flags = OFlag::from_bits_retain(current) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(flags)).map_err(|error| format!("fcntl_setfl: {error}"))?;
    Ok(())
}

/// Sets `FD_CLOEXEC` on an owned descriptor (through `libc::fcntl`, the pattern the
/// build provider already uses) so it is closed automatically at the next `execve`.
pub(crate) fn set_cloexec(fd: &OwnedFd) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use nix::sys::signal::{SigSet, Signal};

    use super::spawn_masked;

    #[test]
    fn a_masked_thread_accepts_only_faults_and_its_creator_keeps_its_mask() {
        let before = SigSet::thread_get_mask().expect("this thread's mask");
        let (masks, mask) = mpsc::channel();

        spawn_masked(thread::Builder::new(), move || {
            let _ = masks.send(SigSet::thread_get_mask());
        })
        .expect("spawn");

        let blocked = mask.recv().expect("the thread ran").expect("its mask");

        for signal in [
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGHUP,
            Signal::SIGCHLD,
        ] {
            assert!(blocked.contains(signal), "{signal} is accepted");
        }
        assert!(!blocked.contains(Signal::SIGSEGV), "SIGSEGV is blocked");
        assert_eq!(SigSet::thread_get_mask(), Ok(before));
    }

    #[test]
    fn a_refused_spawn_leaves_the_creators_mask() {
        let before = SigSet::thread_get_mask().expect("this thread's mask");

        spawn_masked(thread::Builder::new().stack_size(1 << 60), || {})
            .expect_err("no address space holds the stack");

        assert_eq!(SigSet::thread_get_mask(), Ok(before));
    }
}
