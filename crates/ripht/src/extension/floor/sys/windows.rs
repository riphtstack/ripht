//! The Windows arm of the floor's platform seam: loopback TCP pairs and `socket2`
//! socket calls. Every reason string here is part of the refusal values PHP reads.
//!
//! A pair is two ends of one loopback TCP connection. A listener bound to
//! `127.0.0.1:0` exists only while [`pair`] runs, and the accepted end is kept only
//! when its peer address is the connecting end's own address, so a stray local
//! connection never becomes half of a pair. Both ends are non-inheritable and set
//! `TCP_NODELAY`.
//!
//! Measured on Windows (loopback TCP under `polling`'s IOCP backend): level
//! readiness re-reports undrained data, a half-close and a clean close both read
//! EOF, and closing an end that still holds unread data resets the peer (`10054`)
//! instead of sending EOF. A refused loopback connect reports writable with its
//! error after about 2 s; until then `peer_addr` already names the target, so a
//! connect's outcome is read from `SO_ERROR` alone.
//!
//! A standard-stream handle is the PHP end of a relay pair
//! ([`windows_std`](super::windows_std)): it reads like any socket, and one
//! [`send`] on it writes at most one relay chunk.

use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, Shutdown, SocketAddr};
use std::os::windows::io::{AsRawSocket, OwnedSocket};
use std::thread;

use socket2::{Domain, Protocol, SockRef, Socket, Type};
use windows_sys::Win32::Networking::WinSock::{
    POLLERR, POLLHUP, POLLIN, POLLRDNORM, SOCKET, WSAPOLLFD, WSAPoll,
};

use super::windows_std;

/// Starts a thread. Windows threads have no signal mask.
pub(crate) fn spawn_masked(
    builder: thread::Builder,
    body: impl FnOnce() + Send + 'static,
) -> io::Result<thread::JoinHandle<()>> {
    builder.spawn(body)
}

/// Mints a connected loopback TCP pair, both ends non-inheritable and
/// `TCP_NODELAY`. Both ends are blocking, except that `first_nonblocking` makes
/// the first end non-blocking.
///
/// # Errors
///
/// Returns `<label>: <os error>` when a socket call fails, and
/// `<label>: peer_mismatch` when two accepted connections in a row did not come
/// from the connecting end.
pub(crate) fn pair(
    label: &str,
    first_nonblocking: bool,
) -> Result<(OwnedSocket, OwnedSocket), String> {
    let fail = |error: io::Error| format!("{label}: {error}");

    let listener = tcp_socket(Domain::IPV4).map_err(fail)?;
    listener
        .bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())
        .map_err(fail)?;
    listener.listen(4).map_err(fail)?;
    // A blocking loopback connect returns once the connection sits in the
    // listener's backlog, so a non-blocking accept finds it without waiting, and
    // an accept that finds nothing fails instead of hanging.
    listener.set_nonblocking(true).map_err(fail)?;

    let connector = tcp_socket(Domain::IPV4).map_err(fail)?;
    connector
        .connect(&listener.local_addr().map_err(fail)?)
        .map_err(fail)?;
    let own = connector.local_addr().map_err(fail)?.as_socket();
    let accepted = accept_peer(&listener, own).map_err(|reason| format!("{label}: {reason}"))?;

    // An accepted socket inherits the listener's non-blocking mode, so both modes
    // are set here outright. `socket2` creates and accepts sockets
    // non-inheritable; the accepted end is set again so the invariant is local.
    accepted.set_nonblocking(false).map_err(fail)?;
    accepted.set_no_inherit(true).map_err(fail)?;
    connector.set_nonblocking(first_nonblocking).map_err(fail)?;
    connector.set_tcp_nodelay(true).map_err(fail)?;
    accepted.set_tcp_nodelay(true).map_err(fail)?;

    Ok((connector.into(), accepted.into()))
}

/// Accepts the connection whose peer address is `own`, the connecting end's
/// address. A connection from anywhere else is dropped and one more accept is
/// tried; a second stranger refuses `peer_mismatch`.
fn accept_peer(listener: &Socket, own: Option<SocketAddr>) -> Result<Socket, String> {
    for _ in 0..2 {
        let (accepted, peer) = listener.accept().map_err(|error| error.to_string())?;

        if own.is_some() && peer.as_socket() == own {
            return Ok(accepted);
        }
    }

    Err("peer_mismatch".to_string())
}

/// A TCP stream socket, non-inheritable from creation (`socket2` passes
/// `WSA_FLAG_NO_HANDLE_INHERIT`).
fn tcp_socket(domain: Domain) -> io::Result<Socket> {
    Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
}

