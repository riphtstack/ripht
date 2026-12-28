//! TCP listener sources and pluggable TLS/transport acceptors.
//!
//! Pass a [`ListenerSource`] to [`ServerBuilder::listener`](crate::ServerBuilder::listener)
//! to either bind a TCP address or adopt a socket you bound yourself (for
//! example port `0` in tests or a socket inherited from systemd). Adopted
//! listeners are marked `FD_CLOEXEC` on Unix so child PHP workers never inherit
//! the listening socket.
//!
//! To serve HTTPS directly without a reverse proxy, implement [`Acceptor`]
//! around your TLS library (such as `tokio-rustls`) and attach it via
//! [`ServerBuilder::acceptor`](crate::ServerBuilder::acceptor). Up to 1,024
//! handshakes run concurrently, and any handshake that takes longer than 10
//! seconds closes its connection without stalling other clients.

use std::{future::Future, io, net::SocketAddr, pin::Pin, sync::Arc, time::Duration};

use axum::{
    extract::connect_info::Connected,
    serve::{IncomingStream, Listener},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

use crate::write_deadline::WriteDeadlineListener;
use crate::{Connection, ServeError, runtime::NoDelayTcpListener};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HANDSHAKES: usize = 1024;

/// Where [`ServerBuilder`](crate::ServerBuilder) gets its TCP listener: either
/// an address to bind during startup, or an already-bound socket.
///
/// Any listener accepts both HTTP/1.1 and HTTP/2 (when a client opens with
/// HTTP/2 or negotiates `h2` over TLS ALPN). On Unix, adopted listeners are
/// marked close-on-exec so PHP worker processes never inherit the socket.
#[non_exhaustive]
pub enum ListenerSource {
    /// Bind a new TCP listener to this address when the server starts.
    Address(SocketAddr),
    /// Adopt an already-bound [`std::net::TcpListener`] (for example bound on
    /// port `0` or passed in by a service manager like systemd).
    Standard(std::net::TcpListener),
    /// Adopt an already-bound Tokio [`TcpListener`].
    Tokio(TcpListener),
}

impl From<SocketAddr> for ListenerSource {
    fn from(address: SocketAddr) -> Self {
        Self::Address(address)
    }
}

impl From<std::net::TcpListener> for ListenerSource {
    fn from(listener: std::net::TcpListener) -> Self {
        Self::Standard(listener)
    }
}

impl From<TcpListener> for ListenerSource {
    fn from(listener: TcpListener) -> Self {
        Self::Tokio(listener)
    }
}

impl ListenerSource {
    pub(crate) async fn open(self) -> Result<(TcpListener, SocketAddr), ServeError> {
        match self {
            Self::Address(address) => {
                let listener = TcpListener::bind(address)
                    .await
                    .map_err(|source| ServeError::Bind { address, source })?;
                let actual = listener
                    .local_addr()
                    .map_err(|source| ServeError::Bind { address, source })?;
                Ok((listener, actual))
            }
            Self::Standard(listener) => adopt(listener).map_err(ServeError::ProvidedListener),
            Self::Tokio(listener) => {
                let socket = listener.into_std().map_err(ServeError::ProvidedListener)?;
                adopt(socket).map_err(ServeError::ProvidedListener)
            }
        }
    }
}

fn adopt(listener: std::net::TcpListener) -> io::Result<(TcpListener, SocketAddr)> {
    let address = listener.local_addr()?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    nix::fcntl::fcntl(
        &listener,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
    )
    .map_err(io::Error::from)?;
    listener.set_nonblocking(true)?;
    Ok((TcpListener::from_std(listener)?, address))
}

/// Wraps each accepted TCP connection (for example with TLS) before HTTP runs on it.
///
/// Implement this trait and pass it to [`ServerBuilder::acceptor`](crate::ServerBuilder::acceptor)
/// to terminate HTTPS directly inside your binary using any Tokio-compatible
/// TLS crate (such as `tokio-rustls`). Configure ALPN protocols `h2` and
/// `http/1.1` on your TLS server config to offer HTTP/2 over HTTPS.
///
/// Up to 1,024 handshakes run in parallel; any handshake still pending after
/// 10 seconds is dropped without blocking other connections.
///
/// # Examples
///
/// ```
/// use std::io;
/// use ripht_host::Acceptor;
/// use tokio::net::TcpStream;
///
/// struct PlainPassThrough;
///
/// impl Acceptor for PlainPassThrough {
///     type Io = TcpStream;
///
///     async fn accept(&self, stream: TcpStream) -> io::Result<Self::Io> {
///         Ok(stream)
///     }
///
///     fn terminates_tls(&self) -> bool {
///         false
///     }
/// }
/// ```
pub trait Acceptor: Send + Sync + 'static {
    /// Plaintext async byte stream handed to the HTTP/1.1 + HTTP/2 server once
    /// [`Self::accept`] succeeds.
    type Io: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Performs the connection handshake (for example TLS accept) or returns an
    /// error to close the connection.
    fn accept(&self, stream: TcpStream) -> impl Future<Output = io::Result<Self::Io>> + Send;

    /// Returns `true` when this acceptor terminates TLS.
    ///
    /// When `true`, [`Connection::is_tls`] is `true` and PHP receives
    /// `$_SERVER['HTTPS'] = 'on'`.
    fn terminates_tls(&self) -> bool;
}

