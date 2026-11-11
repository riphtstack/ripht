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

/// Child environment key carrying the loopback endpoint address.
pub const ENDPOINT_ADDRESS_ENV: &str = "RIPHT_MANAGED_SERVICE_ADDR";
/// Child environment key carrying the one-generation authentication token.
pub const ENDPOINT_TOKEN_ENV: &str = "RIPHT_MANAGED_SERVICE_TOKEN";
/// Child environment key carrying the nonzero service generation.
pub const ENDPOINT_GENERATION_ENV: &str = "RIPHT_MANAGED_SERVICE_GENERATION";

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(250);

/// Read-only changed-state observer for one managed-service generation.
///
/// An observer owns no lifecycle transition authority and does not occupy an
/// attached-client slot. Each wait blocks at the endpoint until the actor's
/// durable revision changes or the endpoint closes.
pub struct Observer {
    credentials: Credentials,
    identity: ClientIdentity,
    sequence: u64,
    timeout: Duration,
}

impl Observer {
    /// Creates an observer for the current exact process.
    ///
    /// # Errors
    ///
    /// Returns an exact-process identity failure.
    pub fn new(credentials: Credentials) -> Result<Self, ClientError> {
        Ok(Self {
            credentials,
            identity: ProcessIdentity::current()?.into(),
            sequence: 0,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    /// Blocks until the durable lifecycle revision differs from `revision`.
    ///
    /// # Errors
    ///
    /// Returns bounded connection, authentication, framing, or endpoint
    /// failures. The lifecycle wait itself has no cadence timeout.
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

/// Private launch facts for one managed-service generation.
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

    /// Returns the loopback endpoint address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Returns the service generation without exposing authentication material.
    pub fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    /// Adds private endpoint facts to a child launch description.
    #[must_use]
    pub fn apply_to_launch(&self, launch: ProcessLaunchSpec) -> ProcessLaunchSpec {
        launch
            .environment(ENDPOINT_ADDRESS_ENV, self.address.to_string())
            .environment(ENDPOINT_TOKEN_ENV, encode_token(&self.token))
            .environment(ENDPOINT_GENERATION_ENV, self.generation.to_string())
    }

    /// Returns child environment values for launch APIs not owned by Ripht.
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

    /// Consumes endpoint facts from the current process environment.
    ///
    /// # Safety
    ///
    /// The caller must ensure no other thread can read or mutate the process
    /// environment. Call this after `exec` and before creating threads.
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

/// One sequential, reconnecting client for a post-fork child process.
pub struct Client {
    credentials: Credentials,
    identity: ClientIdentity,
    sequence: u64,
    pending: Option<(u64, Command)>,
    timeout: Duration,
}

impl Client {
    /// Attaches the current exact process to one endpoint generation.
    ///
    /// # Errors
    ///
    /// Returns identity, transport, protocol, authentication, or lifecycle
    /// failures. A bounded single reconnect reuses the same sequence.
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

    /// Replaces the per-attempt read, write, and connect timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Reports successful startup.
    pub fn report_ready(&mut self) -> Result<Snapshot, ClientError> {
        self.send(Command::Ready)
    }

    /// Reports a bounded one-line startup refusal.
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

    /// Publishes the latest service health.
    pub fn report_health(&mut self, health: Health) -> Result<Snapshot, ClientError> {
        self.send(Command::Health { health })
    }

    /// Accepts responsibility for stopping after a requested drain.
    ///
    /// The supervisor retains its forced-stop deadline but no longer sends the
    /// soft stop signal.
    pub fn accept_stop(&mut self) -> Result<Snapshot, ClientError> {
        self.send(Command::AcceptStop)
    }

    /// Requests drain with optional graceful-stop and forced-stop delays.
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

    /// Requests graceful or immediate forced stop.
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

    /// Reads the latest durable lifecycle snapshot.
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

/// Why a child endpoint operation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClientError {
    /// The inherited launch facts were absent, partial, or malformed.
    InvalidEnvironment(&'static str),
    /// The current exact process identity could not be read.
    Identity(ProcessIdentityError),
    /// A bounded loopback operation failed.
    Transport(std::io::Error),
    /// A bounded Serde frame could not be encoded or decoded.
    Encode(serde_json::Error),
    /// A frame exceeded the fixed transport cap.
    FrameTooLarge(usize),
    /// Response version, generation, or sequence did not match the request.
    InvalidResponse,
    /// A prior command has uncertain delivery and a different command was attempted.
    PendingCommand,
    /// The per-process command sequence cannot advance.
    SequenceExhausted,
    /// A duration cannot be projected into wire milliseconds.
    DurationOverflow,
    /// The authenticated endpoint refused the request.
    Remote {
        /// Stable wire error code.
        code: String,
        /// Bounded refusal detail.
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