/// Opens a non-blocking, non-inheritable TCP socket and starts connecting it to
/// `addr`. The connection may still be in flight when this returns: a
/// `WSAEWOULDBLOCK` from the connect is that case, as `EINPROGRESS` is on Unix.
pub(crate) fn connect_tcp(addr: SocketAddr) -> Result<OwnedSocket, String> {
    let socket =
        tcp_socket(Domain::for_address(addr)).map_err(|error| format!("socket: {error}"))?;
    socket
        .set_nonblocking(true)
        .map_err(|error| format!("ioctlsocket: {error}"))?;

    match socket.connect(&addr.into()) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(format!("connect: {error}")),
    }

    Ok(socket.into())
}

/// How a connect started by [`connect_tcp`] ended, read from the socket's pending
/// `SO_ERROR`. Call it after a WRITABLE readiness event. `peer_addr` is never a
/// substitute: it names the target while the connect is still pending.
pub(crate) fn connect_outcome(socket: &OwnedSocket) -> Result<(), String> {
    match SockRef::from(socket).take_error() {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(format!("connect_failed: {error}")),
        Err(error) => Err(format!("getsockopt: {error}")),
    }
}

/// Reads into `buffer` once. A standard-stream handle is a socket too, so `std`
/// changes nothing here.
pub(crate) fn recv(socket: &OwnedSocket, buffer: &mut [u8], _std: bool) -> io::Result<usize> {
    let socket = SockRef::from(socket);

    (&*socket).read(buffer)
}

/// Writes `bytes` once; returns the count written. Windows raises no signal on a
/// write to a closed peer; the write fails instead.
///
/// A standard-stream handle (`std`) writes at most one relay chunk per call and
/// counts what it wrote against its stream. Windows accepts a whole large send
/// into a small send buffer, so without the cap a large write would never meet
/// `WouldBlock`.
pub(crate) fn send(socket: &OwnedSocket, bytes: &[u8], std: bool) -> io::Result<usize> {
    if !std {
        return (&*SockRef::from(socket)).write(bytes);
    }

    let written = (&*SockRef::from(socket)).write(windows_std::capped(bytes))?;
    windows_std::accepted(socket, written);

    Ok(written)
}

/// Half-closes a socket's write side (`SD_SEND`): the peer reads EOF once it
/// drains what was sent, while this end keeps reading.
pub(crate) fn shutdown_write(socket: &OwnedSocket) -> io::Result<()> {
    SockRef::from(socket).shutdown(Shutdown::Write)
}

