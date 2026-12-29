//! Loopback TCP server for a single managed-service run.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::managed_service::{Control, ControlError};
use crate::process::{ProcessIdentity, ProcessIdentityError};

use super::client::Credentials;
use super::protocol::{
    ClientIdentity, Command, ErrorCode, FRAME_LIMIT, MAGIC, PREFACE_BYTES, PROTOCOL_VERSION,
    Request, RequestHeader, Response, Snapshot, TOKEN_BYTES, drain_from_wire, refusal_from_wire,
    stop_from_wire,
};

const DEFAULT_IO_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the endpoint waits before it accepts again after a failure that
/// would repeat at once, such as having no file descriptor left.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Connection, queue, and timeout limits for one [`Endpoint`].
///
/// [`Default`] sets `connection_limit = 32`, `observer_limit = 16`,
/// `queue_capacity = 32`, `client_limit = 256`, and `io_timeout = 250ms`.
/// `observer_limit` must stay strictly smaller than `connection_limit` so
/// long-lived [`super::Observer`] waits can never crowd out lifecycle commands.
#[derive(Clone, Copy, Debug)]
pub struct EndpointConfig {
    connection_limit: NonZeroUsize,
    observer_limit: NonZeroUsize,
    queue_capacity: NonZeroUsize,
    client_limit: NonZeroUsize,
    io_timeout: Duration,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            connection_limit: NonZeroUsize::new(32).expect("nonzero connection limit"),
            observer_limit: NonZeroUsize::new(16).expect("nonzero observer limit"),
            queue_capacity: NonZeroUsize::new(32).expect("nonzero queue capacity"),
            client_limit: NonZeroUsize::new(256).expect("nonzero client limit"),
            io_timeout: DEFAULT_IO_TIMEOUT,
        }
    }
}

impl EndpointConfig {
    /// Sets the maximum number of simultaneous TCP connections (including
    /// connections still authenticating and waiting observers).
    #[must_use]
    pub fn connection_limit(mut self, limit: NonZeroUsize) -> Self {
        self.connection_limit = limit;
        self
    }

    /// Sets the maximum number of simultaneous [`super::Observer::wait_for_change`]
    /// connections. Must be strictly less than [`Self::connection_limit`].
    #[must_use]
    pub fn observer_limit(mut self, limit: NonZeroUsize) -> Self {
        self.observer_limit = limit;
        self
    }

    /// Sets how many parsed requests can queue for dispatch before new
    /// requests receive a `Backpressure` error.
    #[must_use]
    pub fn queue_capacity(mut self, capacity: NonZeroUsize) -> Self {
        self.queue_capacity = capacity;
        self
    }

    /// Sets the maximum number of distinct attached child process identities
    /// remembered for deduplication during one generation.
    ///
    /// When the table fills, entries for processes that have already exited
    /// are reclaimed automatically.
    #[must_use]
    pub fn client_limit(mut self, limit: NonZeroUsize) -> Self {
        self.client_limit = limit;
        self
    }

    /// Sets the timeout for each authentication, request-read, dispatch, and
    /// response-write step on a connection.
    #[must_use]
    pub fn io_timeout(mut self, timeout: Duration) -> Self {
        self.io_timeout = timeout;
        self
    }

    fn ensure_valid(&self) -> Result<(), EndpointError> {
        if self.observer_limit >= self.connection_limit {
            return Err(EndpointError::ObserverLimit {
                observer: self.observer_limit,
                connections: self.connection_limit,
            });
        }

        Ok(())
    }
}

/// Running loopback TCP endpoint attached to one
/// [`Control`].
///
/// Accepts authenticated requests from [`super::Client`] and
/// [`super::Observer`] processes on `127.0.0.1` and forwards lifecycle commands
/// to the managed-service supervisor. Call [`Endpoint::shutdown`] to stop
/// accepting connections and drain in-flight tasks cleanly.
pub struct Endpoint {
    credentials: Credentials,
    activity: watch::Receiver<EndpointActivity>,
    commands: watch::Receiver<EndpointCommandActivity>,
    shutdown: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

/// Notification emitted on [`Endpoint::subscribe_activity`] whenever a new
/// child process successfully attaches to the endpoint.
///
/// Intentionally omits the client's PID and role so observers use it only as a
/// wake signal to refresh state from an authoritative source.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EndpointActivity {
    revision: u64,
}

