//! Immutable host status snapshots.

use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;

use tokio::sync::watch;

use crate::{ShutdownPhase, WorkerStatus};

/// Monotonic identity for one complete host snapshot.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HostSnapshotRevision(NonZeroU64);

impl HostSnapshotRevision {
    pub(crate) const INITIAL: Self = Self(NonZeroU64::MIN);
    #[cfg(test)]
    pub(crate) const MAX: Self = Self(NonZeroU64::MAX);

    /// Returns the nonzero host-local revision number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    pub(crate) fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

/// Lifecycle state captured by one complete host snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HostSnapshotState {
    /// The host can still advance through its lifecycle.
    Active(ShutdownPhase),
    /// The host committed its final stopped state.
    Terminal,
}

impl HostSnapshotState {
    /// Returns the captured shutdown phase.
    #[must_use]
    pub const fn phase(self) -> ShutdownPhase {
        match self {
            Self::Active(phase) => phase,
            Self::Terminal => ShutdownPhase::Stopped,
        }
    }

    /// Reports whether the host may accept new work at this revision.
    #[must_use]
    pub const fn admits_work(self) -> bool {
        matches!(self, Self::Active(ShutdownPhase::Running))
    }

    /// Reports whether no later host revision can be committed.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal)
    }
}

/// One complete immutable view of host lifecycle, workers, and queued work.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct HostSnapshot {
    revision: HostSnapshotRevision,
    state: HostSnapshotState,
    workers: Box<[WorkerStatus]>,
    queued: usize,
    background_failures: u64,
}

impl HostSnapshot {
    pub(crate) fn new(
        revision: HostSnapshotRevision,
        phase: ShutdownPhase,
        workers: Vec<WorkerStatus>,
        queued: usize,
        background_failures: u64,
    ) -> Self {
        let state = if phase == ShutdownPhase::Stopped {
            HostSnapshotState::Terminal
        } else {
            HostSnapshotState::Active(phase)
        };

        Self {
            revision,
            state,
            workers: workers.into_boxed_slice(),
            queued,
            background_failures,
        }
    }

    /// Returns this snapshot's host-local revision.
    #[must_use]
    pub const fn revision(&self) -> HostSnapshotRevision {
        self.revision
    }

    /// Returns the captured host lifecycle state.
    #[must_use]
    pub const fn state(&self) -> HostSnapshotState {
        self.state
    }

    /// Returns the captured shutdown phase.
    #[must_use]
    pub const fn phase(&self) -> ShutdownPhase {
        self.state.phase()
    }

    /// Reports whether the host may accept new work at this revision.
    #[must_use]
    pub const fn admits_work(&self) -> bool {
        self.state.admits_work()
    }

    /// Returns fixed worker slots in slot order.
    #[must_use]
    pub fn workers(&self) -> &[WorkerStatus] {
        &self.workers
    }

    /// Returns the number of admitted requests awaiting a lease.
    #[must_use]
    pub const fn queued(&self) -> usize {
        self.queued
    }

    /// Returns detached response-completion failures observed by the host.
    #[must_use]
    pub const fn background_failures(&self) -> u64 {
        self.background_failures
    }

    pub(crate) fn same_facts(&self, other: &Self) -> bool {
        self.state == other.state
            && self.workers == other.workers
            && self.queued == other.queued
            && self.background_failures == other.background_failures
    }
}

/// Result of asking whether a newer complete snapshot exists.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HostSnapshotChange {
    /// A newer complete snapshot is available.
    Changed(Arc<HostSnapshot>),
    /// The latest complete snapshot has the requested revision.
    Unchanged {
        /// Latest complete revision.
        revision: HostSnapshotRevision,
    },
}

