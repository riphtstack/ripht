//! Accepts HTTP connections from caller-provided sockets and transports.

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

/// A server's TCP address or a socket the caller has already bound.
#[non_exhaustive]
pub enum ListenerSource {
    /// Bind TCP to this address during startup.
    Address(SocketAddr),
    /// Adopt a standard TCP listener.
    Standard(std::net::TcpListener),
    /// Adopt a Tokio TCP listener.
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

/// Turns an accepted TCP connection into an HTTP transport.
///
/// A TLS implementation supplies certificates and negotiates ALPN. Ripht
/// accepts the returned stream after the handshake completes.
pub trait Acceptor: Send + Sync + 'static {
    /// Stream containing plaintext HTTP after the acceptor finishes.
    type Io: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Accepts the connection or returns the error that closes it.
    fn accept(&self, stream: TcpStream) -> impl Future<Output = io::Result<Self::Io>> + Send;

    /// Reports whether connections accepted here use TLS.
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

/// A caller's acceptor stored independently of its stream type.
pub struct TransportAcceptor {
    acceptor: Arc<dyn ErasedAcceptor>,
    tls: bool,
}

impl TransportAcceptor {
    /// Prepares a caller-provided acceptor for a non-generic server builder.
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
