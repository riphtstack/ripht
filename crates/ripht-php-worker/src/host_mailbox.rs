//! Per-request reply slot shared between the background input reader thread and
//! the synchronous PHP execution thread.
//!
//! When a Rust native function calls [`HostPort::request`](crate::HostPort::request)
//! or [`HostPort::call`](crate::HostPort::call), the engine thread sleeps on
//! [`Mailbox`]'s condition variable instead of polling. The input reader wakes
//! it whenever a host reply arrives, a control frame updates
//! [`ExecutionControl`], the host pipe closes, or the request ends.

use std::marker::PhantomData;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ripht_php_protocol::{HostCallResult, HostDecision, MAX_HOST_CALL_ID};
use ripht_php_sapi::ExecutionControl;

use crate::host_port::HostCallOutcome;

/// Which frame answers a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyKind {
    /// A `HostReply` carrying a [`HostDecision`].
    Decision,
    /// A `HostCallReply` carrying a [`HostCallResult`].
    Call,
}

/// A reply the host sent, of either kind.
#[derive(Debug)]
pub(crate) enum Reply {
    Decision(HostDecision),
    Call(HostCallResult),
}

impl Reply {
    fn kind(&self) -> ReplyKind {
        match self {
            Self::Decision(_) => ReplyKind::Decision,
            Self::Call(_) => ReplyKind::Call,
        }
    }
}

/// The answer a pending call waits for, and the slot it lands in.
pub(crate) trait Answer: Sized {
    const KIND: ReplyKind;

    fn take(state: &mut State) -> Option<Self>;
}

impl Answer for HostDecision {
    const KIND: ReplyKind = ReplyKind::Decision;

    fn take(state: &mut State) -> Option<Self> {
        state.decision.take()
    }
}

impl Answer for HostCallResult {
    const KIND: ReplyKind = ReplyKind::Call;

    fn take(state: &mut State) -> Option<Self> {
        state.result.take()
    }
}

#[derive(Debug, Default)]
pub(crate) struct State {
    /// The call whose reply is awaited, and the kind of frame that answers it.
    /// At most one: a second call is refused rather than queued, because a
    /// native runs on the engine thread and a second concurrent native would be
    /// a second engine thread.
    pending: Option<(u64, ReplyKind)>,
    /// The decision the host sent for a pending host request, until the waiter
    /// takes it.
    decision: Option<HostDecision>,
    /// The result the host sent for a pending host call, until the waiter
    /// takes it.
    result: Option<HostCallResult>,
    /// Highest call id handed out on this request.
    last_call_id: u64,
    /// Counts control frames applied by the reader.
    ///
    /// Control state lives in atomics on `ExecutionControl`, which carry no
    /// wake-up of their own. A waiter compares this counter before and after
    /// sleeping, so a control frame applied at any point after it last read
    /// the atomics still wakes it.
    notifications: u64,
    /// The input stream ended or failed; no reply or control will ever arrive.
    closed: bool,
    /// The request completed; the port is no longer usable.
    ended: bool,
}

/// The reply slot for one request.
#[derive(Debug, Default)]
pub(crate) struct Mailbox {
    state: Mutex<State>,
    changed: Condvar,
}

/// What one look at the mailbox and the request's control decided.
enum Step<T> {
    /// The call is over.
    Done(HostCallOutcome<T>),
    /// The call is still open; sleep until an event or this instant.
    Wait(Instant),
}

impl Mailbox {
    /// Locks the state, ignoring poison.
    ///
    /// A native that panics while it holds this lock must not turn every later
    /// call into a second panic. The state is plain data with no invariant
    /// spanning two fields that a panic between two statements could leave
    /// half-written in a harmful way, so it stays readable.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers the next call, or refuses it.
    ///
    /// The refusal is the outcome the caller reports: [`HostCallOutcome::Unavailable`]
    /// once the request ended, [`HostCallOutcome::Busy`] while another call is
    /// pending, and [`HostCallOutcome::WriteFailed`] once `MAX_HOST_CALL_ID`
    /// call ids have been used, which no request reaches in practice.
    pub(crate) fn begin_call<T: Answer>(&self) -> Result<PendingCall<'_, T>, HostCallOutcome<T>> {
        let mut state = self.lock();

