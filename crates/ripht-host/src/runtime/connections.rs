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
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Method, Request, Version};
use axum::response::Response;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{Id, JoinError, JoinSet};
use tokio::time::Instant;
use tower::Service;

use crate::{Connection, ServeError, TransportAcceptor};

mod activity;
#[cfg(unix)]
mod open_files;
mod write_deadline;

use activity::{Activity, LAST_BYTES, Next, OpenRequest, ResponseBody};
use write_deadline::{Returned, WriteDeadline, log_write_timeout};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the server reads on from an HTTP/2 client before it closes the
/// socket.
const LINGER: Duration = Duration::from_secs(30);

/// How long to wait for a place or a file before looking again for a
/// connection to close.
const RETRY: Duration = Duration::from_millis(100);

/// How long a shortage stays away before the next one is logged again.
const EPISODE: Duration = Duration::from_secs(60);

/// What a server allows its client connections.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionLimits {
    pub(crate) idle_timeout: Duration,
    pub(crate) write_timeout: Duration,
    pub(crate) max_connections: usize,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(75),
            write_timeout: Duration::from_secs(60),
            max_connections: 1024,
        }
    }
}

impl ConnectionLimits {
    /// Refuses a timeout of zero or one too long for the timer.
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

    /// Lets this process open the files its connections need, and lowers their
    /// number to what fits where it may not.
    pub(crate) fn fit_open_files(self) -> Self {
        #[cfg(unix)]
        let max_connections = open_files::make_room_for(self.max_connections);
        #[cfg(not(unix))]
        let max_connections = self.max_connections;

        Self {
            max_connections,
            ..self
        }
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
    let mut connections = Connections::new(ConnectionService {
        router: router.with_state(()),
        acceptor,
        limits,
        lingering: Semaphore::new(limits.max_connections),
    });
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

/// A shortage that is logged when it begins.
#[derive(Default)]
struct Episode {
    seen: Option<Instant>,
}

impl Episode {
    fn begins(&mut self) -> bool {
        let last = self.seen.replace(Instant::now());

        last.is_none_or(|last| last.elapsed() > EPISODE)
    }
}

struct Connections {
    service: Arc<ConnectionService>,
    /// Each open socket holds one, also after an upgrade.
    places: Arc<Semaphore>,
    tasks: JoinSet<()>,
    open: HashMap<Id, Arc<Activity>>,
    full: Episode,
    failing: Episode,
}

impl Connections {
    fn new(service: ConnectionService) -> Self {
        Self {
            places: Arc::new(Semaphore::new(service.limits.max_connections)),
            service: Arc::new(service),
            tasks: JoinSet::new(),
            open: HashMap::new(),
            full: Episode::default(),
            failing: Episode::default(),
        }
    }

    async fn accept(&mut self, listener: &TcpListener) {
        tokio::select! {
            biased;
            Some(ended) = self.tasks.join_next_with_id() => self.forget(ended),
            accepted = listener.accept() => match accepted {
                Ok((stream, remote)) => {
                    let place = self.place().await;

                    self.start(stream, remote, place);
                }
                Err(error) => self.accept_failed(error).await,
            }
        }
    }

    fn forget(&mut self, ended: Result<(Id, ()), JoinError>) {
        let id = ended.map_or_else(|error| error.id(), |(id, ())| id);

        self.open.remove(&id);
    }

    /// Waits for a place, and closes idle connections to get one.
    async fn place(&mut self) -> OwnedSemaphorePermit {
        if let Ok(place) = Arc::clone(&self.places).try_acquire_owned() {
            return place;
        }

        loop {
            if self.full.begins() {
                tracing::warn!(
                    target: "ripht::server",
                    event = "connection.limit_reached",
                    limit = self.service.limits.max_connections,
                    "connection limit reached; closing idle connections to make room"
                );
            }

            self.close_longest_idle();

            let place = Arc::clone(&self.places).acquire_owned();

            if let Ok(place) = tokio::time::timeout(RETRY, place).await {
                return place.expect("the places are never closed");
            }
        }
    }

    async fn accept_failed(&mut self, error: io::Error) {
        // Its client gave the connection up before it was accepted.
        if matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionReset
        ) {
            return;
        }
        if self.failing.begins() {
            tracing::warn!(
                target: "ripht::server",
                event = "connection.accept_failed",
                %error,
                "could not accept a connection"
            );
        }

        if is_out_of_files(&error) {
            self.close_longest_idle();
        }

        tokio::select! {
            Some(ended) = self.tasks.join_next_with_id() => self.forget(ended),
            () = tokio::time::sleep(RETRY) => {}
        }
    }

    fn close_longest_idle(&mut self) {
        while let Some(ended) = self.tasks.try_join_next_with_id() {
            self.forget(ended);
        }

        let longest = self
            .open
            .values()
            .filter_map(|activity| Some((activity.idle_since()?, activity)))
            .min_by_key(|(since, _)| *since);

        if let Some((_, activity)) = longest {
            activity.close();
        }
    }

    fn start(&mut self, stream: TcpStream, remote: SocketAddr, place: OwnedSemaphorePermit) {
        let activity = Arc::new(Activity::new());
        let service = Arc::clone(&self.service);
        let task = self
            .tasks
            .spawn(service.serve(stream, remote, place, Arc::clone(&activity)));

        self.open.insert(task.id(), activity);
    }

    async fn finish(mut self) {
        for activity in self.open.values() {
            activity.close();
        }

        while let Some(ended) = self.tasks.join_next_with_id().await {
            self.forget(ended);
        }
    }
}

/// Ends the connections that are still open.
impl Drop for Connections {
    fn drop(&mut self) {
        for activity in self.open.values() {
            activity.cut_off();
        }
    }
}

/// What every connection of a server runs.
struct ConnectionService {
    router: Router,
    acceptor: Option<TransportAcceptor>,
    limits: ConnectionLimits,
    /// Lets as many connections linger as may be open. One that lingers holds its
    /// socket but no place.
    lingering: Semaphore,
}

impl ConnectionService {
    async fn serve(
        self: Arc<Self>,
        stream: TcpStream,
        remote: SocketAddr,
        place: OwnedSemaphorePermit,
        activity: Arc<Activity>,
    ) {
        if stream.set_nodelay(true).is_err() {
            return;
        }

        let local = stream.local_addr().ok();
        let Some(acceptor) = &self.acceptor else {
            let connection = Connection::from_socket(remote, local, false);

            return self.serve_http(stream, connection, place, activity).await;
        };
        let connection = Connection::from_socket(remote, local, acceptor.terminates_tls());
        let limit = HANDSHAKE_TIMEOUT.min(self.limits.idle_timeout);
        let accepted = tokio::select! {
            accepted = tokio::time::timeout(limit, acceptor.accept(stream)) => accepted,
            () = activity.closing() => return,
        };

        match accepted {
            Ok(Ok(stream)) => self.serve_http(stream, connection, place, activity).await,
            Ok(Err(error)) => tracing::debug!(%remote, %error, "connection handshake failed"),
            Err(_) => tracing::debug!(%remote, "connection handshake timed out"),
        }
    }

