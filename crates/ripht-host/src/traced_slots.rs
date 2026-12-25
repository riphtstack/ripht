//! Which worker slots record traces, which requests are sampled, and which
//! idle slot a request runs on.
//!
//! A slot traces when its worker command starts PHP with the function
//! observer. When some slots trace and some don't, a sampled request prefers a
//! traced slot and an unsampled one an untraced slot; either takes the other
//! kind rather than wait. A sampled request that runs on an untraced slot is
//! demoted: it records no trace, and the host snapshot counts it.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::WorkerCommand;

/// Which requests a traced worker records.
///
/// The default samples every request. Sampling decides only whether a request
/// records its trace; it never makes a request wait for a traced worker.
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
    /// Samples every request.
    #[must_use]
    pub fn every() -> Self {
        Self(Sampling::Every)
    }

    /// Samples the first request and then every `n`th one after it. Clones
    /// share one count, so a server and its copies sample together.
    #[must_use]
    pub fn one_in(n: NonZeroU32) -> Self {
        Self(Sampling::OneIn {
            every: n,
            seen: Arc::new(AtomicU32::new(0)),
        })
    }

    /// Samples the requests `decide` returns true for, such as those whose
    /// `traceparent` header has its sampled flag set.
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
