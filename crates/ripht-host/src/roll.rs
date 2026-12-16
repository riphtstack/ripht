//! Replacing every worker generation without closing the listener.

use std::num::NonZeroU32;
use std::time::Duration;

use crate::RuntimeError;

/// How a roll through [`ServerControl::roll_workers`](crate::ServerControl::roll_workers)
/// replaces workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct RollRequest {
    max_unavailable: NonZeroU32,
}

impl Default for RollRequest {
    /// One worker out of service at a time.
    fn default() -> Self {
        Self {
            max_unavailable: NonZeroU32::MIN,
        }
    }
}

impl RollRequest {
    /// Sets how many workers the roll may take out of service at once.
    ///
    /// A worker counts from the moment it is chosen until its replacement is
    /// ready, including while it finishes the request it is running. While two
    /// or more workers can serve, the roll keeps at least one of them serving,
    /// whatever this allows.
    pub fn max_unavailable(mut self, workers: NonZeroU32) -> Self {
        self.max_unavailable = workers;
        self
    }

    pub(crate) fn unavailable(self) -> NonZeroU32 {
        self.max_unavailable
    }
}

/// How a completed roll left the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RollOutcome {
    pub(crate) replaced: u32,
    pub(crate) retired: u32,
    pub(crate) stopped_by_policy: u32,
    pub(crate) elapsed: Duration,
}

impl RollOutcome {
    /// Worker slots now serving a generation started after the roll began.
    #[must_use]
    pub fn replaced(&self) -> u32 {
        self.replaced
    }

    /// Worker slots the memory limit retired; they stay retired.
    #[must_use]
    pub fn retired(&self) -> u32 {
        self.retired
    }

    /// Worker slots left stopped without being retired: those the restart
    /// policy did not restart, and any already stopped when the roll began.
    #[must_use]
    pub fn stopped_by_policy(&self) -> u32 {
        self.stopped_by_policy
    }

    /// Time from the request to the last replacement's handshake.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
}

/// Why a roll did not complete.
#[derive(Debug)]
#[non_exhaustive]
pub enum RollError {
    /// The host is draining or stopped, so it starts no replacement.
    NotRunning,
    /// A replacement worker, or the template replacements fork from, failed
    /// to start. No further worker is stopped, and the remaining workers keep
    /// serving.
    ReplacementFailed {
        /// The slot whose replacement failed; `None` when no single slot did.
        slot: Option<u32>,
        /// The startup failure. When several callers wait on one roll, the
        /// most recent caller gets this error as it happened, and the others
        /// get its message as [`RuntimeError::WorkerStartupFailed`].
        source: RuntimeError,
    },
    /// The supervisor could not take the request.
    Runtime(RuntimeError),
}

impl std::fmt::Display for RollError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => {
                formatter.write_str("the host is not running, so workers do not roll")
            }
            Self::ReplacementFailed {
                slot: Some(slot),
                source,
            } => write!(
                formatter,
                "the replacement for worker slot {slot} failed: {source}"
            ),
            Self::ReplacementFailed { slot: None, source } => {
                write!(formatter, "the worker template failed: {source}")
            }
            Self::Runtime(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for RollError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotRunning => None,
            Self::ReplacementFailed { source, .. } | Self::Runtime(source) => Some(source),
        }
    }
}
