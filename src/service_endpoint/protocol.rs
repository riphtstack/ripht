use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::managed_service::{
    ManagedServiceDrain, ManagedServiceHealth, ManagedServiceOutcome, ManagedServicePhase,
    ManagedServiceReadiness, ManagedServiceRefusal, ManagedServiceStatus, ManagedServiceStop,
};
use crate::process::ProcessIdentity;

pub(super) const MAGIC: &[u8; 8] = b"RIPHTMS1";
pub(super) const TOKEN_BYTES: usize = 32;
pub(super) const PREFACE_BYTES: usize = MAGIC.len() + TOKEN_BYTES;
pub(super) const FRAME_LIMIT: usize = 16 * 1024;
pub(super) const PROTOCOL_VERSION: u16 = 1;
const MAX_ROLE_BYTES: usize = 64;
const MAX_DETAIL_BYTES: usize = 512;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Request {
    pub version: u16,
    pub generation: u64,
    pub client: ClientIdentity,
    pub sequence: u64,
    pub command: Command,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(super) struct ClientIdentity {
    pub pid: u32,
    pub start_token: u64,
}

impl From<ProcessIdentity> for ClientIdentity {
    fn from(identity: ProcessIdentity) -> Self {
        Self {
            pid: identity.pid().get(),
            start_token: identity.start_token(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Command {
    Attach {
        role: String,
    },
    Ready,
    Refused {
        message: String,
        exit_code: Option<u8>,
    },
    Health {
        health: Health,
    },
    AcceptStop,
    Drain {
        stop_after_ms: Option<u64>,
        kill_after_ms: Option<u64>,
    },
    Stop {
        forced: bool,
        kill_after_ms: Option<u64>,
    },
    Wait {
        revision: u64,
    },
    Observe,
}

impl Command {
    pub(super) fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Attach { role } => validate_role(role),
            Self::Refused { message, .. } => validate_detail("refusal", message),
            Self::Health {
                health: Health::Unhealthy { detail },
            } => validate_detail("health", detail),
            Self::Health { .. }
            | Self::Ready
            | Self::AcceptStop
            | Self::Drain { .. }
            | Self::Stop { .. }
            | Self::Wait { .. }
            | Self::Observe => Ok(()),
        }
    }
}

/// Health fact accepted by the generic lifecycle owner.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Health {
    /// No health conclusion is available.
    Unknown,
    /// Service behavior is healthy.
    Healthy,
    /// Service behavior is unhealthy for a bounded diagnostic reason.
    Unhealthy {
        /// One-line diagnostic detail.
        detail: String,
    },
}

impl From<Health> for ManagedServiceHealth {
    fn from(health: Health) -> Self {
        match health {
            Health::Unknown => Self::Unknown,
            Health::Healthy => Self::Healthy,
            Health::Unhealthy { detail } => Self::Unhealthy(detail),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Response {
    pub version: u16,
    pub generation: u64,
    pub sequence: u64,
    pub result: ResponseResult,
}

impl Response {
    pub(super) fn state(generation: u64, sequence: u64, state: Snapshot) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            generation,
            sequence,
            result: ResponseResult::State { state },
        }
    }

    pub(super) fn error(
        generation: u64,
        sequence: u64,
        code: ErrorCode,
        message: impl Into<String>,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            generation,
            sequence,
            result: ResponseResult::Error {
                code,
                message: message.into(),
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum ResponseResult {
    State { state: Snapshot },
    Error { code: ErrorCode, message: String },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ErrorCode {
    WrongVersion,
    WrongGeneration,
    InvalidMessage,
    NotAttached,
    StaleSequence,
    ClientLimit,
    Backpressure,
    Lifecycle,
}

/// Process-authority-free lifecycle projection returned to a child.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    /// Endpoint generation.
    pub generation: u64,
    /// Current lifecycle phase.
    pub phase: Phase,
    /// Changed-only state revision.
    pub revision: u64,
    /// Startup readiness or refusal.
    pub readiness: Readiness,
    /// Latest accepted health fact.
    pub health: Health,
    /// Remaining duration to the nearest deadline when one is armed.
    pub deadline_after_ms: Option<u64>,
    /// Whether teardown reached forced process termination.
    pub forced: bool,
    /// Terminal meaning when the phase is terminal.
    pub outcome: Option<Outcome>,
}

impl Snapshot {
    pub(super) fn from_status(status: &ManagedServiceStatus) -> Self {
        let deadline_after_ms = status.deadline.map(|deadline| {
            u64::try_from(
                deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX)
        });

        Self {
            generation: status.generation.get(),
            phase: status.phase.into(),
            revision: status.revision,
            readiness: (&status.readiness).into(),
            health: (&status.health).into(),
            deadline_after_ms,
            forced: status.forced,
            outcome: status.outcome.as_ref().map(Into::into),
        }
    }
}

/// Public lifecycle phase without supervisor or process authority.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Child exists but has not accepted work.
    Booting,
    /// Child accepted work.
    Ready,
    /// New work is closed while accepted work drains.
    Draining,
    /// Process termination is underway by supervisor signal or child acceptance.
    Stopping,
    /// Requested termination completed.
    Stopped,
    /// Startup or runtime ended unsuccessfully.
    Failed,
}

impl From<ManagedServicePhase> for Phase {
    fn from(phase: ManagedServicePhase) -> Self {
        match phase {
            ManagedServicePhase::Booting => Self::Booting,
            ManagedServicePhase::Ready => Self::Ready,
            ManagedServicePhase::Draining => Self::Draining,
            ManagedServicePhase::Stopping => Self::Stopping,
            ManagedServicePhase::Stopped => Self::Stopped,
            ManagedServicePhase::Failed => Self::Failed,
        }
    }
}

/// Public startup result.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Readiness {
    /// No startup result has arrived.
    Pending,
    /// Startup accepted work.
    Ready,
    /// Startup refused work.
    Refused {
        /// One-line refusal detail.
        message: String,
        /// Product exit code requested by the child.
        exit_code: Option<u8>,
    },
}

impl From<&ManagedServiceReadiness> for Readiness {
    fn from(readiness: &ManagedServiceReadiness) -> Self {
        match readiness {
            ManagedServiceReadiness::Pending => Self::Pending,
            ManagedServiceReadiness::Ready => Self::Ready,
            ManagedServiceReadiness::Refused(refusal) => Self::Refused {
                message: refusal.message.clone(),
                exit_code: refusal.exit_code,
            },
        }
    }
}

impl From<&ManagedServiceHealth> for Health {
    fn from(health: &ManagedServiceHealth) -> Self {
        match health {
            ManagedServiceHealth::Unknown => Self::Unknown,
            ManagedServiceHealth::Healthy => Self::Healthy,
            ManagedServiceHealth::Unhealthy(detail) => Self::Unhealthy {
                detail: detail.clone(),
            },
        }
    }
}

/// Public terminal meaning without process-control authority.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// Requested stop completed.
    Stopped {
        /// Normal operating-system exit code.
        code: Option<i32>,
        /// Operating-system termination signal.
        signal: Option<i32>,
        /// Whether forced termination was used.
        forced: bool,
    },
    /// Startup refusal was preserved through reap.
    Refused {
        /// Child refusal detail.
        message: String,
        /// Product exit code requested by the child.
        exit_code: Option<u8>,
        /// Normal operating-system exit code.
        code: Option<i32>,
        /// Operating-system termination signal.
        signal: Option<i32>,
    },
    /// Child exited without a requested stop.
    Exited {
        /// Normal operating-system exit code.
        code: Option<i32>,
        /// Operating-system termination signal.
        signal: Option<i32>,
    },
    /// Lifecycle mechanics failed.
    Failed {
        /// Bounded failure detail.
        message: String,
    },
}

impl From<&ManagedServiceOutcome> for Outcome {
    fn from(outcome: &ManagedServiceOutcome) -> Self {
        match outcome {
            ManagedServiceOutcome::Stopped { exit, forced } => Self::Stopped {
                code: exit.code,
                signal: exit.signal,
                forced: *forced,
            },
            ManagedServiceOutcome::Refused { refusal, exit } => Self::Refused {
                message: refusal.message.clone(),
                exit_code: refusal.exit_code,
                code: exit.code,
                signal: exit.signal,
            },
            ManagedServiceOutcome::Exited { exit } => Self::Exited {
                code: exit.code,
                signal: exit.signal,
            },
            ManagedServiceOutcome::Failed { message } => Self::Failed {
                message: message.clone(),
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ProtocolError {
    InvalidRole,
    InvalidDetail(&'static str),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRole => formatter.write_str(
                "client role must be 1-64 lowercase ASCII characters, digits, or underscores",
            ),
            Self::InvalidDetail(kind) => write!(
                formatter,
                "{kind} detail must be one non-empty line of at most {MAX_DETAIL_BYTES} bytes"
            ),
        }
    }
}

pub(super) fn drain_from_wire(
    stop_after_ms: Option<u64>,
    kill_after_ms: Option<u64>,
) -> ManagedServiceDrain {
    ManagedServiceDrain {
        stop_after: stop_after_ms.map(Duration::from_millis),
        kill_after: kill_after_ms.map(Duration::from_millis),
    }
}

pub(super) fn stop_from_wire(forced: bool, kill_after_ms: Option<u64>) -> ManagedServiceStop {
    if forced {
        ManagedServiceStop::Forced
    } else {
        ManagedServiceStop::Graceful {
            kill_after: kill_after_ms.map(Duration::from_millis),
        }
    }
}

pub(super) fn refusal_from_wire(message: String, exit_code: Option<u8>) -> ManagedServiceRefusal {
    ManagedServiceRefusal { message, exit_code }
}

fn validate_role(role: &str) -> Result<(), ProtocolError> {
    if role.is_empty()
        || role.len() > MAX_ROLE_BYTES
        || !role
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(ProtocolError::InvalidRole);
    }

    Ok(())
}

fn validate_detail(kind: &'static str, detail: &str) -> Result<(), ProtocolError> {
    if detail.trim().is_empty() || detail.len() > MAX_DETAIL_BYTES || detail.contains(['\r', '\n'])
    {
        return Err(ProtocolError::InvalidDetail(kind));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_request_has_a_stable_versioned_wire_shape() {
        let request = Request {
            version: PROTOCOL_VERSION,
            generation: 41,
            client: ClientIdentity {
                pid: 72,
                start_token: 93,
            },
            sequence: 1,
            command: Command::Attach {
                role: "event_worker".to_string(),
            },
        };

        assert_eq!(
            serde_json::to_string(&request).expect("serialize attach request"),
            r#"{"version":1,"generation":41,"client":{"pid":72,"start_token":93},"sequence":1,"command":{"kind":"attach","role":"event_worker"}}"#,
        );
    }

    #[test]
    fn accept_stop_request_has_a_stable_versioned_wire_shape() {
        let request = Request {
            version: PROTOCOL_VERSION,
            generation: 41,
            client: ClientIdentity {
                pid: 72,
                start_token: 93,
            },
            sequence: 4,
            command: Command::AcceptStop,
        };

        assert_eq!(
            serde_json::to_string(&request).expect("serialize accept-stop request"),
            r#"{"version":1,"generation":41,"client":{"pid":72,"start_token":93},"sequence":4,"command":{"kind":"accept_stop"}}"#,
        );
    }
}
