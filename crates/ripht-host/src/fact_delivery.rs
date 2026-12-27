//! Live event stream published by a running host.
//!
//! Subscribe through [`ServerControl::subscribe_facts`](crate::ServerControl::subscribe_facts)
//! or [`HostRuntime::subscribe_facts`](crate::HostRuntime::subscribe_facts) to
//! receive [`HostFact`] values as requests finish, PHP call trees arrive,
//! workers change state or exit, and shutdown progresses.
//!
//! Publishing never blocks request handling. Each subscriber gets a bounded
//! forward-only buffer (capacity [`HOST_FACT_CAPACITY`]): a subscriber that
//! falls behind receives [`FactReceiveError::Lagged`] with the exact number of
//! missed facts and can continue reading newer ones.

use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::{
    RequestCompletion, RequestTrace, ShutdownPhase, WorkerExit, WorkerIdentity, WorkerStatus,
};

/// Number of facts buffered for each subscriber on a host runtime (`256`).
pub const HOST_FACT_CAPACITY: usize = 256;

/// Largest exact power-of-two capacity accepted by [`fact_channel`].
pub const MAX_FACT_CAPACITY: usize = 1_usize << (usize::BITS - 2);

/// Error returned when [`fact_channel`] receives an unsupported buffer capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactChannelError {
    /// The requested capacity is not a power of two (Tokio would silently round it up).
    CapacityNotPowerOfTwo {
        /// Requested nonzero capacity.
        requested: NonZeroUsize,
    },
    /// The requested capacity exceeds [`MAX_FACT_CAPACITY`].
    CapacityTooLarge {
        /// Requested nonzero capacity.
        requested: NonZeroUsize,
        /// Largest accepted exact capacity.
        maximum: NonZeroUsize,
    },
}

impl fmt::Display for FactChannelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityNotPowerOfTwo { requested } => write!(
                formatter,
                "host fact capacity {requested} must be a power of two"
            ),
            Self::CapacityTooLarge { requested, maximum } => write!(
                formatter,
                "host fact capacity {requested} exceeds the maximum {maximum}"
            ),
        }
    }
}

impl std::error::Error for FactChannelError {}

/// One event published on the host's live observation stream.
///
/// Subscribe with [`ServerControl::subscribe_facts`](crate::ServerControl::subscribe_facts)
/// to power structured access logs, metrics, or trace exporters without adding
/// PHP extensions like Xdebug. When a request records a PHP function trace,
/// [`HostFact::RequestTrace`] is published immediately before its matching
/// [`HostFact::RequestCompleted`] with the same [`RequestId`](crate::RequestId).
///
/// # Examples
///
/// ```rust,no_run
/// use ripht_host::{FactReceiveError, HostFact, ServerControl};
///
/// async fn log_events(control: ServerControl) {
///     let mut facts = control.subscribe_facts();
///     loop {
///         match facts.receive().await {
///             Ok(HostFact::RequestCompleted(req)) => {
///                 println!(
///                     "{} {} {} {} us",
///                     req.method,
///                     req.path,
///                     req.status_code,
///                     req.duration_ns / 1_000,
///                 );
///             }
///             Ok(HostFact::RequestTrace(traced)) => {
///                 let calls: Vec<&str> = traced
///                     .trace
///                     .nodes
///                     .iter()
///                     .map(|node| traced.trace.name_of(node))
///                     .collect();
///                 println!("  calls: {}", calls.join(", "));
///             }
///             Ok(_) => {}
///             Err(FactReceiveError::Lagged { dropped }) => {
///                 eprintln!("missed {dropped} host facts");
///             }
///             Err(FactReceiveError::Closed | FactReceiveError::Empty) | Err(_) => break,
///         }
///     }
/// }
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(tag = "kind", content = "fact", rename_all = "snake_case")]
pub enum HostFact {
    /// PHP function call tree recorded for one request. Emitted immediately
    /// before the matching [`Self::RequestCompleted`].
    RequestTrace(RequestTrace),
    /// Final access-log summary for one HTTP request after response delivery
    /// and worker cleanup complete.
    RequestCompleted(RequestCompletion),
    /// Updated status for one worker slot (for example `Starting` -> `Idle` -> `Leased`).
    WorkerChanged(WorkerStatus),
    /// One worker process exited (cleanly, crashed, recycled, or retired).
    WorkerExited {
        /// Slot, generation, and OS PID of the exited worker.
        identity: WorkerIdentity,
        /// Why the worker exited.
        exit: WorkerExit,
    },
    /// Host shutdown moved to a new [`ShutdownPhase`].
    ShutdownChanged(ShutdownPhase),
}

/// Outcome of calling [`FactPublisher::publish`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactPublishOutcome {
    /// At least one subscriber was attached when the fact was published.
    Delivered {
        /// Number of subscribers that received the fact.
        receivers: NonZeroUsize,
    },
    /// No subscribers were attached, so the fact was discarded immediately.
    NoSubscribers,
}

/// Reason a [`FactSubscriber`] could not return the next [`HostFact`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactReceiveError {
    /// This subscriber fell behind and older unread facts were overwritten.
    /// Keep calling [`FactSubscriber::receive`] to read newer facts.
    Lagged {
        /// Exact number of facts dropped for this subscriber.
        dropped: NonZeroU64,
    },
    /// No fact is currently buffered (returned only by [`FactSubscriber::try_receive`]).
    Empty,
    /// The host stopped and every [`FactPublisher`] was dropped after draining buffered facts.
    Closed,
}

impl fmt::Display for FactReceiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lagged { dropped } => {
                write!(formatter, "subscriber lagged by {dropped} host facts")
            }
            Self::Empty => formatter.write_str("no host fact is ready"),
            Self::Closed => formatter.write_str("host fact delivery is closed"),
        }
    }
}