impl EndpointActivity {
    /// Returns the monotonic attachment counter incremented on each new
    /// client attachment.
    pub fn revision(self) -> u64 {
        self.revision
    }
}

/// Notification emitted on [`Endpoint::subscribe_command_activity`] whenever
/// an authenticated, non-replayed mutating command (or attach) succeeds.
///
/// Read-only `observe` calls and duplicate sequence retries do not advance
/// this counter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EndpointCommandActivity {
    revision: u64,
}

impl EndpointCommandActivity {
    /// Returns the monotonic counter incremented each time an authenticated
    /// command is applied.
    pub fn revision(self) -> u64 {
        self.revision
    }
}

/// Bound loopback listener and random token created by [`Endpoint::reserve`]
/// before spawning the managed child process.
///
/// Reserve first so you can inject [`Self::credentials`] into the child's
/// launch environment, spawn the [`crate::managed_service::Service`],
/// and then call [`Self::start`] with the resulting controller.
pub struct EndpointReservation {
    listener: TcpListener,
    credentials: Credentials,
    config: EndpointConfig,
}

impl EndpointReservation {
    /// Returns a clone of the [`Credentials`] to pass into the child process's
    /// environment.
    pub fn credentials(&self) -> Credentials {
        self.credentials.clone()
    }

    /// Starts serving requests on the reserved listener using `controller`.
    ///
    /// # Errors
    ///
    /// Returns [`EndpointError::RunIdMismatch`] if `controller.run_id()`
    /// does not match the run ID passed to [`Endpoint::reserve`].
    pub fn start(self, controller: Control) -> Result<Endpoint, EndpointError> {
        if controller.run_id() != self.credentials.run_id() {
            return Err(EndpointError::RunIdMismatch {
                reserved: self.credentials.run_id(),
                control: controller.run_id(),
            });
        }
        let (shutdown, shutdown_rx) = watch::channel(false);
        let (activity, activity_rx) = watch::channel(EndpointActivity::default());
        let (commands, commands_rx) = watch::channel(EndpointCommandActivity::default());
        let task = tokio::spawn(run_endpoint(
            self.listener,
            self.credentials.token,
            controller,
            self.config,
            shutdown_rx,
            activity,
            commands,
        ));

        Ok(Endpoint {
            credentials: self.credentials,
            activity: activity_rx,
            commands: commands_rx,
            shutdown,
            task: Some(task),
        })
    }
}

impl Endpoint {
    /// Binds an ephemeral `127.0.0.1:0` TCP listener and generates a 32-byte
    /// random authentication token for `generation` before the child is
    /// spawned.
    ///
    /// Pass [`EndpointReservation::credentials`] into the child's
    /// [`crate::process::ProcessLaunchSpec`], launch the managed service, and
    /// then call [`EndpointReservation::start`].
    ///
    /// # Errors
    ///
    /// Returns [`EndpointError`] if `config` is invalid (for example,
    /// `observer_limit >= connection_limit`), binding loopback fails, or OS
    /// randomness is unavailable.
    pub async fn reserve(
        run_id: NonZeroU64,
        config: EndpointConfig,
    ) -> Result<EndpointReservation, EndpointError> {
        config.ensure_valid()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(EndpointError::Bind)?;
        let address = listener.local_addr().map_err(EndpointError::Address)?;
        let mut token = [0_u8; TOKEN_BYTES];
        getrandom::fill(&mut token).map_err(|error| EndpointError::Random(error.to_string()))?;

        Ok(EndpointReservation {
            listener,
            credentials: Credentials::new(address, token, run_id),
            config,
        })
    }

