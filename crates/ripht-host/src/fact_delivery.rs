//! Bounded, nonblocking delivery of immutable host facts.

use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::{
    RequestCompletion, RequestTrace, ShutdownPhase, WorkerExit, WorkerIdentity, WorkerStatus,
};

/// Number of facts retained by a host runtime for each forward-only subscription.
pub const HOST_FACT_CAPACITY: usize = 256;

/// Largest exact power-of-two capacity accepted by [`fact_channel`].
pub const MAX_FACT_CAPACITY: usize = 1_usize << (usize::BITS - 2);

/// Invalid bounded fact-channel configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactChannelError {
    /// Tokio rounds non-power-of-two capacities, so the requested bound would
    /// not be the effective bound.
    CapacityNotPowerOfTwo {
        /// Requested nonzero capacity.
        requested: NonZeroUsize,
    },
    /// The requested capacity exceeds Tokio's panic-free supported range.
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

/// One immutable observation published by a PHP host.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(tag = "kind", content = "fact", rename_all = "snake_case")]
pub enum HostFact {
    /// A request-correlated PHP call tree.
    RequestTrace(RequestTrace),
    /// Terminal request facts after response delivery and cleanup.
    RequestCompleted(RequestCompletion),
    /// The newest state of one fixed worker slot.
    WorkerChanged(WorkerStatus),
    /// One exact worker process exit.
    WorkerExited {
        /// Exact worker identity observed before the process exited.
        identity: WorkerIdentity,
        /// Host classification of the exit.
        exit: WorkerExit,
    },
    /// A changed host shutdown phase.
    ShutdownChanged(ShutdownPhase),
}

/// Result of one nonblocking publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactPublishOutcome {
    /// Every current subscriber can observe the fact unless it later falls behind.
    Delivered {
        /// Number of subscribers present when the fact was published.
        receivers: NonZeroUsize,
    },
    /// No subscriber was present, so the fact was discarded.
    NoSubscribers,
}

/// Reason a fact could not be returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactReceiveError {
    /// The subscriber fell behind and older facts were overwritten.
    Lagged {
        /// Exact number of facts overwritten for this subscriber.
        dropped: NonZeroU64,
    },
    /// No retained fact is ready for a nonblocking receive.
    Empty,
    /// Every publisher was dropped after retained facts were drained.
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

/// Cloneable nonblocking publisher for an advanced host composition.
#[derive(Clone, Debug)]
pub struct FactPublisher {
    sender: broadcast::Sender<HostFact>,
}

impl FactPublisher {
    /// Publishes one immutable fact without waiting for a subscriber.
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

    /// Creates a forward-only subscription at the publisher's current position.
    #[must_use]
    pub fn subscribe(&self) -> FactSubscriber {
        FactSubscriber {
            receiver: self.sender.subscribe(),
        }
    }
}

/// One forward-only bounded subscription to host facts.
#[derive(Debug)]
pub struct FactSubscriber {
    receiver: broadcast::Receiver<HostFact>,
}

impl FactSubscriber {
    /// Waits asynchronously for the next retained fact.
    ///
    /// # Errors
    ///
    /// Returns Lagged after facts are overwritten and Closed after every
    /// publisher is dropped and retained facts are drained.
    pub async fn receive(&mut self) -> Result<HostFact, FactReceiveError> {
        self.receiver.recv().await.map_err(map_receive_error)
    }

    /// Waits synchronously for the next retained fact.
    ///
    /// This method panics when called from an asynchronous execution context.
    /// Use receive from Tokio tasks.
    ///
    /// # Errors
    ///
    /// Returns Lagged after facts are overwritten and Closed after every
    /// publisher is dropped and retained facts are drained.
    pub fn blocking_receive(&mut self) -> Result<HostFact, FactReceiveError> {
        self.receiver.blocking_recv().map_err(map_receive_error)
    }

    /// Attempts to receive one retained fact without waiting.
    ///
    /// # Errors
    ///
    /// Returns Empty when no fact is ready, Lagged after facts are
    /// overwritten, and Closed after every publisher is dropped and retained
    /// facts are drained.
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

/// Creates a bounded fact publisher and its first subscription.
///
/// The channel retains each fact once and never coalesces. A slow subscriber
/// observes exact loss through FactReceiveError::Lagged.
///
/// # Errors
///
/// Returns [`FactChannelError::CapacityNotPowerOfTwo`] instead of allowing
/// Tokio to round the effective bound, or [`FactChannelError::CapacityTooLarge`]
/// instead of allowing Tokio to panic.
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
