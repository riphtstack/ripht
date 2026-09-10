use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::AbortReason;

/// Shared handle for controlling a request from another thread.
///
/// Wrap one in an `Arc`, hand it to
/// [`ExecutionOptions::with_control`], keep a clone on the host side, and
/// you can cancel the request or mark the client gone while PHP runs.
///
/// Like deadlines, control signals are **cooperative**: the engine observes
/// them at output edges, so they cut off delivery rather than interrupting
/// a computing script. One control drives at most one request — reusing a
/// claimed control fails the next execute call with
/// [`ExecutionError::ControlAlreadyUsed`](crate::ExecutionError::ControlAlreadyUsed).
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use ripht_php_sapi::{ExecutionControl, ExecutionOptions};
///
/// let control = Arc::new(ExecutionControl::default());
/// let options = ExecutionOptions::with_control(Arc::clone(&control));
///
/// // ...from any thread, while the request runs:
/// control.cancel();
/// ```
#[derive(Debug, Default)]
pub struct ExecutionControl {
    claimed: AtomicBool,
    cancelled: AtomicBool,
    client_closed: AtomicBool,
    deadline_exceeded: AtomicBool,
    deadline: Mutex<Option<Instant>>,
}

impl ExecutionControl {
    /// Creates a control that already carries a deadline.
    pub fn with_deadline(deadline: Instant) -> Self {
        Self {
            deadline: Mutex::new(Some(deadline)),
            ..Self::default()
        }
    }

    pub(crate) fn claim_for_request(&self) -> bool {
        self.claimed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Asks the engine to stop delivering this request's response
    /// ([`AbortReason::HostAbort`]). The script itself is not interrupted.
    pub fn cancel(&self) {
        self.cancelled
            .store(true, Ordering::SeqCst);
    }

    /// Records that the client is gone; delivery stops at the next output
    /// edge and the report sets `client_closed`.
    pub fn mark_client_closed(&self) {
        self.client_closed
            .store(true, Ordering::SeqCst);
    }

    /// Sets or replaces the deadline, even mid-request.
    pub fn set_deadline(&self, deadline: Instant) {
        if let Ok(mut current) = self.deadline.lock() {
            *current = Some(deadline);
        }
    }

    /// Whether [`cancel`](Self::cancel) has been called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
            .load(Ordering::SeqCst)
    }

    /// Whether [`mark_client_closed`](Self::mark_client_closed) has been
    /// called (or a sink returned `Closed`).
    pub fn is_client_closed(&self) -> bool {
        self.client_closed
            .load(Ordering::SeqCst)
    }

    /// Whether the deadline has already been observed as missed. Does not
    /// re-check the clock — see [`deadline_exceeded`](Self::deadline_exceeded).
    pub fn is_deadline_exceeded(&self) -> bool {
        self.deadline_exceeded
            .load(Ordering::SeqCst)
    }

    /// Checks the deadline against `now`, **latching** the result: once this
    /// returns `true`, the control stays deadline-exceeded permanently.
    pub fn deadline_exceeded(&self, now: Instant) -> bool {
        if self.is_deadline_exceeded() {
            return true;
        }

        let Some(deadline) = self
            .deadline
            .lock()
            .ok()
            .and_then(|deadline| *deadline)
        else {
            return false;
        };

        if now < deadline {
            return false;
        }

        self.deadline_exceeded
            .store(true, Ordering::SeqCst);
        true
    }

    /// The abort cause this control would report right now — deadline takes
    /// precedence over cancellation; `None` when neither has fired.
    pub fn abort_reason(&self) -> Option<AbortReason> {
        if self.is_deadline_exceeded() {
            return Some(AbortReason::DeadlineExceeded);
        }

        if self.is_cancelled() {
            return Some(AbortReason::HostAbort);
        }

        None
    }
}

/// Per-request execution options: a deadline and/or a shared
/// [`ExecutionControl`].
///
/// # Deadlines are cooperative, not preemptive
///
/// The engine observes the deadline at output edges — unbuffered writes,
/// flushes, and header sends — and once more after the script returns. A
/// CPU-bound script that emits no output runs to completion; the report then
/// records `timed_out` and post-deadline output is suppressed, but nothing
/// interrupts the computation itself. Hosts that need a hard wall-clock stop
/// must supervise at the process level (for example `ripht-host`'s
/// request timeout), with this deadline as the in-request delivery cutoff.
#[derive(Debug, Clone, Default)]
pub struct ExecutionOptions {
    deadline: Option<Instant>,
    control: Option<Arc<ExecutionControl>>,
}

impl ExecutionOptions {
    /// Options carrying a shared [`ExecutionControl`].
    pub fn with_control(control: Arc<ExecutionControl>) -> Self {
        Self {
            deadline: None,
            control: Some(control),
        }
    }

    /// Options carrying only a deadline.
    pub fn with_deadline(deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            control: None,
        }
    }

    /// Adds or replaces the deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Adds or replaces the shared control.
    pub fn control(mut self, control: Arc<ExecutionControl>) -> Self {
        self.control = Some(control);
        self
    }

    pub(crate) fn into_control(self) -> Option<Arc<ExecutionControl>> {
        let control = self
            .control
            .unwrap_or_else(|| Arc::new(ExecutionControl::default()));

        if !control.claim_for_request() {
            return None;
        }

        if let Some(deadline) = self.deadline {
            control.set_deadline(deadline);
        }

        Some(control)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn options_reject_reused_cancelled_control() {
        let control = Arc::new(ExecutionControl::default());

        assert!(
            ExecutionOptions::with_control(Arc::clone(&control))
                .into_control()
                .is_some()
        );

        control.cancel();

        assert!(
            ExecutionOptions::with_control(control)
                .into_control()
                .is_none()
        );
    }

    #[test]
    fn options_reject_reused_client_closed_control() {
        let control = Arc::new(ExecutionControl::default());

        assert!(
            ExecutionOptions::with_control(Arc::clone(&control))
                .into_control()
                .is_some()
        );

        control.mark_client_closed();

        assert!(
            ExecutionOptions::with_control(control)
                .into_control()
                .is_none()
        );
    }

    #[test]
    fn options_reject_reused_deadline_control() {
        let control = Arc::new(ExecutionControl::with_deadline(
            Instant::now() - Duration::from_secs(1),
        ));

        assert!(
            ExecutionOptions::with_control(Arc::clone(&control))
                .into_control()
                .is_some()
        );

        assert!(control.deadline_exceeded(Instant::now()));

        assert!(
            ExecutionOptions::with_control(control)
                .deadline(Instant::now())
                .into_control()
                .is_none()
        );
    }
}
