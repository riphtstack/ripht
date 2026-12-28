use std::any::{Any, TypeId};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::AbortReason;

/// Shared handle for canceling a running PHP request or marking its client
/// disconnected from another thread.
///
/// Wrap one in an [`Arc`], pass it to [`ExecutionOptions::control`], and keep
/// a clone in your host code. Calling [`cancel`](Self::cancel) or
/// [`mark_client_closed`](Self::mark_client_closed) stops further response
/// delivery the next time PHP writes or flushes output.
///
/// Like deadlines, these signals are **cooperative**: PHP checks them when
/// sending headers, writing output, or flushing — a silent CPU loop is not
/// interrupted mid-computation. Each `ExecutionControl` is single-use: passing
/// an already-used control to another request fails with
/// [`ExecutionError::ControlAlreadyUsed`](crate::ExecutionError::ControlAlreadyUsed).
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use ripht_php_sapi::{ExecutionControl, ExecutionOptions};
///
/// let control = Arc::new(ExecutionControl::default());
/// let _options = ExecutionOptions::default().control(Arc::clone(&control));
///
/// // From another thread while PHP runs:
/// control.cancel();
/// assert!(control.is_canceled());
/// ```
#[derive(Debug, Default)]
pub struct ExecutionControl {
    claimed: AtomicBool,
    canceled: AtomicBool,
    client_closed: AtomicBool,
    deadline_exceeded: AtomicBool,
    deadline: Mutex<Option<Instant>>,
}

impl ExecutionControl {
    /// Creates a control preconfigured with a cooperative `deadline`.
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

    /// Stops delivering this request's response at the next output check
    /// ([`AbortReason::HostAbort`]).
    ///
    /// Does not preemptively interrupt a PHP loop that is not writing output.
    pub fn cancel(&self) {
        self.canceled
            .store(true, Ordering::SeqCst);
    }

    /// Marks the client as disconnected.
    ///
    /// Delivery stops at the next output check and
    /// [`ExecutionReport::client_closed`](crate::ExecutionReport::client_closed)
    /// is set. If the response is still open, PHP also stops the script there
    /// unless it called `ignore_user_abort(true)`.
    pub fn mark_client_closed(&self) {
        self.client_closed
            .store(true, Ordering::SeqCst);
    }

    /// Sets or replaces the request deadline, including while the request is
    /// already running.
    pub fn set_deadline(&self, deadline: Instant) {
        *self.locked_deadline() = Some(deadline);
    }

    fn locked_deadline(&self) -> MutexGuard<'_, Option<Instant>> {
        self.deadline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns `true` if [`cancel`](Self::cancel) was called.
    pub fn is_canceled(&self) -> bool {
        self.canceled
            .load(Ordering::SeqCst)
    }

    /// Returns `true` if [`mark_client_closed`](Self::mark_client_closed) was
    /// called or the sink returned [`SinkResult::Closed`](crate::SinkResult::Closed).
    pub fn is_client_closed(&self) -> bool {
        self.client_closed
            .load(Ordering::SeqCst)
    }

    /// Returns `true` if the deadline has already been observed as expired.
    ///
    /// Does not check the clock again; call
    /// [`expire_if_past`](Self::expire_if_past) to test against a current
    /// [`Instant`].
    pub fn is_deadline_exceeded(&self) -> bool {
        self.deadline_exceeded
            .load(Ordering::SeqCst)
    }

    /// Checks whether `now` has reached or passed the deadline and latches the
    /// result.
    ///
    /// Once this returns `true`, the control permanently reports
    /// deadline-exceeded even if [`set_deadline`](Self::set_deadline) is called
    /// later.
    pub fn expire_if_past(&self, now: Instant) -> bool {
        if self.is_deadline_exceeded() {
            return true;
        }

        let Some(deadline) = *self.locked_deadline() else {
            return false;
        };

        if now < deadline {
            return false;
        }

        self.deadline_exceeded
            .store(true, Ordering::SeqCst);
        true
    }

