//! Pure lifecycle state machine for a managed child service.
//!
//! Computes phase transitions, deadline tightening, and signal actions without
//! performing I/O so every transition rule can be unit-tested deterministically.

use tokio::time::Instant;

use crate::process::{ProcessIdentity, ProcessSignal};

use super::types::{
    ManagedServiceExit, ManagedServiceHealth, ManagedServiceOutcome, ManagedServicePhase,
    ManagedServiceReadiness, ManagedServiceRefusal, ManagedServiceStatus,
};

pub(super) enum ServiceEvent {
    Ready,
    Refused {
        refusal: ManagedServiceRefusal,
        kill_at: Option<Instant>,
    },
    Health(ManagedServiceHealth),
    AcceptStop,
    Drain {
        stop_at: Option<Instant>,
        kill_at: Option<Instant>,
    },
    Stop {
        kill_at: Option<Instant>,
        forced: bool,
    },
    Deadline(Instant),
    ChildExited(ManagedServiceExit),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ServiceAction {
    SignalRoot(ProcessSignal),
    SignalTree(ProcessSignal),
}

pub(super) struct ServiceState {
    status: ManagedServiceStatus,
    drain_signal: Option<ProcessSignal>,
    stop_signal: ProcessSignal,
    stop_at: Option<Instant>,
    kill_at: Option<Instant>,
    stop_requested: bool,
}

impl ServiceState {
    pub(super) fn new(
        generation: std::num::NonZeroU64,
        root: ProcessIdentity,
        drain_signal: Option<ProcessSignal>,
        stop_signal: ProcessSignal,
    ) -> Self {
        Self {
            status: ManagedServiceStatus {
                generation,
                root,
                phase: ManagedServicePhase::Booting,
                revision: 0,
                readiness: ManagedServiceReadiness::Pending,
                health: ManagedServiceHealth::Unknown,
                stop_deadline: None,
                kill_deadline: None,
                forced: false,
                outcome: None,
            },
            drain_signal,
            stop_signal,
            stop_at: None,
            kill_at: None,
            stop_requested: false,
        }
    }

    pub(super) fn status(&self) -> &ManagedServiceStatus {
        &self.status
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        [self.stop_at, self.kill_at].into_iter().flatten().min()
    }

    pub(super) fn reduce(&mut self, event: ServiceEvent) -> Vec<ServiceAction> {
        let before = self.status.clone();
        let mut actions = Vec::new();

        match event {
            ServiceEvent::Ready => self.ready(),
            ServiceEvent::Refused { refusal, kill_at } => {
                self.refused(refusal, kill_at, &mut actions);
            }
            ServiceEvent::Health(health) => self.health(health),
            ServiceEvent::AcceptStop => self.accept_stop(),
            ServiceEvent::Drain { stop_at, kill_at } => {
                self.drain(stop_at, kill_at, &mut actions);
            }
            ServiceEvent::Stop { kill_at, forced } => {
                self.stop(kill_at, forced, &mut actions);
            }
            ServiceEvent::Deadline(now) => self.deadline(now, &mut actions),
            ServiceEvent::ChildExited(exit) => self.child_exited(exit),
        }

        self.sync_deadlines();
        if self.status != before {
            self.status.revision = before.revision.saturating_add(1);
        }

        actions
    }

    pub(super) fn fail(&mut self, message: String) {
        if self.status.phase.is_terminal() {
            return;
        }

        let revision = self.status.revision.saturating_add(1);
        self.clear_deadlines();
        self.status.phase = ManagedServicePhase::Failed;
        self.status.outcome = Some(ManagedServiceOutcome::Failed { message });
        self.status.revision = revision;
    }

    fn ready(&mut self) {
        if self.status.phase != ManagedServicePhase::Booting {
            return;
        }

        self.status.phase = ManagedServicePhase::Ready;
        self.status.readiness = ManagedServiceReadiness::Ready;
    }