pub(crate) trait HttpStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> HttpStream for T {}

type AcceptedStream = Box<dyn HttpStream>;
type Handshake = Pin<Box<dyn Future<Output = io::Result<AcceptedStream>> + Send>>;

trait ErasedAcceptor: Send + Sync {
    fn accept(self: Arc<Self>, stream: TcpStream) -> Handshake;
}

impl<A: Acceptor> ErasedAcceptor for A {
    fn accept(self: Arc<Self>, stream: TcpStream) -> Handshake {
        Box::pin(async move {
            let accepted = Acceptor::accept(self.as_ref(), stream).await?;
            Ok(Box::new(accepted) as AcceptedStream)
        })
    }
}

/// Type-erased wrapper around an [`Acceptor`] for [`ServerBuilder::acceptor`](crate::ServerBuilder::acceptor).
pub struct TransportAcceptor {
    acceptor: Arc<dyn ErasedAcceptor>,
    tls: bool,
}

impl TransportAcceptor {
    /// Wraps any [`Acceptor`] so it can be stored on [`ServerBuilder`](crate::ServerBuilder).
    pub fn new(acceptor: impl Acceptor) -> Self {
        let tls = acceptor.terminates_tls();
        Self {
            acceptor: Arc::new(acceptor),
            tls,
        }
    }
}

impl<A: Acceptor> From<A> for TransportAcceptor {
    fn from(acceptor: A) -> Self {
        Self::new(acceptor)
    }
}

pub(crate) struct AcceptingListener {
    tcp: NoDelayTcpListener,
    transport: TransportAcceptor,
    handshakes: JoinSet<Option<(AcceptedStream, Connection)>>,
}

impl AcceptingListener {
    pub(crate) fn new(tcp: NoDelayTcpListener, transport: TransportAcceptor) -> Self {
        Self {
            tcp,
            transport,
            handshakes: JoinSet::new(),
        }
    }
}

impl Listener for AcceptingListener {
    type Io = AcceptedStream;
    type Addr = Connection;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            tokio::select! {
                biased;
                result = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    match result {
                        Some(Ok(Some(accepted))) => return accepted,
                        Some(Err(error)) => tracing::debug!(%error, "acceptor task failed"),
                        _ => {}
                    }
                }
                (stream, remote) = self.tcp.accept(), if self.handshakes.len() < MAX_HANDSHAKES => {
                    let acceptor = self.transport.acceptor.clone();
                    let connection = Connection::from_socket(remote, stream.local_addr().ok(), self.transport.tls);
                    self.handshakes.spawn(async move {
                        match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                            Ok(Ok(stream)) => Some((stream, connection)),
                            Ok(Err(error)) => {
                                tracing::debug!(%remote, %error, "connection handshake failed");
                                None
                            }
                            Err(_) => {
                                tracing::debug!(%remote, "connection handshake timed out");
                                None
                            }
                        }
                    });
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        let address = self.tcp.local_addr()?;
        Ok(Connection::new(address, address, self.transport.tls))
    }
}

impl Connected<IncomingStream<'_, AcceptingListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, AcceptingListener>) -> Self {
        *stream.remote_addr()
    }
}

impl Connected<IncomingStream<'_, WriteDeadlineListener<AcceptingListener>>> for Connection {
    fn connect_info(stream: IncomingStream<'_, WriteDeadlineListener<AcceptingListener>>) -> Self {
        *stream.remote_addr()
    }
}
