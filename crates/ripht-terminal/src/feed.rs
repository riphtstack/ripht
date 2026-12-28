//! Bounded, non-blocking event channel for forwarding [`TerminalEvent`] values.
//!
//! Call [`event_feed`] when one thread reads terminal events (or synthesizes
//! events in tests) and another thread consumes them with a deadline. Publishing
//! never blocks: if the consumer falls behind and the buffer fills up,
//! [`EventSender::publish`] returns [`PublishError::Full`] with the rejected
//! event so the producer can decide whether to drop or coalesce it.

use std::fmt;
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::Duration;

use crate::TerminalEvent;

/// Error returned by [`EventSender::publish`] when an event cannot be queued.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PublishError {
    /// The bounded buffer is full; carries the event that was not queued.
    Full(TerminalEvent),
    /// The matching [`EventReceiver`] has been dropped; carries the unsent
    /// event.
    Closed(TerminalEvent),
}

impl PublishError {
    /// Consumes the error and returns the event that could not be published.
    pub fn into_event(self) -> TerminalEvent {
        match self {
            Self::Full(event) | Self::Closed(event) => event,
        }
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full(_) => formatter.write_str("terminal event feed is full"),
            Self::Closed(_) => formatter.write_str("terminal event feed is closed"),
        }
    }
}

impl std::error::Error for PublishError {}

/// Error returned by [`EventReceiver::receive_timeout`] when no event arrives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReceiveError {
    /// No event arrived before the requested timeout elapsed.
    TimedOut,
    /// Every [`EventSender`] for this feed has been dropped.
    Closed,
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => formatter.write_str("terminal event deadline elapsed"),
            Self::Closed => formatter.write_str("terminal event feed closed"),
        }
    }
}

impl std::error::Error for ReceiveError {}

/// Cloneable producer handle for a bounded terminal event feed.
///
/// Created by [`event_feed`].
#[derive(Clone)]
pub struct EventSender {
    sender: SyncSender<TerminalEvent>,
}

/// Consumer handle for a bounded terminal event feed.
///
/// Created by [`event_feed`].
pub struct EventReceiver {
    receiver: Receiver<TerminalEvent>,
}

/// Creates a bounded [`TerminalEvent`] channel holding at most `capacity`
/// unread events.
///
/// # Examples
///
/// ```rust
/// use std::num::NonZeroUsize;
/// use std::time::Duration;
/// use ripht_terminal::{TerminalEvent, TerminalSize, event_feed};
///
/// let (tx, rx) = event_feed(NonZeroUsize::new(4).unwrap());
/// tx.publish(TerminalEvent::Resize(TerminalSize::new(24, 80))).unwrap();
///
/// let event = rx.receive_timeout(Duration::from_millis(50)).unwrap();
/// assert_eq!(event, TerminalEvent::Resize(TerminalSize::new(24, 80)));
/// ```
pub fn event_feed(capacity: NonZeroUsize) -> (EventSender, EventReceiver) {
    let (sender, receiver) = mpsc::sync_channel(capacity.get());

    (EventSender { sender }, EventReceiver { receiver })
}

impl EventSender {
    /// Queues `event` without blocking the caller.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::Full`] if the buffer has no free slot or
    /// [`PublishError::Closed`] if the [`EventReceiver`] has been dropped. Both
    /// variants hand back `event` via [`PublishError::into_event`].
    pub fn publish(&self, event: TerminalEvent) -> Result<(), PublishError> {
        match self.sender.try_send(event) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(event)) => Err(PublishError::Full(event)),
            Err(TrySendError::Disconnected(event)) => Err(PublishError::Closed(event)),
        }
    }
}

impl EventReceiver {
    /// Waits up to `timeout` for the next queued [`TerminalEvent`].
    ///
    /// # Errors
    ///
    /// Returns [`ReceiveError::TimedOut`] if `timeout` elapses first or
    /// [`ReceiveError::Closed`] if all [`EventSender`] handles have been
    /// dropped and no buffered events remain.
    pub fn receive_timeout(&self, timeout: Duration) -> Result<TerminalEvent, ReceiveError> {
        self.receiver
            .recv_timeout(timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => ReceiveError::TimedOut,
                mpsc::RecvTimeoutError::Disconnected => ReceiveError::Closed,
            })
    }
}