    /// Returns a clone of this endpoint's [`Credentials`].
    pub fn credentials(&self) -> Credentials {
        self.credentials.clone()
    }

    /// Returns a watch channel updated each time a new child process attaches.
    pub fn subscribe_activity(&self) -> watch::Receiver<EndpointActivity> {
        self.activity.clone()
    }

    /// Returns a watch channel updated each time an authenticated command is
    /// applied.
    pub fn subscribe_command_activity(&self) -> watch::Receiver<EndpointCommandActivity> {
        self.commands.clone()
    }

    /// Stops accepting new connections and waits for active connection and
    /// dispatch tasks to finish.
    pub async fn shutdown(mut self) {
        self.shutdown.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

/// Error returned when reserving or starting an [`Endpoint`].
#[derive(Debug)]
#[non_exhaustive]
pub enum EndpointError {
    /// Failed to bind a TCP listener on `127.0.0.1:0`.
    Bind(std::io::Error),
    /// Failed to query the assigned local socket address after binding.
    Address(std::io::Error),
    /// The operating system could not supply 32 random bytes for the token.
    Random(String),
    /// [`EndpointConfig::observer_limit`] was greater than or equal to
    /// [`EndpointConfig::connection_limit`], leaving no slots for commands.
    ObserverLimit {
        /// Configured observer limit.
        observer: NonZeroUsize,
        /// Configured total connection limit.
        connections: NonZeroUsize,
    },
    /// The controller passed to [`EndpointReservation::start`] belonged to a
    /// different generation than the reservation.
    RunIdMismatch {
        /// Generation number supplied to [`Endpoint::reserve`].
        reserved: NonZeroU64,
        /// Generation number owned by the [`Control`].
        control: NonZeroU64,
    },
}

impl fmt::Display for EndpointError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bind(error) => write!(
                formatter,
                "could not bind managed-service endpoint: {error}"
            ),
            Self::Address(error) => {
                write!(
                    formatter,
                    "could not read managed-service endpoint address: {error}"
                )
            }
            Self::Random(error) => {
                write!(
                    formatter,
                    "could not generate managed-service token: {error}"
                )
            }
            Self::ObserverLimit {
                observer,
                connections,
            } => write!(
                formatter,
                "managed-service observer limit {observer} must be lower than connection limit {connections}"
            ),
            Self::RunIdMismatch { reserved, control } => write!(
                formatter,
                "managed-service endpoint run ID {reserved} cannot attach to control run ID {control}"
            ),
        }
    }
}

impl std::error::Error for EndpointError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bind(error) | Self::Address(error) => error.source(),
            Self::Random(_) | Self::ObserverLimit { .. } | Self::RunIdMismatch { .. } => None,
        }
    }
}

struct Inbound {
    request: Request,
    response: oneshot::Sender<Response>,
}

struct ClientState {
    role: String,
    sequence: u64,
    response: Response,
}

struct ConnectionContext {
    token: [u8; TOKEN_BYTES],
    run_id: NonZeroU64,
    io_timeout: Duration,
    inbound: mpsc::Sender<Inbound>,
    controller: Control,
    observers: Arc<Semaphore>,
    shutdown: watch::Receiver<bool>,
    _connection_permit: OwnedSemaphorePermit,
}

