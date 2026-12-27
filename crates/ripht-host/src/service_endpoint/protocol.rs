//! Wire types and public lifecycle snapshots exchanged between
//! [`super::Endpoint`] and [`super::Client`] / [`super::Observer`].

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
pub(super) const PROTOCOL_VERSION: u16 = 2;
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

/// Health status reported over a [`super::Endpoint`] and returned in
/// [`Snapshot::health`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Health {
    /// No health status has been reported yet.
    Unknown,
    /// The service reports healthy operation.
    Healthy,
    /// The service reports degraded or unhealthy operation with a single-line
    /// reason (up to 512 bytes).
    Unhealthy {
        /// Non-empty single-line description of why the service is unhealthy.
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

/// Read-only lifecycle snapshot returned by [`super::Client`] and
/// [`super::Observer`] calls.
///
/// Reflects the current state of the backing
/// [`crate::managed_service::ManagedService`] without exposing PIDs, start
/// tokens, or process-control handles.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    /// Service generation number for this endpoint.
    pub generation: u64,
    /// Current lifecycle phase.
    pub phase: Phase,
    /// Monotonic counter incremented only when a lifecycle field changes.
    ///
    /// Pass this value to [`super::Observer::wait_for_change`] to block until
    /// the next state transition.
    pub revision: u64,
    /// Startup readiness or refusal state.
    pub readiness: Readiness,
    /// Most recently reported health status.
    pub health: Health,
    /// Approximate milliseconds left before drain escalates to the graceful
    /// stop signal, or `None` if no soft stop timer is armed.
    pub stop_after_ms: Option<u64>,
    /// Approximate milliseconds left before the supervisor force-kills the
    /// child's process group, or `None` if no kill timer is armed.
    pub kill_after_ms: Option<u64>,
    /// `true` if teardown has escalated to `SIGKILL`.
    pub forced: bool,
    /// Final outcome once [`phase`](Self::phase) reaches [`Phase::Stopped`] or
    /// [`Phase::Failed`].
    pub outcome: Option<Outcome>,
}

impl<'de> Deserialize<'de> for Snapshot {
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        let wire = SnapshotWire::deserialize(deserializer)?;
        let stop_after_ms = wire
            .stop_after_ms
            .ok_or_else(|| serde::de::Error::missing_field("stop_after_ms"))?;
        let kill_after_ms = wire
            .kill_after_ms
            .ok_or_else(|| serde::de::Error::missing_field("kill_after_ms"))?;

