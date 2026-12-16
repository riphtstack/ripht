use std::any::{Any, TypeId};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::AbortReason;

/// Shared handle for controlling a request from another thread.
///
/// Wrap one in an `Arc`, hand it to
/// [`ExecutionOptions::control`], keep a clone on the host side, and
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
/// let options = ExecutionOptions::default().control(Arc::clone(&control));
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
    /// edge and the report sets `client_closed`. A script whose response is
    /// still open stops there too, unless it set `ignore_user_abort`.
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

    /// How long remains until the deadline, measured from `now`.
    ///
    /// Returns `None` when no deadline is set and `Some(Duration::ZERO)` once
    /// it has passed or has already been latched as exceeded. It only reads:
    /// unlike [`deadline_exceeded`](Self::deadline_exceeded) it never latches
    /// anything, so a native that bounds a wait by it can call it repeatedly.
    ///
    /// A native that blocks must end its wait no later than this, in addition
    /// to `max_execution_time` (see `Call::execution_time_remaining`); the
    /// engine does not interrupt a parked native at either limit.
    pub fn deadline_remaining(&self, now: Instant) -> Option<Duration> {
        if self.is_deadline_exceeded() {
            return Some(Duration::ZERO);
        }

        let deadline = (*self
            .deadline
            .lock()
            .unwrap_or_else(PoisonError::into_inner))?;

        Some(deadline.saturating_duration_since(now))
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

/// Values the host attaches to one request for its natives to read.
///
/// One entry per concrete type: attaching a second value of the same type
/// replaces the first. The derive cannot describe `dyn Any`, so `Debug` is
/// written by hand.
#[derive(Clone, Default)]
pub(crate) struct RequestState {
    entries: Vec<(TypeId, Arc<dyn Any + Send + Sync>)>,
}

impl RequestState {
    fn insert<T: Any + Send + Sync>(&mut self, state: Arc<T>) {
        let id = TypeId::of::<T>();
        let state: Arc<dyn Any + Send + Sync> = state;

        match self
            .entries
            .iter_mut()
            .find(|(existing, _)| *existing == id)
        {
            Some(entry) => entry.1 = state,
            None => self.entries.push((id, state)),
        }
    }

    pub(crate) fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        let id = TypeId::of::<T>();

        self.entries
            .iter()
            .find(|(existing, _)| *existing == id)
            .and_then(|(_, state)| (**state).downcast_ref::<T>())
    }
}

impl fmt::Debug for RequestState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestState")
            .field("entries", &self.entries.len())
            .finish()
    }
}

/// Per-request execution options: a deadline, a shared
/// [`ExecutionControl`], and host state for natives.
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
    state: RequestState,
    untraced: bool,
}

impl ExecutionOptions {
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

    /// Attaches a value that natives of this request read through
    /// [`Call::request_state`](crate::native::Call::request_state).
    ///
    /// State is keyed by its concrete type: one value per type, and attaching
    /// a second `Arc<T>` replaces the first. It travels with the request and
    /// is visible to no other request. The request releases its reference
    /// after `php_request_shutdown`, never while a native can still read it;
    /// the value itself drops with its last `Arc`, which is at that point
    /// unless the host kept a clone.
    ///
    /// `T::drop` must not panic. The request's own release runs inside
    /// request teardown: a panic there is contained on an early-error path and
    /// otherwise reaches the caller of the execute method, with the engine
    /// already back between requests.
    ///
    /// `T` must be `Send + Sync`: the host builds the state on one thread and
    /// the thread running the execution reads it.
    ///
    /// ```compile_fail
    /// use std::rc::Rc;
    /// use std::sync::Arc;
    /// use ripht_php_sapi::ExecutionOptions;
    ///
    /// let _ = ExecutionOptions::default().request_state(Arc::new(Rc::new(0)));
    /// ```
    pub fn request_state<T: Any + Send + Sync>(
        mut self,
        state: Arc<T>,
    ) -> Self {
        self.state.insert(state);
        self
    }

