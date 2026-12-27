//! Request sampling and worker-slot routing for partial-pool PHP tracing.
//!
//! Starting PHP with the function observer adds a tiny per-call overhead
//! (~2 ns/call) to every PHP call in that worker, even when no patterns match.
//! To keep most workers at zero overhead in production, enable
//! [`WorkerCommand::function_tracing`] on only a subset of worker slots and
//! choose which requests to sample with [`TraceSample`].
//!
//! When a pool has both traced and untraced workers:
//!
//! - Sampled requests prefer an idle traced worker.
//! - Unsampled requests prefer an idle untraced worker.
//! - Neither waits for its preferred kind when another worker is idle.
//! - If a sampled request lands on an untraced worker because every traced
//!   worker is busy, it runs untraced and increments
//!   [`HostSnapshot::trace_demoted`](crate::HostSnapshot::trace_demoted).

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::WorkerCommand;

/// Rule choosing which HTTP requests record a PHP function trace.
///
/// Passed to [`ServerBuilder::trace_sample`](crate::ServerBuilder::trace_sample).
/// Defaults to [`TraceSample::every`]. Sampling only decides whether a request
/// records its trace and which idle worker it prefers; it never delays a
/// request waiting for a traced worker.
///
/// # Examples
///
/// Sample 1 in 10 requests:
///
/// ```
/// use std::num::NonZeroU32;
/// use ripht_host::TraceSample;
///
/// let sample = TraceSample::one_in(NonZeroU32::new(10).expect("nonzero"));
/// # let _ = sample;
/// ```
///
/// Or follow an upstream W3C `traceparent` header's sampled flag:
///
/// ```
/// use ripht_host::TraceSample;
///
/// fn upstream_sampled(request: &axum::http::request::Parts) -> bool {
///     request
///         .headers
///         .get("traceparent")
///         .and_then(|value| value.to_str().ok()?.split('-').nth(3))
///         .and_then(|flags| u8::from_str_radix(flags, 16).ok())
///         .is_some_and(|flags| flags & 1 == 1)
/// }
///
/// let sample = TraceSample::from_request(upstream_sampled);
/// # let _ = sample;
/// ```
#[derive(Clone, Default)]
pub struct TraceSample(Sampling);

#[derive(Clone, Default)]
enum Sampling {
    #[default]
    Every,
    OneIn {
        every: NonZeroU32,
        seen: Arc<AtomicU32>,
    },
    Request(fn(&http::request::Parts) -> bool),
}

impl TraceSample {
    /// Records a trace on every request handled by a traced worker (the default).
    #[must_use]
    pub fn every() -> Self {
        Self(Sampling::Every)
    }

    /// Records the first request and every `n`th request afterward.
    ///
    /// Clones share one atomic counter so the ratio holds across the whole server.
    #[must_use]
    pub fn one_in(n: NonZeroU32) -> Self {
        Self(Sampling::OneIn {
            every: n,
            seen: Arc::new(AtomicU32::new(0)),
        })
    }

    /// Calls `decide` on each incoming request's headers/URI and traces when it
    /// returns `true` (for example checking a W3C `traceparent` header or debug
    /// query/cookie flag).
    #[must_use]
    pub fn from_request(decide: fn(&http::request::Parts) -> bool) -> Self {
        Self(Sampling::Request(decide))
    }

    pub(crate) fn samples(&self, request: &http::request::Parts) -> bool {
        match &self.0 {
            Sampling::Every => true,
            Sampling::OneIn { every, seen } => {
                seen.fetch_add(1, Ordering::Relaxed) % every.get() == 0
            }
            Sampling::Request(decide) => decide(request),
        }
    }
}

impl fmt::Debug for TraceSample {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Sampling::Every => formatter.write_str("TraceSample::every()"),
            Sampling::OneIn { every, .. } => write!(formatter, "TraceSample::one_in({every})"),
            Sampling::Request(_) => formatter.write_str("TraceSample::from_request(..)"),
        }
    }
}

/// The traced and untraced slots of one pool.
pub(crate) struct TracedSlots {
    /// Whether each slot traces, by slot id; empty when every slot is of one
    /// kind.
    traced: Vec<bool>,
}

impl TracedSlots {
    pub(crate) fn new(commands: &BTreeMap<u32, WorkerCommand>) -> Self {
        let traces = commands
            .values()
            .map(WorkerCommand::traces)
            .collect::<Vec<_>>();
        let mixed = traces.contains(&true) && traces.contains(&false);
        let mut traced = Vec::new();
        if mixed {
            for (slot_id, command) in commands {
                let at = *slot_id as usize;
                if traced.len() <= at {
                    traced.resize(at + 1, false);
                }
                traced[at] = command.traces();
            }
        }

        Self { traced }
    }

