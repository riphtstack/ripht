//! Framed JSON protocol shared by `ripht-host` and `ripht-php-worker`.
//!
//! # Wire format
//!
//! Every frame is two 4-byte **big-endian `u32` lengths**, then as many bytes of
//! **UTF-8 JSON** as the first length says, then as many **raw bytes** as the
//! second says:
//!
//! ```text
//! [JSON length][bytes length][JSON][bytes]
//! ```
//!
//! The bytes are the one long list of bytes a message has, which its JSON leaves
//! out: the body of a request (`request`), a chunk of a response (`body`), or
//! what a host call sends and gets back (`host_call`, `host_call_reply`). Every
//! other frame has a second length of zero. [`FrameBytes`] says which field of
//! a message that is. A reader refuses a frame whose two lengths together
//! exceed [`DEFAULT_FRAME_LIMIT`] before it reserves memory for it.
//!
//! The first message in each direction is a **handshake message**, and it has the
//! one layout every protocol version reads: a single length, then JSON with a
//! `protocol` field ([`write_versioned_frame`], [`read_versioned_frame`]). The
//! worker reads first, so a worker whose host has another version ends with an
//! error that names both.
//!
//! Tagged enums serialize with `"kind": "<snake_case variant>"`:
//!
//! - Host -> worker (`WorkerInputFrame`): `configure_trace`, `request`,
//!   `control`, `host_reply`, `host_call_reply`.
//! - Worker -> host (`WorkerResponseFrame`): `trace_selection_refused`, `head`,
//!   `body`, `flush`, `response_end`, `router_declined`, `response_abort`,
//!   `trace`, `host_request`, `host_call`, `request_done`, `children_ready`.
//!
//! Two details matter when writing or debugging a protocol peer:
//!
//! - **A header value is JSON text with one character for each byte**, U+0000
//!   to U+00FF. An ASCII value reads as it is, and a value that is not UTF-8
//!   keeps its bytes.
//! - **The inherited stdout pipe carries protocol frames only.** On startup,
//!   the worker moves that pipe to a private descriptor and restores process
//!   fd 1 from [`WORKER_APPLICATION_STDOUT_FD`]. Any stray byte written to the
//!   frame pipe corrupts framing and fails the request. Diagnostics go to
//!   `stderr`.
//!
//! # Handshake and request flow
//!
//! ```text
//! host → worker   WorkerInit { protocol, slot_id, generation, payload }   (handshake, stdin)
//! worker → host   WorkerReady { protocol, identity, runtime,                (handshake,
//!                               extension_fingerprint }                      response fd)
//!                 or WorkerStartupFailed { protocol, identity, startup_failure }, then exit
//! host → worker   WorkerInputFrame::ConfigureTrace { revision, identity,
//!                                               include, exclude, capture_types }*
//! host → worker   WorkerInputFrame::Request { request_id, identity,
//!                                             deadline_remaining_ns, traced, payload }
//! worker → host   WorkerResponseFrame::TraceSelectionRefused { .. }?       (response fd)
//! worker → host   WorkerResponseFrame::Head { status, headers, .. }        (response fd)
//!                 WorkerResponseFrame::Body { bytes, .. }*
//!                 WorkerResponseFrame::ResponseEnd { .. }
//!                 WorkerResponseFrame::Trace { .. }?
//!                 WorkerResponseFrame::RequestDone { report, .. }
//!
//! worker → host   WorkerResponseFrame::HostRequest { request_id, identity,   (between any two
//!                                                    call_id, request }*      response frames)
//! host → worker   WorkerInputFrame::HostReply { request_id, identity,        (stdin)
//!                                               call_id, decision }
//!
//! worker → host   WorkerResponseFrame::HostCall { request_id, identity,      (between any two
//!                                                 call_id, name, payload,     response frames)
//!                                                 wait_ms }*
//! host → worker   WorkerInputFrame::HostCallReply { request_id, identity,    (stdin)
//!                                                   call_id, result }
//!
//! worker → host   WorkerResponseFrame::ChildrenReady { identity, count }?    (any time after
//!                                                                            WorkerReady)
//! ```
//!
//! [`WorkerReady::protocol`] must match [`PROTOCOL_VERSION`], and every
//! response frame carries [`WorkerIdentity`] (`slot_id`, `generation`, `pid`)
//! checked against the active lease. Response frames follow
//! `TraceSelectionRefused? -> Head -> (Body | Flush)* -> ResponseEnd -> Trace? -> RequestDone`
//! (`RouterDeclined` replaces `Head..ResponseEnd` when a `php -S` router
//! declines a request, and `ResponseAbort` terminates the response tail on
//! failure). `ChildrenReady` belongs to no request and arrives in any of these
//! places, between requests too.
//!
//! [`WorkerReady::extension_fingerprint`] carries an opaque fingerprint of Ripht engine
//! extensions linked into the worker (empty when none are linked); the host
//! compares it against its own fingerprint and rejects mismatches.
//!
//! # Mid-request host requests and host calls
//!
//! While PHP is blocked inside a native Rust function, the worker may send a
//! [`WorkerResponseFrame::HostRequest`] (responded to by
//! [`WorkerInputFrame::HostReply`]) or a [`WorkerResponseFrame::HostCall`]
//! (responded to by [`WorkerInputFrame::HostCallReply`]). Both sit outside the
//! HTTP response state machine: they may appear between any two response
//! frames before `RequestDone` and do not advance response ordering.
//!
//! Both share a per-request `call_id` counter bounded by
//! [`MAX_HOST_CALL_ID`](crate::MAX_HOST_CALL_ID) (so PHP can represent IDs as
//! exact JSON integers) and allow at most one outstanding call at a time.
//! Frame limits:
//!
//! - [`HOST_REQUEST_FRAME_LIMIT`](crate::HOST_REQUEST_FRAME_LIMIT) is enforced
//!   on write by the worker and on read by the host.
//! - [`HOST_REPLY_FRAME_LIMIT`](crate::HOST_REPLY_FRAME_LIMIT) is enforced on
//!   write by the host (the worker reader applies [`DEFAULT_FRAME_LIMIT`]).
//! - [`HOST_CALL_FRAME_LIMIT`](crate::HOST_CALL_FRAME_LIMIT) and
//!   [`HOST_CALL_PAYLOAD_LIMIT`](crate::HOST_CALL_PAYLOAD_LIMIT) bound host
//!   calls and their replies on both sides; `wait_ms` tells the host when to
//!   cancel the handler if the worker stops waiting.
//!
//! A peer that does not implement a frame kind rejects it with
//! [`ProtocolError::UnsupportedFrame`].
//!
//! # Fork-template workers
//!
//! Instead of spawning one process per worker, the host can launch a single
//! template process with [`WORKER_TEMPLATE_ENV`] set and a Unix socket on
//! `stdin`. The template initializes PHP once and forks workers from that
//! state so they share OPcache memory:
//!
//! ```text
//! host → template   TemplateInit { protocol, payload }                     (handshake)
//! template → host   TemplateEvent::Ready { protocol, pid }                 (handshake)
//!                   or TemplateEvent::StartupFailed { protocol, startup_failure }, then exit
//! host → template   TemplateCommand::Fork { slot_id, generation }   (+ FORK_DESCRIPTORS via SCM_RIGHTS)
//! template → host   TemplateEvent::Forked { slot_id, generation, pid }
//!                   or TemplateEvent::ForkFailed { slot_id, generation, error }
//! worker → host     WorkerReady { .. }                                     (handshake, response fd)
//! host → template   TemplateCommand::Kill { pid }
//! template → host   TemplateEvent::Exited { pid, status }                 (once per forked worker)
//! ```
//!
//! A forked worker skips `WorkerInit` (the fork message assigns its slot and
//! generation) and immediately sends `WorkerReady` on its response pipe. The
//! template only signals unreaped children it forked so recycled PIDs are
//! never killed, and exits when its control socket closes.
//!
//! # Graceful shutdown
//!
//! Workers stop gracefully on **stdin EOF**: the host closes the worker's
//! request pipe and waits for it to exit cleanly, sending `SIGKILL` only if
//! the shutdown grace period expires. No `SIGTERM` is sent to workers.

use std::fmt;
use std::io::{self, Read, Write};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::host_call::HostCallResult;
use crate::host_request::{HostDecision, HostRequestKind};

/// Current worker protocol version (`12`).
pub const PROTOCOL_VERSION: u32 = 12;
/// Largest request body and largest buffered response body a host may allow
/// (128 MiB).
pub const MAX_BODY_BYTES: NonZeroUsize = NonZeroUsize::new(128 * 1024 * 1024).unwrap();
/// Largest frame [`read_frame`] and [`write_frame`] accept, its JSON and its
/// bytes together (129 MiB): a body of [`MAX_BODY_BYTES`] and 1 MiB of JSON.
pub const DEFAULT_FRAME_LIMIT: usize = MAX_BODY_BYTES.get() + 1024 * 1024;
/// Maximum encoded size of a host-to-worker [`WorkerInputFrame::ConfigureTrace`]
/// trace-configuration frame (64 KiB).
pub const TRACE_CONFIGURATION_FRAME_LIMIT: usize = 64 * 1024;
/// Maximum byte length of [`WorkerReady::extension_fingerprint`] accepted by
/// [`WorkerReady::ensure_valid`] (4096 bytes).
pub const MAX_EXTENSION_FINGERPRINT_LEN: usize = 4096;
/// Default maximum response body buffered in memory for non-streaming
/// responses: [`MAX_BODY_BYTES`].
pub const DEFAULT_RESPONSE_BUFFER_LIMIT: usize = MAX_BODY_BYTES.get();
/// Environment variable set by `ripht-host` to launch a binary in worker mode
/// (`RIPHT_WORKER`).
pub const WORKER_ENV: &str = "RIPHT_WORKER";
/// The value `ripht-host` gives [`WORKER_ENV`]: `worker-v` and
/// [`PROTOCOL_VERSION`]. A worker starts for every version, so that its
/// handshake can refuse the wrong one by name.
pub const WORKER_TOKEN: &str = "worker-v12";
/// Environment variable enabling PHP function-call trace observer registration
/// inside a worker (`RIPHT_WORKER_FUNCTION_TRACING`).
pub const WORKER_TRACE_ENV: &str = "RIPHT_WORKER_FUNCTION_TRACING";
/// Exact value of [`WORKER_TRACE_ENV`] that arms trace observer registration
/// (`"enabled"`).
pub const WORKER_TRACE_TOKEN: &str = "enabled";
/// File descriptor number carrying application stdout into a Unix worker
/// (`fd 3`), restored onto fd 1 once the protocol frame pipe is relocated.
pub const WORKER_APPLICATION_STDOUT_FD: i32 = 3;
/// Environment variable on Windows carrying inherited decimal pipe handles
/// `<requests>,<responses>` for a worker's frame pipes
/// (`RIPHT_WORKER_CHANNEL`).
pub const WORKER_CHANNEL_ENV: &str = "RIPHT_WORKER_CHANNEL";
/// Environment variable telling a Windows worker which roll of its pool it was
/// started in, in decimal (`RIPHT_WORKER_ROLL`). Unset for the workers a pool
/// starts with.
pub const WORKER_ROLL_ENV: &str = "RIPHT_WORKER_ROLL";
/// Environment variable set to `"1"` to start a worker binary as a Unix
/// fork-template process (`RIPHT_WORKER_TEMPLATE`).
pub const WORKER_TEMPLATE_ENV: &str = "RIPHT_WORKER_TEMPLATE";
/// Name of the Windows event a worker sets when the console it shares with its
/// host, the process `host`, starts closing.
///
/// Windows tells one process on a console at a time that it is closing, and
/// waits for that process to end before it tells the next.
#[must_use]
pub fn console_closing_event(host: u32) -> String {
    format!(r"Local\ripht-console-closing-{host}")
}
/// Number of file descriptors passed via `SCM_RIGHTS` with
/// [`TemplateCommand::Fork`]: `[request_read_end, response_write_end]`.
pub const FORK_DESCRIPTORS: usize = 2;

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