        Ok(Self {
            generation: wire.generation,
            phase: wire.phase,
            revision: wire.revision,
            readiness: wire.readiness,
            health: wire.health,
            stop_after_ms,
            kill_after_ms,
            forced: wire.forced,
            outcome: wire.outcome,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotWire {
    generation: u64,
    phase: Phase,
    revision: u64,
    readiness: Readiness,
    health: Health,
    #[serde(default, deserialize_with = "deserialize_present_millis")]
    stop_after_ms: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_present_millis")]
    kill_after_ms: Option<Option<u64>>,
    forced: bool,
    outcome: Option<Outcome>,
}

fn deserialize_present_millis<'de, Deserializer>(
    deserializer: Deserializer,
) -> Result<Option<Option<u64>>, Deserializer::Error>
where
    Deserializer: serde::Deserializer<'de>,
{
    Option::<u64>::deserialize(deserializer).map(Some)
}

impl Snapshot {
    pub(super) fn from_status(status: &ManagedServiceStatus) -> Self {
        let now = tokio::time::Instant::now();

        Self {
            generation: status.generation.get(),
            phase: status.phase.into(),
            revision: status.revision,
            readiness: (&status.readiness).into(),
            health: (&status.health).into(),
            stop_after_ms: remaining_millis(status.stop_deadline, now),
            kill_after_ms: remaining_millis(status.kill_deadline, now),
            forced: status.forced,
            outcome: status.outcome.as_ref().map(Into::into),
        }
    }
}

fn remaining_millis(
    deadline: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Option<u64> {
    deadline.map(|deadline| {
        u64::try_from(deadline.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
    })
}

/// Lifecycle stage reported in [`Snapshot::phase`].
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The child has started and has not yet reported ready or refused.
    Booting,
    /// The child reported ready and is serving work.
    Ready,
    /// Graceful drain is underway; stop accepting new work and finish active
    /// work.
    Draining,
    /// Shutdown is in progress (either via stop signal or after
    /// [`super::Client::accept_stop`]).
    Stopping,
    /// Requested shutdown finished cleanly.
    Stopped,
    /// Startup was refused, the child exited unexpectedly, or supervision
    /// failed.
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

/// Startup readiness reported in [`Snapshot::readiness`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Readiness {
    /// Neither ready nor refused has been reported yet.
    Pending,
    /// Startup succeeded and the service is ready.
    Ready,
    /// Startup was refused by the child service.
    Refused {
        /// Single-line refusal explanation provided by the child.
        message: String,
        /// Optional exit code requested by the child.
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

/// Final outcome reported in [`Snapshot::outcome`] once the service stops or
/// fails.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// A requested drain or stop completed.
    Stopped {
        /// Exit code returned by the root process, if it exited normally.
        code: Option<i32>,
        /// Unix signal number that ended the root process, if terminated by a
        /// signal.
        signal: Option<i32>,
        /// `true` if forced termination (`SIGKILL`) was used.
        forced: bool,
    },
    /// Startup refusal was preserved through final process exit.
    Refused {
        /// Refusal explanation reported by the child.
        message: String,
        /// Optional exit code requested by the child.
        exit_code: Option<u8>,
        /// Exit code returned by the root process, if it exited normally.
        code: Option<i32>,
        /// Unix signal number that ended the root process, if terminated by a
        /// signal.
        signal: Option<i32>,
    },
    /// The child exited without a drain or stop request.
    Exited {
        /// Exit code returned by the root process, if it exited normally.
        code: Option<i32>,
        /// Unix signal number that ended the root process, if terminated by a
        /// signal.
        signal: Option<i32>,
    },
    /// Supervision or cleanup failed.
    Failed {
        /// Short description of the failure.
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
            r#"{"version":2,"generation":41,"client":{"pid":72,"start_token":93},"sequence":1,"command":{"kind":"attach","role":"event_worker"}}"#,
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
            r#"{"version":2,"generation":41,"client":{"pid":72,"start_token":93},"sequence":4,"command":{"kind":"accept_stop"}}"#,
        );
    }

    #[test]
    fn state_response_has_distinct_deadline_fields() {
        let response = Response::state(
            41,
            5,
            Snapshot {
                generation: 41,
                phase: Phase::Draining,
                revision: 3,
                readiness: Readiness::Ready,
                health: Health::Healthy,
                stop_after_ms: Some(125),
                kill_after_ms: Some(500),
                forced: false,
                outcome: None,
            },
        );

        assert_eq!(
            serde_json::to_string(&response).expect("serialize state response"),
            r#"{"version":2,"generation":41,"sequence":5,"result":{"kind":"state","state":{"generation":41,"phase":"draining","revision":3,"readiness":{"kind":"ready"},"health":{"kind":"healthy"},"stop_after_ms":125,"kill_after_ms":500,"forced":false,"outcome":null}}}"#,
        );
    }

    #[test]
    fn snapshot_requires_both_deadline_fields() {
        let missing_stop = r#"{"generation":41,"phase":"draining","revision":3,"readiness":{"kind":"ready"},"health":{"kind":"healthy"},"kill_after_ms":500,"forced":false,"outcome":null}"#;
        let missing_kill = r#"{"generation":41,"phase":"draining","revision":3,"readiness":{"kind":"ready"},"health":{"kind":"healthy"},"stop_after_ms":125,"forced":false,"outcome":null}"#;

        let stop_error = serde_json::from_str::<Snapshot>(missing_stop)
            .expect_err("snapshot without stop deadline field");
        let kill_error = serde_json::from_str::<Snapshot>(missing_kill)
            .expect_err("snapshot without kill deadline field");

        assert!(
            stop_error
                .to_string()
                .contains("missing field `stop_after_ms`")
        );
        assert!(
            kill_error
                .to_string()
                .contains("missing field `kill_after_ms`")
        );
    }

    #[test]
    fn snapshot_refuses_an_unknown_deadline_field() {
        let unknown_field = r#"{"generation":41,"phase":"draining","revision":3,"readiness":{"kind":"ready"},"health":{"kind":"healthy"},"stop_after_ms":125,"kill_after_ms":500,"deadline_after_ms":125,"forced":false,"outcome":null}"#;

        let error = serde_json::from_str::<Snapshot>(unknown_field)
            .expect_err("snapshot with unknown deadline field");

        assert!(
            error
                .to_string()
                .contains("unknown field `deadline_after_ms`")
        );
    }
}
