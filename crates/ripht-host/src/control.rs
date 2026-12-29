//! Graceful drain and shutdown progression for the host.
//!
//! Build a [`ShutdownRequest`] (with [`ShutdownRequest::graceful`] or
//! [`ShutdownRequest::forced`]) and pass it to
//! [`RunningServer::shutdown`](crate::RunningServer::shutdown),
//! [`PhpPool::shutdown`](crate::PhpPool::shutdown), or
//! [`HostControl::shutdown`](crate::HostControl::shutdown). The host then
//! moves forward through [`ShutdownPhase`] stages:
//!
//! ```text
//! Running -> Draining -> Canceling -> Forced -> Stopped
//! ```
//!
//! This crate does not install OS signal handlers; wire `SIGINT`/`SIGTERM` in
//! your binary.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
/// Snapshot of the host's shutdown state at one point in time.
pub struct ShutdownSnapshot {
    /// Counter incremented each time a shutdown request is applied.
    pub revision: u64,
    /// Current stage in the shutdown lifecycle.
    pub phase: ShutdownPhase,
    /// Optional human-readable reason for the shutdown (for example `"SIGTERM"`).
    pub reason: Option<String>,
    /// Elapsed time after shutdown began when in-flight requests start being canceled.
    pub soft_deadline: Option<Duration>,
    /// Elapsed time after shutdown began when remaining workers are forcefully killed.
    pub hard_deadline: Option<Duration>,
}

impl ShutdownSnapshot {
    /// Returns `true` when the host is still [`ShutdownPhase::Running`] and
    /// accepting new requests.
    pub fn admits_work(&self) -> bool {
        self.phase.admits_work()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
/// Lifecycle stage of a running or stopping host.
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ShutdownPhase {
    /// Normal operation: accepting and serving new requests.
    Running,
    /// Stopped accepting new requests while giving in-flight requests time to finish.
    Draining,
    /// Drain deadline elapsed; actively canceling requests still running.
    Canceling,
    /// Hard deadline elapsed (or forced shutdown requested); killing remaining workers immediately.
    Forced,
    /// Every request has ended and every worker process has been reaped.
    Stopped,
}

impl ShutdownPhase {
    /// Returns the lowercase name used in status JSON and logs
    /// (`"running"`, `"draining"`, `"canceling"`, `"forced"`, or `"stopped"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Draining => "draining",
            Self::Canceling => "canceling",
            Self::Forced => "forced",
            Self::Stopped => "stopped",
        }
    }

    /// Reports whether the host may accept new work in this phase.
    #[must_use]
    pub const fn admits_work(self) -> bool {
        matches!(self, Self::Running)
    }

    /// Whether requests that arrived before a stop still reach a worker.
    pub(crate) const fn awaits_requests(self) -> bool {
        matches!(self, Self::Running | Self::Draining)
    }

    /// Reports whether the host has reached its final stopped phase.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Validated instructions for draining or immediately stopping a host.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use ripht_host::ShutdownRequest;
///
/// // Give in-flight PHP requests 5 seconds to finish, then force exit at 10 seconds.
/// let request = ShutdownRequest::graceful()
///     .reason("SIGTERM")
///     .drain(Duration::from_secs(5))
///     .deadline(Duration::from_secs(10))
///     .build()?;
/// # let _ = request;
/// # Ok::<(), ripht_host::ShutdownRequestError>(())
/// ```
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
    /// Starts building a graceful shutdown request.
    ///
    /// A graceful shutdown stops accepting new connections, closes held SSE
    /// streams, and lets in-flight PHP requests finish up to the configured
    /// drain and deadline intervals. Downloads and Rust routes have until the
    /// deadline.
    ///
    /// It does not wait for WebSockets or other event streams, whose clients
    /// have to connect again anyway. They close within a second, or with the
    /// last response under way on the same HTTP/2 connection. A PHP script that
    /// writes one learns of it as if its client had left.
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

