//! Socket type passed to [`DuplexRegistry::register`](crate::extension::duplex::DuplexRegistry::register)
//! handlers, plus its blocking `std` and async Tokio stream wrappers.
//!
//! ```text
//! DuplexSocket                     the Rust handler's end of the channel
//! -> into_std()    DuplexStdStream blocking Read + Write stream
//! -> into_tokio()  DuplexStream    non-blocking Tokio AsyncRead + AsyncWrite stream
//!    -> into_split()               (DuplexReadHalf, DuplexWriteHalf), both Send + 'static
//! ```
//!
//! Handlers written against [`DuplexSocket`] compile unchanged across Unix
//! (`AF_UNIX` socketpair) and Windows (peer-verified loopback TCP). On Windows,
//! closing a socket while unread data remains resets the connection instead of
//! sending a clean EOF.

use std::io::{self, Read, Write};
use std::net::Shutdown;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket, RawSocket};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::sys;

#[cfg(unix)]
type StdStream = std::os::unix::net::UnixStream;

#[cfg(windows)]
type StdStream = std::net::TcpStream;

#[cfg(unix)]
type TokioStream = tokio::net::UnixStream;

#[cfg(windows)]
type TokioStream = tokio::net::TcpStream;

/// Owned read half returned by [`DuplexStream::into_split`].
#[cfg(unix)]
pub type DuplexReadHalf = tokio::net::unix::OwnedReadHalf;

/// Owned write half returned by [`DuplexStream::into_split`].
///
/// Calling `shutdown()` half-closes the write direction so PHP reads EOF while
/// this half's companion [`DuplexReadHalf`] can still read incoming bytes.
#[cfg(unix)]
pub type DuplexWriteHalf = tokio::net::unix::OwnedWriteHalf;

/// Owned read half returned by [`DuplexStream::into_split`].
#[cfg(windows)]
pub type DuplexReadHalf = tokio::net::tcp::OwnedReadHalf;

/// Owned write half returned by [`DuplexStream::into_split`].
///
/// Calling `shutdown()` half-closes the write direction so PHP reads EOF while
/// this half's companion [`DuplexReadHalf`] can still read incoming bytes.
#[cfg(windows)]
pub type DuplexWriteHalf = tokio::net::tcp::OwnedWriteHalf;

// Each half moves into its own task, so both must be `Send + 'static` on every
// platform.
const _: () = {
    const fn moves_into_a_task<T: Send + 'static>() {}

    moves_into_a_task::<DuplexReadHalf>();
    moves_into_a_task::<DuplexWriteHalf>();
    moves_into_a_task::<DuplexStream>();
    moves_into_a_task::<DuplexSocket>();
};

/// The raw end of a duplex channel, which a handler turns into a blocking
/// [`DuplexStdStream`] with [`into_std`](Self::into_std) or an async
/// [`DuplexStream`] with [`into_tokio`](Self::into_tokio).
///
/// Ripht hands it to the registered Rust endpoint handler when PHP calls
/// `ripht_duplex_open`. Dropping the socket closes the channel so PHP reads EOF.
/// The socket is marked close-on-exec / non-inheritable so child processes do not
/// inherit it.
#[derive(Debug)]
pub struct DuplexSocket(pub(super) sys::Owned);

impl DuplexSocket {
    /// Creates a connected pair of blocking [`DuplexSocket`]s using the same
    /// transport backend as `ripht_duplex_open` (handy for unit-testing
    /// handlers).
    ///
    /// # Errors
    ///
    /// Returns the OS error if creating the socket pair fails.
    pub fn pair() -> io::Result<(Self, Self)> {
        let (first, second) = sys::pair("duplex_socket_pair", false).map_err(io::Error::other)?;

        Ok((Self(first), Self(second)))
    }

    /// Converts this socket into a blocking [`DuplexStdStream`].
    ///
    /// # Errors
    ///
    /// Returns the OS error if switching to blocking mode fails (closing the
    /// socket).
    pub fn into_std(self) -> io::Result<DuplexStdStream> {
        let stream = StdStream::from(self.0);

        stream.set_nonblocking(false)?;

        Ok(DuplexStdStream(stream))
    }

