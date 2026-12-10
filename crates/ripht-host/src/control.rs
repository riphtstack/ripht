//! Host shutdown control state machine.
//!
//! [`HostControl`] advances [`ShutdownPhase`] transitions driven by validated
//! [`ShutdownRequest`]s, elapsed time, and remaining work. It holds no worker
//! or process state of its own.

use std::time::{Duration, Instant};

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
    soft_deadline: Option<ShutdownDeadline>,
    hard_deadline: Option<ShutdownDeadline>,
    force: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownDeadline {
    Relative(Duration),
    Absolute(Instant),
}

impl ShutdownRequest {
    /// Builds a graceful shutdown request.
    pub fn graceful() -> ShutdownRequestBuilder {
        ShutdownRequestBuilder {
            request: Self {
                reason: None,
                soft_deadline: None,
                hard_deadline: None,
                force: false,
            },
        }
    }

    /// Creates an immediate forced shutdown request.
    pub fn forced(reason: Option<String>) -> Self {
        Self {
            reason,
            soft_deadline: Some(ShutdownDeadline::Relative(Duration::ZERO)),
            hard_deadline: Some(ShutdownDeadline::Relative(Duration::ZERO)),
            force: true,
        }
    }

    fn relative_to(mut self, origin: Instant) -> Self {
        self.soft_deadline = self
            .soft_deadline
            .map(|deadline| deadline.relative_to(origin));
        self.hard_deadline = self
            .hard_deadline
            .map(|deadline| deadline.relative_to(origin));
        self
    }
}

/// Configures the drain and deadline for a graceful host shutdown.
#[derive(Debug, Clone)]
pub struct ShutdownRequestBuilder {
    request: ShutdownRequest,
}

impl ShutdownRequestBuilder {
    /// Sets the shutdown reason.
    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.request.reason = Some(reason.into());
        self
    }

    /// Sets how long admitted requests may drain before cancellation.
    pub fn drain(mut self, duration: Duration) -> Self {
        self.request.soft_deadline = Some(ShutdownDeadline::Relative(duration));
        self
    }

    /// Sets how long the host may stop workers before forced cleanup.
    pub fn deadline(mut self, duration: Duration) -> Self {
        self.request.hard_deadline = Some(ShutdownDeadline::Relative(duration));
        self
    }

    /// Sets the instant at which the host cancels work still draining.
    pub fn drain_until(mut self, instant: Instant) -> Self {
        self.request.soft_deadline = Some(ShutdownDeadline::Absolute(instant));
        self
    }

    /// Sets the instant at which the host forces cleanup.
    pub fn deadline_at(mut self, instant: Instant) -> Self {
        self.request.hard_deadline = Some(ShutdownDeadline::Absolute(instant));
        self
    }

    /// Validates the deadlines and returns the shutdown request.
    pub fn build(self) -> Result<ShutdownRequest, ShutdownRequestError> {
        match (self.request.soft_deadline, self.request.hard_deadline) {
            (
                Some(ShutdownDeadline::Relative(drain)),
                Some(ShutdownDeadline::Relative(deadline)),
            ) if drain > deadline => Err(ShutdownRequestError::DeadlinesOutOfOrder),
            (
                Some(ShutdownDeadline::Absolute(drain)),
                Some(ShutdownDeadline::Absolute(deadline)),
            ) if drain > deadline => Err(ShutdownRequestError::DeadlinesOutOfOrder),
            (Some(ShutdownDeadline::Relative(_)), Some(ShutdownDeadline::Absolute(_)))
            | (Some(ShutdownDeadline::Absolute(_)), Some(ShutdownDeadline::Relative(_))) => {
                Err(ShutdownRequestError::MixedDeadlineClocks)
            }
            _ => Ok(self.request),
        }
    }
}

impl ShutdownDeadline {
    fn relative_to(self, origin: Instant) -> Self {
        match self {
            Self::Relative(duration) => Self::Relative(duration),
            Self::Absolute(deadline) => Self::Relative(deadline.saturating_duration_since(origin)),
        }
    }