    /// Creates an immediate forced shutdown request that kills workers without
    /// waiting for in-flight requests to drain.
    ///
    /// Useful when handling a second `SIGINT`/`SIGTERM`.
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

/// Builder for a graceful [`ShutdownRequest`].
#[derive(Debug, Clone)]
pub struct ShutdownRequestBuilder {
    request: ShutdownRequest,
}

impl ShutdownRequestBuilder {
    /// Attaches a human-readable shutdown reason (for example `"deploy"` or `"SIGTERM"`).
    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.request.reason = Some(reason.into());
        self
    }

    /// Sets how long in-flight requests may finish before the host begins
    /// canceling them.
    pub fn drain(mut self, duration: Duration) -> Self {
        self.request.soft_deadline = Some(ShutdownDeadline::Relative(duration));
        self
    }

    /// Sets the total time before any remaining workers are killed forcefully.
    ///
    /// Must be greater than or equal to [`Self::drain`] when both are set.
    pub fn deadline(mut self, duration: Duration) -> Self {
        self.request.hard_deadline = Some(ShutdownDeadline::Relative(duration));
        self
    }

    /// Sets the monotonic instant when the host begins canceling in-flight requests.
    ///
    /// Pair with [`Self::deadline_at`] (do not mix relative durations and absolute instants).
    pub fn drain_until(mut self, instant: Instant) -> Self {
        self.request.soft_deadline = Some(ShutdownDeadline::Absolute(instant));
        self
    }

    /// Sets the monotonic instant when any remaining workers are killed forcefully.
    ///
    /// Pair with [`Self::drain_until`] (do not mix relative durations and absolute instants).
    pub fn deadline_at(mut self, instant: Instant) -> Self {
        self.request.hard_deadline = Some(ShutdownDeadline::Absolute(instant));
        self
    }

    /// Validates that the deadlines are consistent and returns the [`ShutdownRequest`].
    ///
    /// # Errors
    ///
    /// - [`ShutdownRequestError::DeadlinesOutOfOrder`] — `drain` is later than `deadline`.
    /// - [`ShutdownRequestError::MixedDeadlineClocks`] — one deadline used a
    ///   `Duration` and the other used an `Instant`.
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
/// Error returned by [`ShutdownRequestBuilder::build`].
#[non_exhaustive]
pub enum ShutdownRequestError {
    /// The drain deadline was set later than the hard shutdown deadline.
    DeadlinesOutOfOrder,
    /// One deadline used a relative `Duration` while the other used an absolute `Instant`.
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
/// Error returned when a shutdown request cannot be applied.
#[non_exhaustive]
pub enum ShutdownError {
    /// The `u64` shutdown revision counter reached `u64::MAX`.
    RevisionExhausted,
}

impl std::fmt::Display for ShutdownError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("shutdown revision is exhausted")
    }
}

impl std::error::Error for ShutdownError {}

#[derive(Debug)]
/// Pure state machine tracking host shutdown phases and deadlines.
///
/// Phases only move forward (`Running` -> `Draining` -> `Canceling` ->
/// `Forced` -> `Stopped`), and repeated shutdown requests can tighten deadlines
/// or escalate to `Forced`, never relax them.
pub(crate) struct ShutdownTracker {
    revision: u64,
    phase: ShutdownPhase,
    reason: Option<String>,
    soft_deadline: Option<Duration>,
    hard_deadline: Option<Duration>,
}

impl ShutdownTracker {
    /// Creates a tracker starting in [`ShutdownPhase::Running`].
    pub fn running(revision: u64) -> Self {
        Self {
            revision,
            phase: ShutdownPhase::Running,
            reason: None,
            soft_deadline: None,
            hard_deadline: None,
        }
    }

    /// Returns a snapshot of the current shutdown state.
    pub fn snapshot(&self) -> ShutdownSnapshot {
        ShutdownSnapshot {
            revision: self.revision,
            phase: self.phase,
            reason: self.reason.clone(),
            soft_deadline: self.soft_deadline,
            hard_deadline: self.hard_deadline,
        }
    }

