//! What a stop waits for, and until when.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::MaintenanceWake;
use crate::{AdmissionError, RuntimeError};

/// Shared by the supervisor, which begins a stop, and what it waits for.
pub(crate) struct Drain {
    /// Requests whose head has arrived and that the supervisor has not queued,
    /// and [`Self::STOPPING`].
    arrivals: AtomicUsize,
    /// Requests without their access record.
    unrecorded: watch::Sender<usize>,
    deadline: watch::Sender<Option<Instant>>,
    maintenance: MaintenanceWake,
}

impl Drain {
    const STOPPING: usize = 1 << (usize::BITS - 1);

    pub(crate) fn new(maintenance: MaintenanceWake) -> Arc<Self> {
        Arc::new(Self {
            arrivals: AtomicUsize::new(0),
            unrecorded: watch::Sender::new(0),
            deadline: watch::Sender::new(None),
            maintenance,
        })
    }

    /// Lets a request in, unless the host stops. A stop then waits until a
    /// worker has the request or the arrival is dropped.
    pub(crate) fn arrive(self: &Arc<Self>) -> Result<Arrival, RuntimeError> {
        let before = self.arrivals.fetch_add(1, Ordering::SeqCst);
        let arrival = Arrival(Arc::clone(self));

        if before & Self::STOPPING == 0 {
            Ok(arrival)
        } else {
            Err(RuntimeError::Admission(AdmissionError::Draining))
        }
    }

    pub(super) fn arriving(&self) -> usize {
        self.arrivals.load(Ordering::SeqCst) & !Self::STOPPING
    }

    pub(crate) fn expect_record(self: &Arc<Self>) -> PendingRecord {
        self.unrecorded.send_modify(|requests| *requests += 1);

        PendingRecord(Arc::clone(self))
    }

    /// Completes once every request has its access record.
    pub(crate) async fn all_recorded(&self) {
        let mut unrecorded = self.unrecorded.subscribe();
        let _ = unrecorded.wait_for(|requests| *requests == 0).await;
    }

    /// Refuses requests that arrive from now on.
    pub(super) fn begin(&self) {
        self.arrivals.fetch_or(Self::STOPPING, Ordering::SeqCst);
    }

    pub(crate) fn end_by(&self, deadline: Option<Instant>) {
        self.deadline.send_replace(deadline);
    }

    /// Completes at the deadline of the stop, or after `grace` if it has none.
    pub(crate) async fn deadline(&self, grace: Duration) {
        let latest = Instant::now() + grace;
        let mut deadline = self.deadline.subscribe();

        loop {
            let ends_at = deadline.borrow_and_update().unwrap_or(latest);

            tokio::select! {
                () = tokio::time::sleep_until(ends_at) => return,
                Ok(()) = deadline.changed() => {}
            }
        }
    }
}

/// A request that has arrived and that the supervisor has not queued yet.
pub(crate) struct Arrival(Arc<Drain>);

impl Drop for Arrival {
    fn drop(&mut self) {
        let before = self.0.arrivals.fetch_sub(1, Ordering::SeqCst);

        if before == Drain::STOPPING + 1 {
            self.0.maintenance.notify();
        }
    }
}

/// Dropped once the access record of its request is written.
pub(crate) struct PendingRecord(Arc<Drain>);

impl Drop for PendingRecord {
    fn drop(&mut self) {
        self.0.unrecorded.send_modify(|requests| *requests -= 1);
    }
}
