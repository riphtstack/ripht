use std::fmt;
use std::io::{self, Read, Write};
use std::num::{NonZeroU32, NonZeroU64};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Current framed worker protocol version.
pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum encoded frame size accepted by the transport.
pub const DEFAULT_FRAME_LIMIT: usize = 128 * 1024 * 1024;

struct EncodedLength(usize);

impl Write for EncodedLength {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("encoded frame length exceeds addressable memory"))?;

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// Exact identity of one process generation in a fixed worker slot.
pub struct WorkerIdentity {
    slot_id: u32,
    generation: NonZeroU64,
    pid: NonZeroU32,
}

impl WorkerIdentity {
    /// Creates an exact identity from nonzero generation and process values.
    pub fn new(slot_id: u32, generation: NonZeroU64, pid: NonZeroU32) -> Self {
        Self {
            slot_id,
            generation,
            pid,
        }
    }

    /// Returns the stable worker slot identifier.
    pub fn slot_id(self) -> u32 {
        self.slot_id
    }

    /// Returns the process generation within the slot.
    pub fn generation(self) -> NonZeroU64 {
        self.generation
    }

    /// Returns the operating-system process identifier.
    pub fn pid(self) -> NonZeroU32 {
        self.pid
    }
}

#[derive(Debug, Deserialize, Serialize)]
/// First parent-to-worker frame establishing generation and host payload.
pub struct WorkerInit<T> {
    /// Framed protocol version.
    pub protocol: u32,
    /// Stable slot assigned by the parent.
    pub slot_id: u32,
    /// Process generation assigned by the parent.
    pub generation: NonZeroU64,
    /// Host-defined worker initialization payload.
    pub payload: T,
}

impl<T> WorkerInit<T> {
    /// Creates an initialization frame for the current protocol.
    pub fn new(slot_id: u32, generation: NonZeroU64, payload: T) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            slot_id,
            generation,
            payload,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
/// Worker handshake proving protocol and exact process identity.
pub struct WorkerReady {
    /// Framed protocol version implemented by the worker.
    pub protocol: u32,
    /// Identity observed and reported by the worker.
    pub identity: WorkerIdentity,
}

impl WorkerReady {
    /// Validates protocol, slot, generation, and spawned process identifier.
    pub fn validate(
        self,
        slot_id: u32,
        generation: NonZeroU64,
        spawned_pid: NonZeroU32,
    ) -> Result<WorkerIdentity, ProtocolError> {
        if self.protocol != PROTOCOL_VERSION {
            return Err(ProtocolError::Version {
                expected: PROTOCOL_VERSION,
                actual: self.protocol,
            });
        }

        let expected = WorkerIdentity::new(slot_id, generation, spawned_pid);

        if self.identity != expected {
            return Err(ProtocolError::WorkerIdentity {
                expected,
                actual: self.identity,
            });
        }

        Ok(self.identity)
    }
}

#[derive(Debug, Deserialize, Serialize)]
/// Request payload assigned to one exact worker generation.
pub struct WorkerRequest<T> {
    /// Host-unique request identifier.
    pub request_id: u64,
    /// Worker generation authorized to execute the request.
    pub identity: WorkerIdentity,
    /// Host-defined execution payload.
    pub payload: T,
}

pub(crate) fn validate_worker_request_size_with_limit<T: Serialize + ?Sized>(
    payload: &T,
    limit: usize,
) -> Result<(), ProtocolError> {
    let request = WorkerRequest {
        request_id: u64::MAX,
        identity: WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX),
        payload,
    };
    let mut length = EncodedLength(0);
    serde_json::to_writer(&mut length, &request)?;

    if length.0 > limit {
        return Err(ProtocolError::FrameTooLarge {
            length: length.0,
            limit,
        });
    }