fn encoded_length<T: Serialize + ?Sized>(value: &T) -> Result<usize, ProtocolError> {
    let mut length = EncodedLength(0);
    serde_json::to_writer(&mut length, value)?;

    Ok(length.0)
}

/// The bytes a message sends after its JSON.
///
/// A message without any keeps both defaults. One that has them returns the
/// same field from both methods and leaves that field out of its JSON with
/// `#[serde(skip)]`.
///
/// ```
/// use ripht_php_protocol::FrameBytes;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Deserialize, Serialize)]
/// struct Upload {
///     name: String,
///     #[serde(skip)]
///     content: Vec<u8>,
/// }
///
/// impl FrameBytes for Upload {
///     fn bytes(&self) -> &[u8] {
///         &self.content
///     }
///
///     fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
///         Some(&mut self.content)
///     }
/// }
/// ```
pub trait FrameBytes {
    /// The bytes to send, empty for a message that has none.
    fn bytes(&self) -> &[u8] {
        &[]
    }

    /// The field that holds the bytes, or `None` for a message without one.
    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        None
    }
}

impl FrameBytes for () {}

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

/// Immutable PHP runtime facts reported by a worker during startup.
///
/// Because PHP and its extensions are statically linked into the worker binary,
/// a worker's runtime never changes after launch. Hosts compare this against
/// the expected runtime profile and reject mismatched workers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkerRuntimeIdentity {
    /// Content fingerprint of the built PHP runtime profile.
    fingerprint: String,
    /// PHP version compiled into the worker (for example, `"8.5.14"`).
    php_version: String,
    /// Sorted, canonical lowercase PHP extension names (`[a-z0-9_]`, no `ext-`).
    extensions: Vec<String>,
}

impl WorkerRuntimeIdentity {
    /// Creates and validates a worker runtime identity.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerRuntimeIdentityError`] if `fingerprint` or
    /// `php_version` is empty or contains NUL, or if `extensions` contains
    /// invalid, duplicate, or unsorted names.
    pub fn try_new(
        fingerprint: impl Into<String>,
        php_version: impl Into<String>,
        extensions: Vec<String>,
    ) -> Result<Self, WorkerRuntimeIdentityError> {
        let identity = Self {
            fingerprint: fingerprint.into(),
            php_version: php_version.into(),
            extensions,
        };
        identity.validate()?;
        Ok(identity)
    }

    /// Returns the runtime profile fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Returns the compiled PHP version.
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns canonical loaded extension names in sorted order.
    pub fn extensions(&self) -> &[String] {
        &self.extensions
    }

    fn validate(&self) -> Result<(), WorkerRuntimeIdentityError> {
        validate_runtime_identity_field("fingerprint", &self.fingerprint)?;
        validate_runtime_identity_field("php_version", &self.php_version)?;

        let mut previous: Option<&str> = None;
        for (index, extension) in self.extensions.iter().enumerate() {
            if extension.is_empty()
                || extension.starts_with("ext-")
                || extension.chars().any(|character| {
                    !(character.is_ascii_lowercase()
                        || character.is_ascii_digit()
                        || character == '_')
                })
            {
                return Err(WorkerRuntimeIdentityError::InvalidExtension {
                    index,
                    name: extension.clone(),
                });
            }

            if let Some(previous) = previous {
                match previous.cmp(extension.as_str()) {
                    std::cmp::Ordering::Equal => {
                        return Err(WorkerRuntimeIdentityError::DuplicateExtension {
                            name: extension.clone(),
                        });
                    }
                    std::cmp::Ordering::Greater => {
                        return Err(WorkerRuntimeIdentityError::ExtensionsNotSorted {
                            previous: previous.to_owned(),
                            current: extension.clone(),
                        });
                    }
                    std::cmp::Ordering::Less => {}
                }
            }
            previous = Some(extension);
        }

        Ok(())
    }
}

#[derive(Deserialize)]
struct WorkerRuntimeIdentityWire {
    fingerprint: String,
    php_version: String,
    extensions: Vec<String>,
}

impl<'de> Deserialize<'de> for WorkerRuntimeIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = WorkerRuntimeIdentityWire::deserialize(deserializer)?;
        Self::try_new(wire.fingerprint, wire.php_version, wire.extensions)
            .map_err(serde::de::Error::custom)
    }
}

fn validate_runtime_identity_field(
    field: &'static str,
    value: &str,
) -> Result<(), WorkerRuntimeIdentityError> {
    if value.trim().is_empty() {
        return Err(WorkerRuntimeIdentityError::EmptyField { field });
    }
    if value.contains('\0') {
        return Err(WorkerRuntimeIdentityError::ContainsNul { field });
    }
    Ok(())
}

/// Error returned when runtime identity facts are not canonical.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerRuntimeIdentityError {
    /// A required identity field is empty or whitespace-only.
    EmptyField {
        /// Identity field name.
        field: &'static str,
    },
    /// An identity field contains a NUL byte.
    ContainsNul {
        /// Identity field name.
        field: &'static str,
    },
    /// An extension name is not canonical.
    InvalidExtension {
        /// Position of the invalid extension.
        index: usize,
        /// Invalid extension name.
        name: String,
    },
    /// An extension was repeated.
    DuplicateExtension {
        /// Repeated canonical extension name.
        name: String,
    },
    /// Extensions were not strictly sorted.
    ExtensionsNotSorted {
        /// Previous extension name.
        previous: String,
        /// Current extension name.
        current: String,
    },
}

impl fmt::Display for WorkerRuntimeIdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyField { field } => write!(formatter, "{field} must not be empty"),
            Self::ContainsNul { field } => write!(formatter, "{field} must not contain NUL"),
            Self::InvalidExtension { index, name } => write!(
                formatter,
                "invalid runtime extension at index {index}: {name:?}"
            ),
            Self::DuplicateExtension { name } => {
                write!(formatter, "runtime extensions contain duplicate {name:?}")
            }
            Self::ExtensionsNotSorted { previous, current } => write!(
                formatter,
                "runtime extensions are not sorted: {previous:?} appears before {current:?}"
            ),
        }
    }
}

impl std::error::Error for WorkerRuntimeIdentityError {}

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

#[derive(Clone, Debug, Deserialize, Serialize)]
/// Worker handshake proving protocol and exact process identity.
pub struct WorkerReady {
    /// Framed protocol version implemented by the worker.
    pub protocol: u32,
    /// Identity observed and reported by the worker.
    pub identity: WorkerIdentity,
    /// Static PHP runtime compiled into the worker.
    pub runtime: WorkerRuntimeIdentity,
    /// Canonical fingerprint of the Ripht engine extensions linked into the
    /// worker.
    ///
    /// Opaque to this crate: the empty string means the worker links no
    /// extensions, and any other value is a form the host that spawned the
    /// worker defines and compares itself. Distinct from
    /// [`WorkerRuntimeIdentity::extensions`], which names the PHP extensions
    /// loaded into the engine.
    pub extension_fingerprint: String,
}

/// A worker's refusal to start, sent in place of [`WorkerReady`] before it
/// exits, so the host can report why.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkerStartupFailed {
    /// Framed protocol version implemented by the worker.
    pub protocol: u32,
    /// Identity observed and reported by the worker.
    pub identity: WorkerIdentity,
    /// The worker's startup error, as text.
    pub startup_failure: String,
}