async fn run_endpoint(
    listener: TcpListener,
    token: [u8; TOKEN_BYTES],
    controller: Control,
    config: EndpointConfig,
    mut shutdown: watch::Receiver<bool>,
    activity: watch::Sender<EndpointActivity>,
    commands: watch::Sender<EndpointCommandActivity>,
) {
    let run_id = controller.run_id();
    let connection_controller = controller.clone();
    let (inbound_tx, inbound_rx) = mpsc::channel(config.queue_capacity.get());
    let dispatcher = tokio::spawn(dispatch(
        controller,
        inbound_rx,
        config.client_limit.get(),
        activity,
        commands,
    ));
    let connection_permits = Arc::new(Semaphore::new(config.connection_limit.get()));
    let observer_permits = Arc::new(Semaphore::new(config.observer_limit.get()));
    let mut connections = JoinSet::new();
    let mut accept_at = Instant::now();
    let mut logged = HashSet::new();

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = accept_after(&listener, accept_at) => {
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        if logged.insert(error.raw_os_error()) {
                            tracing::warn!(
                                target: "ripht::service",
                                event = "service.accept_failed",
                                %run_id,
                                %error,
                                "the managed-service endpoint could not accept a connection and keeps trying",
                            );
                        }
                        if !is_lost_connection(&error) {
                            accept_at = Instant::now() + ACCEPT_PAUSE;
                        }

                        continue;
                    }
                };

                logged.clear();

                if !peer.ip().is_loopback() {
                    continue;
                }
                let Ok(connection_permit) = connection_permits.clone().try_acquire_owned() else {
                    continue;
                };
                let inbound = inbound_tx.clone();
                connections.spawn(handle_connection(stream, ConnectionContext {
                    token,
                    run_id,
                    io_timeout: config.io_timeout,
                    inbound,
                    controller: connection_controller.clone(),
                    observers: observer_permits.clone(),
                    shutdown: shutdown.clone(),
                    _connection_permit: connection_permit,
                }));
            }
            result = connections.join_next(), if !connections.is_empty() => {
                let _ = result;
            }
        }
    }

    drop(inbound_tx);
    while connections.join_next().await.is_some() {}
    let _ = dispatcher.await;
}

async fn accept_after(
    listener: &TcpListener,
    start: Instant,
) -> std::io::Result<(TcpStream, SocketAddr)> {
    tokio::time::sleep_until(start).await;

    listener.accept().await
}

/// Whether `error` is about the one connection that was being accepted, so the
/// next `accept` is unaffected.
fn is_lost_connection(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
    )
}

async fn handle_connection(mut stream: TcpStream, context: ConnectionContext) {
    let ConnectionContext {
        token,
        run_id,
        io_timeout,
        inbound,
        controller,
        observers,
        mut shutdown,
        _connection_permit,
    } = context;
    let authenticated = tokio::time::timeout(io_timeout, authenticate(&mut stream, &token)).await;
    if !matches!(authenticated, Ok(Ok(()))) {
        return;
    }

    let request = match tokio::time::timeout(io_timeout, read_request(&mut stream)).await {
        Ok(Ok(request)) => request,
        Ok(Err((sequence, code, message))) => {
            let response = Response::error(run_id.get(), sequence, code, message);
            let _ = tokio::time::timeout(io_timeout, write_response(&mut stream, &response)).await;
            return;
        }
        Err(_) => return,
    };
    let sequence = request.sequence;
    if let Command::Wait { revision } = &request.command {
        let Ok(_observer_permit) = observers.try_acquire_owned() else {
            let response = Response::error(
                run_id.get(),
                sequence,
                ErrorCode::Backpressure,
                "the managed-service endpoint observer limit is full",
            );
            let _ = tokio::time::timeout(io_timeout, write_response(&mut stream, &response)).await;
            return;
        };
        let revision = *revision;
        let response = wait_for_revision(controller, request, revision);
        tokio::pin!(response);
        let response = tokio::select! {
            // A client that has only closed its sending side still gets an
            // response that is ready.
            biased;
            response = &mut response => response,
            _ = shutdown.changed() => return,
            // An observer sends nothing while it waits: this is its socket
            // closing.
            _ = stream.read_u8() => return,
        };
        let _ = tokio::time::timeout(io_timeout, write_response(&mut stream, &response)).await;
        return;
    }
    let (response_tx, response_rx) = oneshot::channel();
    if inbound
        .try_send(Inbound {
            request,
            response: response_tx,
        })
        .is_err()
    {
        let response = Response::error(
            run_id.get(),
            sequence,
            ErrorCode::Backpressure,
            "the managed-service endpoint queue is full",
        );
        let _ = tokio::time::timeout(io_timeout, write_response(&mut stream, &response)).await;
        return;
    }
    let Ok(Ok(response)) = tokio::time::timeout(io_timeout, response_rx).await else {
        return;
    };
    let _ = tokio::time::timeout(io_timeout, write_response(&mut stream, &response)).await;
}

