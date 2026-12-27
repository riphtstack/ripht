//! Child-side credentials, synchronous RPC client, and blocking state observer
//! for [`super::Endpoint`].

use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::num::NonZeroU64;
use std::time::Duration;

use crate::process::{ProcessIdentity, ProcessIdentityError, ProcessLaunchSpec};

use super::protocol::{
    ClientIdentity, Command, FRAME_LIMIT, Health, MAGIC, PREFACE_BYTES, PROTOCOL_VERSION, Request,
    Response, ResponseResult, Snapshot, TOKEN_BYTES,
};

/// Environment variable carrying the loopback socket address of the
/// [`super::Endpoint`] (for example, `127.0.0.1:54321`).
pub const ENDPOINT_ADDRESS_ENV: &str = "RIPHT_MANAGED_SERVICE_ADDR";
/// Environment variable carrying the 64-character lowercase hex authentication
/// token for one service generation.
pub const ENDPOINT_TOKEN_ENV: &str = "RIPHT_MANAGED_SERVICE_TOKEN";
/// Environment variable carrying the nonzero decimal generation number for the
/// managed service.
pub const ENDPOINT_GENERATION_ENV: &str = "RIPHT_MANAGED_SERVICE_GENERATION";

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(250);

/// Blocking, read-only watcher used inside a child process to wait for
/// supervisor lifecycle changes (such as a drain or stop request).
///
/// Unlike [`Client`], an `Observer` cannot send lifecycle transitions and does
/// not consume an attached-client slot on the endpoint. Each call to
/// [`Observer::wait_for_change`] parks on the endpoint until the supervisor's
/// [`Snapshot::revision`] advances past the revision you pass in, or until the
/// endpoint closes.
pub struct Observer {
    credentials: Credentials,
    identity: ClientIdentity,
    sequence: u64,
    timeout: Duration,
}