    fn traces(&self, slot_id: u32) -> bool {
        self.traced.get(slot_id as usize).copied().unwrap_or(false)
    }

    fn mixed(&self) -> bool {
        !self.traced.is_empty()
    }

    /// Whether a slot is sent the pool's trace selection. In a pool where
    /// every slot is of one kind, every slot is, so a pool started without
    /// the observer still reports the refusal.
    pub(crate) fn receives_selection(&self, slot_id: u32) -> bool {
        !self.mixed() || self.traces(slot_id)
    }

    /// Sorts idle slots by kind once, in slot order.
    pub(crate) fn idle(&self, idle: impl Iterator<Item = u32>) -> IdleSlots {
        let mut slots = IdleSlots::default();
        for slot_id in idle {
            if self.traces(slot_id) {
                slots.traced.push_back(slot_id);
            } else {
                slots.untraced.push_back(slot_id);
            }
        }
        slots
    }

    /// Whether a sampled request running on `slot_id` lost its trace.
    pub(crate) fn demotes(&self, slot_id: u32, sampled: bool) -> bool {
        self.mixed() && sampled && !self.traces(slot_id)
    }
}

/// A pool's idle slots, by kind. A pool of one kind keeps them all in
/// `untraced`, in slot order.
#[derive(Default)]
pub(crate) struct IdleSlots {
    traced: VecDeque<u32>,
    untraced: VecDeque<u32>,
}

impl IdleSlots {
    /// The next idle slot of the kind a request prefers, or of the other kind
    /// rather than wait.
    pub(crate) fn take(&mut self, sampled: bool) -> Option<u32> {
        let (preferred, other) = if sampled {
            (&mut self.traced, &mut self.untraced)
        } else {
            (&mut self.untraced, &mut self.traced)
        };
        preferred.pop_front().or_else(|| other.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(traced: &[bool]) -> TracedSlots {
        let commands = traced
            .iter()
            .enumerate()
            .map(|(slot_id, traces)| {
                let program = std::env::current_exe().expect("test executable");
                let command = WorkerCommand::new(program)
                    .expect("command")
                    .function_tracing(*traces);
                (u32::try_from(slot_id).expect("slot id"), command)
            })
            .collect();
        TracedSlots::new(&commands)
    }

    #[test]
    fn each_request_prefers_its_kind_of_slot_and_takes_the_other_rather_than_wait() {
        let pool = slots(&[false, false, true]);
        let mut idle = pool.idle([0, 1, 2].into_iter());

        assert_eq!(idle.take(true), Some(2));
        assert_eq!(idle.take(true), Some(0));
        assert_eq!(idle.take(false), Some(1));
        assert_eq!(idle.take(false), None);
        assert_eq!(pool.idle([2].into_iter()).take(false), Some(2));
    }

    #[test]
    fn only_a_sampled_request_on_an_untraced_slot_is_demoted() {
        let pool = slots(&[false, true]);

        assert!(pool.demotes(0, true));
        assert!(!pool.demotes(1, true));
        assert!(!pool.demotes(0, false));
        assert!(!pool.demotes(1, false));
    }

    #[test]
    fn a_pool_of_one_kind_routes_in_slot_order_and_demotes_nothing() {
        for traced in [true, false] {
            let pool = slots(&[traced; 3]);

            assert_eq!(pool.idle([1, 2].into_iter()).take(true), Some(1));
            assert_eq!(pool.idle([1, 2].into_iter()).take(false), Some(1));
            assert!(!pool.demotes(1, true));
            assert!(pool.receives_selection(0));
        }
    }

    #[test]
    fn a_mixed_pool_sends_its_selection_to_traced_slots_only() {
        let pool = slots(&[false, true]);

        assert!(!pool.receives_selection(0));
        assert!(pool.receives_selection(1));
    }

    #[test]
    fn one_in_samples_the_first_request_and_every_nth_after() {
        let sample = TraceSample::one_in(NonZeroU32::new(3).expect("nonzero"));
        let (request, ()) = http::Request::new(()).into_parts();

        let sampled: Vec<bool> = (0..7).map(|_| sample.samples(&request)).collect();

        assert_eq!(sampled, [true, false, false, true, false, false, true]);
    }
}