async fn wait_for_revision(controller: Control, request: Request, revision: u64) -> Response {
    let run_id = controller.run_id().get();
    if request.run_id != run_id {
        return Response::error(
            run_id,
            request.sequence,
            ErrorCode::WrongRunId,
            "managed-service run_id does not match this endpoint",
        );
    }
    if request.sequence == 0 {
        return Response::error(
            run_id,
            0,
            ErrorCode::InvalidMessage,
            "managed-service sequence must be nonzero",
        );
    }

    let mut status = controller.subscribe();
    let current_revision = status.borrow_and_update().revision;
    if current_revision == revision && status.changed().await.is_err() {
        return Response::error(
            run_id,
            request.sequence,
            ErrorCode::Lifecycle,
            "the managed-service lifecycle source closed",
        );
    }
    let snapshot = Snapshot::from_status(&status.borrow_and_update());

    Response::state(run_id, request.sequence, snapshot)
}

async fn authenticate(
    stream: &mut TcpStream,
    expected_token: &[u8; TOKEN_BYTES],
) -> Result<(), std::io::Error> {
    let mut preface = [0_u8; PREFACE_BYTES];
    stream.read_exact(&mut preface).await?;
    if &preface[..MAGIC.len()] != MAGIC
        || !constant_time_equal(&preface[MAGIC.len()..], expected_token)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "managed-service authentication failed",
        ));
    }

    Ok(())
}

async fn read_request(stream: &mut TcpStream) -> Result<Request, (u64, ErrorCode, String)> {
    let mut length = [0_u8; 4];
    stream
        .read_exact(&mut length)
        .await
        .map_err(|error| (0, ErrorCode::InvalidMessage, error.to_string()))?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > FRAME_LIMIT {
        return Err((
            0,
            ErrorCode::InvalidMessage,
            format!("managed-service frame length must be 1-{FRAME_LIMIT} bytes"),
        ));
    }
    let mut bytes = vec![0_u8; length];
    stream
        .read_exact(&mut bytes)
        .await
        .map_err(|error| (0, ErrorCode::InvalidMessage, error.to_string()))?;
    let header: RequestHeader = serde_json::from_slice(&bytes)
        .map_err(|error| (0, ErrorCode::InvalidMessage, error.to_string()))?;
    if header.version != PROTOCOL_VERSION {
        return Err((
            header.sequence,
            ErrorCode::WrongVersion,
            "unsupported managed-service protocol version".to_string(),
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        (
            header.sequence,
            ErrorCode::InvalidMessage,
            error.to_string(),
        )
    })
}

async fn write_response(stream: &mut TcpStream, response: &Response) -> Result<(), std::io::Error> {
    let bytes = serde_json::to_vec(response).map_err(std::io::Error::other)?;
    if bytes.len() > FRAME_LIMIT {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed-service response exceeded the frame limit",
        ));
    }
    let length = u32::try_from(bytes.len()).expect("frame limit fits u32");
    stream.write_all(&length.to_be_bytes()).await?;
    stream.write_all(&bytes).await
}

async fn dispatch(
    controller: Control,
    mut inbound: mpsc::Receiver<Inbound>,
    client_limit: usize,
    activity: watch::Sender<EndpointActivity>,
    commands: watch::Sender<EndpointCommandActivity>,
) {
    let mut clients: HashMap<ClientIdentity, ClientState> = HashMap::new();

    while let Some(inbound) = inbound.recv().await {
        let request = inbound.request;
        let response = validate_and_apply(
            &controller,
            &mut clients,
            client_limit,
            request,
            &activity,
            &commands,
        )
        .await;
        let _ = inbound.response.send(response);
    }
}