    /// Returns the time remaining before the deadline relative to `now`,
    /// without latching expiration.
    ///
    /// Returns `None` if no deadline is set and `Some(Duration::ZERO)` once
    /// the deadline has passed or been latched. Safe to call repeatedly from a
    /// blocking native function to bound a wait alongside
    /// [`Call::execution_time_remaining`](crate::native::Call::execution_time_remaining),
    /// because the engine does not interrupt a parked native when either limit
    /// expires.
    pub fn deadline_remaining(&self, now: Instant) -> Option<Duration> {
        if self.is_deadline_exceeded() {
            return Some(Duration::ZERO);
        }

        let deadline = (*self.locked_deadline())?;

        Some(deadline.saturating_duration_since(now))
    }

    /// Returns the [`AbortReason`] active on this control right now, if any.
    ///
    /// [`AbortReason::DeadlineExceeded`] takes precedence over
    /// [`AbortReason::HostAbort`]. Returns `None` when neither has triggered.
    pub fn abort_reason(&self) -> Option<AbortReason> {
        if self.is_deadline_exceeded() {
            return Some(AbortReason::DeadlineExceeded);
        }

        if self.is_canceled() {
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

/// Per-request controls passed to
/// [`Engine::execute_with_sink_and_options`](crate::Engine::execute_with_sink_and_options):
/// a cooperative deadline, a shared [`ExecutionControl`], per-request state for
/// native Rust callbacks, and per-request trace sampling.
///
/// # Deadlines are cooperative
///
/// Ripht checks the deadline whenever PHP sends headers, writes unbuffered
/// output, or flushes, and once more when the script returns. A PHP loop that
/// produces no output runs past the deadline until it writes or finishes; at
/// that point [`ExecutionReport::timed_out`](crate::ExecutionReport::timed_out)
/// is set and further output is dropped. For a hard wall-clock kill, enforce
/// the timeout on a worker process outside this crate.
#[derive(Debug, Clone, Default)]
pub struct ExecutionOptions {
    deadline: Option<Instant>,
    control: Option<Arc<ExecutionControl>>,
    state: RequestState,
    untraced: bool,
}

impl ExecutionOptions {
    /// Sets or replaces the cooperative request deadline.
    #[must_use]
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Attaches a shared [`ExecutionControl`] handle for canceling the
    /// request or signaling client disconnect from another thread.
    #[must_use]
    pub fn control(mut self, control: Arc<ExecutionControl>) -> Self {
        self.control = Some(control);
        self
    }

    /// Attaches a request-scoped value that native Rust callbacks can borrow
    /// through [`Call::request_state`](crate::native::Call::request_state).
    ///
    /// Values are keyed by their concrete Rust type `T` — attaching a second
    /// `Arc<T>` replaces the earlier one. The value is visible only to this
    /// request and is released after `php_request_shutdown` completes, once no
    /// native callback can still borrow it.
    ///
    /// `T::drop` must not panic. The request releases its reference inside
    /// request teardown: a panic there is contained on an early-error path and
    /// otherwise reaches the caller of the execute method, with the engine
    /// already back between requests.
    ///
    /// `T` must be `Send + Sync` so the host can build options on one thread
    /// and execute PHP on another:
    ///
    /// ```compile_fail
    /// use std::rc::Rc;
    /// use std::sync::Arc;
    /// use ripht_php_sapi::ExecutionOptions;
    ///
    /// let _ = ExecutionOptions::default().request_state(Arc::new(Rc::new(0)));
    /// ```
    #[must_use]
    pub fn request_state<T: Any + Send + Sync>(
        mut self,
        state: Arc<T>,
    ) -> Self {
        self.state.insert(state);
        self
    }

    /// Controls whether this request starts an automatic trace session
    /// (default: `true`).
    ///
    /// Pass `false` when sampling requests so unsampled requests record no
    /// trace even on an engine with function tracing enabled.
    #[must_use]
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
    fn a_deadline_holds_after_a_thread_panicked_with_it_locked() {
        let control = ExecutionControl::default();
        let panicked = std::panic::catch_unwind(|| {
            let _locked = control.deadline.lock();
            panic!("while the deadline is locked");
        });
        assert!(panicked.is_err());

        let now = Instant::now();
        control.set_deadline(now);

        assert!(control.expire_if_past(now));
    }

    #[test]
    fn options_reject_reused_canceled_control() {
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

        assert!(control.expire_if_past(Instant::now()));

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

        assert!(control.expire_if_past(now));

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