        if state.ended {
            return Err(HostCallOutcome::Unavailable);
        }

        if state.pending.is_some() {
            return Err(HostCallOutcome::Busy);
        }

        let call_id = state
            .last_call_id
            .checked_add(1)
            .filter(|call_id| *call_id <= MAX_HOST_CALL_ID)
            .ok_or(HostCallOutcome::WriteFailed)?;

        state.last_call_id = call_id;
        state.pending = Some((call_id, T::KIND));
        state.decision = None;
        state.result = None;

        Ok(PendingCall {
            mailbox: self,
            call_id,
            answer: PhantomData,
        })
    }

    /// Stores the host's reply when it answers the call in flight.
    ///
    /// Any other reply is dropped and reported as `false`: one for a call that
    /// already ended (timed out, or its native panicked), one of the other kind
    /// than the pending call waits for, a repeat of one already stored, or one
    /// that arrives after the request ended. That is how a late reply can never
    /// be handed to a later call.
    pub(crate) fn deliver(&self, call_id: u64, reply: Reply) -> bool {
        let mut state = self.lock();

        if state.ended
            || state.pending != Some((call_id, reply.kind()))
            || state.decision.is_some()
            || state.result.is_some()
        {
            return false;
        }

        match reply {
            Reply::Decision(decision) => state.decision = Some(decision),
            Reply::Call(result) => state.result = Some(result),
        }
        self.changed.notify_all();

        true
    }

    /// Wakes a blocked call to re-read the request's control.
    ///
    /// The reader calls this after it applies each control frame, never before,
    /// so the waiter that wakes is guaranteed to see the new state.
    pub(crate) fn notify(&self) {
        self.lock().notifications += 1;
        self.changed.notify_all();
    }

    /// Records that nothing more will arrive for this request.
    ///
    /// Called when the input stream ends or fails. A blocked call reports
    /// [`HostCallOutcome::Shutdown`].
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    /// Records that the request completed.
    ///
    /// Later calls report [`HostCallOutcome::Unavailable`], and a reply that
    /// arrives afterwards is dropped.
    pub(crate) fn end(&self) {
        self.lock().ended = true;
        self.changed.notify_all();
    }

    /// Reports whether the request completed.
    pub(crate) fn is_ended(&self) -> bool {
        self.lock().ended
    }
}

/// One call registered on a [`Mailbox`], waiting for a `T`.
///
/// Dropping it clears the pending slot on every exit path, including a panic
/// inside the native, so a call that never returned normally cannot leave the
/// request permanently [`HostCallOutcome::Busy`].
pub(crate) struct PendingCall<'a, T> {
    mailbox: &'a Mailbox,
    call_id: u64,
    answer: PhantomData<fn() -> T>,
}

