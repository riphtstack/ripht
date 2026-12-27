//! Point-in-time status snapshots of the host's lifecycle, worker slots,
//! request queue, held SSE streams, and trace demotions.
//!
//! Read the latest [`HostSnapshot`] without blocking worker dispatch via
//! [`ServerControl::snapshot`](crate::ServerControl::snapshot), or poll for
//! changes since a previous [`HostSnapshotCursor`] via
//! [`ServerControl::snapshot_after`](crate::ServerControl::snapshot_after).

use std::fmt;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU64;
use std::sync::Arc;

use tokio::sync::watch;

use crate::{ShutdownPhase, WorkerStatus};

#[derive(Debug)]
struct HostSnapshotMarker {
    process_id: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct HostSnapshotOrigin {
    marker: Arc<HostSnapshotMarker>,
}

impl PartialEq for HostSnapshotOrigin {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.marker, &other.marker)
    }
}

impl Eq for HostSnapshotOrigin {}

impl Hash for HostSnapshotOrigin {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.marker).hash(state);
    }
}

impl HostSnapshotOrigin {
    pub(crate) fn allocate() -> Self {
        Self {
            marker: Arc::new(HostSnapshotMarker {
                process_id: std::process::id(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn test(process_id: u32, _sequence: NonZeroU64) -> Self {
        Self {
            marker: Arc::new(HostSnapshotMarker { process_id }),
        }
    }

    pub(crate) fn initial_cursor(&self) -> HostSnapshotCursor {
        HostSnapshotCursor {
            origin: self.clone(),
            revision: NonZeroU64::MIN,
        }
    }
}

/// Opaque position within one host runtime's snapshot history.
///
/// A cursor is valid only for the runtime and process that created it. Pass a
/// cursor returned by [`HostSnapshot::cursor`] back to that runtime when
/// asking whether its status changed.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct HostSnapshotCursor {
    origin: HostSnapshotOrigin,
    revision: NonZeroU64,
}

impl HostSnapshotCursor {
    #[cfg(test)]
    pub(crate) fn maximum(origin: HostSnapshotOrigin) -> Self {
        Self {
            origin,
            revision: NonZeroU64::MAX,
        }
    }

    /// Returns the nonzero revision within this cursor's host runtime.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision.get()
    }

    pub(crate) fn next(&self) -> Option<Self> {
        self.revision.checked_add(1).map(|revision| Self {
            origin: self.origin.clone(),
            revision,
        })
    }

    fn has_origin(&self, other: &Self) -> bool {
        self.origin.marker.process_id == std::process::id() && self.origin == other.origin
    }
}

/// Lifecycle state captured by one complete host snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HostSnapshotState {
    /// The host accepts new work.
    Running,
    /// The host is draining admitted work.
    Draining,
    /// The host is cancelling remaining work.
    Cancelling,
    /// The host is forcing worker termination.
    Forced,
    /// The host committed its final stopped state.
    Terminal,
}

impl HostSnapshotState {
    const fn from_phase(phase: ShutdownPhase) -> Self {
        match phase {
            ShutdownPhase::Running => Self::Running,
            ShutdownPhase::Draining => Self::Draining,
            ShutdownPhase::Cancelling => Self::Cancelling,
            ShutdownPhase::Forced => Self::Forced,
            ShutdownPhase::Stopped => Self::Terminal,
        }
    }

    /// Returns the captured shutdown phase.
    #[must_use]
    pub const fn phase(self) -> ShutdownPhase {
        match self {
            Self::Running => ShutdownPhase::Running,
            Self::Draining => ShutdownPhase::Draining,
            Self::Cancelling => ShutdownPhase::Cancelling,
            Self::Forced => ShutdownPhase::Forced,
            Self::Terminal => ShutdownPhase::Stopped,
        }
    }

    /// Reports whether the host may accept new work at this cursor.
    #[must_use]
    pub const fn admits_work(self) -> bool {
        matches!(self, Self::Running)
    }

    /// Reports whether no later host snapshot can be committed.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal)
    }
}

/// Point-in-time snapshot of a running host's phase, worker slots, queue depth,
/// held SSE streams, and counters.
///
/// Returned by [`ServerControl::snapshot`](crate::ServerControl::snapshot) and
/// passed to custom [`StatusBody`](crate::StatusBody) renderers for health and
/// monitoring pages.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct HostSnapshot {
    cursor: HostSnapshotCursor,
    state: HostSnapshotState,
    workers: Box<[WorkerStatus]>,
    queued: usize,
    background_failures: u64,
    trace_demoted: u64,
    held_streams: usize,
    held_stream_refused: u64,
}

impl HostSnapshot {
    pub(crate) fn new(
        cursor: HostSnapshotCursor,
        phase: ShutdownPhase,
        workers: Vec<WorkerStatus>,
        queued: usize,
        background_failures: u64,
    ) -> Self {
        Self {
            cursor,
            state: HostSnapshotState::from_phase(phase),
            workers: workers.into_boxed_slice(),
            queued,
            background_failures,
            trace_demoted: 0,
            held_streams: 0,
            held_stream_refused: 0,
        }
    }