impl WorkerStartupFailed {
    /// Validates protocol, slot, generation, and spawned process identifier,
    /// as [`WorkerReady::ensure_valid`] does.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::Version`] or [`ProtocolError::WorkerIdentity`].
    pub fn ensure_valid(
        &self,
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

impl WorkerReady {
    /// Validates protocol, slot, generation, and spawned process identifier.
    ///
    /// # Errors
    ///
    /// - [`ProtocolError::Version`] — the worker reported a protocol other
    ///   than [`PROTOCOL_VERSION`].
    /// - [`ProtocolError::FieldTooLong`] — [`extension_fingerprint`](Self::extension_fingerprint)
    ///   is longer than [`MAX_EXTENSION_FINGERPRINT_LEN`] bytes.
    /// - [`ProtocolError::WorkerIdentity`] — the reported identity does not
    ///   match the expected slot, generation, and spawned PID.
    pub fn ensure_valid(
        &self,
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

        if self.extension_fingerprint.len() > MAX_EXTENSION_FINGERPRINT_LEN {
            return Err(ProtocolError::FieldTooLong {
                field: "extension_fingerprint",
                length: self.extension_fingerprint.len(),
                limit: MAX_EXTENSION_FINGERPRINT_LEN,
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
/// First host-to-template frame, carrying the payload every worker starts from.
pub struct TemplateInit<T> {
    /// Framed protocol version.
    pub protocol: u32,
    /// Host-defined worker initialization payload.
    pub payload: T,
}

impl<T> TemplateInit<T> {
    /// Creates a template initialization frame for the current protocol.
    pub fn new(payload: T) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            payload,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
/// Host-to-template command.
pub enum TemplateCommand {
    /// Forks one worker generation.
    ///
    /// The frame's bytes carry [`FORK_DESCRIPTORS`] descriptors by
    /// `SCM_RIGHTS`, which become the worker's request and response streams.
    Fork {
        /// Slot the worker serves.
        slot_id: u32,
        /// Generation the worker reports.
        generation: NonZeroU64,
    },
    /// Sends SIGKILL to a worker the template forked and has not reaped.
    Kill {
        /// The worker's process id.
        pid: NonZeroU32,
    },
}

impl FrameBytes for TemplateCommand {}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
/// Template-to-host event.
pub enum TemplateEvent {
    /// PHP started and the template accepts forks.
    Ready {
        /// Framed protocol version implemented by the template.
        protocol: u32,
        /// The template's process id.
        pid: NonZeroU32,
    },
    /// The template refused to start; it exits after sending this.
    StartupFailed {
        /// Framed protocol version implemented by the template.
        protocol: u32,
        /// The startup error, as text.
        startup_failure: String,
    },
    /// A worker was forked; its handshake follows on its response stream.
    Forked {
        /// Slot named by the fork.
        slot_id: u32,
        /// Generation named by the fork.
        generation: NonZeroU64,
        /// The worker's process id.
        pid: NonZeroU32,
    },
    /// The worker could not be forked.
    ForkFailed {
        /// Slot named by the fork.
        slot_id: u32,
        /// Generation named by the fork.
        generation: NonZeroU64,
        /// Why, as text.
        error: String,
    },
    /// A forked worker exited and was reaped.
    Exited {
        /// The worker's process id.
        pid: NonZeroU32,
        /// The raw `waitpid` status.
        status: i32,
    },
}

impl FrameBytes for TemplateEvent {}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
/// Parent action applied to one active worker request.
pub enum WorkerControlAction {
    /// Records that the HTTP client no longer receives the response.
    ClientClosed,
    /// Requests host cancellation while preserving PHP shutdown.
    HostAbort,
    /// Records that the host request deadline has elapsed.
    DeadlineExceeded,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
/// Tagged parent-to-worker request and control frame.
pub enum WorkerInputFrame<T> {
    /// Assigns one request to the exact worker generation.
    Request {
        /// Host-unique request identifier.
        request_id: u64,
        /// Worker generation authorized to execute the request.
        identity: WorkerIdentity,
        /// Remaining host deadline reconstructed on the worker clock.
        deadline_remaining_ns: Option<u64>,
        /// Whether a worker that traces records this request. False for a
        /// request the host's sampling left out.
        traced: bool,
        /// Host-defined execution payload.
        payload: T,
    },
    /// Replaces the worker's trace selection.
    ///
    /// Worker-scoped, not request-scoped, which is why this is a frame rather
    /// than a [`WorkerControlAction`] — those are addressed to one in-flight
    /// `request_id`. `revision` lets a worker ignore an update it has already
    /// applied, so a resend is harmless.
    ConfigureTrace {
        /// Monotonic counter; a worker ignores anything not newer.
        revision: u64,
        /// Worker generation the frame is addressed to.
        identity: WorkerIdentity,
        /// Patterns selecting functions to observe.
        include: Vec<String>,
        /// Patterns overriding `include`.
        exclude: Vec<String>,
        /// Whether traces record argument and return types.
        capture_types: bool,
    },
    /// Applies an out-of-band action to the active request.
    Control {
        /// Request receiving the action.
        request_id: u64,
        /// Worker generation receiving the action.
        identity: WorkerIdentity,
        /// Action applied to the request-scoped execution control.
        action: WorkerControlAction,
    },
    /// Responds to one worker-initiated host request.
    ///
    /// Addressed to the request whose native function asked. `call_id` echoes
    /// the [`WorkerResponseFrame::HostRequest`] being responded to, so a reply
    /// that arrives after its call has ended cannot be taken as the response to
    /// a later one.
    HostReply {
        /// Request whose native function asked.
        request_id: u64,
        /// Worker generation the reply is addressed to.
        identity: WorkerIdentity,
        /// The `call_id` of the host request being responded to.
        call_id: u64,
        /// The host's decision.
        decision: HostDecision,
    },
    /// Responds to one worker-initiated host call.
    ///
    /// Addressed like [`HostReply`](Self::HostReply), and echoing the
    /// `call_id` of the [`WorkerResponseFrame::HostCall`] being responded to.
    HostCallReply {
        /// Request whose native function called.
        request_id: u64,
        /// Worker generation the reply is addressed to.
        identity: WorkerIdentity,
        /// The `call_id` of the host call being responded to.
        call_id: u64,
        /// How the call ended.
        result: HostCallResult,
    },
}

impl<T: FrameBytes> FrameBytes for WorkerInputFrame<T> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Request { payload, .. } => payload.bytes(),
            Self::HostCallReply { result, .. } => result.bytes(),
            Self::ConfigureTrace { .. } | Self::Control { .. } | Self::HostReply { .. } => &[],
        }
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Request { payload, .. } => payload.bytes_mut(),
            Self::HostCallReply { result, .. } => result.bytes_mut(),
            Self::ConfigureTrace { .. } | Self::Control { .. } | Self::HostReply { .. } => None,
        }
    }
}

impl<T> WorkerInputFrame<T> {
    /// Creates a request frame with a relative deadline.
    pub fn request(
        request_id: u64,
        identity: WorkerIdentity,
        deadline_remaining: Option<Duration>,
        payload: T,
    ) -> Self {
        let deadline_remaining_ns = deadline_remaining
            .map(|remaining| u64::try_from(remaining.as_nanos()).unwrap_or(u64::MAX));

        Self::Request {
            request_id,
            identity,
            deadline_remaining_ns,
            traced: true,
            payload,
        }
    }

    /// Marks a request frame as one the worker records no trace for.
    #[must_use]
    pub fn untraced(mut self) -> Self {
        if let Self::Request { traced, .. } = &mut self {
            *traced = false;
        }
        self
    }

    /// Creates a control frame for one active request.
    pub fn control(request_id: u64, identity: WorkerIdentity, action: WorkerControlAction) -> Self {
        Self::Control {
            request_id,
            identity,
            action,
        }
    }

    /// Creates a reply frame responding to one host request.
    pub fn host_reply(
        request_id: u64,
        identity: WorkerIdentity,
        call_id: u64,
        decision: HostDecision,
    ) -> Self {
        Self::HostReply {
            request_id,
            identity,
            call_id,
            decision,
        }
    }

    /// Creates a reply frame responding to one host call.
    pub fn host_call_reply(
        request_id: u64,
        identity: WorkerIdentity,
        call_id: u64,
        result: HostCallResult,
    ) -> Self {
        Self::HostCallReply {
            request_id,
            identity,
            call_id,
            result,
        }
    }

    /// Returns the request identifier carried by the frame, when it addresses
    /// one.
    ///
    /// `ConfigureTrace` is worker-scoped and has no request, which is why this is an
    /// `Option` rather than a sentinel: a frame that does not belong to a
    /// request should not be able to claim request zero.
    pub fn request_id(&self) -> Option<u64> {
        match self {
            Self::Request { request_id, .. }
            | Self::Control { request_id, .. }
            | Self::HostReply { request_id, .. }
            | Self::HostCallReply { request_id, .. } => Some(*request_id),
            Self::ConfigureTrace { .. } => None,
        }
    }

    /// Returns the exact worker identity carried by the frame.
    pub fn identity(&self) -> WorkerIdentity {
        match self {
            Self::Request { identity, .. }
            | Self::Control { identity, .. }
            | Self::ConfigureTrace { identity, .. }
            | Self::HostReply { identity, .. }
            | Self::HostCallReply { identity, .. } => *identity,
        }
    }

    /// Returns the stable wire name for the frame kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Request { .. } => "request",
            Self::ConfigureTrace { .. } => "configure_trace",
            Self::Control { .. } => "control",
            Self::HostReply { .. } => "host_reply",
            Self::HostCallReply { .. } => "host_call_reply",
        }
    }
}

/// Validates that a [`WorkerInputFrame::Request`] with `payload` (even with
/// maximum-width ID and deadline fields) fits within `limit` bytes, its JSON
/// and the payload's bytes together.
///
/// # Errors
///
/// - [`ProtocolError::FrameTooLarge`] — the request exceeds `limit`.
/// - [`ProtocolError::Json`] — JSON encoding failed while measuring the frame.
pub fn ensure_worker_request_size_with_limit<T: Serialize + FrameBytes>(
    payload: &T,
    limit: usize,
) -> Result<(), ProtocolError> {
    let request = WorkerInputFrame::request(
        u64::MAX,
        WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX),
        Some(Duration::from_nanos(u64::MAX)),
        payload,
    );
    let length = encoded_length(&request)?.saturating_add(payload.bytes().len());

    if length > limit {
        return Err(ProtocolError::FrameTooLarge { length, limit });
    }

    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
/// Reason response streaming or PHP execution was aborted before normal
/// completion.
pub enum WorkerAbortReason {
    /// The HTTP client disconnected.
    ClientClosed,
    /// Writing response bytes to the downstream sink failed.
    SinkFailure,
    /// The host explicitly canceled the request.
    HostAbort,
    /// The request deadline elapsed.
    DeadlineExceeded,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
/// Syslog-style severity level of a PHP error or log message carried on the
/// worker wire.
pub enum WorkerMessageLevel {
    /// Emergency condition.
    Emergency,
    /// Immediate action required.
    Alert,
    /// Critical condition.
    Critical,
    /// Error condition.
    Error,
    /// Warning condition.
    Warning,
    /// Normal but significant condition.
    Notice,
    /// Informational message.
    Info,
    /// Debug message.
    Debug,
}

/// Whether these response headers announce an event stream
/// (`Content-Type: text/event-stream`), which is sent as PHP writes it.
#[must_use]
pub fn is_event_stream(headers: &[(String, Vec<u8>)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-type")
            && value
                .split(|byte| *byte == b';')
                .next()
                .map(<[u8]>::trim_ascii)
                .is_some_and(|mime| mime.eq_ignore_ascii_case(b"text/event-stream"))
    })
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// One PHP error or diagnostic message captured during request execution.
pub struct WorkerExecutionMessage {
    /// Severity level of the message.
    pub level: WorkerMessageLevel,
    /// Message text emitted by PHP.
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// Per-request execution summary sent in [`WorkerResponseFrame::RequestDone`]
/// after PHP request shutdown finishes.
pub struct WorkerExecutionReport {
    /// Final HTTP status code produced by PHP.
    pub status_code: u16,
    /// PHP script exit status (`0` on normal exit).
    pub exit_status: i32,
    /// Whether PHP execution finished without a fatal error.
    pub succeeded: bool,
    /// Whether the HTTP response finished before PHP cleanup ended (for
    /// example, via `fastcgi_finish_request()`).
    pub finalized_early: bool,
    /// Whether request execution or response streaming aborted before normal
    /// completion.
    pub aborted: bool,
    /// Whether the HTTP client closed the connection mid-request.
    pub client_closed: bool,
    /// Whether the request deadline elapsed.
    pub timed_out: bool,
    /// Nanoseconds PHP spent running after early response finalization.
    pub post_finish_duration_ns: Option<u64>,
    /// Why execution or response delivery aborted, when `aborted` is `true`.
    pub abort_reason: Option<WorkerAbortReason>,
    /// PHP messages captured during the request, in order.
    pub messages: Vec<WorkerExecutionMessage>,
    /// How many messages the worker left out of `messages`.
    pub messages_left_out: u64,
}

impl WorkerExecutionReport {
    /// Creates the successful empty report used by non-PHP protocol fixtures.
    pub fn success(status_code: u16) -> Self {
        Self {
            status_code,
            exit_status: 0,
            succeeded: true,
            finalized_early: false,
            aborted: false,
            client_closed: false,
            timed_out: false,
            post_finish_duration_ns: None,
            abort_reason: None,
            messages: Vec::new(),
            messages_left_out: 0,
        }
    }

    /// Creates the report for a request that returned a response without running PHP.
    ///
    /// `aborted` stays false: the response was delivered in full, PHP simply
    /// never produced it. Marking it aborted would tell a host the client got
    /// a partial response.
    #[must_use]
    pub fn failure(status_code: u16) -> Self {
        Self {
            status_code,
            exit_status: 1,
            succeeded: false,
            finalized_early: false,
            aborted: false,
            client_closed: false,
            timed_out: false,
            post_finish_duration_ns: None,
            abort_reason: None,
            messages: Vec::new(),
            messages_left_out: 0,
        }
    }
}

/// One recorded PHP function call inside [`WorkerResponseFrame::Trace`].
///
/// Function names are stored once in the frame's `names` table and referenced
/// by index here to keep trace frames compact on the wire.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkerTraceNode {
    /// Index of the nearest recorded caller in `nodes`, or `None` at a root.
    pub parent: Option<u32>,
    /// Index into [`WorkerResponseFrame::Trace`]'s `names` table.
    pub name: u32,
    /// Inclusive wall-clock duration of the call in nanoseconds.
    pub elapsed_ns: u64,
    /// Call depth counting only recorded frames (`0` at a root).
    pub depth: u32,
    /// Nanosecond offset from the trace's start (`started_unix_ns`).
    pub started_ns: u64,
}

/// What one traced function was called with and returned.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TraceFunctionTypes {
    /// Index into the frame's `names`.
    pub name: u32,
    /// One set per argument position, up to the last position any call passed.
    pub arguments: Vec<TraceTypeSet>,
    /// What the function returned; empty when every call threw.
    pub returns: TraceTypeSet,
}

/// The kinds of value seen at one argument position or as a return value.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct TraceTypeSet {
    /// Kinds seen, each once.
    pub kinds: Vec<TraceValueKind>,
    /// Classes of the objects seen, in the order first seen.
    pub classes: Vec<String>,
    /// Whether more classes were seen than a position keeps.
    pub overflowed: bool,
}

/// A kind of PHP value.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TraceValueKind {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool,
    /// An integer.
    Int,
    /// A float.
    Float,
    /// A string.
    String,
    /// An array.
    Array,
    /// An object.
    Object,
    /// A resource.
    Resource,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
/// Stable reason a worker cleared and disarmed a refused trace selection.
pub enum TraceSelectionRefusal {
    /// The PHP engine started without registering the function observer.
    ObserverNotRegistered,
    /// One selection pattern was rejected by the engine.
    InvalidPattern {
        /// Rejected pattern.
        pattern: String,
    },
    /// One pattern list exceeded the engine's fixed capacity.
    TooManyPatterns {
        /// Maximum patterns accepted per list.
        maximum: u32,
    },
    /// The engine could not accept the selection for another typed reason.
    EngineUnavailable {
        /// Diagnostic detail from the engine boundary.
        detail: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
/// Worker-to-parent response frame.
pub enum WorkerResponseFrame {
    /// Reports that the worker cleared and disarmed a refused trace selection.
    ///
    /// This belongs to the first request boundary that attempted the pending
    /// selection. It precedes that request's response frames and does not
    /// change the response lifecycle.
    TraceSelectionRefused {
        /// Request whose boundary attempted the selection.
        request_id: u64,
        /// Worker generation refusing the selection.
        identity: WorkerIdentity,
        /// Selection revision that was refused.
        revision: u64,
        /// Stable refusal classification.
        refusal: TraceSelectionRefusal,
    },
    /// Carries the request's function-call tree.
    ///
    /// Ordered after the response frames and before `RequestDone`, so a host
    /// that renders it has already finished with the response.
    Trace {
        /// Request owning the trace.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Distinct function names, indexed by each node's `name`.
        names: Vec<String>,
        /// Recorded calls, in call order. A node's parent precedes it.
        nodes: Vec<WorkerTraceNode>,
        /// Calls the tracer could not record, plus any trimmed to fit
        /// the worker's trace-node bound. Zero means the tree is complete.
        dropped: u64,
        /// Unix time in nanoseconds the nodes' `started_ns` count from; zero
        /// when the worker's wall clock was unavailable.
        started_unix_ns: u64,
        /// Argument and return types per function, when the selection
        /// captures them.
        types: Vec<TraceFunctionTypes>,
    },
    /// Starts an HTTP response.
    Head {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// HTTP response status code.
        status: u16,
        /// Ordered HTTP response headers, each value the bytes PHP sent.
        #[serde(with = "crate::header_values")]
        headers: Vec<(String, Vec<u8>)>,
    },
    /// Carries one response-body chunk.
    Body {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Response-body bytes, sent after the JSON.
        #[serde(skip)]
        bytes: Vec<u8>,
    },
    /// Preserves one semantic response flush barrier.
    Flush {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
    },
    /// Marks the end of HTTP response delivery.
    ResponseEnd {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
    },
    /// A router declined the request before any response began: the host
    /// responds itself (php's development server serves the file). Ends
    /// response delivery like [`ResponseEnd`](Self::ResponseEnd).
    RouterDeclined {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
    },
    /// Stops response delivery before normal response completion.
    ResponseAbort {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Reason response delivery stopped.
        reason: WorkerAbortReason,
    },
    /// Asks the host for something on behalf of a native function that is
    /// blocked inside the request.
    ///
    /// Not part of the response lifecycle: it may fall between any two response
    /// frames of its request before `RequestDone` and does not advance the
    /// sequence. The host responds with one [`WorkerInputFrame::HostReply`].
    HostRequest {
        /// Request whose native function is asking.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Chosen by the worker and echoed by the reply.
        ///
        /// At most [`MAX_HOST_CALL_ID`](crate::MAX_HOST_CALL_ID), 48 bits, so a
        /// worker can hand it to PHP as an integer that survives a JSON round
        /// trip.
        call_id: u64,
        /// What the native function asks the host to do.
        ///
        /// Named `request` on the wire because the frame's own `kind` tag
        /// already occupies that key.
        request: HostRequestKind,
    },
    /// Asks the host to run the handler registered under `name` on behalf of a
    /// native function that is blocked inside the request.
    ///
    /// Outside the response lifecycle, as [`HostRequest`](Self::HostRequest)
    /// is. The host responds with one [`WorkerInputFrame::HostCallReply`].
    HostCall {
        /// Request whose native function is calling.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Chosen by the worker and echoed by the reply, from the counter
        /// [`HostRequest`](Self::HostRequest) uses.
        call_id: u64,
        /// The handler's registered name.
        name: String,
        /// The bytes the handler receives, sent after the JSON.
        #[serde(skip)]
        payload: Vec<u8>,
        /// How long the worker waits for the reply, in milliseconds.
        wait_ms: u64,
    },
    /// Marks completion of post-response request cleanup.
    RequestDone {
        /// Request owning the response.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Serializable execution outcome produced after PHP cleanup.
        report: WorkerExecutionReport,
    },
    /// Reports that every PHP child the worker starts ahead of requests has
    /// booted.
    ChildrenReady {
        /// Worker generation whose children are ready.
        identity: WorkerIdentity,
        /// How many children it holds.
        count: u32,
    },
}

impl FrameBytes for WorkerResponseFrame {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Body { bytes, .. } | Self::HostCall { payload: bytes, .. } => bytes,
            Self::TraceSelectionRefused { .. }
            | Self::Head { .. }
            | Self::Flush { .. }
            | Self::ResponseEnd { .. }
            | Self::RouterDeclined { .. }
            | Self::ResponseAbort { .. }
            | Self::Trace { .. }
            | Self::HostRequest { .. }
            | Self::RequestDone { .. }
            | Self::ChildrenReady { .. } => &[],
        }
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Body { bytes, .. } | Self::HostCall { payload: bytes, .. } => Some(bytes),
            Self::TraceSelectionRefused { .. }
            | Self::Head { .. }
            | Self::Flush { .. }
            | Self::ResponseEnd { .. }
            | Self::RouterDeclined { .. }
            | Self::ResponseAbort { .. }
            | Self::Trace { .. }
            | Self::HostRequest { .. }
            | Self::RequestDone { .. }
            | Self::ChildrenReady { .. } => None,
        }
    }
}

impl WorkerResponseFrame {
    /// Returns the request identifier carried by the frame, or `None` for
    /// [`ChildrenReady`](Self::ChildrenReady), which belongs to the worker.
    pub fn request_id(&self) -> Option<u64> {
        match self {
            Self::TraceSelectionRefused { request_id, .. }
            | Self::Head { request_id, .. }
            | Self::Body { request_id, .. }
            | Self::Flush { request_id, .. }
            | Self::ResponseEnd { request_id, .. }
            | Self::RouterDeclined { request_id, .. }
            | Self::ResponseAbort { request_id, .. }
            | Self::Trace { request_id, .. }
            | Self::HostRequest { request_id, .. }
            | Self::HostCall { request_id, .. }
            | Self::RequestDone { request_id, .. } => Some(*request_id),
            Self::ChildrenReady { .. } => None,
        }
    }