impl<T: Answer> PendingCall<'_, T> {
    /// Returns the id the request frame and its reply carry.
    pub(crate) fn call_id(&self) -> u64 {
        self.call_id
    }

    /// Reports the outcome if the call is already over, without waiting.
    ///
    /// Checked before the request frame is written, so a call that could not
    /// succeed does not ask the host for anything.
    pub(crate) fn settled(
        &self,
        limit: Instant,
        control: &ExecutionControl,
    ) -> Option<HostCallOutcome<T>> {
        let mut state = self.mailbox.lock();

        match step(&mut state, self.call_id, limit, control) {
            Step::Done(outcome) => Some(outcome),
            Step::Wait(_) => None,
        }
    }

    /// Blocks until the call is over.
    ///
    /// The thread sleeps on the condition variable until a reply, a control
    /// notification, a close, an end of the request, or the earlier of `limit`
    /// and the request's own deadline. Nothing ticks: with no event and no
    /// deadline the wake-up is exactly `limit`.
    pub(crate) fn wait(&self, limit: Instant, control: &ExecutionControl) -> HostCallOutcome<T> {
        let mut state = self.mailbox.lock();

        loop {
            let wake = match step(&mut state, self.call_id, limit, control) {
                Step::Done(outcome) => return outcome,
                Step::Wait(wake) => wake,
            };
            let seen = state.notifications;
            let timeout = wake.saturating_duration_since(Instant::now());

            state = self
                .mailbox
                .changed
                .wait_timeout_while(state, timeout, |state| {
                    state.notifications == seen
                        && state.decision.is_none()
                        && state.result.is_none()
                        && !state.closed
                        && !state.ended
                })
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl<T> Drop for PendingCall<'_, T> {
    fn drop(&mut self) {
        let mut state = self.mailbox.lock();

        if state
            .pending
            .is_some_and(|(call_id, _)| call_id == self.call_id)
        {
            state.pending = None;
            state.decision = None;
            state.result = None;
        }
    }
}

/// Decides the call from the mailbox and the request's control.
///
/// Precedence, highest first: a reply that has arrived; the request having
/// ended; the input stream having closed; the request deadline; the client
/// having closed; a host abort; the call's own timeout. A reply that is already
/// here wins over a signal that arrived after it, and the request's own limits
/// win over a call timeout that would expire at the same moment.
fn step<T: Answer>(
    state: &mut State,
    call_id: u64,
    limit: Instant,
    control: &ExecutionControl,
) -> Step<T> {
    if state.pending == Some((call_id, T::KIND))
        && let Some(answer) = T::take(state)
    {
        return Step::Done(HostCallOutcome::Reply(answer));
    }

    if state.ended {
        return Step::Done(HostCallOutcome::Unavailable);
    }

    if state.closed {
        return Step::Done(HostCallOutcome::Shutdown);
    }

    let now = Instant::now();
    let request_remaining = control.deadline_remaining(now);

    if request_remaining == Some(Duration::ZERO) {
        return Step::Done(HostCallOutcome::DeadlineExceeded);
    }

    if control.is_client_closed() {
        return Step::Done(HostCallOutcome::ClientClosed);
    }

    if control.is_cancelled() {
        return Step::Done(HostCallOutcome::HostAbort);
    }

    if now >= limit {
        return Step::Done(HostCallOutcome::TimedOut);
    }

    let request_deadline = request_remaining.and_then(|remaining| now.checked_add(remaining));

    Step::Wait(request_deadline.map_or(limit, |deadline| deadline.min(limit)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use ripht_php_protocol::{HostDeferral, HostRefusal};

    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    fn later(after: Duration) -> Instant {
        Instant::now() + after
    }

    fn refusal() -> HostDecision {
        HostDecision::Refused {
            reason: HostRefusal::Rejected,
        }
    }

    #[test]
    fn call_ids_are_monotonic_from_one_and_bounded_by_the_protocol() {
        let mailbox = Mailbox::default();

        for expected in 1..=3 {
            let call = mailbox.begin_call::<HostDecision>().expect("call");

            assert_eq!(call.call_id(), expected);
        }

        mailbox.lock().last_call_id = MAX_HOST_CALL_ID - 1;

        let last = mailbox.begin_call::<HostDecision>().expect("last call id");

        assert_eq!(last.call_id(), MAX_HOST_CALL_ID);
        drop(last);

        assert_eq!(
            mailbox.begin_call::<HostDecision>().err(),
            Some(HostCallOutcome::WriteFailed),
            "an exhausted id space refuses the call"
        );
    }

    #[test]
    fn a_second_call_is_busy_until_the_first_ends() {
        let mailbox = Mailbox::default();
        let first = mailbox.begin_call::<HostDecision>().expect("first call");

        assert_eq!(
            mailbox.begin_call::<HostDecision>().err(),
            Some(HostCallOutcome::Busy)
        );

        drop(first);

        assert!(mailbox.begin_call::<HostDecision>().is_ok());
    }

    #[test]
    fn an_ended_request_refuses_calls_and_drops_replies() {
        let mailbox = Mailbox::default();
        let call = mailbox.begin_call::<HostDecision>().expect("call");

        mailbox.end();

        assert!(mailbox.is_ended());
        assert!(!mailbox.deliver(call.call_id(), Reply::Decision(HostDecision::Accepted)));
        assert_eq!(
            mailbox.begin_call::<HostDecision>().err(),
            Some(HostCallOutcome::Unavailable)
        );
    }

    #[test]
    fn only_the_first_reply_for_the_pending_call_is_kept() {
        let mailbox = Mailbox::default();
        let call = mailbox.begin_call::<HostDecision>().expect("call");
        let control = ExecutionControl::default();

        assert!(
            !mailbox.deliver(call.call_id() + 1, Reply::Decision(refusal())),
            "wrong call id"
        );
        assert!(mailbox.deliver(call.call_id(), Reply::Decision(HostDecision::Accepted)));
        assert!(
            !mailbox.deliver(call.call_id(), Reply::Decision(refusal())),
            "a repeat"
        );
        assert_eq!(
            call.wait(later(LONG), &control),
            HostCallOutcome::Reply(HostDecision::Accepted)
        );
    }

    #[test]
    fn a_reply_for_an_ended_call_is_not_handed_to_the_next_one() {
        let mailbox = Mailbox::default();
        let control = ExecutionControl::default();
        let first = mailbox.begin_call::<HostDecision>().expect("first call");
        let first_id = first.call_id();

        drop(first);

        let second = mailbox.begin_call::<HostDecision>().expect("second call");

        assert!(!mailbox.deliver(first_id, Reply::Decision(refusal())));
        assert_eq!(
            second.wait(later(Duration::ZERO), &control),
            HostCallOutcome::TimedOut
        );
    }

    /// Each row lists what is true when the call looks, and the one outcome it
    /// must report. Every row has the lower-precedence conditions true as well,
    /// so a row passes only if the ordering holds, not merely if its own
    /// condition is detected.
    #[test]
    fn the_wait_ends_by_the_documented_precedence() {
        struct Case {
            reply: bool,
            closed: bool,
            deadline: bool,
            client_closed: bool,
            cancelled: bool,
            expired: bool,
            expected: HostCallOutcome,
        }

        let cases = [
            Case {
                reply: true,
                closed: true,
                deadline: true,
                client_closed: true,
                cancelled: true,
                expired: true,
                expected: HostCallOutcome::Reply(HostDecision::Accepted),
            },
            Case {
                reply: false,
                closed: true,
                deadline: true,
                client_closed: true,
                cancelled: true,
                expired: true,
                expected: HostCallOutcome::Shutdown,
            },
            Case {
                reply: false,
                closed: false,
                deadline: true,
                client_closed: true,
                cancelled: true,
                expired: true,
                expected: HostCallOutcome::DeadlineExceeded,
            },
            Case {
                reply: false,
                closed: false,
                deadline: false,
                client_closed: true,
                cancelled: true,
                expired: true,
                expected: HostCallOutcome::ClientClosed,
            },
            Case {
                reply: false,
                closed: false,
                deadline: false,
                client_closed: false,
                cancelled: true,
                expired: true,
                expected: HostCallOutcome::HostAbort,
            },
            Case {
                reply: false,
                closed: false,
                deadline: false,
                client_closed: false,
                cancelled: false,
                expired: true,
                expected: HostCallOutcome::TimedOut,
            },
        ];

        for case in cases {
            let mailbox = Mailbox::default();
            let control = ExecutionControl::default();
            let call = mailbox.begin_call::<HostDecision>().expect("call");
            let limit = if case.expired {
                Instant::now()
            } else {
                later(LONG)
            };

            if case.reply {
                assert!(mailbox.deliver(call.call_id(), Reply::Decision(HostDecision::Accepted)));
            }

            if case.closed {
                mailbox.close();
            }

            if case.deadline {
                control.set_deadline(Instant::now());
            }

            if case.client_closed {
                control.mark_client_closed();
            }

            if case.cancelled {
                control.cancel();
            }

            assert_eq!(
                call.wait(limit, &control),
                case.expected,
                "outcome for reply={} closed={} deadline={} client_closed={} cancelled={} expired={}",
                case.reply,
                case.closed,
                case.deadline,
                case.client_closed,
                case.cancelled,
                case.expired,
            );
        }
    }

    #[test]
    fn a_call_that_is_already_over_settles_without_waiting() {
        let mailbox = Mailbox::default();
        let control = ExecutionControl::default();
        let call = mailbox.begin_call::<HostDecision>().expect("call");

        assert_eq!(call.settled(later(LONG), &control), None);

        control.mark_client_closed();

        assert_eq!(
            call.settled(later(LONG), &control),
            Some(HostCallOutcome::ClientClosed)
        );
    }

    #[test]
    fn the_request_deadline_ends_the_wait_before_the_call_timeout() {
        let mailbox = Mailbox::default();
        let call = mailbox.begin_call::<HostDecision>().expect("call");
        let started = Instant::now();
        let control = ExecutionControl::with_deadline(started + Duration::from_millis(50));
        let outcome = call.wait(later(LONG), &control);

        assert_eq!(outcome, HostCallOutcome::DeadlineExceeded);
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_notification_wakes_the_wait_to_read_the_new_control_state() {
        let mailbox = Arc::new(Mailbox::default());
        let control = Arc::new(ExecutionControl::default());
        let call = mailbox.begin_call::<HostDecision>().expect("call");
        let signaller = {
            let mailbox = Arc::clone(&mailbox);
            let control = Arc::clone(&control);

            thread::spawn(move || {
                control.mark_client_closed();
                mailbox.notify();
            })
        };
        let outcome = call.wait(later(LONG), &control);

        signaller.join().expect("signaller");

        assert_eq!(outcome, HostCallOutcome::ClientClosed);
    }

    #[test]
    fn a_poisoned_lock_does_not_wedge_the_mailbox() {
        let mailbox = Arc::new(Mailbox::default());
        let control = ExecutionControl::default();
        let poisoner = {
            let mailbox = Arc::clone(&mailbox);

            thread::spawn(move || {
                let _held = mailbox.state.lock().expect("state lock");

                panic!("panic while holding the mailbox lock");
            })
        };

        assert!(poisoner.join().is_err());
        assert!(mailbox.state.is_poisoned());

        let call = mailbox
            .begin_call::<HostDecision>()
            .expect("call after poison");

        assert!(mailbox.deliver(call.call_id(), Reply::Decision(HostDecision::Accepted)));
        mailbox.notify();
        assert_eq!(
            call.wait(later(LONG), &control),
            HostCallOutcome::Reply(HostDecision::Accepted)
        );

        mailbox.close();
        mailbox.end();

        assert!(mailbox.is_ended());
    }

    #[test]
    fn a_deferral_is_a_reply_not_a_failure() {
        let mailbox = Mailbox::default();
        let control = ExecutionControl::default();
        let call = mailbox.begin_call::<HostDecision>().expect("call");
        let decision = HostDecision::Deferred {
            reason: HostDeferral::Busy,
        };

        assert!(mailbox.deliver(call.call_id(), Reply::Decision(decision)));
        assert_eq!(
            call.wait(later(LONG), &control),
            HostCallOutcome::Reply(decision)
        );
    }
}