    Ok(())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// Relative shutdown state relayed across process-local monotonic clocks.
pub struct ShutdownRelay {
    /// Operator-provided shutdown reason.
    pub reason: Option<String>,
    /// Remaining duration until cancellation begins.
    pub graceful_remaining_ns: Option<u64>,
    /// Remaining duration until forced termination begins.
    pub hard_remaining_ns: Option<u64>,
    /// Whether active execution should be cancelled.
    pub cancel: bool,
    /// Whether the process should be terminated immediately.
    pub force: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
/// Worker-to-parent response frame.
pub enum WorkerResponseFrame {
    /// Starts an HTTP response.
    Head {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// HTTP response status code.
        status: u16,
        /// Ordered HTTP response headers.
        headers: Vec<(String, String)>,
        /// Optional shutdown state observed by the worker.
        shutdown: Option<ShutdownRelay>,
    },
    /// Carries one response-body chunk.
    Body {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Response-body bytes.
        bytes: Vec<u8>,
    },
    /// Marks the end of HTTP response delivery.
    ResponseEnd {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Optional shutdown state observed by the worker.
        shutdown: Option<ShutdownRelay>,
    },
    /// Marks completion of post-response request cleanup.
    RequestDone {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Optional shutdown state observed by the worker.
        shutdown: Option<ShutdownRelay>,
    },
}

impl WorkerResponseFrame {
    /// Returns the request identifier carried by the frame.
    pub fn request_id(&self) -> u64 {
        match self {
            Self::Head { request_id, .. }
            | Self::Body { request_id, .. }
            | Self::ResponseEnd { request_id, .. }
            | Self::RequestDone { request_id, .. } => *request_id,
        }
    }

    /// Returns the exact worker identity carried by the frame.
    pub fn identity(&self) -> WorkerIdentity {
        match self {
            Self::Head { identity, .. }
            | Self::Body { identity, .. }
            | Self::ResponseEnd { identity, .. }
            | Self::RequestDone { identity, .. } => *identity,
        }
    }

    /// Returns the stable wire name for the frame kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Head { .. } => "head",
            Self::Body { .. } => "body",
            Self::ResponseEnd { .. } => "response_end",
            Self::RequestDone { .. } => "request_done",
        }
    }
}

#[derive(Debug)]
/// Framing, serialization, identity, or response-sequence failure.
pub enum ProtocolError {
    /// The underlying byte stream failed.
    Io(io::Error),
    /// A frame did not contain valid protocol JSON.
    Json(serde_json::Error),
    /// A frame exceeded the configured transport bound.
    FrameTooLarge {
        /// Encoded frame length.
        length: usize,
        /// Maximum accepted frame length.
        limit: usize,
    },
    /// The peer reported an unsupported protocol version.
    Version {
        /// Locally supported version.
        expected: u32,
        /// Version reported by the peer.
        actual: u32,
    },
    /// A frame came from a different worker generation.
    WorkerIdentity {
        /// Worker generation holding the lease.
        expected: WorkerIdentity,
        /// Worker generation carried by the frame.
        actual: WorkerIdentity,
    },
    /// A frame belongs to a different request.
    RequestIdentity {
        /// Request holding the lease.
        expected: u64,
        /// Request carried by the frame.
        actual: u64,
    },
    /// A response frame violated lifecycle ordering.
    FrameOrder {
        /// Frame kind valid at the current phase.
        expected: &'static str,
        /// Received frame kind.
        actual: &'static str,
    },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "worker protocol I/O failed: {error}"),
            Self::Json(error) => write!(formatter, "worker protocol JSON is invalid: {error}"),
            Self::FrameTooLarge { length, limit } => {
                write!(
                    formatter,
                    "worker frame length {length} exceeds limit {limit}"
                )
            }
            Self::Version { expected, actual } => {
                write!(
                    formatter,
                    "worker protocol version {actual} does not match {expected}"
                )
            }
            Self::WorkerIdentity { expected, actual } => write!(
                formatter,
                "worker identity {actual:?} does not match leased identity {expected:?}"
            ),
            Self::RequestIdentity { expected, actual } => write!(
                formatter,
                "response request {actual} does not match active request {expected}"
            ),
            Self::FrameOrder { expected, actual } => {
                write!(
                    formatter,
                    "response frame {actual} arrived while expecting {expected}"
                )
            }
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ProtocolError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for ProtocolError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Writes one length-prefixed JSON frame and flushes the stream.
pub fn write_frame<T: Serialize>(writer: &mut impl Write, value: &T) -> Result<(), ProtocolError> {
    let bytes = serde_json::to_vec(value)?;

    if bytes.len() > DEFAULT_FRAME_LIMIT {
        return Err(ProtocolError::FrameTooLarge {
            length: bytes.len(),
            limit: DEFAULT_FRAME_LIMIT,
        });
    }

    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;

    Ok(())
}