    async fn serve_http<S>(
        &self,
        stream: S,
        connection: Connection,
        place: OwnedSemaphorePermit,
        activity: Arc<Activity>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let peer = connection.remote_addr();
        let (stream, mut returned) = WriteDeadline::new(
            stream,
            self.limits.write_timeout,
            peer,
            place,
            Arc::clone(&activity),
        );
        let service = service_fn(|request: Request<Incoming>| {
            let open = OpenRequest::begin(&activity, request.version());

            self.respond(request, connection, open)
        });
        let mut builder = Builder::new(TokioExecutor::new());

        // A WebSocket over HTTP/2 needs it.
        builder.http2().enable_connect_protocol();

        {
            let mut http =
                pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));
            let mut look = pin!(tokio::time::sleep_until(Instant::now()));

            loop {
                tokio::select! {
                    biased;
                    ended = http.as_mut() => {
                        if let Err(error) = ended {
                            tracing::debug!(%peer, %error, "connection ended with an error");
                        }
                        break;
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
                    Next::End => break,
                    Next::Stalled => return log_write_timeout(peer),
                }
            }
        }

        if let Some(responded_at) = activity.http2_responded_at()
            && let Ok(returned) = returned.try_recv()
            && let Ok(_lingering) = self.lingering.try_acquire()
        {
            activity.close();
            linger(returned, responded_at).await;
        }
    }

    fn respond(
        &self,
        mut request: Request<Incoming>,
        connection: Connection,
        mut open: OpenRequest,
    ) -> impl Future<Output = Result<Response<ResponseBody>, Infallible>> + Send + 'static {
        let tunnels = request.method() == Method::CONNECT && request.version() == Version::HTTP_2;

