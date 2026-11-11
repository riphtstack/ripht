//! Monotonic lifecycle deadlines.
//!
//! [`PhaseDeadline`] pairs a [`TimeoutPhase`] with a monotonic expiry so the
//! host can query remaining time and expiry per lifecycle phase.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Runtime phase governed by a monotonic deadline.
pub enum TimeoutPhase {
    /// Worker spawn and handshake.
    Startup,
    /// Waiting in the admission queue.
    Queue,
    /// Worker request execution.
    Request,
    /// Worker or host shutdown.
    Shutdown,
}

#[derive(Clone, Copy, Debug)]
/// Monotonic deadline associated with one lifecycle phase.
pub struct PhaseDeadline {
    phase: TimeoutPhase,
    deadline: Instant,
}

impl PhaseDeadline {
    /// Creates a deadline when the timeout fits the monotonic clock range.
    ///
    /// # Errors
    ///
    /// - [`DeadlineError::Overflow`] — `started_at + timeout` exceeds the
    ///   monotonic clock range.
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

    /// Returns the lifecycle phase governed by the deadline.
    pub fn phase(self) -> TimeoutPhase {
        self.phase
    }

    /// Returns the time remaining, saturating at zero after expiry.
    pub fn remaining(self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }

    /// Reports whether the supplied instant reached the deadline.
    pub fn is_expired(self, now: Instant) -> bool {
        now >= self.deadline
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Refusal returned while creating a phase deadline.
#[non_exhaustive]
pub enum DeadlineError {
    /// Adding the timeout exceeded the monotonic clock range.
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