/// Reads one length-prefixed JSON frame, returning `None` only on clean EOF.
pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> Result<Option<T>, ProtocolError> {
    let mut length = [0_u8; 4];

    match reader.read(&mut length[..1]) {
        Ok(0) => return Ok(None),
        Ok(1) => {}
        Ok(_) => unreachable!("one-byte buffer cannot accept more than one byte"),
        Err(error) => return Err(error.into()),
    }

    reader.read_exact(&mut length[1..])?;

    let length = u32::from_be_bytes(length) as usize;

    if length > DEFAULT_FRAME_LIMIT {
        return Err(ProtocolError::FrameTooLarge {
            length,
            limit: DEFAULT_FRAME_LIMIT,
        });
    }

    let mut bytes = vec![0_u8; length];
    reader.read_exact(&mut bytes)?;

    Ok(Some(serde_json::from_slice(&bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct BytePayload {
        bytes: Vec<u8>,
        headers: Vec<(String, Vec<u8>)>,
    }

    #[test]
    fn ready_requires_exact_slot_generation_and_pid() {
        let ready = WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity: WorkerIdentity::new(
                1,
                NonZeroU64::new(3).expect("generation"),
                NonZeroU32::new(42).expect("pid"),
            ),
        };

        assert!(
            ready
                .validate(
                    1,
                    NonZeroU64::new(3).expect("generation"),
                    NonZeroU32::new(42).expect("pid"),
                )
                .is_ok()
        );
        assert!(matches!(
            ready.validate(
                1,
                NonZeroU64::new(4).expect("generation"),
                NonZeroU32::new(42).expect("pid"),
            ),
            Err(ProtocolError::WorkerIdentity { .. })
        ));
    }

    #[test]
    fn frames_round_trip_without_losing_identity() {
        let frame = WorkerResponseFrame::ResponseEnd {
            request_id: 9,
            identity: WorkerIdentity::new(
                2,
                NonZeroU64::new(5).expect("generation"),
                NonZeroU32::new(77).expect("pid"),
            ),
            shutdown: None,
        };
        let mut bytes = Vec::new();

        write_frame(&mut bytes, &frame).expect("write frame");

        let decoded = read_frame::<WorkerResponseFrame>(&mut bytes.as_slice())
            .expect("read frame")
            .expect("frame");

        assert_eq!(decoded.request_id(), 9);
        assert_eq!(decoded.identity().pid().get(), 77);
    }

    #[test]
    fn clean_eof_is_not_a_frame() {
        let mut bytes = [].as_slice();

        assert!(
            read_frame::<WorkerReady>(&mut bytes)
                .expect("clean eof")
                .is_none()
        );
    }

    #[test]
    fn truncated_prefix_and_body_are_protocol_errors() {
        let mut prefix = [0_u8, 0].as_slice();
        let mut body = [0_u8, 0, 0, 4, b'{'].as_slice();

        assert!(matches!(
            read_frame::<WorkerReady>(&mut prefix),
            Err(ProtocolError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
        assert!(matches!(
            read_frame::<WorkerReady>(&mut body),
            Err(ProtocolError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn request_size_gate_counts_json_byte_expansion_and_maximum_envelope() {
        let payload = BytePayload {
            bytes: vec![u8::MAX; 8],
            headers: vec![
                ("x-repeat".to_string(), vec![u8::MAX; 4]),
                ("x-repeat".to_string(), vec![u8::MAX; 4]),
            ],
        };
        let request = WorkerRequest {
            request_id: 1,
            identity: WorkerIdentity::new(
                1,
                NonZeroU64::new(1).expect("generation"),
                NonZeroU32::new(1).expect("pid"),
            ),
            payload: &payload,
        };
        let actual = serde_json::to_vec(&request).expect("encoded request").len();
        let mut maximum = EncodedLength(0);
        serde_json::to_writer(
            &mut maximum,
            &WorkerRequest {
                request_id: u64::MAX,
                identity: WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX),
                payload: &payload,
            },
        )
        .expect("count maximum request");

        assert!(maximum.0 > actual);
        assert!(validate_worker_request_size_with_limit(&payload, maximum.0).is_ok());
        assert!(matches!(
            validate_worker_request_size_with_limit(&payload, maximum.0 - 1),
            Err(ProtocolError::FrameTooLarge { length, limit })
                if length == maximum.0 && limit == maximum.0 - 1
        ));
        assert!(maximum.0 >= 32 + actual);
    }
}