/// Reason a complete host snapshot cannot be returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HostSnapshotUnavailable {
    /// The supervisor has not committed its first complete snapshot.
    Incomplete,
    /// The requested revision is ahead of the latest complete revision.
    Stale {
        /// Latest complete revision.
        available: HostSnapshotRevision,
        /// Revision the caller already claimed to observe.
        requested_after: HostSnapshotRevision,
    },
    /// The producer closed without committing a terminal snapshot.
    Closed {
        /// Last complete revision retained by the query path, when any.
        last_complete: Option<HostSnapshotRevision>,
    },
    /// The host exhausted its snapshot revision space.
    RevisionExhausted,
}

impl fmt::Display for HostSnapshotUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => formatter.write_str("host status snapshot is incomplete"),
            Self::Stale {
                available,
                requested_after,
            } => write!(
                formatter,
                "host status revision {} precedes requested revision {}",
                available.get(),
                requested_after.get()
            ),
            Self::Closed {
                last_complete: Some(revision),
            } => write!(
                formatter,
                "host status producer closed after revision {}",
                revision.get()
            ),
            Self::Closed {
                last_complete: None,
            } => formatter.write_str("host status producer closed before its first snapshot"),
            Self::RevisionExhausted => {
                formatter.write_str("host status snapshot revision is exhausted")
            }
        }
    }
}