async fn validate_and_apply(
    controller: &Control,
    clients: &mut HashMap<ClientIdentity, ClientState>,
    client_limit: usize,
    request: Request,
    activity: &watch::Sender<EndpointActivity>,
    commands: &watch::Sender<EndpointCommandActivity>,
) -> Response {
    let run_id = controller.run_id().get();
    if request.run_id != run_id {
        return Response::error(
            run_id,
            request.sequence,
            ErrorCode::WrongRunId,
            "managed-service run_id does not match this endpoint",
        );
    }
    if request.sequence == 0 {
        return Response::error(
            run_id,
            0,
            ErrorCode::InvalidMessage,
            "managed-service sequence must be nonzero",
        );
    }
    if let Err(error) = request.command.ensure_valid() {
        return Response::error(
            run_id,
            request.sequence,
            ErrorCode::InvalidMessage,
            error.to_string(),
        );
    }

    if let Some(client) = clients.get(&request.client) {
        if request.sequence == client.sequence {
            return client.response.clone();
        }
        if request.sequence < client.sequence {
            return Response::error(
                run_id,
                request.sequence,
                ErrorCode::StaleSequence,
                "managed-service sequence is older than the last accepted command",
            );
        }
        if let Command::Attach { role } = &request.command
            && role != &client.role
        {
            return Response::error(
                run_id,
                request.sequence,
                ErrorCode::InvalidMessage,
                "an attached client cannot change roles",
            );
        }
    } else if !matches!(&request.command, Command::Attach { .. }) {
        return Response::error(
            run_id,
            request.sequence,
            ErrorCode::NotAttached,
            "the exact client process must attach before sending lifecycle commands",
        );
    } else if clients.len() >= client_limit {
        reclaim_noncurrent_clients(clients);

        if clients.len() >= client_limit {
            return Response::error(
                run_id,
                request.sequence,
                ErrorCode::ClientLimit,
                "the managed-service client limit is full",
            );
        }
    }

    let new_attachment = !clients.contains_key(&request.client)
        && matches!(&request.command, Command::Attach { .. });
    let result = apply(controller, &request.command).await;
    let applied = result.is_ok() && !matches!(&request.command, Command::Observe);
    let attached = new_attachment && result.is_ok();
    let response = match result {
        Ok(status) => Response::state(run_id, request.sequence, Snapshot::from_status(&status)),
        Err(error) => Response::error(
            run_id,
            request.sequence,
            ErrorCode::Lifecycle,
            error.to_string(),
        ),
    };
    let role = match &request.command {
        Command::Attach { role } => role.clone(),
        _ => clients
            .get(&request.client)
            .expect("non-attach request has an attached client")
            .role
            .clone(),
    };
    clients.insert(
        request.client,
        ClientState {
            role,
            sequence: request.sequence,
            response: response.clone(),
        },
    );
    if attached {
        activity.send_modify(|current| {
            current.revision = current.revision.saturating_add(1);
        });
    }
    if applied {
        commands.send_modify(|current| {
            current.revision = current.revision.saturating_add(1);
        });
    }

    response
}

fn reclaim_noncurrent_clients(clients: &mut HashMap<ClientIdentity, ClientState>) {
    clients.retain(|identity, _| {
        let current = ProcessIdentity::from_start_token(identity.pid, identity.start_token)
            .and_then(ProcessIdentity::is_current);

        client_identity_is_retained(current)
    });
}

fn client_identity_is_retained(current: Result<bool, ProcessIdentityError>) -> bool {
    !matches!(current, Ok(false))
}

async fn apply(
    controller: &Control,
    command: &Command,
) -> Result<crate::managed_service::Status, ControlError> {
    match command {
        Command::Attach { .. } | Command::Observe => Ok(controller.subscribe().borrow().clone()),
        Command::Ready => controller.report_ready().await,
        Command::Refused { message, exit_code } => {
            controller
                .report_refused(refusal_from_wire(message.clone(), *exit_code))
                .await
        }
        Command::Health { health } => controller.report_health(health.clone().into()).await,
        Command::AcceptStop => controller.accept_stop().await,
        Command::Drain {
            stop_after_ms,
            kill_after_ms,
        } => {
            controller
                .request_drain(drain_from_wire(*stop_after_ms, *kill_after_ms))
                .await
        }
        Command::Stop(stop) => controller.request_stop(stop_from_wire(*stop)).await,
        Command::Wait { .. } => unreachable!("wait commands bypass lifecycle dispatch"),
    }
}