    /// Converts this socket into a non-blocking [`DuplexStream`] registered
    /// with the current Tokio runtime.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime or inside one built without
    /// `enable_io()`.
    ///
    /// # Errors
    ///
    /// Returns the OS error if setting non-blocking mode or registering with
    /// Tokio fails (closing the socket).
    pub fn into_tokio(self) -> io::Result<DuplexStream> {
        let stream = StdStream::from(self.0);

        stream.set_nonblocking(true)?;

        Ok(DuplexStream(TokioStream::from_std(stream)?))
    }
}

/// The blocking stream (`Read` + `Write`) of a duplex channel, for a handler that
/// reads and writes on its own thread; [`DuplexSocket::into_std`] creates it.
///
/// Once PHP called `ripht_fd_shutdown_write` or closed its handle, reads return what
/// is left and then `0`. After `ripht_fd_shutdown_write` PHP still reads what this
/// stream writes.
///
/// It converts into the standard library's stream for code that needs one
/// (`UnixStream` on Linux and macOS, `TcpStream` on Windows). On macOS a blocking
/// read on that `UnixStream` can miss `ripht_fd_shutdown_write` and wait until PHP
/// closes its handle, so wait with `poll` before each read there.
#[derive(Debug)]
pub struct DuplexStdStream(StdStream);

impl DuplexStdStream {
    /// Creates a second handle to this stream, so one thread can read while another
    /// writes. Both share their timeouts, and the channel closes once every handle
    /// is dropped.
    ///
    /// # Errors
    ///
    /// Returns the OS error if duplicating the socket fails.
    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    /// Limits how long a read waits for data; `None` waits without a limit.
    ///
    /// A read that reaches the limit fails with [`io::ErrorKind::WouldBlock`] on
    /// Linux and macOS and with [`io::ErrorKind::TimedOut`] on Windows.
    ///
    /// # Errors
    ///
    /// Returns an error if `timeout` is zero or the OS refuses it.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    /// Limits how long a write waits for PHP to read; `None` waits without a limit.
    ///
    /// A write that reaches the limit fails with [`io::ErrorKind::WouldBlock`] on
    /// Linux and macOS and with [`io::ErrorKind::TimedOut`] on Windows.
    ///
    /// # Errors
    ///
    /// Returns an error if `timeout` is zero or the OS refuses it.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(timeout)
    }

    /// Ends reading, writing or both, for every handle to this stream. After
    /// [`Shutdown::Write`] PHP reads end-of-file, and this stream still reads what
    /// PHP writes.
    ///
    /// # Errors
    ///
    /// Returns the OS error if the socket cannot be shut down.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }
}

impl Read for DuplexStdStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // On Linux and Windows a socket waits for data even when asked for none.
        if buffer.is_empty() {
            return Ok(0);
        }
        #[cfg(target_os = "macos")]
        sys::unix::wait_for_data(&self.0, self.0.read_timeout()?)?;

        self.0.read(buffer)
    }
}

impl Write for DuplexStdStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl From<DuplexStdStream> for StdStream {
    fn from(stream: DuplexStdStream) -> Self {
        stream.0
    }
}

#[cfg(unix)]
impl AsFd for DuplexStdStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[cfg(unix)]
impl AsRawFd for DuplexStdStream {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

#[cfg(windows)]
impl AsSocket for DuplexStdStream {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.0.as_socket()
    }
}

#[cfg(windows)]
impl AsRawSocket for DuplexStdStream {
    fn as_raw_socket(&self) -> RawSocket {
        self.0.as_raw_socket()
    }
}

/// The async Tokio stream (`AsyncRead` + `AsyncWrite`) of a duplex channel, for a
/// handler that runs a Tokio runtime; [`DuplexSocket::into_tokio`] creates it.
///
/// `AsyncWriteExt::shutdown` half-closes the write side so PHP reads EOF while
/// reads from PHP continue.
#[derive(Debug)]
pub struct DuplexStream(TokioStream);