    fn refused(
        &mut self,
        refusal: ManagedServiceRefusal,
        kill_at: Option<Instant>,
        actions: &mut Vec<ServiceAction>,
    ) {
        if self.status.phase != ManagedServicePhase::Booting {
            return;
        }

        self.status.readiness = ManagedServiceReadiness::Refused(refusal);
        self.stop_requested = true;
        self.status.phase = ManagedServicePhase::Stopping;
        self.kill_at = earlier(self.kill_at, kill_at);
        actions.push(ServiceAction::SignalTree(self.stop_signal));
    }

    fn health(&mut self, health: ManagedServiceHealth) {
        if !self.status.phase.is_terminal() {
            self.status.health = health;
        }
    }

    fn accept_stop(&mut self) {
        if self.status.phase != ManagedServicePhase::Draining {
            return;
        }

        self.stop_at = None;
        self.status.phase = ManagedServicePhase::Stopping;
    }

    fn drain(
        &mut self,
        stop_at: Option<Instant>,
        kill_at: Option<Instant>,
        actions: &mut Vec<ServiceAction>,
    ) {
        if self.status.phase.is_terminal() || self.status.forced {
            return;
        }

        if self.status.phase == ManagedServicePhase::Stopping {
            self.kill_at = earlier(self.kill_at, kill_at);

            return;
        }

        let entering = self.status.phase != ManagedServicePhase::Draining;
        self.stop_requested = true;
        self.status.phase = ManagedServicePhase::Draining;
        self.stop_at = earlier(self.stop_at, stop_at);
        self.kill_at = earlier(self.kill_at, kill_at);
        if let (Some(stop), Some(kill)) = (self.stop_at, self.kill_at)
            && stop > kill
        {
            self.stop_at = Some(kill);
        }
        if entering && let Some(signal) = self.drain_signal {
            actions.push(ServiceAction::SignalRoot(signal));
        }
    }

    fn stop(&mut self, kill_at: Option<Instant>, forced: bool, actions: &mut Vec<ServiceAction>) {
        if self.status.phase.is_terminal() {
            return;
        }
        if self.status.forced && !forced {
            return;
        }

        self.stop_requested = true;
        self.stop_at = None;
        self.kill_at = earlier(self.kill_at, kill_at);
        if forced {
            if !self.status.forced {
                actions.push(ServiceAction::SignalTree(ProcessSignal::Kill));
            }
            self.status.forced = true;
            self.kill_at = None;
        } else if self.status.phase != ManagedServicePhase::Stopping {
            actions.push(ServiceAction::SignalTree(self.stop_signal));
        }
        self.status.phase = ManagedServicePhase::Stopping;
    }

    fn deadline(&mut self, now: Instant, actions: &mut Vec<ServiceAction>) {
        if self.status.phase.is_terminal() {
            return;
        }

        if self.stop_at.is_some_and(|deadline| deadline <= now) {
            self.stop_at = None;
            self.status.phase = ManagedServicePhase::Stopping;
            actions.push(ServiceAction::SignalTree(self.stop_signal));
        }
        if self.kill_at.is_some_and(|deadline| deadline <= now) {
            self.kill_at = None;
            self.status.phase = ManagedServicePhase::Stopping;
            if !self.status.forced {
                actions.push(ServiceAction::SignalTree(ProcessSignal::Kill));
            }
            self.status.forced = true;
        }
    }

    fn child_exited(&mut self, exit: ManagedServiceExit) {
        if self.status.phase.is_terminal() {
            return;
        }

        self.clear_deadlines();
        let outcome = match &self.status.readiness {
            ManagedServiceReadiness::Refused(refusal) => ManagedServiceOutcome::Refused {
                refusal: refusal.clone(),
                exit,
            },
            _ if self.stop_requested => ManagedServiceOutcome::Stopped {
                exit,
                forced: self.status.forced,
            },
            _ => ManagedServiceOutcome::Exited { exit },
        };
        self.status.phase = if matches!(&outcome, ManagedServiceOutcome::Stopped { .. }) {
            ManagedServicePhase::Stopped
        } else {
            ManagedServicePhase::Failed
        };
        self.status.outcome = Some(outcome);
    }

