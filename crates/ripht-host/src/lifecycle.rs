//! Monotonic deadlines for worker startup, queueing, requests, and shutdown.
//!
//! [`PhaseDeadline`] pairs a [`TimeoutPhase`] with an [`Instant`] so timeouts
//! are never affected by wall-clock adjustments (such as NTP jumps) and
//! overflow is reported cleanly via [`DeadlineError`].

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Lifecycle phase tracked by a [`PhaseDeadline`].
pub enum TimeoutPhase {
    /// Worker process spawn and readiness handshake.
    Startup,
    /// Waiting in the admission queue for an idle worker.
    Queue,
    /// End-to-end execution of one PHP request.
    Request,
    /// Draining and stopping workers during shutdown.
    Shutdown,
}

#[derive(Clone, Copy, Debug)]
/// Monotonic expiry timestamp tied to one [`TimeoutPhase`].
///
/// # Examples
///
/// ```
/// use std::time::{Duration, Instant};
/// use ripht_host::{PhaseDeadline, TimeoutPhase};
///
/// let start = Instant::now();
/// let deadline = PhaseDeadline::after(TimeoutPhase::Request, start, Duration::from_secs(30))?;
///
/// assert_eq!(deadline.phase(), TimeoutPhase::Request);
/// assert!(!deadline.is_expired(start));
/// assert_eq!(deadline.remaining(start + Duration::from_secs(10)), Duration::from_secs(20));
/// # Ok::<(), ripht_host::DeadlineError>(())
/// ```
pub struct PhaseDeadline {
    phase: TimeoutPhase,
    deadline: Instant,
}

impl PhaseDeadline {
    /// Computes `started_at + timeout` for `phase`, failing cleanly on overflow.
    ///
    /// # Errors
    ///
    /// Returns [`DeadlineError::Overflow`] if adding `timeout` exceeds the
    /// platform's monotonic clock range.
    pub fn after(
        phase: TimeoutPhase,
        started_at: Instant,
        timeout: Duration,
    ) -> Result<Self, DeadlineError> {
        let deadline = started_at
            .checked_add(timeout)
            .ok_or(DeadlineError::Overflow)?;

        Ok(Self { phase, deadline })
    }

    /// Returns which lifecycle phase this deadline governs.
    pub fn phase(self) -> TimeoutPhase {
        self.phase
    }

    /// Returns how much time remains until the deadline, or [`Duration::ZERO`]
    /// once expired.
    pub fn remaining(self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }

    /// Returns `true` if `now` has reached or passed the deadline.
    pub fn is_expired(self, now: Instant) -> bool {
        now >= self.deadline
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Error returned when [`PhaseDeadline::after`] overflows the monotonic clock.
#[non_exhaustive]
pub enum DeadlineError {
    /// `started_at + timeout` exceeded the representable monotonic clock range.
    Overflow,
}

impl std::fmt::Display for DeadlineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("timeout exceeds the monotonic clock range")
    }
}

impl std::error::Error for DeadlineError {}

pub(crate) fn tokio_deadline_after(
    started_at: tokio::time::Instant,
    timeout: Duration,
) -> Result<tokio::time::Instant, DeadlineError> {
    started_at
        .checked_add(timeout)
        .ok_or(DeadlineError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_reports_remaining_time_and_expiry() {
        let started_at = Instant::now();
        let deadline =
            PhaseDeadline::after(TimeoutPhase::Request, started_at, Duration::from_secs(2))
                .expect("representable deadline");

        assert_eq!(
            deadline.remaining(started_at + Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert!(deadline.is_expired(started_at + Duration::from_secs(2)));
    }

    #[test]
    fn tokio_deadline_rejects_overflow() {
        assert_eq!(
            tokio_deadline_after(tokio::time::Instant::now(), Duration::MAX),
            Err(DeadlineError::Overflow)
        );
    }
}
