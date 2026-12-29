//! Accepts a server's client connections, serves HTTP on them and ends the
//! ones that no longer do anything.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Version};
use axum::response::Response;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{Id, JoinSet};
use tokio::time::Instant;
use tower::Service;

use crate::{Connection, ServeError, TransportAcceptor};

mod activity;
mod write_deadline;

use activity::{Activity, AnswerBody, Next, OpenRequest};
use write_deadline::{WriteDeadline, log_write_timeout};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// What a server allows its client connections.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionLimits {
    pub(crate) idle_timeout: Duration,
    pub(crate) write_timeout: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(75),
            write_timeout: Duration::from_secs(60),
        }
    }
}

impl ConnectionLimits {
    /// Refuses a timeout of zero or one past the monotonic clock range.
    pub(crate) fn ensure_valid(&self) -> Result<(), ServeError> {
        let unusable =
            |timeout: Duration| timeout.is_zero() || Instant::now().checked_add(timeout).is_none();

        if unusable(self.idle_timeout) {
            return Err(ServeError::ConnectionIdleTimeout(self.idle_timeout));
        }
        if unusable(self.write_timeout) {
            return Err(ServeError::WriteTimeout(self.write_timeout));
        }

        Ok(())
    }
}

/// Serves `router` to the clients of `listener` until `stop` completes, then
/// until every connection has ended.
pub(crate) async fn serve_connections(
    listener: TcpListener,
    router: Router,
    acceptor: Option<TransportAcceptor>,
    limits: ConnectionLimits,
    stop: impl Future<Output = ()>,
) {
    let mut connections = Connections {
        service: Arc::new(ConnectionService {
            router: router.with_state(()),
            acceptor,
            limits,
        }),
        tasks: JoinSet::new(),
        open: HashMap::new(),
    };
    let mut stop = pin!(stop);

    loop {
        tokio::select! {
            biased;
            () = &mut stop => break,
            () = connections.accept(&listener) => {}
        }
    }

    drop(listener);
    connections.finish().await;
}

/// A connection its client gave up before it was accepted is no failure of
/// the listener.
async fn accept_failed(error: io::Error) {
    if !matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        tracing::error!(%error, "accept failed");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

struct Connections {
    service: Arc<ConnectionService>,
    tasks: JoinSet<()>,
    open: HashMap<Id, Arc<Activity>>,
}

impl Connections {
    async fn accept(&mut self, listener: &TcpListener) {
        tokio::select! {
            biased;
            Some(ended) = self.tasks.join_next_with_id() => {
                let id = ended.map_or_else(|error| error.id(), |(id, ())| id);

                self.open.remove(&id);
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, remote)) => self.start(stream, remote),
                Err(error) => accept_failed(error).await,
            }
        }
    }

    fn start(&mut self, stream: TcpStream, remote: SocketAddr) {
        let activity = Arc::new(Activity::new());
        let service = Arc::clone(&self.service);
        let task = self
            .tasks
            .spawn(service.serve(stream, remote, Arc::clone(&activity)));

        self.open.insert(task.id(), activity);
    }

    async fn finish(mut self) {
        for activity in self.open.values() {
            activity.close();
        }

        while self.tasks.join_next().await.is_some() {}
    }
}

/// What every connection of a server runs.
struct ConnectionService {
    router: Router,
    acceptor: Option<TransportAcceptor>,
    limits: ConnectionLimits,
}

impl ConnectionService {
    async fn serve(
        self: Arc<Self>,
        stream: TcpStream,
        remote: SocketAddr,
        activity: Arc<Activity>,
    ) {
        if stream.set_nodelay(true).is_err() {
            return;
        }

        let local = stream.local_addr().ok();
        let Some(acceptor) = &self.acceptor else {
            let connection = Connection::from_socket(remote, local, false);

            return self.serve_http(stream, connection, activity).await;
        };
        let connection = Connection::from_socket(remote, local, acceptor.terminates_tls());
        let limit = HANDSHAKE_TIMEOUT.min(self.limits.idle_timeout);
        let accepted = tokio::select! {
            accepted = tokio::time::timeout(limit, acceptor.accept(stream)) => accepted,
            () = activity.closing() => return,
        };

        match accepted {
            Ok(Ok(stream)) => self.serve_http(stream, connection, activity).await,
            Ok(Err(error)) => tracing::debug!(%remote, %error, "connection handshake failed"),
            Err(_) => tracing::debug!(%remote, "connection handshake timed out"),
        }
    }

    async fn serve_http<S>(&self, stream: S, connection: Connection, activity: Arc<Activity>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let peer = connection.remote_addr();
        let stream = WriteDeadline::new(
            stream,
            self.limits.write_timeout,
            peer,
            Arc::clone(&activity),
        );
        let service = service_fn(|request: Request<Incoming>| {
            self.answer(request, connection, OpenRequest::begin(&activity))
        });
        let mut builder = Builder::new(TokioExecutor::new());

        // A WebSocket over HTTP/2 needs it.
        builder.http2().enable_connect_protocol();

        let mut http = pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));
        let mut look = pin!(tokio::time::sleep_until(Instant::now()));

        loop {
            tokio::select! {
                biased;
                ended = http.as_mut() => {
                    if let Err(error) = ended {
                        tracing::debug!(%peer, %error, "connection ended with an error");
                    }
                    return;
                }
                () = activity.closing() => {}
                () = look.as_mut() => {}
            }

            match activity.next(&self.limits) {
                Next::Wait(until) => look.as_mut().reset(until),
                Next::Finish(until) => {
                    http.as_mut().graceful_shutdown();
                    look.as_mut().reset(until);
                }
                Next::End => return,
                Next::Stalled => return log_write_timeout(peer),
            }
        }
    }

    fn answer(
        &self,
        request: Request<Incoming>,
        connection: Connection,
        mut open: OpenRequest,
    ) -> impl Future<Output = Result<Response<AnswerBody>, Infallible>> + Send + 'static {
        let tunnels = request.method() == Method::CONNECT && request.version() == Version::HTTP_2;
        let mut request = request;

        request.extensions_mut().insert(ConnectInfo(connection));

        let response = self.router.clone().call(request);

        async move {
            let response = response.await?;

            if tunnels && response.status().is_success() {
                open.becomes_tunnel();
            }

            Ok(response.map(|body| AnswerBody::new(body, open)))
        }
    }
}