impl Observer {
    /// Creates a new observer bound to the current process's exact
    /// [`ProcessIdentity`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Identity`] if the current process's identity
    /// cannot be read from the operating system.
    pub fn new(credentials: Credentials) -> Result<Self, ClientError> {
        Ok(Self {
            credentials,
            identity: ProcessIdentity::current()?.into(),
            sequence: 0,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    /// Blocks until the supervisor's [`Snapshot::revision`] differs from
    /// `revision`, returning the new [`Snapshot`].
    ///
    /// Retries once automatically on transient transport errors. Unlike
    /// command calls on [`Client`], the read wait itself has no timeout so an
    /// idle service does not wake up on a polling timer.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if connecting, authenticating, framing, or
    /// server validation fails, or if the endpoint shuts down.
    pub fn wait_for_change(&mut self, revision: u64) -> Result<Snapshot, ClientError> {
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(ClientError::SequenceExhausted)?;
        let request = Request {
            version: PROTOCOL_VERSION,
            generation: self.credentials.generation.get(),
            client: self.identity,
            sequence,
            command: Command::Wait { revision },
        };
        let response = exchange(&self.credentials, self.timeout, &request, false).or_else(
            |error| match error {
                ClientError::Transport(_) => {
                    exchange(&self.credentials, self.timeout, &request, false)
                }
                error => Err(error),
            },
        )?;
        self.sequence = sequence;

        response_state(response)
    }
}

/// Loopback address, random token, and generation number that let a child
/// process connect to its supervisor's [`super::Endpoint`].
///
/// [`fmt::Debug`] redacts the secret token (`"[REDACTED]"`). Pass credentials
/// to a child via [`Self::apply_to_launch`] (or [`Self::environment`]) and
/// read + clear them in the child with [`Self::consume_environment`].
#[derive(Clone)]
pub struct Credentials {
    pub(super) address: SocketAddr,
    pub(super) token: [u8; TOKEN_BYTES],
    pub(super) generation: NonZeroU64,
}

impl Credentials {
    pub(super) fn new(
        address: SocketAddr,
        token: [u8; TOKEN_BYTES],
        generation: NonZeroU64,
    ) -> Self {
        Self {
            address,
            token,
            generation,
        }
    }

    /// Returns the loopback address (`127.0.0.1:<port>`) where the endpoint is
    /// listening.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Returns the nonzero service generation number.
    pub fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    /// Adds the three endpoint environment variables
    /// ([`ENDPOINT_ADDRESS_ENV`], [`ENDPOINT_TOKEN_ENV`], and
    /// [`ENDPOINT_GENERATION_ENV`]) to a [`ProcessLaunchSpec`].
    #[must_use]
    pub fn apply_to_launch(&self, launch: ProcessLaunchSpec) -> ProcessLaunchSpec {
        launch
            .environment(ENDPOINT_ADDRESS_ENV, self.address.to_string())
            .environment(ENDPOINT_TOKEN_ENV, encode_token(&self.token))
            .environment(ENDPOINT_GENERATION_ENV, self.generation.to_string())
    }

    /// Returns the three `(key, value)` environment pairs for spawning a child
    /// through [`std::process::Command`] or another non-Ripht launcher.
    pub fn environment(&self) -> [(OsString, OsString); 3] {
        [
            (ENDPOINT_ADDRESS_ENV.into(), self.address.to_string().into()),
            (ENDPOINT_TOKEN_ENV.into(), encode_token(&self.token).into()),
            (
                ENDPOINT_GENERATION_ENV.into(),
                self.generation.to_string().into(),
            ),
        ]
    }

    /// Reads and immediately removes the three endpoint environment variables
    /// from the current process so they cannot leak to grandchildren or PHP
    /// `$_ENV` / `getenv()`.
    ///
    /// Returns `Ok(None)` when none of the three variables are set.
    ///
    /// # Safety
    ///
    /// Mutates the process environment with [`std::env::remove_var`]. Call
    /// this early in child startup before spawning any additional threads.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::InvalidEnvironment`] if only a subset of the
    /// three variables is set, the address is not loopback, the token is not
    /// 64 lowercase hex characters, or the generation is not a nonzero integer.
    pub unsafe fn consume_environment() -> Result<Option<Self>, ClientError> {
        let address = std::env::var(ENDPOINT_ADDRESS_ENV).ok();
        let token = std::env::var(ENDPOINT_TOKEN_ENV).ok();
        let generation = std::env::var(ENDPOINT_GENERATION_ENV).ok();

        // SAFETY: upheld by this function's caller.
        unsafe {
            std::env::remove_var(ENDPOINT_ADDRESS_ENV);
            std::env::remove_var(ENDPOINT_TOKEN_ENV);
            std::env::remove_var(ENDPOINT_GENERATION_ENV);
        }

        match (address, token, generation) {
            (None, None, None) => Ok(None),
            (Some(address), Some(token), Some(generation)) => {
                let address: SocketAddr = address.parse().map_err(|_| {
                    ClientError::InvalidEnvironment(
                        "managed-service address must be a socket address",
                    )
                })?;
                if !address.ip().is_loopback() {
                    return Err(ClientError::InvalidEnvironment(
                        "managed-service address must be loopback-only",
                    ));
                }
                let token = decode_token(&token)?;
                let generation = generation
                    .parse::<u64>()
                    .ok()
                    .and_then(NonZeroU64::new)
                    .ok_or(ClientError::InvalidEnvironment(
                        "managed-service generation must be a nonzero integer",
                    ))?;

                Ok(Some(Self::new(address, token, generation)))
            }
            _ => Err(ClientError::InvalidEnvironment(
                "managed-service address, token, and generation must be provided together",
            )),
        }
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("address", &self.address)
            .field("token", &"[REDACTED]")
            .field("generation", &self.generation)
            .finish()
    }
}

/// Synchronous RPC client used by a child process to report lifecycle updates
/// to its supervisor's [`super::Endpoint`].
///
/// Each request carries the child's exact [`ProcessIdentity`] and a monotonic
/// sequence number. If a transport error occurs mid-call, the client retries
/// once with the same sequence number; the server deduplicates matching
/// sequence numbers so retries never double-apply commands.
pub struct Client {
    credentials: Credentials,
    identity: ClientIdentity,
    sequence: u64,
    pending: Option<(u64, Command)>,
    timeout: Duration,
}

impl Client {
    /// Attaches the current process to the endpoint under `role` (1–64
    /// lowercase ASCII letters, digits, or `_`) and returns `(client, snapshot)`.
    ///
    /// A child must attach once before calling any other lifecycle method on
    /// the endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if identity lookup, connection, authentication,
    /// role validation, or server admission fails.
    pub fn attach(
        credentials: Credentials,
        role: impl Into<String>,
    ) -> Result<(Self, Snapshot), ClientError> {
        let identity = ProcessIdentity::current()?;
        let mut client = Self {
            credentials,
            identity: identity.into(),
            sequence: 0,
            pending: None,
            timeout: DEFAULT_TIMEOUT,
        };
        let snapshot = client.send(Command::Attach { role: role.into() })?;

        Ok((client, snapshot))
    }

    /// Sets the per-attempt TCP connect, write, and read timeout (defaults to
    /// 250 ms).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Tells the supervisor that startup succeeded and the service is ready.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] on transport, framing, pending-command, or
    /// server rejection failures.
    pub fn report_ready(&mut self) -> Result<Snapshot, ClientError> {
        self.send(Command::Ready)
    }

    /// Tells the supervisor that startup failed, with a single-line reason
    /// (up to 512 bytes) and optional desired exit code.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if `message` is empty/multiline/too long or if
    /// the endpoint call fails.
    pub fn report_refused(
        &mut self,
        message: impl Into<String>,
        exit_code: Option<u8>,
    ) -> Result<Snapshot, ClientError> {
        self.send(Command::Refused {
            message: message.into(),
            exit_code,
        })
    }

    /// Reports the child's current [`Health`] status to the supervisor.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if an unhealthy detail is invalid or if the
    /// endpoint call fails.
    pub fn report_health(&mut self, health: Health) -> Result<Snapshot, ClientError> {
        self.send(Command::Health { health })
    }

    /// Acknowledges a supervisor drain request and tells the supervisor the
    /// child is handling its own shutdown.
    ///
    /// Moves the service to [`super::Phase::Stopping`] and suppresses the
    /// supervisor's soft stop signal while keeping any armed forced-kill
    /// deadline in place.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the endpoint call fails.
    pub fn accept_stop(&mut self) -> Result<Snapshot, ClientError> {
        self.send(Command::AcceptStop)
    }

    /// Requests graceful drain with optional escalation delays before graceful
    /// stop (`stop_after`) and forced kill (`kill_after`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::DurationOverflow`] if a delay exceeds `u64`
    /// milliseconds, or another [`ClientError`] if the endpoint call fails.
    pub fn request_drain(
        &mut self,
        stop_after: Option<Duration>,
        kill_after: Option<Duration>,
    ) -> Result<Snapshot, ClientError> {
        self.send(Command::Drain {
            stop_after_ms: duration_millis(stop_after)?,
            kill_after_ms: duration_millis(kill_after)?,
        })
    }

    /// Requests a graceful stop (`forced = false`) or immediate `SIGKILL`
    /// (`forced = true`), with an optional forced-kill fallback delay.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::DurationOverflow`] if `kill_after` exceeds `u64`
    /// milliseconds, or another [`ClientError`] if the endpoint call fails.
    pub fn request_stop(
        &mut self,
        forced: bool,
        kill_after: Option<Duration>,
    ) -> Result<Snapshot, ClientError> {
        self.send(Command::Stop {
            forced,
            kill_after_ms: duration_millis(kill_after)?,
        })
    }

    /// Fetches the supervisor's latest [`Snapshot`] without mutating lifecycle
    /// state.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the endpoint call fails.
    pub fn observe(&mut self) -> Result<Snapshot, ClientError> {
        self.send(Command::Observe)
    }

    fn send(&mut self, command: Command) -> Result<Snapshot, ClientError> {
        let (sequence, command) = match &self.pending {
            Some((sequence, pending)) if pending == &command => (*sequence, pending.clone()),
            Some(_) => return Err(ClientError::PendingCommand),
            None => {
                let sequence = self
                    .sequence
                    .checked_add(1)
                    .ok_or(ClientError::SequenceExhausted)?;
                self.pending = Some((sequence, command.clone()));
                (sequence, command)
            }
        };
        let request = Request {
            version: PROTOCOL_VERSION,
            generation: self.credentials.generation.get(),
            client: self.identity,
            sequence,
            command,
        };

        let first = self.exchange(&request);
        let response = match first {
            Ok(response) => response,
            Err(ClientError::Transport(_)) => self.exchange(&request)?,
            Err(error) => return Err(error),
        };
        self.sequence = sequence;
        self.pending = None;

        match response.result {
            ResponseResult::State { state } => Ok(state),
            ResponseResult::Error { code, message } => Err(ClientError::Remote {
                code: format!("{code:?}"),
                message,
            }),
        }
    }

    fn exchange(&self, request: &Request) -> Result<Response, ClientError> {
        exchange(&self.credentials, self.timeout, request, true)
    }
}

fn exchange(
    credentials: &Credentials,
    timeout: Duration,
    request: &Request,
    bounded_read: bool,
) -> Result<Response, ClientError> {
    let mut stream = TcpStream::connect_timeout(&credentials.address, timeout)
        .map_err(ClientError::Transport)?;
    stream
        .set_read_timeout(bounded_read.then_some(timeout))
        .map_err(ClientError::Transport)?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(ClientError::Transport)?;

    let mut preface = [0_u8; PREFACE_BYTES];
    preface[..MAGIC.len()].copy_from_slice(MAGIC);
    preface[MAGIC.len()..].copy_from_slice(&credentials.token);
    stream.write_all(&preface).map_err(ClientError::Transport)?;
    write_frame(&mut stream, request)?;
    let response: Response = read_frame(&mut stream)?;
    if response.version != PROTOCOL_VERSION
        || response.generation != credentials.generation.get()
        || response.sequence != request.sequence
    {
        return Err(ClientError::InvalidResponse);
    }

    Ok(response)
}

fn response_state(response: Response) -> Result<Snapshot, ClientError> {
    match response.result {
        ResponseResult::State { state } => Ok(state),
        ResponseResult::Error { code, message } => Err(ClientError::Remote {
            code: format!("{code:?}"),
            message,
        }),
    }
}

/// Error returned by [`Credentials::consume_environment`], [`Client`], or
/// [`Observer`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ClientError {
    /// The endpoint environment variables were incomplete, malformed, or
    /// pointed to a non-loopback address.
    InvalidEnvironment(&'static str),
    /// Could not read the current process's [`ProcessIdentity`].
    Identity(ProcessIdentityError),
    /// Connecting to, writing to, or reading from the loopback socket failed.
    Transport(std::io::Error),
    /// Serializing a request or deserializing a response frame failed.
    Encode(serde_json::Error),
    /// An outgoing or incoming JSON frame exceeded the 16 KiB limit.
    FrameTooLarge(usize),
    /// The server's response did not match the request's protocol version,
    /// generation, or sequence number.
    InvalidResponse,
    /// The previous command failed with an uncertain transport error; retry
    /// that exact command before sending a different one so sequence numbers
    /// stay consistent.
    PendingCommand,
    /// The `u64` per-client request sequence counter reached `u64::MAX`.
    SequenceExhausted,
    /// A supplied [`Duration`] could not be represented as `u64` milliseconds
    /// on the wire.
    DurationOverflow,
    /// The endpoint rejected the request with a structured error response.
    Remote {
        /// Wire error code name (such as `"NotAttached"` or `"Backpressure"`).
        code: String,
        /// Human-readable error explanation from the endpoint.
        message: String,
    },
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEnvironment(message) => formatter.write_str(message),
            Self::Identity(error) => error.fmt(formatter),
            Self::Transport(error) => {
                write!(formatter, "managed-service transport failed: {error}")
            }
            Self::Encode(error) => write!(formatter, "managed-service frame was invalid: {error}"),
            Self::FrameTooLarge(size) => write!(
                formatter,
                "managed-service frame was {size} bytes; the limit is {FRAME_LIMIT}"
            ),
            Self::InvalidResponse => formatter.write_str("managed-service response was mismatched"),
            Self::PendingCommand => formatter.write_str(
                "a prior managed-service command has uncertain delivery and must be retried first",
            ),
            Self::SequenceExhausted => {
                formatter.write_str("managed-service client sequence is exhausted")
            }
            Self::DurationOverflow => {
                formatter.write_str("managed-service duration exceeds the millisecond wire range")
            }
            Self::Remote { code, message } => {
                write!(
                    formatter,
                    "managed-service endpoint refused {code}: {message}"
                )
            }
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Identity(error) => Some(error),
            Self::Transport(error) => Some(error),
            Self::Encode(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ProcessIdentityError> for ClientError {
    fn from(error: ProcessIdentityError) -> Self {
        Self::Identity(error)
    }
}

fn write_frame(stream: &mut TcpStream, value: &impl serde::Serialize) -> Result<(), ClientError> {
    let bytes = serde_json::to_vec(value).map_err(ClientError::Encode)?;
    if bytes.len() > FRAME_LIMIT {
        return Err(ClientError::FrameTooLarge(bytes.len()));
    }
    let length = u32::try_from(bytes.len()).expect("frame limit fits u32");
    stream
        .write_all(&length.to_be_bytes())
        .and_then(|()| stream.write_all(&bytes))
        .map_err(ClientError::Transport)
}

fn read_frame<T: serde::de::DeserializeOwned>(stream: &mut TcpStream) -> Result<T, ClientError> {
    let mut length = [0_u8; 4];
    stream
        .read_exact(&mut length)
        .map_err(ClientError::Transport)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > FRAME_LIMIT {
        return Err(ClientError::FrameTooLarge(length));
    }
    let mut bytes = vec![0_u8; length];
    stream
        .read_exact(&mut bytes)
        .map_err(ClientError::Transport)?;
    serde_json::from_slice(&bytes).map_err(ClientError::Encode)
}

fn duration_millis(duration: Option<Duration>) -> Result<Option<u64>, ClientError> {
    duration
        .map(|duration| {
            u64::try_from(duration.as_millis()).map_err(|_| ClientError::DurationOverflow)
        })
        .transpose()
}

fn encode_token(token: &[u8; TOKEN_BYTES]) -> String {
    let mut encoded = String::with_capacity(TOKEN_BYTES * 2);
    for byte in token {
        use std::fmt::Write as _;
        write!(encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    encoded
}

fn decode_token(encoded: &str) -> Result<[u8; TOKEN_BYTES], ClientError> {
    if encoded.len() != TOKEN_BYTES * 2
        || !encoded
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(ClientError::InvalidEnvironment(
            "managed-service token must be 64 lowercase hexadecimal characters",
        ));
    }
    let mut token = [0_u8; TOKEN_BYTES];
    for (index, byte) in token.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&encoded[index * 2..index * 2 + 2], 16).map_err(|_| {
            ClientError::InvalidEnvironment(
                "managed-service token must be 64 lowercase hexadecimal characters",
            )
        })?;
    }

    Ok(token)
}
