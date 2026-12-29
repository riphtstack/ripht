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
    deadline: watch::Sender<Option<Instant>>,
    maintenance: MaintenanceWake,
}

impl Drain {
    const STOPPING: usize = 1 << (usize::BITS - 1);

    pub(crate) fn new(maintenance: MaintenanceWake) -> Arc<Self> {
        Arc::new(Self {
            arrivals: AtomicUsize::new(0),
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
