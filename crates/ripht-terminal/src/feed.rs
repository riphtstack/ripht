use std::fmt;
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::Duration;

use crate::TerminalEvent;

/// Error from a nonblocking event publication attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PublishError {
    /// The feed had no remaining capacity.
    Full(TerminalEvent),
    /// The receiver has been dropped.
    Closed(TerminalEvent),
}

impl PublishError {
    /// Returns the event that was not published.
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

/// Error returned while waiting for an event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReceiveError {
    /// The requested deadline elapsed.
    Timeout,
    /// Every sender has been dropped.
    Closed,
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => formatter.write_str("terminal event deadline elapsed"),
            Self::Closed => formatter.write_str("terminal event feed closed"),
        }
    }
}

impl std::error::Error for ReceiveError {}

/// Producer side of a bounded terminal event feed.
#[derive(Clone)]
pub struct EventSender {
    sender: SyncSender<TerminalEvent>,
}

/// Consumer side of a bounded terminal event feed.
pub struct EventReceiver {
    receiver: Receiver<TerminalEvent>,
}

/// Creates a bounded terminal event feed.
pub fn event_feed(capacity: NonZeroUsize) -> (EventSender, EventReceiver) {
    let (sender, receiver) = mpsc::sync_channel(capacity.get());

    (EventSender { sender }, EventReceiver { receiver })
}

impl EventSender {
    /// Publishes without blocking the caller.
    ///
    /// # Errors
    ///
    /// Returns the rejected event when the feed is full or closed.
    pub fn publish(&self, event: TerminalEvent) -> Result<(), PublishError> {
        match self.sender.try_send(event) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(event)) => Err(PublishError::Full(event)),
            Err(TrySendError::Disconnected(event)) => Err(PublishError::Closed(event)),
        }
    }
}

impl EventReceiver {
    /// Waits for one event until `timeout` elapses.
    pub fn receive_timeout(&self, timeout: Duration) -> Result<TerminalEvent, ReceiveError> {
        self.receiver
            .recv_timeout(timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => ReceiveError::Timeout,
                mpsc::RecvTimeoutError::Disconnected => ReceiveError::Closed,
            })
    }
}