    fn sync_deadlines(&mut self) {
        self.status.stop_deadline = self.stop_at;
        self.status.kill_deadline = self.kill_at;
    }

    fn clear_deadlines(&mut self) {
        self.stop_at = None;
        self.kill_at = None;
        self.sync_deadlines();
    }
}

fn earlier(current: Option<Instant>, candidate: Option<Instant>) -> Option<Instant> {
    match (current, candidate) {
        (Some(current), Some(candidate)) => Some(current.min(candidate)),
        (Some(current), None) => Some(current),
        (None, candidate) => candidate,
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use super::*;

    fn state() -> ServiceState {
        ServiceState::new(
            NonZeroU64::new(7).expect("generation"),
            ProcessIdentity::current().expect("current identity"),
            Some(ProcessSignal::Urgent),
            ProcessSignal::Terminate,
        )
    }

    #[test]
    fn repeats_do_not_advance_revision() {
        let mut state = state();

        state.reduce(ServiceEvent::Ready);
        let revision = state.status().revision;
        state.reduce(ServiceEvent::Ready);

        assert_eq!(state.status().revision, revision);
    }

    #[test]
    fn drain_tightens_deadlines_and_escalates_once() {
        let mut state = state();
        state.reduce(ServiceEvent::Ready);
        let now = Instant::now();

        assert_eq!(
            state.reduce(ServiceEvent::Drain {
                stop_at: Some(now + std::time::Duration::from_secs(2)),
                kill_at: Some(now + std::time::Duration::from_secs(4)),
            }),
            vec![ServiceAction::SignalRoot(ProcessSignal::Urgent)]
        );
        assert_eq!(
            state.status().stop_deadline,
            Some(now + std::time::Duration::from_secs(2))
        );
        assert_eq!(
            state.status().kill_deadline,
            Some(now + std::time::Duration::from_secs(4))
        );
        let initial_revision = state.status().revision;
        assert!(
            state
                .reduce(ServiceEvent::Drain {
                    stop_at: Some(now + std::time::Duration::from_secs(3)),
                    kill_at: Some(now + std::time::Duration::from_secs(5)),
                })
                .is_empty()
        );
        assert_eq!(state.status().revision, initial_revision);
        assert!(
            state
                .reduce(ServiceEvent::Drain {
                    stop_at: Some(now + std::time::Duration::from_secs(3)),
                    kill_at: Some(now + std::time::Duration::from_secs(3)),
                })
                .is_empty()
        );
        assert_eq!(state.status().revision, initial_revision + 1);
        assert_eq!(
            state.status().kill_deadline,
            Some(now + std::time::Duration::from_secs(3))
        );
        assert_eq!(
            state.reduce(ServiceEvent::Deadline(
                now + std::time::Duration::from_secs(2)
            )),
            vec![ServiceAction::SignalTree(ProcessSignal::Terminate)]
        );
        assert_eq!(
            state.reduce(ServiceEvent::Deadline(
                now + std::time::Duration::from_secs(3)
            )),
            vec![ServiceAction::SignalTree(ProcessSignal::Kill)]
        );
        let forced_revision = state.status().revision;
        assert!(state.status().forced);
        assert!(
            state
                .reduce(ServiceEvent::Deadline(
                    now + std::time::Duration::from_secs(5)
                ))
                .is_empty()
        );
        assert_eq!(state.status().revision, forced_revision);
    }

    #[test]
    fn accepted_stop_suppresses_soft_signal_but_retains_forced_deadline() {
        let mut state = state();
        state.reduce(ServiceEvent::Ready);
        let now = Instant::now();
        state.reduce(ServiceEvent::Drain {
            stop_at: Some(now + std::time::Duration::from_secs(2)),
            kill_at: Some(now + std::time::Duration::from_secs(4)),
        });

        assert!(state.reduce(ServiceEvent::AcceptStop).is_empty());
        assert_eq!(state.status().phase, ManagedServicePhase::Stopping);
        assert_eq!(state.status().stop_deadline, None);
        assert_eq!(
            state.status().kill_deadline,
            Some(now + std::time::Duration::from_secs(4))
        );
        assert_eq!(
            state.next_deadline(),
            Some(now + std::time::Duration::from_secs(4))
        );
        assert!(
            state
                .reduce(ServiceEvent::Deadline(
                    now + std::time::Duration::from_secs(2)
                ))
                .is_empty()
        );
        assert_eq!(
            state.reduce(ServiceEvent::Deadline(
                now + std::time::Duration::from_secs(4)
            )),
            vec![ServiceAction::SignalTree(ProcessSignal::Kill)]
        );
    }

    #[test]
    fn accepted_stop_can_gain_and_tighten_a_hard_deadline() {
        let mut state = state();
        let now = Instant::now();
        let early = now + std::time::Duration::from_secs(1);
        let late = now + std::time::Duration::from_secs(10);

        state.reduce(ServiceEvent::Drain {
            stop_at: None,
            kill_at: None,
        });
        state.reduce(ServiceEvent::AcceptStop);

        for deadline in [late, early, late] {
            assert!(
                state
                    .reduce(ServiceEvent::Drain {
                        stop_at: Some(now),
                        kill_at: Some(deadline),
                    })
                    .is_empty()
            );

            assert_eq!(state.status().phase, ManagedServicePhase::Stopping);

            assert_eq!(state.status().stop_deadline, None);
        }

        assert_eq!(state.status().kill_deadline, Some(early));

        assert_eq!(
            state.reduce(ServiceEvent::Deadline(early)),
            vec![ServiceAction::SignalTree(ProcessSignal::Kill)]
        );
    }

    #[test]
    fn repeated_drain_renormalizes_the_combined_deadlines() {
        let mut state = state();
        state.reduce(ServiceEvent::Ready);
        let now = Instant::now();

        state.reduce(ServiceEvent::Drain {
            stop_at: Some(now + std::time::Duration::from_secs(10)),
            kill_at: Some(now + std::time::Duration::from_secs(20)),
        });
        assert!(
            state
                .reduce(ServiceEvent::Drain {
                    stop_at: None,
                    kill_at: Some(now + std::time::Duration::from_secs(5)),
                })
                .is_empty()
        );

        assert_eq!(
            state.status().stop_deadline,
            Some(now + std::time::Duration::from_secs(5))
        );
        assert_eq!(
            state.status().kill_deadline,
            Some(now + std::time::Duration::from_secs(5))
        );
    }

    #[test]
    fn refusal_survives_reap_as_terminal_truth() {
        let mut state = state();
        let refusal = ManagedServiceRefusal {
            message: "address in use".to_string(),
            exit_code: Some(78),
        };

        state.reduce(ServiceEvent::Refused {
            refusal: refusal.clone(),
            kill_at: None,
        });
        state.reduce(ServiceEvent::ChildExited(ManagedServiceExit {
            code: Some(78),
            signal: None,
        }));

        assert_eq!(state.status().phase, ManagedServicePhase::Failed);
        assert!(matches!(
            state.status().outcome.as_ref(),
            Some(ManagedServiceOutcome::Refused { refusal: found, .. }) if found == &refusal
        ));
        assert_eq!(state.status().stop_deadline, None);
        assert_eq!(state.status().kill_deadline, None);
    }

    #[test]
    fn lifecycle_failure_clears_both_deadlines() {
        let mut state = state();
        let now = Instant::now();
        state.reduce(ServiceEvent::Ready);
        state.reduce(ServiceEvent::Drain {
            stop_at: Some(now + std::time::Duration::from_secs(2)),
            kill_at: Some(now + std::time::Duration::from_secs(4)),
        });

        state.fail("observer failed".to_string());

        assert_eq!(state.status().phase, ManagedServicePhase::Failed);
        assert_eq!(state.status().stop_deadline, None);
        assert_eq!(state.status().kill_deadline, None);
    }
}