impl std::error::Error for HostSnapshotUnavailable {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum HostSnapshotPublication {
    Snapshot(Arc<HostSnapshot>),
    Unavailable(HostSnapshotUnavailable),
}

impl HostSnapshotPublication {
    pub(crate) fn revision(&self) -> Option<HostSnapshotRevision> {
        match self {
            Self::Snapshot(snapshot) => Some(snapshot.revision()),
            Self::Unavailable(_) => None,
        }
    }
}

pub(crate) fn latest_snapshot(
    status: &watch::Receiver<HostSnapshotPublication>,
) -> Result<Arc<HostSnapshot>, HostSnapshotUnavailable> {
    latest_snapshot_with(status, || {})
}

fn latest_snapshot_with(
    status: &watch::Receiver<HostSnapshotPublication>,
    after_closure_check: impl FnOnce(),
) -> Result<Arc<HostSnapshot>, HostSnapshotUnavailable> {
    // Once closure is observed, borrowing afterward must see the sender's
    // final value. If the sender closes later, this query linearizes first.
    let producer_closed = status.has_changed().is_err();
    after_closure_check();
    let publication = status.borrow().clone();

    match publication {
        HostSnapshotPublication::Snapshot(snapshot)
            if !producer_closed || snapshot.state() == HostSnapshotState::Terminal =>
        {
            Ok(snapshot)
        }
        HostSnapshotPublication::Snapshot(snapshot) => Err(HostSnapshotUnavailable::Closed {
            last_complete: Some(snapshot.revision()),
        }),
        HostSnapshotPublication::Unavailable(error) if !producer_closed => Err(error),
        HostSnapshotPublication::Unavailable(_) => Err(HostSnapshotUnavailable::Closed {
            last_complete: None,
        }),
    }
}

pub(crate) fn snapshot_after(
    status: &watch::Receiver<HostSnapshotPublication>,
    revision: HostSnapshotRevision,
) -> Result<HostSnapshotChange, HostSnapshotUnavailable> {
    let snapshot = latest_snapshot(status)?;

    match snapshot.revision().cmp(&revision) {
        std::cmp::Ordering::Greater => Ok(HostSnapshotChange::Changed(snapshot)),
        std::cmp::Ordering::Equal => Ok(HostSnapshotChange::Unchanged { revision }),
        std::cmp::Ordering::Less => Err(HostSnapshotUnavailable::Stale {
            available: snapshot.revision(),
            requested_after: revision,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_state_projects_stopped_phase() {
        let snapshot = HostSnapshot::new(
            HostSnapshotRevision::INITIAL,
            ShutdownPhase::Stopped,
            Vec::new(),
            0,
            0,
        );

        assert_eq!(snapshot.state(), HostSnapshotState::Terminal);
        assert_eq!(snapshot.phase(), ShutdownPhase::Stopped);
        assert!(!snapshot.admits_work());
    }

    #[test]
    fn active_state_preserves_phase_and_admission() {
        let running = HostSnapshot::new(
            HostSnapshotRevision::INITIAL,
            ShutdownPhase::Running,
            Vec::new(),
            0,
            0,
        );
        let draining = HostSnapshot::new(
            HostSnapshotRevision::INITIAL,
            ShutdownPhase::Draining,
            Vec::new(),
            0,
            0,
        );

        assert_eq!(running.phase(), ShutdownPhase::Running);
        assert!(running.admits_work());
        assert_eq!(draining.phase(), ShutdownPhase::Draining);
        assert!(!draining.admits_work());
    }

    #[test]
    fn query_distinguishes_new_unchanged_and_caller_ahead_revisions() {
        let first = HostSnapshotRevision::INITIAL;
        let second = first.next().expect("second revision");
        let snapshot = Arc::new(HostSnapshot::new(
            second,
            ShutdownPhase::Running,
            Vec::new(),
            0,
            0,
        ));
        let (_publisher, status) =
            watch::channel(HostSnapshotPublication::Snapshot(Arc::clone(&snapshot)));

        assert_eq!(
            snapshot_after(&status, first),
            Ok(HostSnapshotChange::Changed(snapshot))
        );
        assert_eq!(
            snapshot_after(&status, second),
            Ok(HostSnapshotChange::Unchanged { revision: second })
        );
        let third = second.next().expect("third revision");
        assert_eq!(
            snapshot_after(&status, third),
            Err(HostSnapshotUnavailable::Stale {
                available: second,
                requested_after: third,
            })
        );
    }

    #[test]
    fn closed_active_publication_is_unavailable() {
        let snapshot = Arc::new(HostSnapshot::new(
            HostSnapshotRevision::INITIAL,
            ShutdownPhase::Running,
            Vec::new(),
            0,
            0,
        ));
        let (publisher, status) = watch::channel(HostSnapshotPublication::Snapshot(snapshot));
        drop(publisher);

        assert_eq!(
            latest_snapshot(&status),
            Err(HostSnapshotUnavailable::Closed {
                last_complete: Some(HostSnapshotRevision::INITIAL),
            })
        );
    }

    #[test]
    fn closed_terminal_publication_remains_available() {
        let snapshot = Arc::new(HostSnapshot::new(
            HostSnapshotRevision::INITIAL,
            ShutdownPhase::Stopped,
            Vec::new(),
            0,
            0,
        ));
        let (publisher, status) =
            watch::channel(HostSnapshotPublication::Snapshot(Arc::clone(&snapshot)));
        drop(publisher);

        assert_eq!(latest_snapshot(&status), Ok(snapshot));
    }

    #[test]
    fn terminal_publication_during_query_remains_available() {
        let active = Arc::new(HostSnapshot::new(
            HostSnapshotRevision::INITIAL,
            ShutdownPhase::Running,
            Vec::new(),
            0,
            0,
        ));
        let terminal = Arc::new(HostSnapshot::new(
            HostSnapshotRevision::INITIAL
                .next()
                .expect("terminal revision"),
            ShutdownPhase::Stopped,
            Vec::new(),
            0,
            0,
        ));
        let (publisher, status) = watch::channel(HostSnapshotPublication::Snapshot(active));

        assert_eq!(
            latest_snapshot_with(&status, || {
                publisher.send_replace(HostSnapshotPublication::Snapshot(Arc::clone(&terminal)));
                drop(publisher);
            }),
            Ok(terminal)
        );
    }

    #[test]
    fn closed_initial_publication_reports_no_complete_revision() {
        let (publisher, status) = watch::channel(HostSnapshotPublication::Unavailable(
            HostSnapshotUnavailable::Incomplete,
        ));
        assert_eq!(
            latest_snapshot(&status),
            Err(HostSnapshotUnavailable::Incomplete)
        );
        drop(publisher);

        assert_eq!(
            latest_snapshot(&status),
            Err(HostSnapshotUnavailable::Closed {
                last_complete: None,
            })
        );
    }
}