    fn duration(self) -> Duration {
        match self {
            Self::Relative(duration) => duration,
            Self::Absolute(_) => unreachable!("shutdown deadline must be normalized"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Refusal returned while constructing a shutdown request.
#[non_exhaustive]
pub enum ShutdownRequestError {
    /// The soft deadline occurs after the hard deadline.
    DeadlinesOutOfOrder,
    /// The drain and deadline were set using different clocks.
    MixedDeadlineClocks,
}

impl std::fmt::Display for ShutdownRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeadlinesOutOfOrder => {
                formatter.write_str("soft shutdown deadline must not exceed hard deadline")
            }
            Self::MixedDeadlineClocks => formatter
                .write_str("use durations for both shutdown deadlines or instants for both"),
        }
    }
}

impl std::error::Error for ShutdownRequestError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Failure to apply a host control transition.
#[non_exhaustive]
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
        self.request_shutdown_at(request, Instant::now())
    }

    pub(crate) fn request_shutdown_at(
        &mut self,
        request: ShutdownRequest,
        origin: Instant,
    ) -> Result<ControlSnapshot, ControlError> {
        let request = request.relative_to(origin);
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(ControlError::GenerationExhausted)?;
        self.reason = request.reason.or_else(|| self.reason.take());
        self.soft_deadline = earlier_deadline(
            self.soft_deadline,
            request.soft_deadline.map(ShutdownDeadline::duration),
        );
        self.hard_deadline = earlier_deadline(
            self.hard_deadline,
            request.hard_deadline.map(ShutdownDeadline::duration),
        );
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
    fn shutdown_deadlines_use_one_clock() {
        let result = ShutdownRequest::graceful()
            .drain(Duration::from_secs(1))
            .deadline_at(Instant::now() + Duration::from_secs(2))
            .build();

        assert_eq!(result, Err(ShutdownRequestError::MixedDeadlineClocks));
    }

    #[test]
    fn shutdown_deadlines_must_be_ordered() {
        let result = ShutdownRequest::graceful()
            .drain(Duration::from_secs(2))
            .deadline(Duration::from_secs(1))
            .build();

        assert_eq!(result, Err(ShutdownRequestError::DeadlinesOutOfOrder));
    }

    #[test]
    fn absolute_shutdown_deadlines_are_measured_from_acceptance_origin() {
        let origin = Instant::now();
        let request = ShutdownRequest::graceful()
            .drain_until(origin + Duration::from_secs(2))
            .deadline_at(origin + Duration::from_secs(4))
            .build()
            .expect("ordered deadlines");
        let mut control = HostControl::running(1);

        let snapshot = control
            .request_shutdown_at(request, origin)
            .expect("shutdown");

        assert_eq!(snapshot.soft_deadline, Some(Duration::from_secs(2)));
        assert_eq!(snapshot.hard_deadline, Some(Duration::from_secs(4)));
    }

    #[test]
    fn graceful_shutdown_drains_before_cancelling_and_forcing() {
        let mut control = HostControl::running(4);
        let request = ShutdownRequest::graceful()
            .reason("deploy")
            .drain(Duration::from_secs(2))
            .deadline(Duration::from_secs(4))
            .build()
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
        let request = ShutdownRequest::graceful().build().expect("valid request");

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
        let graceful = ShutdownRequest::graceful()
            .drain(Duration::from_secs(10))
            .deadline(Duration::from_secs(20))
            .build()
            .expect("graceful shutdown");
        let snapshot = control
            .request_shutdown(graceful)
            .expect("repeated shutdown");

        assert_eq!(snapshot.phase, ShutdownPhase::Forced);
        assert_eq!(snapshot.reason.as_deref(), Some("urgent"));
        assert_eq!(snapshot.hard_deadline, Some(Duration::ZERO));
    }
}
