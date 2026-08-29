//! Private host view of the worker-owned framed protocol.
//!
//! The wire contract lives with `ripht-php-worker`; this facade keeps the
//! host's internal modules focused on scheduling and HTTP policy without
//! reintroducing a dependency from the worker back into the host.

use std::fmt;

use serde::{Deserialize, Serialize};

pub(crate) use ripht_php_worker::WORKER_APPLICATION_STDOUT_FD;
pub(crate) use ripht_php_worker::protocol::WorkerIdentity as WireWorkerIdentity;
pub(crate) use ripht_php_worker::protocol::{
    DEFAULT_FRAME_LIMIT, ProtocolError, WorkerInit, WorkerInputFrame, WorkerReady,
    WorkerResponseFrame, validate_worker_request_size_with_limit,
};
#[cfg(test)]
pub(crate) use ripht_php_worker::protocol::{
    WireTraceNode, WorkerAbortReason, WorkerExecutionReport,
};
pub(crate) use ripht_php_worker::protocol::{
    WorkerControlAction as WireWorkerControlAction,
    WorkerRuntimeIdentity as WireWorkerRuntimeIdentity,
};

/// Stable worker identity facts exposed by host diagnostics.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkerIdentityFacts {
    slot_id: u32,
    generation: std::num::NonZeroU64,
    pid: std::num::NonZeroU32,
}

impl WorkerIdentityFacts {
    /// Creates identity facts for one worker generation.
    pub fn new(slot_id: u32, generation: std::num::NonZeroU64, pid: std::num::NonZeroU32) -> Self {
        Self {
            slot_id,
            generation,
            pid,
        }
    }

    pub(crate) fn from_wire(identity: WireWorkerIdentity) -> Self {
        Self {
            slot_id: identity.slot_id(),
            generation: identity.generation(),
            pid: identity.pid(),
        }
    }

    pub(crate) fn into_wire(self) -> WireWorkerIdentity {
        WireWorkerIdentity::new(self.slot_id, self.generation, self.pid)
    }

    /// Returns the stable worker slot identifier.
    pub fn slot_id(self) -> u32 {
        self.slot_id
    }

    /// Returns the process generation within the slot.
    pub fn generation(self) -> std::num::NonZeroU64 {
        self.generation
    }

    /// Returns the operating-system process identifier.
    pub fn pid(self) -> std::num::NonZeroU32 {
        self.pid
    }
}

/// Host-owned classification of a framed worker transport failure.
#[derive(Debug)]
#[non_exhaustive]
pub enum WorkerProtocolError {
    /// The underlying byte stream failed.
    Io(std::io::Error),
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
        expected: WorkerIdentityFacts,
        /// Worker generation carried by the frame.
        actual: WorkerIdentityFacts,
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

impl fmt::Display for WorkerProtocolError {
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
            Self::Version { expected, actual } => write!(
                formatter,
                "worker protocol version {actual} does not match {expected}"
            ),
            Self::WorkerIdentity { expected, actual } => write!(
                formatter,
                "worker identity {actual:?} does not match leased identity {expected:?}"
            ),
            Self::RequestIdentity { expected, actual } => write!(
                formatter,
                "response request {actual} does not match active request {expected}"
            ),
            Self::FrameOrder { expected, actual } => write!(
                formatter,
                "response frame {actual} arrived while expecting {expected}"
            ),
        }
    }
}

impl std::error::Error for WorkerProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl WorkerProtocolError {
    pub(crate) fn from_wire(error: ProtocolError) -> Self {
        match error {
            ProtocolError::Io(error) => Self::Io(error),
            ProtocolError::Json(error) => Self::Json(error),
            ProtocolError::FrameTooLarge { length, limit } => Self::FrameTooLarge { length, limit },
            ProtocolError::Version { expected, actual } => Self::Version { expected, actual },
            ProtocolError::WorkerIdentity { expected, actual } => Self::WorkerIdentity {
                expected: WorkerIdentityFacts::from_wire(expected),
                actual: WorkerIdentityFacts::from_wire(actual),
            },
            ProtocolError::RequestIdentity { expected, actual } => {
                Self::RequestIdentity { expected, actual }
            }
            ProtocolError::FrameOrder { expected, actual } => Self::FrameOrder { expected, actual },
        }
    }
}

pub(crate) type WorkerIdentity = WorkerIdentityFacts;

/// Immutable identity of the PHP runtime linked into a worker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkerRuntimeIdentity {
    fingerprint: String,
    php_version: String,
    extensions: Vec<String>,
}

impl WorkerRuntimeIdentity {
    /// Creates a canonical runtime identity.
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

    pub(crate) fn from_wire(identity: WireWorkerRuntimeIdentity) -> Self {
        Self {
            fingerprint: identity.fingerprint().to_owned(),
            php_version: identity.php_version().to_owned(),
            extensions: identity.extensions().to_vec(),
        }
    }