fn constant_time_equal(found: &[u8], expected: &[u8]) -> bool {
    if found.len() != expected.len() {
        return false;
    }
    found
        .iter()
        .zip(expected)
        .fold(0_u8, |difference, (found, expected)| {
            difference | (found ^ expected)
        })
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_service::{Config, Service, Stop};
    use crate::process::ProcessLaunchSpec;
    use tokio::net::TcpStream;

    #[test]
    fn client_reclamation_removes_only_proven_departures() {
        assert!(!client_identity_is_retained(Ok(false)));
        assert!(client_identity_is_retained(Ok(true)));

        for error in [
            ProcessIdentityError::InvalidPid(0),
            ProcessIdentityError::CurrentProcessMissing,
            ProcessIdentityError::IdentityUnavailable(72),
            ProcessIdentityError::Inspect("unavailable".to_string()),
        ] {
            assert!(client_identity_is_retained(Err(error)));
        }
    }

    #[tokio::test]
    async fn full_ingress_queue_returns_typed_backpressure() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("test listener address");
        let token = [7_u8; TOKEN_BYTES];
        let generation = NonZeroU64::new(41).expect("generation");
        let service = Service::launch(Config::new(
            ProcessLaunchSpec::new("/bin/sh").arguments(["-c", "while sleep 30; do :; done"]),
            generation,
        ))
        .await
        .expect("launch test service");
        let controller = service.control.clone();
        let (inbound, _queued) = mpsc::channel(1);
        let (unused_response, _) = oneshot::channel();
        inbound
            .try_send(Inbound {
                request: attach_request(generation),
                response: unused_response,
            })
            .expect("fill ingress queue");
        let permit = Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .expect("connection permit");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept test client");
            handle_connection(
                stream,
                ConnectionContext {
                    token,
                    run_id: generation,
                    io_timeout: Duration::from_secs(1),
                    inbound,
                    controller,
                    observers: Arc::new(Semaphore::new(1)),
                    shutdown: watch::channel(false).1,
                    _connection_permit: permit,
                },
            )
            .await;
        });
        let mut client = TcpStream::connect(address)
            .await
            .expect("connect test client");
        client.write_all(MAGIC).await.expect("write magic");
        client.write_all(&token).await.expect("write token");
        let request = serde_json::to_vec(&attach_request(generation)).expect("encode request");
        client
            .write_all(&(request.len() as u32).to_be_bytes())
            .await
            .expect("write request length");
        client.write_all(&request).await.expect("write request");

        let mut length = [0_u8; 4];
        client
            .read_exact(&mut length)
            .await
            .expect("read response length");
        let mut response = vec![0_u8; u32::from_be_bytes(length) as usize];
        client
            .read_exact(&mut response)
            .await
            .expect("read response");
        let response: Response = serde_json::from_slice(&response).expect("decode response");
        assert!(matches!(
            response.result,
            super::super::protocol::ResponseResult::Error {
                code: ErrorCode::Backpressure,
                ..
            }
        ));
        server.await.expect("join test server");
        service
            .control
            .request_stop(Stop::Forced)
            .await
            .expect("stop test service");
        service.completion.await.expect("complete test service");
    }

    fn attach_request(run_id: NonZeroU64) -> Request {
        Request {
            version: PROTOCOL_VERSION,
            run_id: run_id.get(),
            client: ClientIdentity {
                pid: 72,
                start_token: 93,
            },
            sequence: 1,
            command: Command::Attach {
                role: "event_worker".to_string(),
            },
        }
    }
}