    /// Returns the exact worker identity carried by the frame.
    pub fn identity(&self) -> WorkerIdentity {
        match self {
            Self::TraceSelectionRefused { identity, .. }
            | Self::Head { identity, .. }
            | Self::Body { identity, .. }
            | Self::Flush { identity, .. }
            | Self::ResponseEnd { identity, .. }
            | Self::RouterDeclined { identity, .. }
            | Self::ResponseAbort { identity, .. }
            | Self::Trace { identity, .. }
            | Self::HostRequest { identity, .. }
            | Self::HostCall { identity, .. }
            | Self::RequestDone { identity, .. }
            | Self::ChildrenReady { identity, .. } => *identity,
        }
    }

    /// Returns the stable wire name for the frame kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::TraceSelectionRefused { .. } => "trace_selection_refused",
            Self::Head { .. } => "head",
            Self::Body { .. } => "body",
            Self::Flush { .. } => "flush",
            Self::ResponseEnd { .. } => "response_end",
            Self::RouterDeclined { .. } => "router_declined",
            Self::ResponseAbort { .. } => "response_abort",
            Self::Trace { .. } => "trace",
            Self::HostRequest { .. } => "host_request",
            Self::HostCall { .. } => "host_call",
            Self::RequestDone { .. } => "request_done",
            Self::ChildrenReady { .. } => "children_ready",
        }
    }
}