    fn validate(&self) -> Result<(), WorkerRuntimeIdentityError> {
        validate_field("fingerprint", &self.fingerprint)?;
        validate_field("php_version", &self.php_version)?;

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

impl<'de> Deserialize<'de> for WorkerRuntimeIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            fingerprint: String,
            php_version: String,
            extensions: Vec<String>,
        }

        let value = Wire::deserialize(deserializer)?;
        Self::try_new(value.fingerprint, value.php_version, value.extensions)
            .map_err(serde::de::Error::custom)
    }
}

fn validate_field(field: &'static str, value: &str) -> Result<(), WorkerRuntimeIdentityError> {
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
pub enum WorkerRuntimeIdentityError {
    /// A required identity field is empty or whitespace-only.
    EmptyField {
        /// Field name.
        field: &'static str,
    },
    /// An identity field contains a NUL byte.
    ContainsNul {
        /// Field name.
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
        /// Repeated extension name.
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
            Self::InvalidExtension { index, name } => {
                write!(
                    formatter,
                    "invalid runtime extension at index {index}: {name:?}"
                )
            }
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

/// Action applied to one active PHP request.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerControlAction {
    /// Records that the HTTP client no longer receives the response.
    ClientClosed,
    /// Requests host cancellation while preserving PHP shutdown.
    HostAbort,
    /// Records that the host request deadline has elapsed.
    DeadlineExceeded,
}

impl WorkerControlAction {
    pub(crate) fn into_wire(self) -> WireWorkerControlAction {
        match self {
            Self::ClientClosed => WireWorkerControlAction::ClientClosed,
            Self::HostAbort => WireWorkerControlAction::HostAbort,
            Self::DeadlineExceeded => WireWorkerControlAction::DeadlineExceeded,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_protocol_version_is_pinned() {
        // Pinned deliberately: host and worker ship together, and a version
        // bump that nobody notices is how a wire mismatch becomes a runtime
        // mystery instead of a handshake failure.
        assert_eq!(ripht_php_worker::PROTOCOL_VERSION, 5);
    }

    #[test]
    fn runtime_identity_requires_canonical_fields() {
        assert!(WorkerRuntimeIdentity::try_new("", "8.5.0", Vec::new()).is_err());
        assert!(
            WorkerRuntimeIdentity::try_new(
                "sha256:test",
                "8.5.0",
                vec!["redis".to_owned(), "curl".to_owned()],
            )
            .is_err()
        );

        let identity = WorkerRuntimeIdentity::try_new(
            "sha256:test",
            "8.5.0",
            vec!["curl".to_owned(), "redis".to_owned()],
        )
        .expect("canonical runtime identity");
        assert_eq!(identity.fingerprint(), "sha256:test");
        assert_eq!(identity.php_version(), "8.5.0");
        assert_eq!(identity.extensions(), ["curl", "redis"]);
    }

    #[test]
    fn runtime_identity_deserialization_rejects_noncanonical_extensions() {
        let invalid = r#"{
            "fingerprint": "sha256:test",
            "php_version": "8.5.0",
            "extensions": ["redis", "curl"]
        }"#;

        assert!(serde_json::from_str::<WorkerRuntimeIdentity>(invalid).is_err());
    }

    #[test]
    fn worker_identity_facts_round_trip_the_private_wire_identity() {
        let identity = WorkerIdentityFacts::new(
            7,
            std::num::NonZeroU64::new(3).unwrap(),
            std::num::NonZeroU32::new(42).unwrap(),
        );

        let wire = identity.into_wire();
        let round_trip = WorkerIdentityFacts::from_wire(wire);

        assert_eq!(round_trip, identity);
    }

    #[test]
    fn protocol_error_mapping_preserves_identity_and_sequence_facts() {
        let expected = WorkerIdentityFacts::new(
            1,
            std::num::NonZeroU64::new(2).unwrap(),
            std::num::NonZeroU32::new(3).unwrap(),
        );
        let actual = WorkerIdentityFacts::new(
            4,
            std::num::NonZeroU64::new(5).unwrap(),
            std::num::NonZeroU32::new(6).unwrap(),
        );

        let identity_error = WorkerProtocolError::from_wire(ProtocolError::WorkerIdentity {
            expected: expected.into_wire(),
            actual: actual.into_wire(),
        });
        assert!(matches!(
            identity_error,
            WorkerProtocolError::WorkerIdentity {
                expected: mapped_expected,
                actual: mapped_actual,
            } if mapped_expected == expected && mapped_actual == actual
        ));

        let order_error = WorkerProtocolError::from_wire(ProtocolError::FrameOrder {
            expected: "response_end",
            actual: "request_done",
        });
        assert!(matches!(
            order_error,
            WorkerProtocolError::FrameOrder {
                expected: "response_end",
                actual: "request_done",
            }
        ));
    }
}