impl std::error::Error for FactReceiveError {}

/// Cloneable, non-blocking publisher for [`HostFact`] streams.
#[derive(Clone, Debug)]
pub struct FactPublisher {
    sender: broadcast::Sender<HostFact>,
}

impl FactPublisher {
    /// Publishes one [`HostFact`] to all current subscribers without blocking.
    #[must_use]
    pub fn publish(&self, fact: HostFact) -> FactPublishOutcome {
        match self.sender.send(fact) {
            Ok(receivers) => FactPublishOutcome::Delivered {
                receivers: NonZeroUsize::new(receivers)
                    .expect("broadcast reports a nonzero receiver count on success"),
            },
            Err(_) => FactPublishOutcome::NoSubscribers,
        }
    }

    /// Creates a new [`FactSubscriber`] that receives facts published after this call.
    #[must_use]
    pub fn subscribe(&self) -> FactSubscriber {
        FactSubscriber {
            receiver: self.sender.subscribe(),
        }
    }
}

/// Forward-only subscription to a host's [`HostFact`] stream.
///
/// Created via [`ServerControl::subscribe_facts`](crate::ServerControl::subscribe_facts),
/// [`RunningServer::take_startup_facts`](crate::RunningServer::take_startup_facts),
/// or [`fact_channel`].
#[derive(Debug)]
pub struct FactSubscriber {
    receiver: broadcast::Receiver<HostFact>,
}

impl FactSubscriber {
    /// Waits asynchronously for the next [`HostFact`].
    ///
    /// # Errors
    ///
    /// - [`FactReceiveError::Lagged`] — older facts were overwritten because
    ///   this subscriber fell behind; call `receive` again to keep reading.
    /// - [`FactReceiveError::Closed`] — all publishers were dropped and all
    ///   buffered facts have been drained.
    pub async fn receive(&mut self) -> Result<HostFact, FactReceiveError> {
        self.receiver.recv().await.map_err(map_receive_error)
    }

    /// Waits synchronously for the next [`HostFact`] on a non-async thread.
    ///
    /// Panics if called from inside a Tokio async runtime; use [`Self::receive`]
    /// from async tasks instead.
    ///
    /// # Errors
    ///
    /// - [`FactReceiveError::Lagged`] — older facts were overwritten.
    /// - [`FactReceiveError::Closed`] — all publishers were dropped and all
    ///   buffered facts have been drained.
    pub fn blocking_receive(&mut self) -> Result<HostFact, FactReceiveError> {
        self.receiver.blocking_recv().map_err(map_receive_error)
    }

    /// Returns the next buffered [`HostFact`] without waiting.
    ///
    /// # Errors
    ///
    /// - [`FactReceiveError::Empty`] — no fact is currently queued.
    /// - [`FactReceiveError::Lagged`] — older facts were overwritten.
    /// - [`FactReceiveError::Closed`] — all publishers were dropped and all
    ///   buffered facts have been drained.
    pub fn try_receive(&mut self) -> Result<HostFact, FactReceiveError> {
        self.receiver.try_recv().map_err(|error| match error {
            broadcast::error::TryRecvError::Empty => FactReceiveError::Empty,
            broadcast::error::TryRecvError::Closed => FactReceiveError::Closed,
            broadcast::error::TryRecvError::Lagged(dropped) => FactReceiveError::Lagged {
                dropped: NonZeroU64::new(dropped)
                    .expect("broadcast lag always contains at least one dropped fact"),
            },
        })
    }
}

/// Creates a bounded [`HostFact`] broadcast channel with an exact power-of-two capacity.
///
/// Facts are never coalesced; a slow subscriber sees the exact count of dropped
/// facts via [`FactReceiveError::Lagged`].
///
/// # Examples
///
/// ```
/// use std::num::NonZeroUsize;
/// use ripht_host::{HostFact, ShutdownPhase, fact_channel};
///
/// let (publisher, mut subscriber) = fact_channel(NonZeroUsize::new(16).expect("nonzero"))?;
/// let _ = publisher.publish(HostFact::ShutdownChanged(ShutdownPhase::Draining));
///
/// assert_eq!(
///     subscriber.try_receive()?,
///     HostFact::ShutdownChanged(ShutdownPhase::Draining),
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// - [`FactChannelError::CapacityNotPowerOfTwo`] — `capacity` is not a power of two.
/// - [`FactChannelError::CapacityTooLarge`] — `capacity` exceeds [`MAX_FACT_CAPACITY`].
pub fn fact_channel(
    capacity: NonZeroUsize,
) -> Result<(FactPublisher, FactSubscriber), FactChannelError> {
    let maximum = NonZeroUsize::new(MAX_FACT_CAPACITY).expect("maximum capacity is nonzero");
    if capacity > maximum {
        return Err(FactChannelError::CapacityTooLarge {
            requested: capacity,
            maximum,
        });
    }
    if !capacity.is_power_of_two() {
        return Err(FactChannelError::CapacityNotPowerOfTwo {
            requested: capacity,
        });
    }
    let (sender, receiver) = broadcast::channel(capacity.get());

    Ok((FactPublisher { sender }, FactSubscriber { receiver }))
}

fn map_receive_error(error: broadcast::error::RecvError) -> FactReceiveError {
    match error {
        broadcast::error::RecvError::Closed => FactReceiveError::Closed,
        broadcast::error::RecvError::Lagged(dropped) => FactReceiveError::Lagged {
            dropped: NonZeroU64::new(dropped)
                .expect("broadcast lag always contains at least one dropped fact"),
        },
    }
}