#[derive(Debug)]
/// Framing, serialization, identity, or response-sequence failure.
#[non_exhaustive]
pub enum ProtocolError {
    /// The underlying byte stream failed.
    Io(io::Error),
    /// A frame did not contain valid protocol JSON.
    Json(serde_json::Error),
    /// A frame exceeded the configured transport bound.
    FrameTooLarge {
        /// Frame length, its JSON and its bytes together.
        length: usize,
        /// Maximum accepted frame length.
        limit: usize,
    },
    /// A frame has bytes after its JSON, and its kind has no field for them.
    UnexpectedBytes {
        /// How many bytes follow the JSON.
        length: usize,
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
    /// A trace-selection result belongs to a different selection revision.
    TraceSelectionRevision {
        /// Most recent selection sent to the worker.
        expected: u64,
        /// Selection revision carried by the result.
        actual: u64,
    },
    /// A response frame violated lifecycle ordering.
    FrameOrder {
        /// Frame kind valid at the current phase.
        expected: &'static str,
        /// Received frame kind.
        actual: &'static str,
    },
    /// A handshake field is longer than the protocol allows.
    FieldTooLong {
        /// Wire name of the field.
        field: &'static str,
        /// Length the peer sent, in bytes.
        length: usize,
        /// Longest length accepted, in bytes.
        limit: usize,
    },
    /// A host request carries a call id no worker issues.
    ///
    /// Call ids count up from 1 and never pass
    /// [`MAX_HOST_CALL_ID`](crate::MAX_HOST_CALL_ID).
    HostCallId {
        /// The call id the frame carried.
        call_id: u64,
    },
    /// A host call payload is longer than
    /// [`HOST_CALL_PAYLOAD_LIMIT`](crate::HOST_CALL_PAYLOAD_LIMIT).
    PayloadTooLarge {
        /// Payload length, in bytes.
        length: usize,
        /// Longest payload accepted, in bytes.
        limit: usize,
    },
    /// The peer sent a frame kind this side does not implement.
    ///
    /// Distinct from [`ProtocolError::FrameOrder`]: the frame is well-formed
    /// and would be valid on a peer that implements it, so the fault is the
    /// sender's assumption about what this side supports, not its sequencing.
    UnsupportedFrame {
        /// Stable wire name of the refused frame kind.
        kind: &'static str,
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
            Self::UnexpectedBytes { length } => write!(
                formatter,
                "worker frame has {length} unexpected trailing bytes"
            ),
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
            Self::TraceSelectionRevision { expected, actual } => write!(
                formatter,
                "trace-selection revision {actual} does not match current revision {expected}"
            ),
            Self::FrameOrder { expected, actual } => {
                write!(
                    formatter,
                    "response frame {actual} arrived while expecting {expected}"
                )
            }
            Self::FieldTooLong {
                field,
                length,
                limit,
            } => write!(
                formatter,
                "worker handshake field {field} is {length} bytes; the limit is {limit}"
            ),
            Self::HostCallId { call_id } => write!(
                formatter,
                "host request call id {call_id} is outside 1..={}",
                crate::MAX_HOST_CALL_ID
            ),
            Self::PayloadTooLarge { length, limit } => write!(
                formatter,
                "host call payload is {length} bytes; the limit is {limit}"
            ),
            Self::UnsupportedFrame { kind } => {
                write!(formatter, "frame kind {kind} is not supported by this peer")
            }
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => error.source(),
            Self::Json(error) => error.source(),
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

/// The two lengths at the start of every frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLengths {
    /// Length of the JSON.
    pub json: usize,
    /// Length of the bytes after it.
    pub bytes: usize,
}

impl FrameLengths {
    /// How many bytes both lengths take on the wire.
    pub const SIZE: usize = 8;

    /// Reads both lengths from the start of a frame.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::FrameTooLarge`] when the two together exceed `limit`.
    pub fn decode(start: [u8; Self::SIZE], limit: usize) -> Result<Self, ProtocolError> {
        let [a, b, c, d, e, f, g, h] = start;
        let lengths = Self {
            json: u32::from_be_bytes([a, b, c, d]) as usize,
            bytes: u32::from_be_bytes([e, f, g, h]) as usize,
        };
        let length = lengths.json.saturating_add(lengths.bytes);

        if length > limit {
            return Err(ProtocolError::FrameTooLarge { length, limit });
        }

        Ok(lengths)
    }
}

/// Encodes what one frame has before its bytes: both lengths and `value` as
/// JSON. The caller writes `bytes` more bytes right after it.
///
/// # Errors
///
/// - [`ProtocolError::Json`] — the value failed JSON serialization.
/// - [`ProtocolError::FrameTooLarge`] — the JSON and `bytes` together exceed
///   `limit`.
pub fn encode_frame_start<T: Serialize>(
    value: &T,
    bytes: usize,
    limit: usize,
) -> Result<Vec<u8>, ProtocolError> {
    let mut start = vec![0_u8; FrameLengths::SIZE];
    serde_json::to_writer(&mut start, value)?;
    let json = start.len() - FrameLengths::SIZE;
    let length = json.saturating_add(bytes);

    if length > limit {
        return Err(ProtocolError::FrameTooLarge { length, limit });
    }

    start[..4].copy_from_slice(&(json as u32).to_be_bytes());
    start[4..8].copy_from_slice(&(bytes as u32).to_be_bytes());

    Ok(start)
}

/// Writes one frame and flushes the stream.
///
/// The JSON and the bytes are two writes, so a writer that several threads
/// share must be locked for the whole call.
///
/// # Errors
///
/// - [`ProtocolError::Json`] — the value failed JSON serialization.
/// - [`ProtocolError::FrameTooLarge`] — the frame exceeds
///   [`DEFAULT_FRAME_LIMIT`].
/// - [`ProtocolError::Io`] — writing or flushing the stream failed.
pub fn write_frame<T: Serialize + FrameBytes>(
    writer: &mut impl Write,
    value: &T,
) -> Result<(), ProtocolError> {
    let bytes = value.bytes();
    let start = encode_frame_start(value, bytes.len(), DEFAULT_FRAME_LIMIT)?;

    writer.write_all(&start)?;
    writer.write_all(bytes)?;
    writer.flush()?;

    Ok(())
}

/// Puts a frame together from the JSON and the bytes that were read.
///
/// # Errors
///
/// - [`ProtocolError::Json`] — `json` is not valid protocol JSON.
/// - [`ProtocolError::UnexpectedBytes`] — the message has no field for `bytes`.
pub fn decode_frame<T: DeserializeOwned + FrameBytes>(
    json: &[u8],
    bytes: Vec<u8>,
) -> Result<T, ProtocolError> {
    let mut frame: T = serde_json::from_slice(json)?;

    match frame.bytes_mut() {
        Some(field) => *field = bytes,
        None if bytes.is_empty() => {}
        None => {
            return Err(ProtocolError::UnexpectedBytes {
                length: bytes.len(),
            });
        }
    }

    Ok(frame)
}

/// Reads one frame, returning `None` only on clean EOF.
///
/// # Errors
///
/// - [`ProtocolError::Io`] — the stream failed, or ended inside a frame
///   (`UnexpectedEof`).
/// - [`ProtocolError::FrameTooLarge`] — the two lengths together exceed
///   [`DEFAULT_FRAME_LIMIT`].
/// - [`ProtocolError::Json`] — the frame's JSON is not valid protocol JSON.
/// - [`ProtocolError::UnexpectedBytes`] — the message has no field for the
///   frame's bytes.
pub fn read_frame<T: DeserializeOwned + FrameBytes>(
    reader: &mut impl Read,
) -> Result<Option<T>, ProtocolError> {
    let Some(start) = read_start(reader)? else {
        return Ok(None);
    };
    let lengths = FrameLengths::decode(start, DEFAULT_FRAME_LIMIT)?;

    let mut json = vec![0_u8; lengths.json];
    reader.read_exact(&mut json)?;

    let mut bytes = vec![0_u8; lengths.bytes];
    reader.read_exact(&mut bytes)?;

    decode_frame(&json, bytes).map(Some)
}

/// Reads the `N` bytes a message starts with, or `None` when the stream ended
/// before the first of them.
fn read_start<const N: usize>(reader: &mut impl Read) -> Result<Option<[u8; N]>, ProtocolError> {
    let mut start = [0_u8; N];

    if reader.read(&mut start[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut start[1..])?;

    Ok(Some(start))
}

#[derive(Deserialize)]
struct ProtocolHeader {
    protocol: u32,
}

/// Decodes the JSON of a handshake message after checking its `protocol` field
/// equals [`PROTOCOL_VERSION`].
///
/// Checking `protocol` before deserializing `T` ensures a peer from another
/// protocol version fails with [`ProtocolError::Version`] even when required
/// fields differ.
///
/// # Errors
///
/// - [`ProtocolError::Json`] — `json` is not valid JSON or lacks a numeric
///   `protocol` field.
/// - [`ProtocolError::Version`] — `protocol` does not equal
///   [`PROTOCOL_VERSION`].
pub fn decode_versioned_frame<T: DeserializeOwned>(json: &[u8]) -> Result<T, ProtocolError> {
    let header: ProtocolHeader = serde_json::from_slice(json)?;
    if header.protocol != PROTOCOL_VERSION {
        return Err(ProtocolError::Version {
            expected: PROTOCOL_VERSION,
            actual: header.protocol,
        });
    }
    Ok(serde_json::from_slice(json)?)
}

/// Writes one handshake message in the layout every protocol version reads: a
/// 4-byte length, then JSON.
///
/// # Errors
///
/// - [`ProtocolError::Json`] — the value failed JSON serialization.
/// - [`ProtocolError::FrameTooLarge`] — the JSON exceeds
///   [`DEFAULT_FRAME_LIMIT`].
/// - [`ProtocolError::Io`] — writing or flushing the stream failed.
pub fn write_versioned_frame<T: Serialize>(
    writer: &mut impl Write,
    value: &T,
) -> Result<(), ProtocolError> {
    let mut message = vec![0_u8; 4];
    serde_json::to_writer(&mut message, value)?;
    let length = message.len() - 4;

    if length > DEFAULT_FRAME_LIMIT {
        return Err(ProtocolError::FrameTooLarge {
            length,
            limit: DEFAULT_FRAME_LIMIT,
        });
    }

    message[..4].copy_from_slice(&(length as u32).to_be_bytes());
    writer.write_all(&message)?;
    writer.flush()?;

    Ok(())
}

/// Reads one handshake message bounded by [`DEFAULT_FRAME_LIMIT`], checking
/// `protocol` before decoding `T`. Returns `None` only on clean EOF.
///
/// # Errors
///
/// - [`ProtocolError::Io`] — the stream failed, or ended inside a message
///   (`UnexpectedEof`).
/// - [`ProtocolError::FrameTooLarge`] — the length exceeds
///   [`DEFAULT_FRAME_LIMIT`].
/// - [`ProtocolError::Json`] — the message is not valid JSON or lacks a
///   numeric `protocol` field.
/// - [`ProtocolError::Version`] — `protocol` does not equal
///   [`PROTOCOL_VERSION`].
pub fn read_versioned_frame<T: DeserializeOwned>(
    reader: &mut impl Read,
) -> Result<Option<T>, ProtocolError> {
    let Some(start) = read_start(reader)? else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(start) as usize;

    if length > DEFAULT_FRAME_LIMIT {
        return Err(ProtocolError::FrameTooLarge {
            length,
            limit: DEFAULT_FRAME_LIMIT,
        });
    }

    let mut json = vec![0_u8; length];
    reader.read_exact(&mut json)?;

    decode_versioned_frame(&json).map(Some)
}

#[cfg(test)]
mod trace_frame_tests {
    use super::*;

    fn identity() -> WorkerIdentity {
        WorkerIdentity::new(
            1,
            NonZeroU64::new(1).expect("generation"),
            NonZeroU32::new(77).expect("pid"),
        )
    }

    fn frame(nodes: Vec<WorkerTraceNode>, names: Vec<String>, dropped: u64) -> WorkerResponseFrame {
        WorkerResponseFrame::Trace {
            request_id: 9,
            identity: identity(),
            names,
            nodes,
            dropped,
            started_unix_ns: 1_765_000_000_000_000_000,
            types: Vec::new(),
        }
    }

    /// The frame survives the wire with its structure intact.
    #[test]
    fn a_trace_frame_round_trips() {
        let original = frame(
            vec![
                WorkerTraceNode {
                    parent: None,
                    name: 0,
                    elapsed_ns: 900,
                    depth: 0,
                    started_ns: 0,
                },
                WorkerTraceNode {
                    parent: Some(0),
                    name: 1,
                    elapsed_ns: 400,
                    depth: 1,
                    started_ns: 100,
                },
                WorkerTraceNode {
                    parent: Some(0),
                    name: 1,
                    elapsed_ns: 100,
                    depth: 1,
                    started_ns: 600,
                },
            ],
            vec![
                "App\\Outer::handle".to_string(),
                "App\\Inner::leaf".to_string(),
            ],
            0,
        );

        let encoded = serde_json::to_vec(&original).expect("encode");
        let decoded: WorkerResponseFrame = serde_json::from_slice(&encoded).expect("decode");

        assert_eq!(decoded.request_id(), Some(9));
        assert_eq!(decoded.identity(), identity());
        assert_eq!(decoded.kind(), "trace");

        let WorkerResponseFrame::Trace {
            names,
            nodes,
            dropped,
            started_unix_ns,
            ..
        } = decoded
        else {
            panic!("decoded to the wrong variant");
        };
        assert_eq!(dropped, 0);
        assert_eq!(
            names.len(),
            2,
            "the name table must not be expanded per node"
        );
        assert_eq!(nodes.len(), 3);
        assert_eq!(
            nodes[1].name, nodes[2].name,
            "siblings share one name entry"
        );
        assert_eq!(nodes[1].parent, Some(0));
        assert_eq!(
            nodes.iter().map(|node| node.started_ns).collect::<Vec<_>>(),
            [0, 100, 600]
        );
        assert_eq!(started_unix_ns, 1_765_000_000_000_000_000);
    }

    #[test]
    fn a_type_profile_round_trips_with_its_trace() {
        let WorkerResponseFrame::Trace {
            names,
            nodes,
            dropped,
            ..
        } = frame(Vec::new(), vec!["App\\total".to_string()], 0)
        else {
            unreachable!("frame builds a trace");
        };
        let types = vec![TraceFunctionTypes {
            name: 0,
            arguments: vec![TraceTypeSet {
                kinds: vec![TraceValueKind::Object],
                classes: vec!["App\\Invoice".to_string()],
                overflowed: false,
            }],
            returns: TraceTypeSet {
                kinds: vec![TraceValueKind::Int, TraceValueKind::Null],
                ..TraceTypeSet::default()
            },
        }];
        let original = WorkerResponseFrame::Trace {
            request_id: 9,
            identity: identity(),
            names,
            nodes,
            dropped,
            started_unix_ns: 0,
            types: types.clone(),
        };

        let encoded = serde_json::to_vec(&original).expect("encode");
        let WorkerResponseFrame::Trace { types: decoded, .. } =
            serde_json::from_slice(&encoded).expect("decode")
        else {
            panic!("decoded to the wrong variant");
        };

        assert_eq!(decoded, types);
        assert!(
            String::from_utf8(encoded)
                .expect("utf8")
                .contains(r#""kinds":["int","null"]"#)
        );
    }

    /// Deduplication is the point: a repeated name costs one table entry, not
    /// one copy per node.
    #[test]
    fn the_name_table_is_shared_across_nodes() {
        const NAME: &str = "App\\Persistence\\Query\\Builder::where";

        let shared = frame(
            (0..1_000)
                .map(|_| WorkerTraceNode {
                    parent: Some(0),
                    name: 0,
                    elapsed_ns: 1,
                    depth: 1,
                    started_ns: 0,
                })
                .collect(),
            vec![NAME.to_string()],
            0,
        );
        let encoded =
            String::from_utf8(serde_json::to_vec(&shared).expect("encode")).expect("utf8");

        // The direct property, independent of how much the node encoding
        // happens to cost: the text appears once however many nodes use it.
        assert_eq!(
            encoded.matches("Builder::where").count(),
            1,
            "the name was repeated per node instead of shared"
        );

        // At 1,000 nodes sharing saves about half the frame.
        let inlined = serde_json::to_vec(&frame(
            (0..1_000)
                .map(|index| WorkerTraceNode {
                    parent: Some(0),
                    name: index,
                    elapsed_ns: 1,
                    depth: 1,
                    started_ns: 0,
                })
                .collect(),
            (0..1_000).map(|_| NAME.to_string()).collect(),
            0,
        ))
        .expect("encode");

        assert!(
            encoded.len() < inlined.len() * 2 / 3,
            "sharing saved too little to justify the indirection: {} vs {}",
            encoded.len(),
            inlined.len()
        );
    }

    /// `ConfigureTrace` is worker-scoped, so it has no request to name.
    #[test]
    fn configure_carries_no_request_id() {
        let configure = WorkerInputFrame::<()>::ConfigureTrace {
            revision: 3,
            identity: identity(),
            include: vec!["App\\*".to_string()],
            exclude: Vec::new(),
            capture_types: false,
        };

        assert_eq!(configure.request_id(), None);
        assert_eq!(configure.identity(), identity());

        let encoded = serde_json::to_vec(&configure).expect("encode");
        let decoded: WorkerInputFrame<()> = serde_json::from_slice(&encoded).expect("decode");
        assert_eq!(decoded.request_id(), None);
    }

    #[test]
    fn a_report_of_prespawned_children_names_no_request() {
        let report = WorkerResponseFrame::ChildrenReady {
            identity: identity(),
            count: 3,
        };
        let encoded = serde_json::to_value(&report).expect("encode");

        assert_eq!(
            encoded,
            serde_json::json!({
                "kind": "children_ready",
                "identity": {"slot_id": 1, "generation": 1, "pid": 77},
                "count": 3,
            })
        );
        let decoded: WorkerResponseFrame = serde_json::from_value(encoded).expect("decode");
        assert_eq!(decoded.request_id(), None);
        assert_eq!(decoded.identity(), identity());
        assert_eq!(decoded.kind(), "children_ready");
    }

    #[test]
    fn trace_selection_refusal_round_trips_with_request_identity() {
        let refusal = WorkerResponseFrame::TraceSelectionRefused {
            request_id: 41,
            identity: identity(),
            revision: 7,
            refusal: TraceSelectionRefusal::ObserverNotRegistered,
        };
        let encoded = serde_json::to_vec(&refusal).expect("encode");
        let decoded: WorkerResponseFrame = serde_json::from_slice(&encoded).expect("decode");

        assert_eq!(decoded.request_id(), Some(41));
        assert_eq!(decoded.identity(), identity());
        assert_eq!(decoded.kind(), "trace_selection_refused");
        assert!(matches!(
            decoded,
            WorkerResponseFrame::TraceSelectionRefused {
                revision: 7,
                refusal: TraceSelectionRefusal::ObserverNotRegistered,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> WorkerIdentity {
        WorkerIdentity::new(
            2,
            NonZeroU64::new(5).expect("generation"),
            NonZeroU32::new(77).expect("pid"),
        )
    }

    #[test]
    fn a_cause_is_in_the_text_and_not_the_source() {
        let json = || serde_json::from_str::<u32>("{").expect_err("incomplete JSON");
        let errors = [
            (
                ProtocolError::Io(io::Error::other("the pipe broke")),
                "the pipe broke".to_owned(),
            ),
            (ProtocolError::Json(json()), json().to_string()),
        ];

        for (error, cause) in errors {
            assert!(
                error.to_string().ends_with(&format!(": {cause}")),
                "{error}"
            );
            assert!(std::error::Error::source(&error).is_none(), "{error}");
        }
    }

    fn body(bytes: &[u8]) -> WorkerResponseFrame {
        WorkerResponseFrame::Body {
            request_id: 9,
            identity: identity(),
            bytes: bytes.to_vec(),
        }
    }

    fn written<T: Serialize + FrameBytes>(frame: &T) -> Vec<u8> {
        let mut wire = Vec::new();
        write_frame(&mut wire, frame).expect("write frame");

        wire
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
            runtime: WorkerRuntimeIdentity::try_new("sha256:test", "8.5.0", Vec::new())
                .expect("valid runtime identity"),
            extension_fingerprint: String::new(),
        };

        assert!(
            ready
                .ensure_valid(
                    1,
                    NonZeroU64::new(3).expect("generation"),
                    NonZeroU32::new(42).expect("pid"),
                )
                .is_ok()
        );
        assert!(matches!(
            ready.ensure_valid(
                1,
                NonZeroU64::new(4).expect("generation"),
                NonZeroU32::new(42).expect("pid"),
            ),
            Err(ProtocolError::WorkerIdentity { .. })
        ));
    }

    fn ready(protocol: u32, extension_fingerprint: &str) -> WorkerReady {
        WorkerReady {
            protocol,
            identity: WorkerIdentity::new(
                1,
                NonZeroU64::new(3).expect("generation"),
                NonZeroU32::new(42).expect("pid"),
            ),
            runtime: WorkerRuntimeIdentity::try_new("sha256:test", "8.5.0", Vec::new())
                .expect("valid runtime identity"),
            extension_fingerprint: extension_fingerprint.to_string(),
        }
    }

    fn validate_ready(ready: &WorkerReady) -> Result<WorkerIdentity, ProtocolError> {
        ready.ensure_valid(
            1,
            NonZeroU64::new(3).expect("generation"),
            NonZeroU32::new(42).expect("pid"),
        )
    }

    #[test]
    fn template_frames_are_tagged_by_kind() {
        let fork = TemplateCommand::Fork {
            slot_id: 2,
            generation: NonZeroU64::new(5).expect("generation"),
        };
        let exited = TemplateEvent::Exited {
            pid: NonZeroU32::new(77).expect("pid"),
            status: 9,
        };

        assert_eq!(
            serde_json::to_value(fork).expect("encode fork"),
            serde_json::json!({"kind": "fork", "slot_id": 2, "generation": 5})
        );
        assert_eq!(
            serde_json::to_value(&exited).expect("encode exit"),
            serde_json::json!({"kind": "exited", "pid": 77, "status": 9})
        );
    }

    #[test]
    fn the_version_and_the_worker_token_move_together() {
        assert_eq!(PROTOCOL_VERSION, 12);
        assert_eq!(WORKER_TOKEN, "worker-v12");
        assert_eq!(WORKER_TOKEN, format!("worker-v{PROTOCOL_VERSION}"));
    }

    /// A worker built before host calls cannot reach `UnsupportedFrame` in the
    /// middle of a request: its handshake is refused first.
    #[test]
    fn a_ready_from_the_previous_protocol_is_refused_by_version() {
        for protocol in [6, 11] {
            assert!(matches!(
                validate_ready(&ready(protocol, "")),
                Err(ProtocolError::Version {
                    expected: 12,
                    actual,
                }) if actual == protocol
            ));
        }
        assert!(validate_ready(&ready(PROTOCOL_VERSION, "")).is_ok());
    }

    /// A worker on another protocol version writes a handshake without
    /// `extension_fingerprint`. Version-first decoding rejects it by version
    /// before checking the handshake fields.
    #[test]
    fn a_v6_ready_payload_is_refused_by_version() {
        let v6 = serde_json::json!({
            "protocol": 6,
            "identity": {"slot_id": 1, "generation": 3, "pid": 42},
            "runtime": {
                "fingerprint": "sha256:test",
                "php_version": "8.5.0",
                "extensions": [],
            },
        });
        let bytes = serde_json::to_vec(&v6).expect("encode v6 handshake");

        assert!(matches!(
            decode_versioned_frame::<WorkerReady>(&bytes),
            Err(ProtocolError::Version {
                expected: 12,
                actual: 6,
            })
        ));
    }

    #[test]
    fn a_fingerprint_over_the_cap_is_refused_and_one_at_the_cap_is_accepted() {
        let at_cap = "x".repeat(MAX_EXTENSION_FINGERPRINT_LEN);
        let over_cap = "x".repeat(MAX_EXTENSION_FINGERPRINT_LEN + 1);

        assert!(validate_ready(&ready(PROTOCOL_VERSION, &at_cap)).is_ok());

        let error = validate_ready(&ready(PROTOCOL_VERSION, &over_cap))
            .expect_err("a fingerprint over the cap is refused");

        assert!(matches!(
            error,
            ProtocolError::FieldTooLong {
                field: "extension_fingerprint",
                length: 4097,
                limit: 4096,
            }
        ));
        assert_eq!(
            error.to_string(),
            "worker handshake field extension_fingerprint is 4097 bytes; the limit is 4096"
        );
    }

    /// The version check comes first, so a worker on another protocol version
    /// is reported as one whatever its fingerprint holds.
    #[test]
    fn the_version_is_refused_before_the_fingerprint_is_measured() {
        let over_cap = "x".repeat(MAX_EXTENSION_FINGERPRINT_LEN + 1);

        assert!(matches!(
            validate_ready(&ready(6, &over_cap)),
            Err(ProtocolError::Version { .. })
        ));
    }

    #[test]
    fn a_host_call_id_error_names_the_valid_range() {
        assert_eq!(
            ProtocolError::HostCallId { call_id: 0 }.to_string(),
            "host request call id 0 is outside 1..=281474976710655"
        );
    }

    #[test]
    fn the_limit_counts_the_json_and_the_bytes() {
        let value = serde_json::json!({"kind": "flush"});
        let length = 16 + 7;

        assert_eq!(
            encode_frame_start(&value, 7, length).expect("at the limit"),
            [&[0, 0, 0, 16, 0, 0, 0, 7], &br#"{"kind":"flush"}"#[..]].concat()
        );
        assert!(matches!(
            encode_frame_start(&value, 7, length - 1),
            Err(ProtocolError::FrameTooLarge {
                length: 23,
                limit: 22
            })
        ));
        assert_eq!(
            FrameLengths::decode([0, 0, 0, 16, 0, 0, 0, 7], length).expect("at the limit"),
            FrameLengths { json: 16, bytes: 7 }
        );
        assert!(matches!(
            FrameLengths::decode([0, 0, 0, 16, 0, 0, 0, 7], length - 1),
            Err(ProtocolError::FrameTooLarge {
                length: 23,
                limit: 22
            })
        ));
    }

    /// The longest request envelope counts against the limit, so a request the
    /// check accepts always fits its frame.
    #[test]
    fn a_request_is_measured_with_its_body_and_the_longest_envelope() {
        struct Upload(Vec<u8>);

        impl Serialize for Upload {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str("upload")
            }
        }

        impl FrameBytes for Upload {
            fn bytes(&self) -> &[u8] {
                &self.0
            }
        }

        let upload = Upload(vec![u8::MAX; 1_000]);
        let envelope = serde_json::to_vec(&WorkerInputFrame::request(
            u64::MAX,
            WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX),
            Some(Duration::from_nanos(u64::MAX)),
            &upload,
        ))
        .expect("encode request")
        .len();

        assert!(ensure_worker_request_size_with_limit(&upload, envelope + 1_000).is_ok());
        assert!(matches!(
            ensure_worker_request_size_with_limit(&upload, envelope + 999),
            Err(ProtocolError::FrameTooLarge { length, .. }) if length == envelope + 1_000
        ));
    }

    /// Protocol 11 reads and writes every message this way: one length, then
    /// JSON.
    #[test]
    fn a_peer_on_version_11_and_this_one_read_each_others_version() {
        for (name, json) in [
            (
                "worker init",
                r#"{"protocol":11,"slot_id":0,"generation":1,"payload":null}"#,
            ),
            ("template init", r#"{"protocol":11,"payload":null}"#),
            (
                "worker ready",
                r#"{"protocol":11,"identity":{"slot_id":0,"generation":1,"pid":7}}"#,
            ),
            (
                "template ready",
                r#"{"kind":"ready","protocol":11,"pid":7}"#,
            ),
        ] {
            let message = [&(json.len() as u32).to_be_bytes()[..], json.as_bytes()].concat();

            assert!(
                matches!(
                    read_versioned_frame::<serde_json::Value>(&mut message.as_slice()),
                    Err(ProtocolError::Version {
                        expected: 12,
                        actual: 11
                    })
                ),
                "{name}"
            );
        }

        let mut message = Vec::new();
        write_versioned_frame(&mut message, &TemplateInit::new("app")).expect("write init");
        let (length, json) = message.split_first_chunk().expect("a length");

        assert_eq!(u32::from_be_bytes(*length) as usize, json.len());
        assert_eq!(json, br#"{"protocol":12,"payload":"app"}"#);
    }

    #[test]
    fn the_extension_fingerprint_survives_the_wire_untouched() {
        for fingerprint in ["", "host-control@1;metrics@0.3.1"] {
            let mut bytes = Vec::new();

            write_versioned_frame(&mut bytes, &ready(PROTOCOL_VERSION, fingerprint))
                .expect("write ready");

            let decoded = read_versioned_frame::<WorkerReady>(&mut bytes.as_slice())
                .expect("read ready")
                .expect("ready frame");

            assert_eq!(decoded.extension_fingerprint, fingerprint);
            assert!(validate_ready(&decoded).is_ok());
        }

        assert_eq!(
            serde_json::to_value(ready(PROTOCOL_VERSION, "a@1")).expect("encode ready"),
            serde_json::json!({
                "protocol": 12,
                "identity": {"slot_id": 1, "generation": 3, "pid": 42},
                "runtime": {
                    "fingerprint": "sha256:test",
                    "php_version": "8.5.0",
                    "extensions": [],
                },
                "extension_fingerprint": "a@1",
            })
        );
    }

    #[test]
    fn a_host_request_frame_has_a_fixed_wire_shape() {
        let frame = WorkerResponseFrame::HostRequest {
            request_id: 9,
            identity: identity(),
            call_id: 41,
            request: HostRequestKind::RecycleWorker,
        };

        assert_eq!(
            serde_json::to_value(&frame).expect("encode request"),
            serde_json::json!({
                "kind": "host_request",
                "request_id": 9,
                "identity": {"slot_id": 2, "generation": 5, "pid": 77},
                "call_id": 41,
                "request": "recycle_worker",
            })
        );

        let mut bytes = Vec::new();

        write_frame(&mut bytes, &frame).expect("write request");

        let decoded = read_frame::<WorkerResponseFrame>(&mut bytes.as_slice())
            .expect("read request")
            .expect("request frame");

        assert_eq!(decoded.request_id(), Some(9));
        assert_eq!(decoded.identity().pid().get(), 77);
        assert_eq!(decoded.kind(), "host_request");
        assert!(matches!(
            decoded,
            WorkerResponseFrame::HostRequest {
                call_id: 41,
                request: HostRequestKind::RecycleWorker,
                ..
            }
        ));
    }

    #[test]
    fn a_host_reply_frame_has_a_fixed_wire_shape() {
        let identity = identity();
        let frame = WorkerInputFrame::<()>::host_reply(
            9,
            identity,
            41,
            HostDecision::Refused {
                reason: crate::HostRefusal::StaleIdentity,
            },
        );

        assert_eq!(
            serde_json::to_value(&frame).expect("encode reply"),
            serde_json::json!({
                "kind": "host_reply",
                "request_id": 9,
                "identity": {"slot_id": 2, "generation": 5, "pid": 77},
                "call_id": 41,
                "decision": {"outcome": "refused", "reason": "stale_identity"},
            })
        );
        assert_eq!(frame.request_id(), Some(9));
        assert_eq!(frame.identity(), identity);
        assert_eq!(frame.kind(), "host_reply");
    }

    #[test]
    fn input_frame_kinds_are_the_wire_tags() {
        let identity = identity();
        let frames = [
            WorkerInputFrame::request(9, identity, None, ()),
            WorkerInputFrame::ConfigureTrace {
                revision: 1,
                identity,
                include: Vec::new(),
                exclude: Vec::new(),
                capture_types: false,
            },
            WorkerInputFrame::control(9, identity, WorkerControlAction::HostAbort),
            WorkerInputFrame::host_reply(9, identity, 1, HostDecision::Accepted),
            WorkerInputFrame::host_call_reply(
                9,
                identity,
                1,
                HostCallResult::Ok {
                    payload: Vec::new(),
                },
            ),
        ];

        for frame in frames {
            let value = serde_json::to_value(&frame).expect("encode frame");

            assert_eq!(value["kind"], frame.kind());
        }
    }

    #[test]
    fn unsupported_frames_name_the_refused_kind() {
        let error = ProtocolError::UnsupportedFrame {
            kind: "host_request",
        };

        assert_eq!(
            error.to_string(),
            "frame kind host_request is not supported by this peer"
        );
    }

    #[test]
    fn frames_round_trip_without_losing_identity() {
        let frame = WorkerResponseFrame::ResponseEnd {
            request_id: 9,
            identity: identity(),
        };
        let mut bytes = Vec::new();

        write_frame(&mut bytes, &frame).expect("write frame");

        let decoded = read_frame::<WorkerResponseFrame>(&mut bytes.as_slice())
            .expect("read frame")
            .expect("frame");

        assert_eq!(decoded.request_id(), Some(9));
        assert_eq!(decoded.identity().pid().get(), 77);
        assert_eq!(decoded.kind(), "response_end");
    }

    #[test]
    fn input_frames_distinguish_requests_from_controls() {
        let identity = identity();
        let request = WorkerInputFrame::request(9, identity, Some(Duration::from_millis(25)), ());
        let control = WorkerInputFrame::<()>::control(9, identity, WorkerControlAction::HostAbort);
        let mut bytes = Vec::new();

        write_frame(&mut bytes, &request).expect("write request");
        write_frame(&mut bytes, &control).expect("write control");

        let mut bytes = bytes.as_slice();
        let request = read_frame::<WorkerInputFrame<()>>(&mut bytes)
            .expect("read request")
            .expect("request");
        let control = read_frame::<WorkerInputFrame<()>>(&mut bytes)
            .expect("read control")
            .expect("control");

        assert!(matches!(
            request,
            WorkerInputFrame::Request {
                request_id: 9,
                deadline_remaining_ns: Some(25_000_000),
                ..
            }
        ));
        assert!(matches!(
            control,
            WorkerInputFrame::Control {
                request_id: 9,
                action: WorkerControlAction::HostAbort,
                ..
            }
        ));
    }

    #[test]
    fn completion_report_round_trips_without_sapi_types() {
        let report = WorkerExecutionReport {
            status_code: 503,
            exit_status: 17,
            succeeded: false,
            finalized_early: true,
            aborted: true,
            client_closed: false,
            timed_out: true,
            post_finish_duration_ns: Some(42),
            abort_reason: Some(WorkerAbortReason::DeadlineExceeded),
            messages: vec![WorkerExecutionMessage {
                level: WorkerMessageLevel::Warning,
                message: "deadline reached".to_string(),
            }],
            messages_left_out: 2,
        };
        let frame = WorkerResponseFrame::RequestDone {
            request_id: 9,
            identity: identity(),
            report: report.clone(),
        };
        let mut bytes = Vec::new();

        write_frame(&mut bytes, &frame).expect("write completion");
        let decoded = read_frame::<WorkerResponseFrame>(&mut bytes.as_slice())
            .expect("read completion")
            .expect("completion");
        let WorkerResponseFrame::RequestDone {
            report: decoded, ..
        } = decoded
        else {
            panic!("completion frame changed kind");
        };

        assert_eq!(decoded, report);
    }

    #[test]
    fn a_stream_that_ends_between_messages_has_no_more() {
        assert!(matches!(
            read_frame::<WorkerResponseFrame>(&mut [].as_slice()),
            Ok(None)
        ));
        assert!(matches!(
            read_versioned_frame::<WorkerReady>(&mut [].as_slice()),
            Ok(None)
        ));
    }

    #[test]
    fn a_frame_sends_its_bytes_after_its_json() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        let json =
            br#"{"kind":"body","request_id":9,"identity":{"slot_id":2,"generation":5,"pid":77}}"#;
        let wire = written(&body(&bytes));

        assert_eq!(
            wire,
            [&[0, 0, 0, 79, 0, 0, 1, 0], &json[..], &bytes[..]].concat()
        );
        assert!(matches!(
            read_frame::<WorkerResponseFrame>(&mut wire.as_slice()).expect("read body"),
            Some(WorkerResponseFrame::Body { bytes: read, .. }) if read == bytes
        ));
    }

    #[test]
    fn a_frame_without_bytes_has_a_second_length_of_zero() {
        let json =
            br#"{"kind":"flush","request_id":9,"identity":{"slot_id":2,"generation":5,"pid":77}}"#;

        assert_eq!(
            written(&WorkerResponseFrame::Flush {
                request_id: 9,
                identity: identity(),
            }),
            [&[0, 0, 0, 80, 0, 0, 0, 0], &json[..]].concat()
        );
    }

    #[test]
    fn a_header_value_stays_readable_and_keeps_every_byte() {
        let every_byte: Vec<u8> = (0..=u8::MAX).collect();
        let head = WorkerResponseFrame::Head {
            request_id: 9,
            identity: identity(),
            status: 200,
            headers: vec![
                ("content-type".to_string(), b"text/html".to_vec()),
                ("x-name".to_string(), b"caf\xe9".to_vec()),
                ("x-bytes".to_string(), every_byte.clone()),
            ],
        };
        let json = serde_json::to_value(&head).expect("encode head");

        assert_eq!(
            json["headers"][0],
            serde_json::json!(["content-type", "text/html"])
        );
        assert_eq!(
            json["headers"][1],
            serde_json::json!(["x-name", "caf\u{e9}"])
        );
        assert!(matches!(
            read_frame(&mut written(&head).as_slice()).expect("read head"),
            Some(WorkerResponseFrame::Head { headers, .. })
                if headers[1].1 == b"caf\xe9" && headers[2].1 == every_byte
        ));

        let mut json = json;
        json["headers"][1][1] = serde_json::json!("caf\u{101}");
        let error = serde_json::from_value::<WorkerResponseFrame>(json)
            .expect_err("a character no byte stands for");
        assert_eq!(
            error.to_string(),
            "a header value has a character over U+00FF"
        );
    }

    #[test]
    fn a_frame_that_ends_early_is_an_error_at_every_byte() {
        let wire = written(&body(b"payload"));

        for cut in 1..wire.len() {
            assert!(
                matches!(
                    read_frame::<WorkerResponseFrame>(&mut &wire[..cut]),
                    Err(ProtocolError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
                ),
                "after {cut} bytes"
            );
        }
    }

    #[test]
    fn no_message_over_the_limit_is_read_or_written() {
        let over_limit = DEFAULT_FRAME_LIMIT + 1;
        let length = (over_limit as u32).to_be_bytes();
        let payload = HostCallResult::Ok {
            payload: vec![0; over_limit],
        };
        // Each number is 39 digits and a comma.
        let numbers = vec![u128::MAX; over_limit / 40 + 1];
        let mut written = Vec::new();

        for (name, result) in [
            (
                "read_versioned_frame",
                read_versioned_frame::<()>(&mut length.as_slice()).map(drop),
            ),
            (
                "read_frame",
                read_frame::<()>(&mut [length, [0; 4]].as_flattened()).map(drop),
            ),
            (
                "write_versioned_frame",
                write_versioned_frame(&mut written, &numbers),
            ),
            ("write_frame", write_frame(&mut written, &payload)),
        ] {
            assert!(
                matches!(
                    result,
                    Err(ProtocolError::FrameTooLarge {
                        limit: DEFAULT_FRAME_LIMIT,
                        ..
                    })
                ),
                "{name}: {result:?}"
            );
        }
        assert!(written.is_empty());
    }

    /// A length over the limit has nothing after it here, so reading on would
    /// report the end of the stream instead of the limit.
    #[test]
    fn a_broken_frame_is_refused() {
        let limit = DEFAULT_FRAME_LIMIT as u32;
        let flush =
            br#"{"kind":"flush","request_id":9,"identity":{"slot_id":2,"generation":5,"pid":77}}"#;
        let size = flush.len() as u32;
        let over_limit = "exceeds limit 135266304";
        let cases = [
            ("JSON over the limit", limit + 1, 0, &b""[..], over_limit),
            ("bytes over the limit", 0, limit + 1, b"", over_limit),
            ("both over the limit together", limit, 1, b"", over_limit),
            ("the largest lengths", u32::MAX, u32::MAX, b"", over_limit),
            ("no JSON", 0, 0, b"", "EOF while parsing a value"),
            ("only bytes", 0, 3, b"abc", "EOF while parsing a value"),
            (
                "JSON cut short",
                size - 1,
                1,
                flush,
                "EOF while parsing an object",
            ),
            (
                "JSON that is not JSON",
                3,
                0,
                b"\xff\x00\xff",
                "expected value",
            ),
            (
                "bytes counted as JSON",
                size + 3,
                0,
                &[&flush[..], b"abc"].concat(),
                "trailing characters",
            ),
            (
                "bytes the frame has no place for",
                size,
                3,
                &[&flush[..], b"abc"].concat(),
                "3 unexpected trailing bytes",
            ),
        ];

        for (name, json, bytes, rest, message) in cases {
            let wire = [&json.to_be_bytes()[..], &bytes.to_be_bytes(), rest].concat();
            let error = read_frame::<WorkerResponseFrame>(&mut wire.as_slice()).expect_err(name);

            assert!(error.to_string().contains(message), "{name}: {error}");
        }
    }
}