/// Reports whether the other end of `socket` is closed, without blocking.
///
/// `WSAPoll` with a zero timeout reports a hang-up or an error directly. Readable
/// alone is a closed peer when a one-byte peek reads EOF or a reset. The peek runs
/// only after `WSAPoll` reported readable, so it never blocks, and it consumes
/// nothing.
pub(crate) fn peer_closed(socket: &OwnedSocket) -> bool {
    let mut probe = WSAPOLLFD {
        fd: socket.as_raw_socket() as SOCKET,
        events: POLLIN,
        revents: 0,
    };

    // SAFETY: `probe` is one valid `WSAPOLLFD` naming a socket `socket` keeps open
    // for the call, the count is 1, and a zero timeout never blocks.
    let ready = unsafe { WSAPoll(&raw mut probe, 1, 0) };

    if ready <= 0 {
        return false;
    }
    if probe.revents & (POLLHUP | POLLERR) != 0 {
        return true;
    }
    if probe.revents & POLLRDNORM == 0 {
        return false;
    }

    let mut byte = [MaybeUninit::<u8>::uninit()];

    match SockRef::from(socket).peek(&mut byte) {
        Ok(read) => read == 0,
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::os::windows::io::{AsRawSocket, OwnedSocket};
    use std::time::{Duration, Instant};

    use polling::{Event, Events, PollMode, Poller};
    use socket2::{Domain, SockRef, Socket};
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};

    use super::{
        accept_peer, connect_outcome, connect_tcp, pair, peer_closed, recv, send, tcp_socket,
    };

    /// `HANDLE_FLAG_INHERIT` of a socket, read with `GetHandleInformation`.
    fn inheritable(socket: &OwnedSocket) -> bool {
        let mut flags = 0_u32;

        // SAFETY: a SOCKET is a kernel handle; `GetHandleInformation` only reads
        // its flags into `flags`, which outlives the call.
        let read = unsafe {
            GetHandleInformation(socket.as_raw_socket() as usize as HANDLE, &raw mut flags)
        };

        assert_ne!(
            read,
            0,
            "GetHandleInformation: {}",
            std::io::Error::last_os_error()
        );

        flags & HANDLE_FLAG_INHERIT != 0
    }

    fn listener() -> Socket {
        let listener = tcp_socket(Domain::IPV4).expect("listener");

        listener
            .bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())
            .expect("bind");
        listener.listen(8).expect("listen");

        listener
    }

    fn connected_to(listener: &Socket) -> Socket {
        let client = tcp_socket(Domain::IPV4).expect("client");

        client
            .connect(&listener.local_addr().expect("listener address"))
            .expect("connect");

        client
    }

    /// Waits up to `bound` for `socket` to report writable.
    fn writable_within(socket: &OwnedSocket, bound: Duration) -> bool {
        let poller = Poller::new().expect("poller");
        let mut events = Events::new();

        // SAFETY: `socket` outlives the registration, which is deleted below.
        unsafe {
            poller
                .add_with_mode(socket, Event::writable(1), PollMode::Level)
                .expect("add");
        }
        poller.wait(&mut events, Some(bound)).expect("wait");
        poller.delete(socket).expect("delete");

        !events.is_empty()
    }

    #[test]
    fn pair_ends_are_not_inheritable() {
        let (a, b) = pair("socketpair", false).expect("pair");

        assert!(!inheritable(&a), "the first end must not be inheritable");
        assert!(!inheritable(&b), "the second end must not be inheritable");
    }

    #[test]
    fn pair_ends_carry_bytes_both_ways() {
        let (a, b) = pair("socketpair", false).expect("pair");
        let mut buffer = [0_u8; 8];

        assert_eq!(send(&a, b"ping", false).expect("send a"), 4);
        assert_eq!(recv(&b, &mut buffer, false).expect("recv b"), 4);
        assert_eq!(&buffer[..4], b"ping");
        assert_eq!(send(&b, b"pong", false).expect("send b"), 4);
        assert_eq!(recv(&a, &mut buffer, false).expect("recv a"), 4);
        assert_eq!(&buffer[..4], b"pong");
    }

    /// The first end alone is non-blocking: it reports `WouldBlock` at once, while
    /// the second end blocks until its read timeout.
    #[test]
    fn only_the_first_end_is_non_blocking() {
        let (a, b) = pair("socketpair", true).expect("pair");
        let mut buffer = [0_u8; 1];

        assert_eq!(
            recv(&a, &mut buffer, false)
                .expect_err("nothing to read")
                .kind(),
            std::io::ErrorKind::WouldBlock,
        );

        SockRef::from(&b)
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("read timeout");
        let started = Instant::now();
        let blocked = recv(&b, &mut buffer, false).expect_err("nothing to read");

        assert_eq!(blocked.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    /// A stranger that connected first is dropped and the connecting end's own
    /// connection is accepted; two strangers refuse `peer_mismatch`.
    #[test]
    fn pair_peer_is_verified() {
        let listener = listener();
        let _stranger = connected_to(&listener);
        let own = connected_to(&listener);
        let own_address = own.local_addr().expect("own address").as_socket();

        let accepted = accept_peer(&listener, own_address).expect("own connection accepted");

        assert_eq!(
            accepted.peer_addr().expect("peer address").as_socket(),
            own_address,
        );

        let _first = connected_to(&listener);
        let _second = connected_to(&listener);
        let elsewhere = Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 1)));

        assert_eq!(
            accept_peer(&listener, elsewhere).err().as_deref(),
            Some("peer_mismatch"),
        );
    }

    #[test]
    fn connect_to_a_loopback_listener_succeeds() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("listener");
        let socket = connect_tcp(listener.local_addr().expect("address")).expect("connect");

        assert!(writable_within(&socket, Duration::from_secs(5)));
        assert_eq!(connect_outcome(&socket), Ok(()));
    }

    /// A refused loopback connect reports writable with its error after about 2 s.
    #[test]
    fn connect_to_a_closed_port_is_connect_failed() {
        let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("listener")
            .local_addr()
            .expect("address");
        let started = Instant::now();
        let socket = connect_tcp(closed).expect("the connect starts");

        assert!(writable_within(&socket, Duration::from_secs(5)));
        assert!(started.elapsed() < Duration::from_secs(5));

        let outcome = connect_outcome(&socket).expect_err("the connect is refused");

        assert!(outcome.starts_with("connect_failed: "), "{outcome}");
    }

    #[test]
    fn a_closed_peer_is_seen_without_blocking() {
        let (a, b) = pair("socketpair", false).expect("pair");

        assert!(!peer_closed(&a), "an open peer is not closed");

        drop(b);
        let started = Instant::now();

        while !peer_closed(&a) {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the close was never seen"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
