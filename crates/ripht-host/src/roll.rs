//! Rolling worker replacement (`systemctl reload php-fpm` equivalent).
//!
//! Calling [`HostControl::roll_workers`](crate::HostControl::roll_workers)
//! replaces every PHP worker process with a fresh generation without closing
//! the HTTP listener or dropping connections.
//!
//! # What a roll picks up
//!
//! - Changes to `php.ini` files loaded through `PHPRC` or PHP's scan directory.
//! - A fresh OPcache (including preloading), so deploying with
//!   `opcache.validate_timestamps = 0` picks up new code.
//! - The document root, read again from its configured path. When that path
//!   holds a link, requests go to the directory the link names now, from the
//!   moment the first new worker is ready.
//! - A fresh realpath cache.
//!
//! A roll also starts every slot that has no worker: one that waits to retry a
//! failed start, and one stopped by the memory limit or its restart policy.
//!
//! Changes to Rust code, the worker command, or INI settings baked into the
//! server startup init payload require restarting the server process.
//!
//! Under [`ProcessModel::Fork`](crate::ProcessModel::Fork), the roll starts a
//! fresh template process and waits until it is ready before stopping any
//! existing worker; if the new template fails to start, no worker is stopped
//! and [`RollError::ReplacementFailed`] is returned.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use crate::{ResolverBuildError, RuntimeError};

/// Options for a rolling worker reload passed to
/// [`HostControl::roll_workers`](crate::HostControl::roll_workers).
///
/// Defaults to replacing one worker at a time.
///
/// # Examples
///
/// ```
/// use std::num::NonZeroU32;
/// use ripht_host::RollRequest;
///
/// // Replace up to two workers in parallel while keeping at least one serving.
/// let request = RollRequest::default()
///     .max_unavailable(NonZeroU32::new(2).expect("nonzero"));
/// # let _ = request;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct RollRequest {
    max_unavailable: NonZeroU32,
}

impl Default for RollRequest {
    /// Replaces one worker at a time (`max_unavailable = 1`).
    fn default() -> Self {
        Self {
            max_unavailable: NonZeroU32::MIN,
        }
    }
}

impl RollRequest {
    /// Sets the maximum number of workers the roll may take out of service at
    /// once while waiting for their replacements.
    ///
    /// A worker counts as unavailable from the moment it is selected (including
    /// while it finishes its in-flight request) until its replacement completes
    /// its handshake. Whenever two or more workers can serve, the roll always
    /// keeps at least one serving worker in service regardless of this value.
    /// On a single-worker server, incoming requests queue while that worker
    /// restarts (answering `503` if the queue fills).
    pub fn max_unavailable(mut self, workers: NonZeroU32) -> Self {
        self.max_unavailable = workers;
        self
    }

    pub(crate) fn unavailable(self) -> NonZeroU32 {
        self.max_unavailable
    }
}

/// Summary of a completed rolling worker reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RollOutcome {
    pub(crate) replaced: u32,
    pub(crate) retired: u32,
    pub(crate) stopped_by_policy: u32,
    pub(crate) elapsed: Duration,
}

impl RollOutcome {
    /// Number of worker slots now serving a fresh generation started by this roll.
    #[must_use]
    pub fn replaced(&self) -> u32 {
        self.replaced
    }

    /// Number of worker slots whose new worker was stopped by the memory limit
    /// before the roll ended.
    #[must_use]
    pub fn retired(&self) -> u32 {
        self.retired
    }

    /// Number of worker slots whose new worker exited before the roll ended and
    /// stays stopped under [`RestartPolicy`](crate::RestartPolicy).
    #[must_use]
    pub fn stopped_by_policy(&self) -> u32 {
        self.stopped_by_policy
    }

    /// Total wall-clock time from the roll request until the final replacement
    /// worker reported ready.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
}

/// Failure returned by [`HostControl::roll_workers`](crate::HostControl::roll_workers).
#[derive(Debug)]
#[non_exhaustive]
pub enum RollError {
    /// The host is already draining or stopped, so no workers were rolled.
    NotRunning,
    /// The configured document root can't be served as it is now.
    ///
    /// No worker is stopped, and requests still go to the earlier root.
    DocumentRoot(Arc<ResolverBuildError>),
    /// A replacement worker or fresh fork template failed to start.
    ///
    /// No further workers are stopped; remaining healthy workers keep serving.
    ReplacementFailed {
        /// Zero-based worker slot whose replacement failed, or `None` if a
        /// shared fork template failed before any slot stopped.
        slot: Option<u32>,
        /// Underlying startup failure. When overlapping callers await the same
        /// roll, the newest caller receives the original error and earlier
        /// callers receive its message in [`RuntimeError::WorkerStartupFailed`].
        source: RuntimeError,
    },
    /// The host supervisor closed before answering the roll request.
    Runtime(RuntimeError),
}

impl std::fmt::Display for RollError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => {
                formatter.write_str("the host is not running, so workers do not roll")
            }
            Self::DocumentRoot(source) => write!(formatter, "no worker was replaced: {source}"),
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
            Self::DocumentRoot(source) => Some(&**source),
            Self::ReplacementFailed { source, .. } | Self::Runtime(source) => Some(source),
        }
    }
}