impl DuplexStream {
    /// Splits this stream into independent [`DuplexReadHalf`] and
    /// [`DuplexWriteHalf`] halves that can move into separate Tokio tasks.
    pub fn into_split(self) -> (DuplexReadHalf, DuplexWriteHalf) {
        self.0.into_split()
    }
}

impl AsyncRead for DuplexStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

impl AsyncWrite for DuplexStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, buffer)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(context, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, ErrorKind, Read, Write};
    use std::net::Shutdown;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{DuplexSocket, sys};
    use crate::extension::floor::reactor::Reactor;
    #[cfg(target_os = "macos")]
    use crate::extension::floor::test_globals;

    /// How long a blocking read with a timeout must wait before it gives up.
    const READ_TIMEOUT: Duration = Duration::from_millis(100);

    const MEBIBYTE: usize = 1 << 20;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_io()
            .build()
            .expect("tokio runtime")
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    /// What `call` returns, or a failed test when it still runs after five seconds.
    fn in_time<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, returned) = mpsc::channel();

        thread::spawn(move || done.send(call()));
        returned
            .recv_timeout(Duration::from_secs(5))
            .expect("the call returns within five seconds")
    }

    /// A read on an empty blocking stream waits out its timeout; a non-blocking
    /// one would return `WouldBlock` at once.
    #[test]
    fn into_std_returns_a_blocking_stream_from_a_non_blocking_socket() {
        let (first, _second) = sys::pair("test_pair", true).expect("pair");
        let mut stream = DuplexSocket(first).into_std().expect("into_std");

        stream
            .set_read_timeout(Some(READ_TIMEOUT))
            .expect("read timeout");
        let started = Instant::now();
        let error = in_time(move || stream.read(&mut [0_u8; 1])).expect_err("nothing was written");

        assert!(
            matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "{error}"
        );
        assert!(
            started.elapsed() >= READ_TIMEOUT / 2,
            "the read returned after {:?}, so the stream is not blocking",
            started.elapsed()
        );
    }

    /// Signals keep arriving while a read waits: it waits out its timeout, no less
    /// and no more.
    #[cfg(target_os = "macos")]
    #[test]
    fn signals_leave_a_read_timeout_as_it_is() {
        use std::os::unix::thread::JoinHandleExt;

        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

        extern "C" fn ignore(_signal: libc::c_int) {}

        let _globals = test_globals();
        let ignoring = SigAction::new(
            SigHandler::Handler(ignore),
            SaFlags::empty(),
            SigSet::empty(),
        );
        // SAFETY: the handler does nothing, so it is safe at any point of the process.
        let before = unsafe { sigaction(Signal::SIGUSR1, &ignoring) }.expect("handle SIGUSR1");
        let (near, far) = DuplexSocket::pair().expect("pair");
        let mut stream = near.into_std().expect("into_std");

        stream
            .set_read_timeout(Some(READ_TIMEOUT))
            .expect("read timeout");
        let started = Instant::now();
        let reader = thread::spawn(move || {
            let started = Instant::now();
            let error = stream
                .read(&mut [0_u8; 1])
                .expect_err("nothing was written");

            (error.kind(), started.elapsed())
        });

        while !reader.is_finished() && started.elapsed() < READ_TIMEOUT * 20 {
            // SAFETY: the thread is not joined yet, so its id is valid.
            unsafe { libc::pthread_kill(reader.as_pthread_t(), libc::SIGUSR1) };
            thread::sleep(READ_TIMEOUT / 10);
        }
        // Ends a read that its timeout did not.
        drop(far);
        let (kind, waited) = reader.join().expect("reader");
        // SAFETY: puts back the action that was in place before.
        unsafe { sigaction(Signal::SIGUSR1, &before) }.expect("restore SIGUSR1");

        assert_eq!(kind, ErrorKind::WouldBlock);
        assert!(waited >= READ_TIMEOUT, "the read ended after {waited:?}");
        assert!(waited < READ_TIMEOUT * 10, "the read took {waited:?}");
    }

    /// A stream set to non-blocking answers at once, whatever its read timeout.
    #[test]
    fn a_non_blocking_stream_does_not_wait_for_data() {
        let (near, _far) = DuplexSocket::pair().expect("pair");
        let mut stream = near.into_std().expect("into_std");

        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream.0.set_nonblocking(true).expect("non-blocking");
        let started = Instant::now();
        let error = stream
            .read(&mut [0_u8; 1])
            .expect_err("nothing was written");

        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the read waited"
        );
    }

    /// A read of no bytes returns at once, however quiet the other end is.
    #[test]
    fn an_empty_read_does_not_wait_for_data() {
        let (near, _far) = DuplexSocket::pair().expect("pair");
        let mut stream = near.into_std().expect("into_std");

        assert_eq!(
            in_time(move || stream.read(&mut [])).expect("read from the stream"),
            0
        );

        let (near, _far) = DuplexSocket::pair().expect("pair");
        let read = in_time(move || {
            let reactor = Reactor::new();

            reactor.open()?;
            let handle = reactor.adopt(near.0)?;

            reactor.read(handle, 0, None)
        });
        assert_eq!(read, Ok(Vec::new()));
    }

    /// Half-closes the other end just as `read` begins to wait, 500 times. macOS
    /// loses about one in four of these for a thread that waits inside `recv`.
    fn assert_sees_half_closes(
        mut read: impl FnMut(DuplexSocket) -> io::Result<usize> + Send + 'static,
    ) {
        let (sockets, readers) = mpsc::channel();
        let (results, ended) = mpsc::channel();
        let reading = Arc::new(AtomicUsize::new(0));
        let entered = Arc::clone(&reading);
        let reader = thread::spawn(move || {
            for (round, socket) in readers.into_iter().enumerate() {
                entered.store(round + 1, Ordering::Release);
                let _ = results.send(read(socket));
            }
        });

        for round in 1..=500 {
            let (near, far) = DuplexSocket::pair().expect("pair");
            let far = far.into_std().expect("far into_std");

            sockets.send(near).expect("the reader runs");
            while reading.load(Ordering::Acquire) != round {
                std::hint::spin_loop();
            }
            // The pause changes each round, so some half-closes meet the start of the wait.
            for _ in 0..round % 100 * 4 {
                std::hint::spin_loop();
            }
            far.shutdown(Shutdown::Write).expect("half-close");

            let read = ended
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("round {round}: the read missed the half-close"));
            assert_eq!(read.expect("read"), 0, "end-of-file");
        }

        drop(sockets);
        reader.join().expect("reader");
    }

    #[test]
    fn a_blocking_stream_sees_every_half_close() {
        assert_sees_half_closes(|socket| socket.into_std()?.read(&mut [0_u8; 1]));
    }

    /// A PHP child's handle is a blocking socket, read without a poll before it.
    #[test]
    fn a_blocking_reactor_handle_sees_every_half_close() {
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        assert_sees_half_closes(move |socket| {
            let handle = reactor.adopt(socket.0).map_err(io::Error::other)?;
            let read = reactor.read(handle, 1, None).map_err(io::Error::other)?;

            reactor.close(handle).map_err(io::Error::other)?;

            Ok(read.len())
        });
    }

    #[test]
    fn pair_ends_are_connected_both_ways() {
        let (first, second) = DuplexSocket::pair().expect("pair");
        let mut first = first.into_std().expect("first into_std");
        let mut second = second.into_std().expect("second into_std");
        let mut received = [0_u8; 4];

        first.write_all(b"ping").expect("write ping");
        second.read_exact(&mut received).expect("read ping");
        assert_eq!(&received, b"ping");

        second.write_all(b"pong").expect("write pong");
        first.read_exact(&mut received).expect("read pong");
        assert_eq!(&received, b"pong");
    }

    /// One mebibyte goes out through one tokio stream, comes back through an echo
    /// on the other, and arrives byte for byte.
    #[test]
    fn into_tokio_round_trips_a_mebibyte() {
        let sent = pattern(MEBIBYTE);
        let expected = sent.clone();

        let received = runtime().block_on(async move {
            let (near, far) = DuplexSocket::pair().expect("pair");
            let (mut far_reader, mut far_writer) =
                far.into_tokio().expect("far into_tokio").into_split();
            let echo = tokio::spawn(async move {
                tokio::io::copy(&mut far_reader, &mut far_writer)
                    .await
                    .expect("echo");
                far_writer.shutdown().await.expect("echo shutdown");
            });
            let (mut reader, mut writer) = near.into_tokio().expect("near into_tokio").into_split();
            let writes = tokio::spawn(async move {
                writer.write_all(&sent).await.expect("write");
                writer.shutdown().await.expect("shutdown");
            });
            let mut received = Vec::with_capacity(MEBIBYTE);

            reader.read_to_end(&mut received).await.expect("read");
            writes.await.expect("writer task");
            echo.await.expect("echo task");

            received
        });

        assert_eq!(received.len(), expected.len());
        assert!(received == expected, "the echoed bytes differ");
    }

    /// The unsplit stream's shutdown half-closes too: the peer reads what was
    /// written, then end-of-file, and the stream still reads the peer's reply.
    #[test]
    fn a_shut_down_duplex_stream_still_reads_its_peer() {
        let (near, far) = DuplexSocket::pair().expect("pair");
        let mut far = far.into_std().expect("far into_std");
        let runtime = runtime();
        let mut near = {
            let _context = runtime.enter();

            near.into_tokio().expect("near into_tokio")
        };

        runtime.block_on(async {
            near.write_all(b"done").await.expect("write");
            near.shutdown().await.expect("shutdown");
        });

        far.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut received = Vec::new();
        far.read_to_end(&mut received)
            .expect("the peer reads end-of-file");
        assert_eq!(received, b"done");

        far.write_all(b"reply").expect("reply");
        drop(far);

        let mut reply = Vec::new();
        runtime
            .block_on(near.read_to_end(&mut reply))
            .expect("read the reply");
        assert_eq!(reply, b"reply");
    }

    /// Reads the PHP end through the reactor until end-of-file, collecting what
    /// arrived before it. Panics when end-of-file does not arrive within 5 s.
    fn read_php_end_to_eof(reactor: &Reactor, handle: u64) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = Vec::new();

        reactor.arm(handle, true, false).expect("arm");

        loop {
            assert!(Instant::now() < deadline, "the PHP end never read EOF");
            let ready = reactor.poll(Some(Duration::from_millis(50))).expect("poll");

            if !ready.iter().any(|fact| fact.id == handle && fact.readable) {
                continue;
            }

            let bytes = reactor.read(handle, 4096, None).expect("PHP-end read");

            if bytes.is_empty() {
                return received;
            }

            received.extend_from_slice(&bytes);
        }
    }

    /// The endpoint's write half shuts down in one task while its read half reads
    /// in another: PHP's end reads end-of-file, and what PHP writes afterwards
    /// still reaches the read half.
    #[test]
    fn a_shut_down_write_half_is_eof_to_php_while_the_read_half_keeps_reading() {
        let runtime = runtime();
        let reactor = Reactor::new();

        reactor.open().expect("open reactor");
        let (php, endpoint) = reactor.duplex_pair().expect("duplex_pair");
        let (mut reader, mut writer) = {
            let _context = runtime.enter();

            endpoint.into_tokio().expect("into_tokio").into_split()
        };
        let writes = runtime.spawn(async move {
            writer.write_all(b"last words").await.expect("write");
            writer.shutdown().await.expect("shutdown");
        });
        let reads = runtime.spawn(async move {
            let mut received = Vec::new();

            reader.read_to_end(&mut received).await.expect("read");

            received
        });

        assert_eq!(read_php_end_to_eof(&reactor, php), b"last words");
        runtime.block_on(writes).expect("writer task");

        assert_eq!(reactor.write(php, b"after").expect("PHP write"), 5);
        reactor.shutdown_write(php).expect("PHP half-close");

        assert_eq!(runtime.block_on(reads).expect("reader task"), b"after");

        reactor.close(php).expect("close the PHP end");
    }
}