    /// Applies `request`, moving to [`ShutdownPhase::Draining`] or
    /// [`ShutdownPhase::Forced`] and tightening deadlines if a shutdown is
    /// already underway.
    ///
    /// # Errors
    ///
    /// Returns [`ShutdownError::RevisionExhausted`] if the `u64` revision
    /// counter would overflow.
    pub(crate) fn request_shutdown_at(
        &mut self,
        request: ShutdownRequest,
        origin: Instant,
    ) -> Result<ShutdownSnapshot, ShutdownError> {
        let request = request.relative_to(origin);
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or(ShutdownError::RevisionExhausted)?;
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
        self.phase = self.phase.max(requested_phase);

        Ok(self.snapshot())
    }

    /// Advances the shutdown phase based on `elapsed` time since shutdown
    /// began and the number of unfinished leases (`active_leases`).
    pub fn advance(&mut self, elapsed: Duration, active_leases: usize) -> ShutdownSnapshot {
        if self.phase == ShutdownPhase::Draining && active_leases == 0 {
            self.phase = ShutdownPhase::Stopped;
        } else if self.phase == ShutdownPhase::Draining
            && self
                .soft_deadline
                .is_some_and(|deadline| elapsed >= deadline)
        {
            self.phase = ShutdownPhase::Canceling;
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

    /// Marks shutdown complete ([`ShutdownPhase::Stopped`]) after all workers have exited.
    pub fn mark_stopped(&mut self) -> ShutdownSnapshot {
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
        let mut control = ShutdownTracker::running(1);

        let snapshot = control
            .request_shutdown_at(request, origin)
            .expect("shutdown");

        assert_eq!(snapshot.soft_deadline, Some(Duration::from_secs(2)));
        assert_eq!(snapshot.hard_deadline, Some(Duration::from_secs(4)));
    }

    #[test]
    fn graceful_shutdown_drains_before_canceling_and_forcing() {
        let mut control = ShutdownTracker::running(4);
        let request = ShutdownRequest::graceful()
            .reason("deploy")
            .drain(Duration::from_secs(2))
            .deadline(Duration::from_secs(4))
            .build()
            .expect("ordered deadlines");

        assert_eq!(
            control
                .request_shutdown_at(request, Instant::now())
                .expect("shutdown")
                .phase,
            ShutdownPhase::Draining
        );
        assert_eq!(
            control.advance(Duration::from_secs(2), 1).phase,
            ShutdownPhase::Canceling
        );
        assert_eq!(
            control.advance(Duration::from_secs(4), 1).phase,
            ShutdownPhase::Forced
        );
    }

    #[test]
    fn empty_pool_finishes_a_graceful_drain() {
        let mut control = ShutdownTracker::running(0);
        let request = ShutdownRequest::graceful().build().expect("valid request");

        control
            .request_shutdown_at(request, Instant::now())
            .expect("shutdown");

        assert_eq!(
            control.advance(Duration::ZERO, 0).phase,
            ShutdownPhase::Stopped
        );
    }

    #[test]
    fn later_shutdown_requests_cannot_downgrade_or_extend_shutdown() {
        let mut control = ShutdownTracker::running(0);

        control
            .request_shutdown_at(
                ShutdownRequest::forced(Some("urgent".to_string())),
                Instant::now(),
            )
            .expect("forced shutdown");
        let graceful = ShutdownRequest::graceful()
            .drain(Duration::from_secs(10))
            .deadline(Duration::from_secs(20))
            .build()
            .expect("graceful shutdown");
        let snapshot = control
            .request_shutdown_at(graceful, Instant::now())
            .expect("repeated shutdown");

        assert_eq!(snapshot.phase, ShutdownPhase::Forced);
        assert_eq!(snapshot.reason.as_deref(), Some("urgent"));
        assert_eq!(snapshot.hard_deadline, Some(Duration::ZERO));
    }
}