    /// Whether this request starts the engine's automatic trace session; on
    /// by default. A host that samples its requests passes `false` for one it
    /// leaves out, so the engine records nothing for it even when tracing is
    /// on.
    pub fn trace_session(mut self, trace: bool) -> Self {
        self.untraced = !trace;
        self
    }

    pub(crate) fn traces(&self) -> bool {
        !self.untraced
    }

    pub(crate) fn into_parts(
        self,
    ) -> Option<(Arc<ExecutionControl>, RequestState)> {
        let control = self
            .control
            .unwrap_or_else(|| Arc::new(ExecutionControl::default()));

        if !control.claim_for_request() {
            return None;
        }

        if let Some(deadline) = self.deadline {
            control.set_deadline(deadline);
        }

        Some((control, self.state))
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
            ExecutionOptions::default()
                .control(Arc::clone(&control))
                .into_parts()
                .is_some()
        );

        control.cancel();

        assert!(
            ExecutionOptions::default()
                .control(control)
                .into_parts()
                .is_none()
        );
    }

    #[test]
    fn options_reject_reused_client_closed_control() {
        let control = Arc::new(ExecutionControl::default());

        assert!(
            ExecutionOptions::default()
                .control(Arc::clone(&control))
                .into_parts()
                .is_some()
        );

        control.mark_client_closed();

        assert!(
            ExecutionOptions::default()
                .control(control)
                .into_parts()
                .is_none()
        );
    }

    #[test]
    fn options_reject_reused_deadline_control() {
        let control = Arc::new(ExecutionControl::with_deadline(
            Instant::now() - Duration::from_secs(1),
        ));

        assert!(
            ExecutionOptions::default()
                .control(Arc::clone(&control))
                .into_parts()
                .is_some()
        );

        assert!(control.deadline_exceeded(Instant::now()));

        assert!(
            ExecutionOptions::default()
                .control(control)
                .deadline(Instant::now())
                .into_parts()
                .is_none()
        );
    }

    #[test]
    fn deadline_remaining_reads_without_latching() {
        let now = Instant::now();
        let control = ExecutionControl::default();

        assert_eq!(control.deadline_remaining(now), None);

        control.set_deadline(now + Duration::from_secs(3));

        assert_eq!(
            control.deadline_remaining(now + Duration::from_secs(1)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            control.deadline_remaining(now + Duration::from_secs(9)),
            Some(Duration::ZERO)
        );
        assert!(!control.is_deadline_exceeded());
    }

    #[test]
    fn deadline_remaining_is_zero_once_latched() {
        let now = Instant::now();
        let control = ExecutionControl::with_deadline(now);

        assert!(control.deadline_exceeded(now));

        control.set_deadline(now + Duration::from_secs(60));

        assert_eq!(control.deadline_remaining(now), Some(Duration::ZERO));
    }

    #[test]
    fn request_state_is_keyed_by_type_and_replaced_in_place() {
        struct First(u8);
        struct Second(u8);

        let options = ExecutionOptions::default()
            .request_state(Arc::new(First(1)))
            .request_state(Arc::new(Second(2)))
            .request_state(Arc::new(First(3)));
        let (_, state) = options
            .into_parts()
            .expect("unclaimed control");

        assert_eq!(
            state
                .get::<First>()
                .map(|value| value.0),
            Some(3)
        );
        assert_eq!(
            state
                .get::<Second>()
                .map(|value| value.0),
            Some(2)
        );
        assert!(state.get::<u8>().is_none());
        assert_eq!(format!("{state:?}"), "RequestState { entries: 2 }");
    }

    #[test]
    fn cloned_options_share_one_state_value() {
        let value = Arc::new(7_u32);
        let options =
            ExecutionOptions::default().request_state(Arc::clone(&value));
        let copy = options.clone();

        assert_eq!(Arc::strong_count(&value), 3);

        drop(options);
        drop(copy);

        assert_eq!(Arc::strong_count(&value), 1);
    }
}