    pub(crate) fn with_trace_demoted(mut self, trace_demoted: u64) -> Self {
        self.trace_demoted = trace_demoted;
        self
    }

    pub(crate) fn with_held_streams(mut self, held: usize, refused: u64) -> Self {
        self.held_streams = held;
        self.held_stream_refused = refused;
        self
    }

    /// Returns this snapshot's opaque host cursor.
    #[must_use]
    pub const fn cursor(&self) -> &HostSnapshotCursor {
        &self.cursor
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

    /// Reports whether the host may accept new work at this cursor.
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

    /// Returns how many sampled requests fell back to an untraced worker
    /// because every traced worker was busy, and therefore recorded no trace.
    ///
    /// Only rises in pools with both traced and untraced workers. If this
    /// counter keeps climbing, enable tracing on more worker slots.
    #[must_use]
    pub const fn trace_demoted(&self) -> u64 {
        self.trace_demoted
    }

    /// Returns how many held Server-Sent Events streams are currently open
    /// (including streams whose PHP script is still writing its initial body).
    #[must_use]
    pub const fn held_streams(&self) -> usize {
        self.held_streams
    }

    /// Returns how many `Ripht-Stream` grants were answered `503 Service Unavailable`
    /// because the host already held `max_streams` concurrent streams.
    #[must_use]
    pub const fn held_stream_refused(&self) -> u64 {
        self.held_stream_refused
    }

    pub(crate) fn same_facts(&self, other: &Self) -> bool {
        self.state == other.state
            && self.workers == other.workers
            && self.queued == other.queued
            && self.background_failures == other.background_failures
            && self.trace_demoted == other.trace_demoted
            && self.held_streams == other.held_streams
            && self.held_stream_refused == other.held_stream_refused
    }
}

/// Result of asking whether a newer complete snapshot exists.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HostSnapshotChange {
    /// A newer complete snapshot is available.
    Changed(Arc<HostSnapshot>),
    /// The latest complete snapshot has the requested cursor.
    Unchanged {
        /// Latest complete cursor.
        cursor: HostSnapshotCursor,
    },
}

/// Reason a complete host snapshot cannot be returned.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HostSnapshotUnavailable {
    /// The supervisor has not committed its first complete snapshot.
    Incomplete,
    /// The cursor belongs to another host runtime or process.
    ForeignCursor,
    /// The requested cursor is ahead of the latest complete cursor.
    Stale {
        /// Latest complete cursor.
        available: HostSnapshotCursor,
        /// Cursor the caller already claimed to observe.
        requested_after: HostSnapshotCursor,
    },
    /// The producer closed without committing a terminal snapshot.
    Closed {
        /// Last complete cursor retained by the query path, when any.
        last_complete: Option<HostSnapshotCursor>,
    },
    /// The host exhausted its snapshot revision space.
    RevisionExhausted {
        /// Last complete cursor retained by the query path.
        last_complete: HostSnapshotCursor,
    },
}

impl HostSnapshotUnavailable {
    fn last_complete(&self) -> Option<&HostSnapshotCursor> {
        match self {
            Self::Stale { available, .. } => Some(available),
            Self::Closed { last_complete } => last_complete.as_ref(),
            Self::RevisionExhausted { last_complete } => Some(last_complete),
            Self::Incomplete | Self::ForeignCursor => None,
        }
    }
}

