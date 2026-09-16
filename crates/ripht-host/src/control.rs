//! Host shutdown control state machine.
//!
//! [`HostControl`] advances [`ShutdownPhase`] transitions driven by validated
//! [`ShutdownRequest`]s, elapsed time, and remaining work. It holds no worker
//! or process state of its own.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
/// Immutable view of host shutdown state.
pub struct ControlSnapshot {
    /// Monotonic shutdown-request generation.
    pub generation: u64,
    /// Current shutdown phase.
    pub phase: ShutdownPhase,
    /// Operator-provided shutdown reason.
    pub reason: Option<String>,
    /// Time after the request at which cancellation begins.
    pub soft_deadline: Option<Duration>,
    /// Time after the request at which forced termination begins.
    pub hard_deadline: Option<Duration>,
}

impl ControlSnapshot {
    /// Reports whether the host may accept new work.
    pub fn admits_work(&self) -> bool {
        self.phase == ShutdownPhase::Running
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// Host shutdown progression.
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ShutdownPhase {
    /// The host accepts new work.
    Running,
    /// New work is refused while admitted work completes.
    Draining,
    /// Active requests should be cancelled.
    Cancelling,
    /// Remaining workers should be terminated immediately.
    Forced,
    /// All work and workers have stopped.
    Stopped,
}

impl ShutdownPhase {
    /// Returns the stable lowercase phase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Draining => "draining",
            Self::Cancelling => "cancelling",
            Self::Forced => "forced",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Validated request to drain and stop the host.
pub struct ShutdownRequest {
    reason: Option<String>,
    soft_deadline: Option<Duration>,
    hard_deadline: Option<Duration>,
    force: bool,
}

impl ShutdownRequest {
    /// Creates a graceful shutdown request with ordered relative deadlines.
    ///
    /// # Errors
    ///
    /// - [`ShutdownRequestError::DeadlinesOutOfOrder`] — both deadlines are
    ///   set and the soft deadline exceeds the hard deadline.
    pub fn graceful(
        reason: Option<String>,
        soft_deadline: Option<Duration>,
        hard_deadline: Option<Duration>,
    ) -> Result<Self, ShutdownRequestError> {
        if matches!((soft_deadline, hard_deadline), (Some(soft), Some(hard)) if soft > hard) {
            return Err(ShutdownRequestError::DeadlinesOutOfOrder);
        }

        Ok(Self {
            reason,
            soft_deadline,
            hard_deadline,
            force: false,
        })
    }

    /// Creates an immediate forced shutdown request.
    pub fn forced(reason: Option<String>) -> Self {
        Self {
            reason,
            soft_deadline: Some(Duration::ZERO),
            hard_deadline: Some(Duration::ZERO),
            force: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Refusal returned while constructing a shutdown request.
pub enum ShutdownRequestError {
    /// The soft deadline occurs after the hard deadline.
    DeadlinesOutOfOrder,
}

impl std::fmt::Display for ShutdownRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("soft shutdown deadline must not exceed hard deadline")
    }
}

impl std::error::Error for ShutdownRequestError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Failure to apply a host control transition.
pub enum ControlError {
    /// The shutdown generation cannot advance without wrapping.
    GenerationExhausted,
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("shutdown generation is exhausted")
    }
}

impl std::error::Error for ControlError {}

#[derive(Debug)]
/// Concrete shutdown controller used by the worker pool.
///
/// [`WorkerPool`](crate::WorkerPool) embeds one, so
/// [`HostRuntime`](crate::HostRuntime) drives it indirectly:
/// [`HostRuntime::shutdown`](crate::HostRuntime::shutdown) is the usual entry
/// point for hosts. Each accepted [`ShutdownRequest`] moves the phase forward
/// (`Running → Draining → Cancelling → Forced → Stopped`), never backward.
/// A controller can also be constructed independently with [`Self::running`]
/// when a host manages its own pool. The library installs no signal
/// handlers — SIGTERM-to-shutdown wiring is owned by the consumer.
pub struct HostControl {
    generation: u64,
    phase: ShutdownPhase,
    reason: Option<String>,
    soft_deadline: Option<Duration>,
    hard_deadline: Option<Duration>,
}

impl HostControl {
    /// Creates a controller in the running phase.
    pub fn running(generation: u64) -> Self {
        Self {
            generation,
            phase: ShutdownPhase::Running,
            reason: None,
            soft_deadline: None,
            hard_deadline: None,
        }
    }

    /// Returns the current immutable control state.
    pub fn snapshot(&self) -> ControlSnapshot {
        ControlSnapshot {
            generation: self.generation,
            phase: self.phase,
            reason: self.reason.clone(),
            soft_deadline: self.soft_deadline,
            hard_deadline: self.hard_deadline,
        }
    }

    /// Begins draining or forces immediate termination.
    ///
    /// # Errors
    ///
    /// - [`ControlError::GenerationExhausted`] — the `u64` shutdown-request
    ///   generation would overflow.
    pub fn request_shutdown(
        &mut self,
        request: ShutdownRequest,
    ) -> Result<ControlSnapshot, ControlError> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(ControlError::GenerationExhausted)?;
        self.reason = request.reason.or_else(|| self.reason.take());
        self.soft_deadline = earlier_deadline(self.soft_deadline, request.soft_deadline);
        self.hard_deadline = earlier_deadline(self.hard_deadline, request.hard_deadline);
        let requested_phase = if request.force {
            ShutdownPhase::Forced
        } else {
            ShutdownPhase::Draining
        };
        self.phase = later_phase(self.phase, requested_phase);

        Ok(self.snapshot())
    }

    /// Advances shutdown using elapsed time and unfinished work count.
    pub fn advance(&mut self, elapsed: Duration, active_leases: usize) -> ControlSnapshot {
        if self.phase == ShutdownPhase::Draining && active_leases == 0 {
            self.phase = ShutdownPhase::Stopped;
        } else if self.phase == ShutdownPhase::Draining
            && self
                .soft_deadline
                .is_some_and(|deadline| elapsed >= deadline)
        {
            self.phase = ShutdownPhase::Cancelling;
        }

        if self.phase != ShutdownPhase::Stopped
            && self
                .hard_deadline
                .is_some_and(|deadline| elapsed >= deadline)
        {
            self.phase = ShutdownPhase::Forced;
        }

        self.snapshot()
    }

    /// Records that all workers have stopped.
    pub fn mark_stopped(&mut self) -> ControlSnapshot {
        self.phase = ShutdownPhase::Stopped;

        self.snapshot()
    }
}

fn earlier_deadline(current: Option<Duration>, requested: Option<Duration>) -> Option<Duration> {
    match (current, requested) {
        (Some(current), Some(requested)) => Some(current.min(requested)),
        (Some(current), None) => Some(current),
        (None, requested) => requested,
    }
}

fn later_phase(current: ShutdownPhase, requested: ShutdownPhase) -> ShutdownPhase {
    if phase_rank(current) >= phase_rank(requested) {
        current
    } else {
        requested
    }
}

fn phase_rank(phase: ShutdownPhase) -> u8 {
    match phase {
        ShutdownPhase::Running => 0,
        ShutdownPhase::Draining => 1,
        ShutdownPhase::Cancelling => 2,
        ShutdownPhase::Forced => 3,
        ShutdownPhase::Stopped => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_deadlines_must_be_ordered() {
        let result = ShutdownRequest::graceful(
            None,
            Some(Duration::from_secs(2)),
            Some(Duration::from_secs(1)),
        );

        assert_eq!(result, Err(ShutdownRequestError::DeadlinesOutOfOrder));
    }

    #[test]
    fn graceful_shutdown_drains_before_cancelling_and_forcing() {
        let mut control = HostControl::running(4);
        let request = ShutdownRequest::graceful(
            Some("deploy".to_string()),
            Some(Duration::from_secs(2)),
            Some(Duration::from_secs(4)),
        )
        .expect("ordered deadlines");

        assert_eq!(
            control.request_shutdown(request).expect("shutdown").phase,
            ShutdownPhase::Draining
        );
        assert_eq!(
            control.advance(Duration::from_secs(2), 1).phase,
            ShutdownPhase::Cancelling
        );
        assert_eq!(
            control.advance(Duration::from_secs(4), 1).phase,
            ShutdownPhase::Forced
        );
    }

    #[test]
    fn empty_pool_finishes_a_graceful_drain() {
        let mut control = HostControl::running(0);
        let request = ShutdownRequest::graceful(None, None, None).expect("valid request");

        control.request_shutdown(request).expect("shutdown");

        assert_eq!(
            control.advance(Duration::ZERO, 0).phase,
            ShutdownPhase::Stopped
        );
    }

    #[test]
    fn later_shutdown_requests_cannot_downgrade_or_extend_shutdown() {
        let mut control = HostControl::running(0);

        control
            .request_shutdown(ShutdownRequest::forced(Some("urgent".to_string())))
            .expect("forced shutdown");
        let graceful = ShutdownRequest::graceful(
            None,
            Some(Duration::from_secs(10)),
            Some(Duration::from_secs(20)),
        )
        .expect("graceful shutdown");
        let snapshot = control
            .request_shutdown(graceful)
            .expect("repeated shutdown");

        assert_eq!(snapshot.phase, ShutdownPhase::Forced);
        assert_eq!(snapshot.reason.as_deref(), Some("urgent"));
        assert_eq!(snapshot.hard_deadline, Some(Duration::ZERO));
    }
}