        request.extensions_mut().insert(ConnectInfo(connection));
        request.extensions_mut().insert(open.closed_by_server());

        let response = self.router.clone().call(request);

        async move {
            let response = response.await?;

            if tunnels && response.status().is_success() {
                open.becomes_tunnel();
            } else if is_event_stream(response.headers()) {
                open.becomes_event_stream();
            }

            Ok(response.map(|body| ResponseBody::new(body, open)))
        }
    }
}

/// Shuts `returned` down and reads on for [`LINGER`], or until the client closes
/// the connection or has been silent for [`LAST_BYTES`] since its last response
/// ended at `responded_at`.
///
/// A client sends HTTP/2 frames while it reads. A closed socket responds to them
/// with a reset, and the system drops what it has not sent of the last response.
async fn linger<S>(returned: Returned<S>, responded_at: Instant)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(returned.stream);
    let mut heard_at = returned.heard_at.max(responded_at);
    let mut discarded = vec![0; 4096];
    let silence = async {
        while let Ok(Ok(1..)) =
            tokio::time::timeout_at(heard_at + LAST_BYTES, reader.read(&mut discarded)).await
        {
            heard_at = Instant::now();
        }
    };
    // Over TLS this waits until the client has taken what is still to be sent.
    let shutdown = async {
        let _ = writer.shutdown().await;
        std::future::pending::<()>().await
    };

    tokio::select! {
        biased;
        () = shutdown => {}
        () = silence => {}
        () = tokio::time::sleep(LINGER) => {}
    }
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.as_bytes().split(|byte| *byte == b';').next())
        .is_some_and(|mime| mime.trim_ascii().eq_ignore_ascii_case(b"text/event-stream"))
}

/// Whether this process or the system has no file left for a connection.
fn is_out_of_files(error: &io::Error) -> bool {
    #[cfg(unix)]
    let codes = [libc::EMFILE, libc::ENFILE];
    #[cfg(windows)]
    let codes = [windows_sys::Win32::Networking::WinSock::WSAEMFILE];

    error
        .raw_os_error()
        .is_some_and(|code| codes.contains(&code))
}

#[cfg(test)]
mod tests {
    use tokio::io::BufWriter;

    use super::*;