impl fmt::Display for HostSnapshotUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => formatter.write_str("host status snapshot is incomplete"),
            Self::ForeignCursor => {
                formatter.write_str("host status cursor belongs to another host")
            }
            Self::Stale {
                available,
                requested_after,
            } => write!(
                formatter,
                "host status revision {} precedes requested revision {}",
                available.revision(),
                requested_after.revision()
            ),
            Self::Closed {
                last_complete: Some(cursor),
            } => write!(
                formatter,
                "host status producer closed after revision {}",
                cursor.revision()
            ),
            Self::Closed {
                last_complete: None,
            } => formatter.write_str("host status producer closed before its first snapshot"),
            Self::RevisionExhausted { .. } => {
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
    pub(crate) fn cursor(&self) -> Option<&HostSnapshotCursor> {
        match self {
            Self::Snapshot(snapshot) => Some(snapshot.cursor()),
            Self::Unavailable(error) => error.last_complete(),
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
            if !producer_closed || snapshot.state().is_terminal() =>
        {
            Ok(snapshot)
        }
        HostSnapshotPublication::Snapshot(snapshot) => Err(HostSnapshotUnavailable::Closed {
            last_complete: Some(snapshot.cursor().clone()),
        }),
        HostSnapshotPublication::Unavailable(error) if !producer_closed => Err(error),
        HostSnapshotPublication::Unavailable(error) => Err(HostSnapshotUnavailable::Closed {
            last_complete: error.last_complete().cloned(),
        }),
    }
}

pub(crate) fn snapshot_after(
    status: &watch::Receiver<HostSnapshotPublication>,
    cursor: &HostSnapshotCursor,
) -> Result<HostSnapshotChange, HostSnapshotUnavailable> {
    let snapshot = latest_snapshot(status)?;

    if !snapshot.cursor().has_origin(cursor) {
        return Err(HostSnapshotUnavailable::ForeignCursor);
    }

    match snapshot.cursor().revision().cmp(&cursor.revision()) {
        std::cmp::Ordering::Greater => Ok(HostSnapshotChange::Changed(snapshot)),
        std::cmp::Ordering::Equal => Ok(HostSnapshotChange::Unchanged {
            cursor: cursor.clone(),
        }),
        std::cmp::Ordering::Less => Err(HostSnapshotUnavailable::Stale {
            available: snapshot.cursor().clone(),
            requested_after: cursor.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(sequence: u64) -> HostSnapshotOrigin {
        HostSnapshotOrigin::test(
            std::process::id(),
            NonZeroU64::new(sequence).expect("nonzero host sequence"),
        )
    }

    #[test]
    fn states_project_only_valid_shutdown_phases() {
        let cases = [
            (ShutdownPhase::Running, HostSnapshotState::Running, true),
            (ShutdownPhase::Draining, HostSnapshotState::Draining, false),
            (
                ShutdownPhase::Cancelling,
                HostSnapshotState::Cancelling,
                false,
            ),
            (ShutdownPhase::Forced, HostSnapshotState::Forced, false),
            (ShutdownPhase::Stopped, HostSnapshotState::Terminal, false),
        ];

        for (phase, state, admits_work) in cases {
            let snapshot = HostSnapshot::new(origin(1).initial_cursor(), phase, Vec::new(), 0, 0);

            assert_eq!(snapshot.state(), state);
            assert_eq!(snapshot.phase(), phase);
            assert_eq!(snapshot.admits_work(), admits_work);
        }
    }

    #[test]
    fn query_distinguishes_changed_unchanged_stale_and_foreign_cursors() {
        let first = origin(1).initial_cursor();
        let second = first.next().expect("second cursor");
        let snapshot = Arc::new(HostSnapshot::new(
            second.clone(),
            ShutdownPhase::Running,
            Vec::new(),
            0,
            0,
        ));
        let (_publisher, status) =
            watch::channel(HostSnapshotPublication::Snapshot(Arc::clone(&snapshot)));

        assert_eq!(
            snapshot_after(&status, &first),
            Ok(HostSnapshotChange::Changed(snapshot))
        );
        assert_eq!(
            snapshot_after(&status, &second),
            Ok(HostSnapshotChange::Unchanged {
                cursor: second.clone(),
            })
        );

        let third = second.next().expect("third cursor");
        assert_eq!(
            snapshot_after(&status, &third),
            Err(HostSnapshotUnavailable::Stale {
                available: second,
                requested_after: third,
            })
        );
        assert_eq!(
            snapshot_after(&status, &origin(2).initial_cursor()),
            Err(HostSnapshotUnavailable::ForeignCursor)
        );
        assert_eq!(
            snapshot_after(
                &status,
                &HostSnapshotOrigin::test(std::process::id().wrapping_add(1), NonZeroU64::MIN)
                    .initial_cursor()
            ),
            Err(HostSnapshotUnavailable::ForeignCursor)
        );
    }

    #[test]
    fn closed_active_publication_retains_its_cursor() {
        let cursor = origin(1).initial_cursor();
        let snapshot = Arc::new(HostSnapshot::new(
            cursor.clone(),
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
                last_complete: Some(cursor),
            })
        );
    }

    #[test]
    fn closed_terminal_publication_remains_available() {
        let snapshot = Arc::new(HostSnapshot::new(
            origin(1).initial_cursor(),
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
        let first = origin(1).initial_cursor();
        let active = Arc::new(HostSnapshot::new(
            first.clone(),
            ShutdownPhase::Running,
            Vec::new(),
            0,
            0,
        ));
        let terminal = Arc::new(HostSnapshot::new(
            first.next().expect("terminal cursor"),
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
    fn closed_exhausted_publication_retains_its_cursor() {
        let cursor = HostSnapshotCursor::maximum(origin(1));
        let error = HostSnapshotUnavailable::RevisionExhausted {
            last_complete: cursor.clone(),
        };
        let (publisher, status) = watch::channel(HostSnapshotPublication::Unavailable(error));

        assert_eq!(
            latest_snapshot(&status),
            Err(HostSnapshotUnavailable::RevisionExhausted {
                last_complete: cursor.clone(),
            })
        );
        drop(publisher);

        assert_eq!(
            latest_snapshot(&status),
            Err(HostSnapshotUnavailable::Closed {
                last_complete: Some(cursor),
            })
        );
    }

    #[test]
    fn closed_initial_publication_reports_no_complete_cursor() {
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
