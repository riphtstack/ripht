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
    static REACTOR: RefCell<Option<Reactor>> = const { RefCell::new(None) };
}

struct Reactor {
    poller: Poller,
    fds: HashMap<u64, OwnedFd>,
    armed: HashSet<u64>,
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

/// Mints a UNIX stream socketpair; returns opaque `(read_id, write_id)` handles.
pub fn socketpair() -> Result<(u64, u64), String> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};

    let (a, b) = socketpair(
        AddressFamily::Unix,
        SockType::Stream,
        None,
        SockFlag::empty(),
    )
    .map_err(|error| format!("socketpair: {error}"))?;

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
pub fn offload_pair() -> Result<(u64, OwnedFd), String> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};

    let (read_fd, write_fd) = socketpair(
        AddressFamily::Unix,
        SockType::Stream,
        None,
        SockFlag::empty(),
    )
    .map_err(|error| format!("offload_socketpair: {error}"))?;

    with_reactor(|reactor| {
        let read_id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(read_id, read_fd);
        Ok((read_id, write_fd))
    })
}

/// Establishes an outbound TCP connection and registers it as an opaque reactor
/// handle (arm/poll/read/write/close all apply). The connect is blocking — fine
/// for the C6 local fixture; a non-blocking connect + park is a later refinement.
/// The connected socket stays blocking, exactly like a socketpair handle: PHP only
/// reads after a readable event, so the read has data. TLS is not yet supported.
pub fn connect(host: &str, port: u16) -> Result<u64, String> {
    use std::net::TcpStream;
    use std::os::fd::{FromRawFd, IntoRawFd};

    let stream = TcpStream::connect((host, port)).map_err(|error| format!("connect: {error}"))?;
    let raw = stream.into_raw_fd();
    // SAFETY: `raw` is a fresh, owned fd from a connected TcpStream we just consumed.
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };

    with_reactor(|reactor| {
        let id = reactor.next;
        reactor.next += 1;
        reactor.fds.insert(id, owned);
        Ok(id)
    })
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

/// Reads up to `max` bytes from a handle (nonblocking-safe after a readable event).
pub fn read(id: u64, max: usize) -> Result<Vec<u8>, String> {
    with_reactor(|reactor| {
        let fd = reactor
            .fds
            .get(&id)
            .ok_or_else(|| "unknown_handle".to_string())?;
        let mut buffer = vec![0_u8; max];
        // SAFETY: fd is owned and valid; buffer has `max` bytes.
        let read = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), max) };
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
        let fd = reactor
            .fds
            .get(&id)
            .ok_or_else(|| "unknown_handle".to_string())?;
        // SAFETY: fd is owned and valid; bytes is a valid slice.
        let written = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if written < 0 {
            return Err(format!("write: {}", std::io::Error::last_os_error()));
        }
        Ok(written as usize)
    })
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
        Ok(())
    })
}