    fn connections() -> Connections {
        Connections::new(ConnectionService {
            router: Router::new(),
            acceptor: None,
            limits: ConnectionLimits {
                max_connections: 1,
                ..ConnectionLimits::default()
            },
            lingering: Semaphore::new(1),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_shortage_is_logged_once() {
        let mut connections = connections();
        let _taken = connections.place().await;
        let waited = tokio::time::timeout(EPISODE * 3, connections.place());

        assert!(waited.await.is_err());
        assert!(!connections.full.begins(), "it still lasts");

        tokio::time::sleep(EPISODE * 2).await;
        assert!(connections.full.begins(), "another one");
    }

    #[tokio::test(start_paused = true)]
    async fn a_handshake_may_take_ten_seconds() {
        struct NeverAccepts;

        impl crate::Acceptor for NeverAccepts {
            type Io = TcpStream;

            async fn accept(&self, _stream: TcpStream) -> io::Result<TcpStream> {
                std::future::pending().await
            }

            fn terminates_tls(&self) -> bool {
                true
            }
        }

        let mut connections = connections();
        let service = Arc::get_mut(&mut connections.service).expect("the only owner");
        service.acceptor = Some(NeverAccepts.into());

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let _client = TcpStream::connect(address).await.expect("client");
        connections.accept(&listener).await;

        let accepted_at = Instant::now();
        let ended = connections.tasks.join_next().await;

        assert!(matches!(ended, Some(Ok(()))), "{ended:?}");
        assert_eq!(accepted_at.elapsed().as_secs(), 10);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_lingers_while_its_client_may_still_read() {
        const SECOND: Duration = Duration::from_secs(1);

        /// What the client does once the connection has ended.
        #[derive(Clone, Copy, Debug)]
        enum Client {
            Silent,
            SendsEverySecond,
            Closes,
        }

        for (client, responded, lingers) in [
            (Client::Silent, SECOND, LAST_BYTES - SECOND),
            (Client::Silent, LAST_BYTES * 2, Duration::ZERO),
            (Client::SendsEverySecond, SECOND, LINGER),
            (Client::Closes, SECOND, Duration::ZERO),
        ] {
            let connected_at = Instant::now();
            let (stream, mut other) = tokio::io::duplex(64);

            tokio::time::advance(responded + SECOND).await;

            let returned = Returned {
                stream,
                heard_at: connected_at,
            };
            let ended_at = Instant::now();
            let acts = async {
                match client {
                    Client::Silent => std::future::pending().await,
                    Client::SendsEverySecond => loop {
                        tokio::time::sleep(SECOND).await;
                        let _ = other.write_all(b"frame").await;
                    },
                    Client::Closes => {
                        drop(other);
                        std::future::pending().await
                    }
                }
            };

            tokio::select! {
                () = linger(returned, connected_at + SECOND) => {}
                () = acts => {}
            }

            let lingered = ended_at.elapsed();

            assert!(
                (lingers..=lingers + Duration::from_millis(1)).contains(&lingered),
                "{client:?} {responded:?} after its response: {lingered:?}"
            );
        }
    }

    /// The client goes on sending, so nothing else ends the lingering before its limit.
    #[tokio::test(start_paused = true)]
    async fn a_connection_lingers_only_while_there_is_room_for_it() {
        const SETTINGS: [u8; 9] = [0, 0, 0, 0x4, 0, 0, 0, 0, 0];
        const GET_ROOT: [u8; 12] = [0, 0, 3, 0x1, 0x5, 0, 0, 0, 1, 0x82, 0x84, 0x86];
        const PING: [u8; 17] = [0, 0, 8, 0x6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

        for (others, lasts) in [(0, LAST_BYTES + LINGER), (1, LAST_BYTES)] {
            let mut connections = connections();
            let service = Arc::clone(&connections.service);
            let _others = service.lingering.try_acquire_many(others).expect("room");
            let place = connections.place().await;
            let activity = Arc::new(Activity::new());
            let connection = Connection::from_socket(([127, 0, 0, 1], 80).into(), None, false);
            let (stream, mut client) = tokio::io::duplex(64 * 1024);
            let started = Instant::now();

            client
                .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
                .await
                .expect("preface");
            client
                .write_all(&[&SETTINGS[..], &GET_ROOT].concat())
                .await
                .expect("request");
            activity.close();

            let sends = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let _ = client.write_all(&PING).await;
                }
            };

            tokio::select! {
                () = service.serve_http(stream, connection, place, activity) => {}
                () = sends => {}
            }

            let lasted = started.elapsed();

            assert!(
                (lasts..lasts + Duration::from_secs(1)).contains(&lasted),
                "beside {others}: {lasted:?}"
            );
        }
    }

    /// As TLS does, the stream sends what it still holds before it shuts down.
    #[tokio::test(start_paused = true)]
    async fn a_lingering_connection_sends_its_end_only_to_a_client_that_is_heard() {
        const RESPONSE: [u8; 100] = [b'x'; 100];
        const READS_AFTER: Duration = Duration::from_secs(8);

        for sends in [false, true] {
            let (stream, mut client) = tokio::io::duplex(64);
            let mut stream = BufWriter::new(stream);
            let ended_at = Instant::now();

            stream.write_all(&RESPONSE).await.expect("buffered");

            let lingering = tokio::spawn(linger(
                Returned {
                    stream,
                    heard_at: ended_at,
                },
                ended_at,
            ));

            while sends && ended_at.elapsed() < READS_AFTER {
                tokio::time::sleep(Duration::from_secs(1)).await;
                client.write_all(b"frame").await.expect("frame");
            }
            if sends {
                let mut received = Vec::new();

                client.read_to_end(&mut received).await.expect("response");
                assert_eq!(received, RESPONSE);
                drop(client);
            }
            lingering.await.expect("connection");

            let lingered = ended_at.elapsed();
            let expected = if sends { READS_AFTER } else { LAST_BYTES };

            assert!(
                (expected..=expected + Duration::from_millis(1)).contains(&lingered),
                "{lingered:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_makes_room_only_for_a_missing_file() {
        for (code, makes_room) in [
            (libc::ENOBUFS, false),
            (libc::EMFILE, true),
            (libc::ENFILE, true),
        ] {
            let mut connections = connections();
            let idle = Arc::new(Activity::new());
            let task = connections.tasks.spawn(std::future::pending());

            connections.open.insert(task.id(), Arc::clone(&idle));
            tokio::time::sleep(Duration::from_secs(10)).await;
            connections
                .accept_failed(io::Error::from_raw_os_error(code))
                .await;

            assert_eq!(idle.idle_since().is_none(), makes_room, "{code}");
        }
    }
}
