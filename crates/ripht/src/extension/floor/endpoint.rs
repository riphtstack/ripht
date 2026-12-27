//! Socket type passed to [`DuplexRegistry::endpoint`](crate::extension::duplex::DuplexRegistry::endpoint)
//! handlers, plus its blocking `std` and async Tokio stream wrappers.
//!
//! ```text
//! DuplexSocket                     the Rust handler's end of the channel
//! -> into_std()    DuplexStdStream blocking UnixStream (Unix) or TcpStream (Windows)
//! -> into_tokio()  DuplexStream    non-blocking Tokio AsyncRead + AsyncWrite stream
//!    -> into_split()               (DuplexReadHalf, DuplexWriteHalf), both Send + 'static
//! ```
//!
//! Handlers written against [`DuplexSocket`] compile unchanged across Unix
//! (`AF_UNIX` socketpair) and Windows (peer-verified loopback TCP). On Windows,
//! closing a socket while unread data remains resets the connection instead of
//! sending a clean EOF.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::sys;

/// Blocking standard-library stream returned by [`DuplexSocket::into_std`]
/// (`UnixStream` on Unix, `TcpStream` on Windows).
#[cfg(unix)]
pub type DuplexStdStream = std::os::unix::net::UnixStream;

/// Blocking standard-library stream returned by [`DuplexSocket::into_std`]
/// (`UnixStream` on Unix, `TcpStream` on Windows).
#[cfg(windows)]
pub type DuplexStdStream = std::net::TcpStream;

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

/// One end of a full-duplex byte channel handed to a registered Rust endpoint
/// handler when PHP calls `ripht_duplex_open`.
///
/// Convert it to a blocking [`DuplexStdStream`] via [`into_std`](Self::into_std)
/// or an async [`DuplexStream`] via [`into_tokio`](Self::into_tokio). Dropping
/// the socket closes the channel so PHP reads EOF. The socket is marked
/// close-on-exec / non-inheritable so child processes do not inherit it.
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
        let stream = DuplexStdStream::from(self.0);

        stream.set_nonblocking(false)?;

        Ok(stream)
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
        let stream = DuplexStdStream::from(self.0);

        stream.set_nonblocking(true)?;

        Ok(DuplexStream(TokioStream::from_std(stream)?))
    }
}

/// Async Tokio stream (`AsyncRead` + `AsyncWrite`) created by
/// [`DuplexSocket::into_tokio`].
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
    use std::io::{ErrorKind, Read, Write};
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{DuplexSocket, sys};
    use crate::extension::floor::reactor::Reactor;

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
        let error = stream
            .read(&mut [0_u8; 1])
            .expect_err("nothing was written");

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

            let bytes = reactor.read(handle, 4096).expect("PHP-end read");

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
