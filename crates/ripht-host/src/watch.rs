//! Watch project directories for file edits, debounce bursts of changes, and
//! detect real content modifications.
//!
//! Development servers and reloaders often need to react when PHP source files
//! or configuration files change on disk without triggering a dozen reloads
//! for a single editor save. This module provides the four building blocks for
//! that workflow (enabled via the `watch` Cargo feature):
//!
//! - [`FilesystemWatcher`]: wraps the OS filesystem notification backend (or a
//!   content-comparing polling backend) and guarantees that
//!   [`FilesystemWatcher::close`] waits for any in-flight callback before
//!   returning.
//! - [`WatchBatcher`]: coalesces rapid bursts of filesystem notifications into
//!   a sorted, path-deduplicated [`WatchBatch`] using a trailing quiet window
//!   capped by a hard maximum deadline.
//! - [`ContentFingerprint`]: computes a BLAKE3 content hash (for files and
//!   symlinks) or metadata snapshot so callers can ignore noisy OS events that
//!   did not actually change file contents.
//! - [`relative_watch_path`]: normalizes event paths relative to a watched
//!   root directory while rejecting paths that escape above it.
//!
//! On Unix platforms, `DirectoryIdentity` and
//! `FilesystemWatcher::watch_verified` additionally verify a directory's exact
//! device and inode before and after registration to guard against symlink or
//! rename races.
//!
//! # Example: debouncing a burst of edits
//!
//! ```rust
//! use std::path::PathBuf;
//! use std::time::{Duration, Instant};
//! use ripht_host::watch::{WatchBatcher, WatchChange, WatchChangeKind};
//!
//! let mut batcher = WatchBatcher::with_windows(
//!     Duration::from_millis(200),
//!     Duration::from_secs(2),
//! );
//! let t0 = Instant::now();
//!
//! // Two rapid edits to the same file collapse to the latest change kind.
//! batcher.record(PathBuf::from("src/Router.php"), WatchChangeKind::Created, t0);
//! batcher.record(
//!     PathBuf::from("src/Router.php"),
//!     WatchChangeKind::Changed,
//!     t0 + Duration::from_millis(50),
//! );
//!
//! assert!(!batcher.is_due(t0 + Duration::from_millis(200)));
//! assert!(batcher.is_due(t0 + Duration::from_millis(250)));
//!
//! let batch = batcher.finish();
//! assert_eq!(
//!     batch.events,
//!     vec![WatchChange {
//!         path: PathBuf::from("src/Router.php"),
//!         kind: WatchChangeKind::Changed,
//!     }]
//! );
//! assert!(!batch.rescan);
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::marker::PhantomData;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use notify::{Config, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};

/// High-level filesystem operation reported by a [`FilesystemWatcher`] backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilesystemKind {
    /// A file, directory, or symlink was created.
    Created,
    /// A path's file content or metadata was modified.
    Changed,
    /// A path was renamed or moved.
    Renamed,
    /// A file, directory, or symlink was removed.
    Deleted,
    /// A path was read or opened without a reported modification.
    Accessed,
    /// A file descriptor opened for writing was closed.
    ///
    /// Closing a writable descriptor does not guarantee bytes were modified.
    WriteClosed,
    /// An event the OS backend could not classify more specifically.
    Other,
}

/// A raw filesystem notification delivered by [`FilesystemWatcher`].
///
/// Check [`rescan`](Self::rescan) on every event: OS watcher queues can
/// overflow during large operations (such as switching Git branches) and set
/// `rescan = true` on any event kind to signal that callers should re-scan the
/// watched tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilesystemEvent {
    /// What kind of filesystem operation the backend reported.
    pub kind: FilesystemKind,
    /// Paths involved in the event, as reported by the backend.
    pub paths: Vec<PathBuf>,
    /// `true` when the backend dropped events or cannot guarantee completeness
    /// and the caller should perform a full directory rescan.
    pub rescan: bool,
}

impl FilesystemEvent {
    /// Creates an event with [`rescan`](Self::rescan) set to `false`.
    ///
    /// Useful in tests or when building custom watch pipelines.
    pub fn new(kind: FilesystemKind, paths: Vec<PathBuf>) -> Self {
        Self {
            kind,
            paths,
            rescan: false,
        }
    }

    /// Marks this event as requiring a full directory rescan.
    pub fn with_rescan(mut self) -> Self {
        self.rescan = true;

        self
    }
}

impl From<notify::Event> for FilesystemEvent {
    fn from(event: notify::Event) -> Self {
        let rescan = event.need_rescan();
        let kind = match event.kind {
            EventKind::Create(_) => FilesystemKind::Created,
            EventKind::Modify(notify::event::ModifyKind::Name(_)) => FilesystemKind::Renamed,
            EventKind::Modify(_) => FilesystemKind::Changed,
            EventKind::Remove(_) => FilesystemKind::Deleted,
            EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Write,
            )) => FilesystemKind::WriteClosed,
            EventKind::Access(_) => FilesystemKind::Accessed,
            EventKind::Any | EventKind::Other => FilesystemKind::Other,
        };

        Self {
            kind,
            paths: event.paths,
            rescan,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WatchErrorKind {
    Backend,
    MissingPath,
    Closed,
    DirectoryIdentity,
}

/// Error returned when creating, configuring, or receiving from a
/// [`FilesystemWatcher`].
///
/// Retains any affected paths reported by the underlying watcher backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchError {
    kind: WatchErrorKind,
    message: String,
    /// Paths associated with the error, when reported by the backend.
    pub paths: Vec<PathBuf>,
}

impl WatchError {
    /// Creates a missing-path error for tests or synthetic watch pipelines.
    pub fn missing_path(paths: Vec<PathBuf>) -> Self {
        Self {
            kind: WatchErrorKind::MissingPath,
            message: "watch path is unavailable".to_string(),
            paths,
        }
    }

    /// Creates a general watcher backend error for tests or custom adapters.
    pub fn other(message: impl Into<String>, paths: Vec<PathBuf>) -> Self {
        Self {
            kind: WatchErrorKind::Backend,
            message: message.into(),
            paths,
        }
    }

    /// Returns `true` if the error occurred because a watched path did not
    /// exist (either `PathNotFound` or [`std::io::ErrorKind::NotFound`]).
    pub fn is_missing_path(&self) -> bool {
        self.kind == WatchErrorKind::MissingPath
    }

    fn closed() -> Self {
        Self {
            kind: WatchErrorKind::Closed,
            message: "filesystem watcher is closed".to_string(),
            paths: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn directory_identity(message: impl Into<String>, path: &Path) -> Self {
        Self {
            kind: WatchErrorKind::DirectoryIdentity,
            message: message.into(),
            paths: vec![path.to_path_buf()],
        }
    }
}

impl fmt::Display for WatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(formatter)
    }
}

impl std::error::Error for WatchError {}

impl From<notify::Error> for WatchError {
    fn from(error: notify::Error) -> Self {
        let kind = match &error.kind {
            notify::ErrorKind::PathNotFound => WatchErrorKind::MissingPath,
            notify::ErrorKind::Io(cause) if cause.kind() == io::ErrorKind::NotFound => {
                WatchErrorKind::MissingPath
            }
            _ => WatchErrorKind::Backend,
        };

        Self {
            kind,
            message: error.to_string(),
            paths: error.paths,
        }
    }
}

/// Controls whether [`FilesystemWatcher::watch`] monitors subdirectories.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatchMode {
    /// Watch the registered directory and all nested subdirectories.
    Recursive,
    /// Watch only the registered path itself, ignoring nested subdirectories.
    NonRecursive,
}

impl From<WatchMode> for RecursiveMode {
    fn from(mode: WatchMode) -> Self {
        match mode {
            WatchMode::Recursive => Self::Recursive,
            WatchMode::NonRecursive => Self::NonRecursive,
        }
    }
}

type EventCallback = Box<dyn FnMut(Result<FilesystemEvent, WatchError>) + Send>;
type CallbackGate = Arc<Mutex<Option<EventCallback>>>;

enum Backend {
    Recommended(RecommendedWatcher),
    Polling(PollWatcher),
}

impl Backend {
    fn watch(&mut self, path: &Path, mode: WatchMode) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.watch(path, mode.into()),
            Self::Polling(watcher) => watcher.watch(path, mode.into()),
        }
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.unwatch(path),
            Self::Polling(watcher) => watcher.unwatch(path),
        }
    }
}

/// Watches directories for filesystem changes and forwards events to a
/// callback.
///
/// Use [`FilesystemWatcher::recommended`] for native OS notifications
/// (`inotify`, `kqueue`/`FSEvents`, or `ReadDirectoryChangesW`), or
/// [`FilesystemWatcher::polling`] for environments where native watchers are
/// unreliable (such as networked filesystems or containers).
///
/// `FilesystemWatcher` is intentionally `!Send` and `!Sync` so one owner
/// controls registration and teardown. Calling [`FilesystemWatcher::close`]
/// (or dropping the watcher) disables future callbacks, waits for any
/// callback currently running to finish, and releases the OS backend.
///
/// # Example
///
/// ```rust,no_run
/// use std::path::Path;
/// use ripht_host::watch::{FilesystemWatcher, WatchMode};
///
/// # fn example() -> Result<(), ripht_host::watch::WatchError> {
/// let mut watcher = FilesystemWatcher::recommended(|event| {
///     if let Ok(event) = event {
///         println!("{:?}: {:?}", event.kind, event.paths);
///     }
/// })?;
/// watcher.watch(Path::new("src"), WatchMode::Recursive)?;
/// // ... run event loop ...
/// watcher.close();
/// # Ok(())
/// # }
/// ```
pub struct FilesystemWatcher {
    backend: Option<Backend>,
    callback: CallbackGate,
    not_transferable: PhantomData<Rc<()>>,
}

impl FilesystemWatcher {
    /// Creates a watcher using the operating system's native notification
    /// backend (`inotify` on Linux, `FSEvents` on macOS,
    /// `ReadDirectoryChangesW` on Windows).
    ///
    /// Events and backend errors are delivered to `callback` on the backend's
    /// background thread.
    ///
    /// # Errors
    ///
    /// Returns a [`WatchError`] if the OS watcher backend cannot be initialized.
    pub fn recommended(
        callback: impl FnMut(Result<FilesystemEvent, WatchError>) + Send + 'static,
    ) -> Result<Self, WatchError> {
        let callback = Arc::new(Mutex::new(Some(Box::new(callback) as EventCallback)));
        let backend =
            RecommendedWatcher::new(event_handler(Arc::clone(&callback)), Config::default())
                .map(Backend::Recommended)
                .map_err(WatchError::from)?;

        Ok(Self {
            backend: Some(backend),
            callback,
            not_transferable: PhantomData,
        })
    }

    /// Creates a polling watcher that checks watched paths every `interval`
    /// and compares file contents to detect changes.
    ///
    /// Prefer [`Self::recommended`] for normal local development; use polling
    /// on filesystems where native kernel events are not delivered (for
    /// example, some virtualized or network mounts) or in deterministic tests.
    ///
    /// # Errors
    ///
    /// Returns a [`WatchError`] if the polling backend cannot be initialized.
    pub fn polling(
        interval: Duration,
        callback: impl FnMut(Result<FilesystemEvent, WatchError>) + Send + 'static,
    ) -> Result<Self, WatchError> {
        let callback = Arc::new(Mutex::new(Some(Box::new(callback) as EventCallback)));
        let config = Config::default()
            .with_poll_interval(interval)
            .with_compare_contents(true);
        let backend = PollWatcher::new(event_handler(Arc::clone(&callback)), config)
            .map(Backend::Polling)
            .map_err(WatchError::from)?;

        Ok(Self {
            backend: Some(backend),
            callback,
            not_transferable: PhantomData,
        })
    }

    /// Starts watching `path` with the requested [`WatchMode`].
    ///
    /// # Errors
    ///
    /// Returns a [`WatchError`] if the watcher is already closed, the path
    /// does not exist, or the OS backend refuses the registration.
    pub fn watch(&mut self, path: &Path, mode: WatchMode) -> Result<(), WatchError> {
        self.backend
            .as_mut()
            .ok_or_else(WatchError::closed)?
            .watch(path, mode)
            .map_err(WatchError::from)
    }

    /// Stops watching a previously registered `path`.
    ///
    /// # Errors
    ///
    /// Returns a [`WatchError`] if the watcher is already closed or the path
    /// is not currently registered.
    pub fn unwatch(&mut self, path: &Path) -> Result<(), WatchError> {
        self.backend
            .as_mut()
            .ok_or_else(WatchError::closed)?
            .unwatch(path)
            .map_err(WatchError::from)
    }

    /// Starts watching a canonical directory while verifying that its device
    /// and inode still match `expected` both before and after registration.
    ///
    /// This prevents watching the wrong directory if the path is swapped for a
    /// symlink or another directory while registration is in progress. If
    /// verification fails, the watcher is closed before the error is returned.
    ///
    /// # Errors
    ///
    /// Returns a [`WatchError`] if the watcher is closed, registration fails,
    /// or the directory's device/inode changed.
    #[cfg(unix)]
    pub fn watch_verified(
        &mut self,
        path: &Path,
        expected: DirectoryIdentity,
        mode: WatchMode,
    ) -> Result<(), WatchError> {
        self.watch_verified_with(path, expected, mode, || {})
    }

    #[cfg(unix)]
    fn watch_verified_with(
        &mut self,
        path: &Path,
        expected: DirectoryIdentity,
        mode: WatchMode,
        after_registration: impl FnOnce(),
    ) -> Result<(), WatchError> {
        let result = expected
            .verify(path)
            .and_then(|()| self.watch(path, mode))
            .and_then(|()| {
                after_registration();

                expected.verify(path)
            });
        if result.is_err() {
            self.close();
        }

        result
    }

    /// Stops delivering events, waits for any in-flight callback to return,
    /// and releases the underlying OS watcher backend.
    ///
    /// Calling `close` more than once is a no-op. Any subsequent call to
    /// [`Self::watch`] or [`Self::unwatch`] returns an error.
    pub fn close(&mut self) {
        // The callback lock fences any delivery that began before close. Drop of
        // the Linux and polling backends does not wait for their worker threads.
        let mut callback = self
            .callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let delivery = callback.take();
        drop(callback);
        drop(delivery);

        self.backend.take();
    }
}

impl Drop for FilesystemWatcher {
    fn drop(&mut self) {
        self.close();
    }
}

fn event_handler(
    callback: CallbackGate,
) -> impl FnMut(notify::Result<notify::Event>) + Send + 'static {
    move |event| {
        let mut callback = callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(callback) = callback.as_mut() {
            callback(event.map(FilesystemEvent::from).map_err(WatchError::from));
        }
    }
}

/// Device and inode pair identifying one concrete directory on Unix.
///
/// Capture a directory's identity with [`DirectoryIdentity::capture`] before
/// calling [`FilesystemWatcher::watch_verified`] to ensure the directory was
/// not replaced or turned into a symlink during watcher registration.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectoryIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
impl DirectoryIdentity {
    /// Records the device and inode of a real, canonical directory.
    ///
    /// Rejects non-directories, symlinks, and paths that are not already
    /// canonical (for example, paths containing `..` or symlinked parents).
    ///
    /// # Errors
    ///
    /// Returns a [`WatchError`] if the path cannot be inspected, is a symlink,
    /// is not a directory, or differs from its canonicalized path.
    pub fn capture(path: &Path) -> Result<Self, WatchError> {
        let metadata = fs::symlink_metadata(path).map_err(|error| {
            WatchError::directory_identity(
                format!("failed to inspect directory {}: {error}", path.display()),
                path,
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(WatchError::directory_identity(
                format!(
                    "watch path must be a directory without a symlink: {}",
                    path.display()
                ),
                path,
            ));
        }

        let canonical = path.canonicalize().map_err(|error| {
            WatchError::directory_identity(
                format!("failed to resolve directory {}: {error}", path.display()),
                path,
            )
        })?;
        if canonical != path {
            return Err(WatchError::directory_identity(
                format!("watch directory must remain canonical: {}", path.display()),
                path,
            ));
        }

        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    /// Checks that `path` still refers to the same canonical directory (same
    /// device and inode, still not a symlink).
    ///
    /// # Errors
    ///
    /// Returns a [`WatchError`] if the directory moved, vanished, was replaced,
    /// or became a symlink.
    pub fn verify(self, path: &Path) -> Result<(), WatchError> {
        if Self::capture(path)? != self {
            return Err(WatchError::directory_identity(
                format!("watch directory identity changed: {}", path.display()),
                path,
            ));
        }

        Ok(())
    }
}

/// Converts an absolute or rooted event `path` into a clean relative path
/// under `root`.
///
/// Removes `.` components and returns `None` if `path` is outside `root` or
/// contains `..`, root, or prefix components after stripping `root`.
///
/// # Example
///
/// ```rust
/// use std::path::{Path, PathBuf};
/// use ripht_host::watch::relative_watch_path;
///
/// let root = Path::new("/srv/app");
/// assert_eq!(
///     relative_watch_path(root, Path::new("/srv/app/src/./Index.php")),
///     Some(PathBuf::from("src/Index.php"))
/// );
/// assert_eq!(relative_watch_path(root, Path::new("/etc/passwd")), None);
/// assert_eq!(relative_watch_path(root, Path::new("/srv/app/../secret")), None);
/// ```
pub fn relative_watch_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?;
    let mut result = PathBuf::new();

    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(component) => result.push(component),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    Some(result)
}

/// Normalized change kind stored inside a [`WatchChange`] and [`WatchBatch`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WatchChangeKind {
    /// The path was created.
    Created,
    /// The path's content or metadata changed.
    Changed,
    /// The path was deleted.
    Deleted,
}

/// One deduplicated path change returned inside a [`WatchBatch`].
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WatchChange {
    /// Path relative to the watched root directory.
    pub path: PathBuf,
    /// Most recent change kind recorded for this path during the batch window.
    pub kind: WatchChangeKind,
}

/// Coalesced set of filesystem changes produced by [`WatchBatcher::finish`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchBatch {
    /// Deduplicated path changes sorted lexicographically by [`WatchChange::path`].
    pub events: Vec<WatchChange>,
    /// `true` if any notification in the batch window requested a full rescan.
    pub rescan: bool,
}

/// Debounces bursts of filesystem events into deduplicated [`WatchBatch`]es.
///
/// Editors and build tools often write several files or perform write-and-rename
/// sequences in quick succession. `WatchBatcher` waits for a trailing
/// `quiet_window` of inactivity before reporting a batch, while enforcing a
/// `hard_window` ceiling measured from the first event in the batch so
/// continuous writes cannot delay delivery forever.
///
/// Within one batch, repeated events for the same path collapse to the latest
/// [`WatchChangeKind`], and [`WatchBatcher::finish`] returns all paths in
/// deterministic sorted order.
///
/// # Example
///
/// ```rust
/// use std::path::PathBuf;
/// use std::time::{Duration, Instant};
/// use ripht_host::watch::{WatchBatcher, WatchChangeKind};
///
/// let start = Instant::now();
/// let mut batcher = WatchBatcher::with_windows(
///     Duration::from_millis(250),
///     Duration::from_secs(2),
/// );
///
/// batcher.record(PathBuf::from("b.php"), WatchChangeKind::Created, start);
/// batcher.record(
///     PathBuf::from("a.php"),
///     WatchChangeKind::Changed,
///     start + Duration::from_millis(100),
/// );
///
/// // Quiet deadline is 250ms after the last event (start + 350ms).
/// assert_eq!(batcher.next_deadline(), Some(start + Duration::from_millis(350)));
/// assert!(batcher.is_due(start + Duration::from_millis(350)));
///
/// let batch = batcher.finish();
/// assert_eq!(batch.events.len(), 2);
/// assert_eq!(batch.events[0].path, PathBuf::from("a.php"));
/// assert_eq!(batch.events[1].path, PathBuf::from("b.php"));
/// ```
#[derive(Debug)]
pub struct WatchBatcher {
    events: BTreeMap<PathBuf, WatchChangeKind>,
    quiet_window: Duration,
    hard_window: Duration,
    quiet_deadline: Option<Instant>,
    hard_deadline: Option<Instant>,
    rescan: bool,
}

impl WatchBatcher {
    /// Creates a batcher with a trailing `quiet_window` and maximum
    /// `hard_window` duration.
    ///
    /// Each event resets the quiet deadline to `arrival + quiet_window`,
    /// clamped to `first_arrival + hard_window`.
    pub fn with_windows(quiet_window: Duration, hard_window: Duration) -> Self {
        Self {
            events: BTreeMap::new(),
            quiet_window,
            hard_window,
            quiet_deadline: None,
            hard_deadline: None,
            rescan: false,
        }
    }

    /// Records a change for `path` at `arrival`, replacing any earlier change
    /// kind queued for the same path and extending the quiet deadline.
    pub fn record(&mut self, path: PathBuf, kind: WatchChangeKind, arrival: Instant) {
        self.events.insert(path, kind);
        self.extend_deadline(arrival);
    }

    /// Marks the current batch as requiring a full directory rescan and arms
    /// or extends the batch deadline, even if no individual paths were recorded.
    pub fn request_rescan(&mut self, arrival: Instant) {
        self.rescan = true;
        self.extend_deadline(arrival);
    }

    /// Extends the quiet deadline of an already-active batch without adding a
    /// path.
    ///
    /// Does nothing if no paths or rescan requests are currently pending. Use
    /// this when an ignored or pathless event arrives during an active burst
    /// (for example, temporary files written by an editor).
    pub fn extend_pending(&mut self, arrival: Instant) {
        if !self.is_empty() {
            self.extend_deadline(arrival);
        }
    }

    /// Returns `true` if a batch is pending and either its quiet deadline or
    /// its hard deadline has been reached at `now`.
    pub fn is_due(&self, now: Instant) -> bool {
        self.quiet_deadline.is_some_and(|deadline| now >= deadline)
            || self.hard_deadline.is_some_and(|deadline| now >= deadline)
    }

    /// Returns the next [`Instant`] at which [`Self::is_due`] will become
    /// `true`, or `None` when the batcher is empty.
    ///
    /// Pass this to your event loop's sleep or wait call so the loop wakes
    /// exactly when the batch is ready.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.quiet_deadline
            .into_iter()
            .chain(self.hard_deadline)
            .min()
    }

    /// Drains all pending changes into a sorted [`WatchBatch`] and resets the
    /// batcher to an empty state.
    pub fn finish(&mut self) -> WatchBatch {
        let events = std::mem::take(&mut self.events)
            .into_iter()
            .map(|(path, kind)| WatchChange { path, kind })
            .collect();
        let rescan = std::mem::take(&mut self.rescan);
        self.quiet_deadline = None;
        self.hard_deadline = None;

        WatchBatch { events, rescan }
    }

    /// Drops all pending changes, clears any pending rescan flag, and disarms
    /// the deadlines without returning a batch.
    pub fn clear(&mut self) {
        self.events.clear();
        self.quiet_deadline = None;
        self.hard_deadline = None;
        self.rescan = false;
    }

    /// Returns `true` when neither path changes nor a rescan request are
    /// pending.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && !self.rescan
    }

    fn extend_deadline(&mut self, arrival: Instant) {
        let hard_deadline = self
            .hard_deadline
            .unwrap_or_else(|| saturating_instant_add(arrival, self.hard_window));
        let quiet_deadline = saturating_instant_add(arrival, self.quiet_window);
        self.quiet_deadline = Some(quiet_deadline.min(hard_deadline));
        self.hard_deadline = Some(hard_deadline);
    }
}

fn saturating_instant_add(start: Instant, duration: Duration) -> Instant {
    if let Some(deadline) = start.checked_add(duration) {
        return deadline;
    }

    let mut accepted = Duration::ZERO;
    let mut rejected = duration;
    while rejected - accepted > Duration::from_nanos(1) {
        let candidate = accepted + (rejected - accepted) / 2;
        if start.checked_add(candidate).is_some() {
            accepted = candidate;
        } else {
            rejected = candidate;
        }
    }

    start.checked_add(accepted).unwrap_or(start)
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum FingerprintValue {
    Missing,
    File(blake3::Hash),
    Symlink(blake3::Hash),
    Directory {
        modified_ns: Option<u128>,
        entries: usize,
    },
    Other {
        modified_ns: Option<u128>,
        len: u64,
    },
}

/// Snapshot of a path's content or metadata used to check whether a file
/// actually changed between two observations.
///
/// Regular files are hashed with BLAKE3 (streamed in 64 KiB chunks), symlinks
/// hash their link target, directories compare modification time and entry
/// count, and missing paths produce a distinct missing fingerprint. Comparing
/// two `ContentFingerprint` values with `==` lets reloaders skip spurious OS
/// events where a file was touched or rewritten with identical bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContentFingerprint(FingerprintValue);

impl ContentFingerprint {
    /// Reads `path` and computes its current [`ContentFingerprint`].
    ///
    /// Never fails: a missing path returns a distinct missing fingerprint, and
    /// unreadable files or symlinks fall back to metadata (modification time
    /// and byte length).
    pub fn capture(path: &Path) -> Self {
        let Ok(metadata) = path.symlink_metadata() else {
            return Self(FingerprintValue::Missing);
        };
        if metadata.file_type().is_symlink() {
            let value = fs::read_link(path)
                .map(|target| {
                    FingerprintValue::Symlink(blake3::hash(target.as_os_str().as_encoded_bytes()))
                })
                .unwrap_or_else(|_| other_fingerprint(&metadata));

            return Self(value);
        }
        if metadata.is_file() {
            let Ok(mut file) = File::open(path) else {
                return Self(other_fingerprint(&metadata));
            };
            let mut hasher = blake3::Hasher::new();
            let mut buffer = [0; 64 * 1024];
            loop {
                match file.read(&mut buffer) {
                    Ok(0) => return Self(FingerprintValue::File(hasher.finalize())),
                    Ok(read) => {
                        hasher.update(&buffer[..read]);
                    }
                    Err(_) => return Self(other_fingerprint(&metadata)),
                }
            }
        }
        if metadata.is_dir() {
            return Self(FingerprintValue::Directory {
                modified_ns: modified_ns(&metadata),
                entries: fs::read_dir(path)
                    .map(|entries| entries.count())
                    .unwrap_or_default(),
            });
        }

        Self(other_fingerprint(&metadata))
    }
}

fn other_fingerprint(metadata: &Metadata) -> FingerprintValue {
    FingerprintValue::Other {
        modified_ns: modified_ns(metadata),
        len: metadata.len(),
    }
}

fn modified_ns(metadata: &Metadata) -> Option<u128> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_nanos())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use static_assertions::assert_not_impl_any;

    use super::*;

    #[test]
    fn backend_event_keeps_rename_and_rescan_separate() {
        let rename = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(PathBuf::from("old.php"))
        .add_path(PathBuf::from("new.php"))
        .set_flag(notify::event::Flag::Rescan);
        let event = FilesystemEvent::from(rename);

        assert_eq!(event.kind, FilesystemKind::Renamed);
        assert!(event.rescan);
        assert_eq!(event.paths.len(), 2);

        let access = FilesystemEvent::from(
            notify::Event::new(EventKind::Access(notify::event::AccessKind::Any))
                .set_flag(notify::event::Flag::Rescan),
        );
        assert_eq!(access.kind, FilesystemKind::Accessed);
        assert!(access.rescan);

        let write_close = FilesystemEvent::from(notify::Event::new(EventKind::Access(
            notify::event::AccessKind::Close(notify::event::AccessMode::Write),
        )));
        assert_eq!(write_close.kind, FilesystemKind::WriteClosed);
    }

    #[test]
    fn error_retains_missing_paths() {
        let path = PathBuf::from("gone.php");
        let error = WatchError::from(notify::Error::path_not_found().add_path(path.clone()));

        assert!(error.is_missing_path());
        assert_eq!(error.paths, vec![path]);
        assert!(
            WatchError::from(notify::Error::io(io::Error::from(io::ErrorKind::NotFound)))
                .is_missing_path()
        );
        assert!(!WatchError::other("backend failed", Vec::new()).is_missing_path());
    }

    #[test]
    fn relative_paths_stay_below_root() {
        let root = Path::new("/app");

        assert_eq!(
            relative_watch_path(root, Path::new("/app/src/./A.php")),
            Some(PathBuf::from("src/A.php"))
        );
        assert_eq!(relative_watch_path(root, Path::new("/other/A.php")), None);
        assert_eq!(relative_watch_path(root, Path::new("/app/../other")), None);
    }

    #[test]
    fn batcher_deduplicates_and_honors_hard_deadline() {
        let start = Instant::now();
        let mut batcher =
            WatchBatcher::with_windows(Duration::from_millis(250), Duration::from_secs(2));

        batcher.record(PathBuf::from("b.php"), WatchChangeKind::Created, start);
        batcher.record(
            PathBuf::from("a.php"),
            WatchChangeKind::Created,
            start + Duration::from_millis(100),
        );
        batcher.record(
            PathBuf::from("b.php"),
            WatchChangeKind::Changed,
            start + Duration::from_millis(1900),
        );
        batcher.request_rescan(start + Duration::from_millis(1900));

        assert_eq!(
            batcher.next_deadline(),
            Some(start + Duration::from_secs(2))
        );
        assert!(!batcher.is_due(start + Duration::from_millis(1999)));
        assert!(batcher.is_due(start + Duration::from_secs(2)));
        assert_eq!(
            batcher.finish(),
            WatchBatch {
                events: vec![
                    WatchChange {
                        path: PathBuf::from("a.php"),
                        kind: WatchChangeKind::Created,
                    },
                    WatchChange {
                        path: PathBuf::from("b.php"),
                        kind: WatchChangeKind::Changed,
                    },
                ],
                rescan: true,
            }
        );
        assert!(batcher.is_empty());
        assert_eq!(batcher.next_deadline(), None);
    }

    #[test]
    fn clearing_pending_work_cancels_deadline_and_rescan() {
        let mut batcher =
            WatchBatcher::with_windows(Duration::from_millis(250), Duration::from_secs(2));
        batcher.request_rescan(Instant::now());
        batcher.clear();

        assert!(batcher.is_empty());
        assert_eq!(batcher.next_deadline(), None);
        assert!(!batcher.finish().rescan);
    }

    #[test]
    fn irrelevant_notification_extends_only_an_existing_batch() {
        let start = Instant::now();
        let mut batcher =
            WatchBatcher::with_windows(Duration::from_millis(250), Duration::from_secs(2));
        batcher.extend_pending(start);
        assert_eq!(batcher.next_deadline(), None);

        batcher.record(PathBuf::from("A.php"), WatchChangeKind::Changed, start);
        batcher.extend_pending(start + Duration::from_millis(100));
        assert_eq!(
            batcher.next_deadline(),
            Some(start + Duration::from_millis(350))
        );
    }

    #[test]
    fn overflowing_positive_window_never_becomes_immediately_due() {
        let start = Instant::now();
        let mut batcher = WatchBatcher::with_windows(Duration::MAX, Duration::MAX);
        batcher.record(PathBuf::from("A.php"), WatchChangeKind::Changed, start);

        assert!(
            batcher
                .next_deadline()
                .is_some_and(|deadline| deadline > start)
        );
        assert!(!batcher.is_due(start));
    }

    #[test]
    fn fingerprints_distinguish_file_content_and_missing_paths() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let file = directory.path().join("A.php");
        assert_eq!(
            ContentFingerprint::capture(&file),
            ContentFingerprint::capture(&file)
        );

        fs::write(&file, b"first").expect("write first content");
        let first = ContentFingerprint::capture(&file);
        fs::write(&file, b"other").expect("write second content");

        assert_ne!(first, ContentFingerprint::capture(&file));
        fs::remove_file(&file).expect("remove file");
        assert_eq!(
            ContentFingerprint::capture(&file),
            ContentFingerprint(FingerprintValue::Missing)
        );
    }

    #[test]
    fn fingerprint_streams_changes_beyond_the_first_buffer() {
        use std::io::{Seek, SeekFrom, Write};

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("large.php");
        let mut file = File::create(&path).expect("create file");
        file.set_len(4 * 64 * 1024).expect("size file");
        let before = ContentFingerprint::capture(&path);

        file.seek(SeekFrom::End(-1)).expect("seek to end");
        file.write_all(b"x").expect("change last byte");
        file.sync_all().expect("flush changed byte");

        assert_ne!(before, ContentFingerprint::capture(&path));
    }

    #[cfg(unix)]
    #[test]
    fn directory_identity_rejects_replacement_during_registration() {
        let parent = tempfile::tempdir().expect("temporary directory");
        let canonical_parent = parent.path().canonicalize().expect("canonical parent");
        let root = canonical_parent.join("root");
        let moved = canonical_parent.join("moved");
        fs::create_dir(&root).expect("create root");
        let identity = DirectoryIdentity::capture(&root).expect("directory identity");

        let mut watcher =
            FilesystemWatcher::polling(Duration::from_secs(1), |_| {}).expect("polling watcher");
        let error = watcher
            .watch_verified_with(&root, identity, WatchMode::NonRecursive, || {
                fs::rename(&root, &moved).expect("move root");
                fs::create_dir(&root).expect("replace root");
            })
            .expect_err("replacement must fail verification");

        assert_eq!(error.paths, vec![root.clone()]);
        assert!(watcher.watch(&root, WatchMode::NonRecursive).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn directory_identity_rejects_symlink_and_noncanonical_path() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().expect("temporary directory");
        let canonical_parent = parent.path().canonicalize().expect("canonical parent");
        let root = canonical_parent.join("root");
        let alias = canonical_parent.join("alias");
        fs::create_dir(&root).expect("create root");
        symlink(&root, &alias).expect("create symlink");

        assert!(DirectoryIdentity::capture(&alias).is_err());
        assert!(DirectoryIdentity::capture(&root.join("../root")).is_err());
    }

    #[test]
    fn close_waits_for_callback_and_rejects_later_delivery() {
        assert_not_impl_any!(FilesystemWatcher: Send, Sync);

        let (entered_sender, entered_receiver) = mpsc::sync_channel(1);
        let (release_sender, release_receiver) = mpsc::sync_channel(1);
        let (again_sender, again_receiver) = mpsc::sync_channel(1);
        let delivered = Arc::new(AtomicUsize::new(0));
        let delivered_in_callback = Arc::clone(&delivered);
        let mut watcher = FilesystemWatcher::polling(Duration::from_secs(1), move |_| {
            delivered_in_callback.fetch_add(1, Ordering::SeqCst);
            entered_sender.send(()).expect("callback entered");
            release_receiver.recv().expect("callback released");
        })
        .expect("polling watcher");
        let mut deliver = event_handler(Arc::clone(&watcher.callback));
        let callback_thread = thread::spawn(move || {
            deliver(Ok(notify::Event::new(EventKind::Any)));
            again_receiver.recv().expect("close completed");
            deliver(Ok(notify::Event::new(EventKind::Any)));
        });
        entered_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("callback entered");

        let release_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            release_sender.send(()).expect("release callback");
        });
        let started = Instant::now();
        watcher.close();
        assert!(started.elapsed() >= Duration::from_millis(75));
        again_sender.send(()).expect("retry callback delivery");

        release_thread.join().expect("release worker");
        callback_thread.join().expect("callback worker");
        watcher.close();
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
        assert!(
            watcher
                .watch(Path::new("."), WatchMode::NonRecursive)
                .is_err()
        );
    }

    #[test]
    fn polling_backend_observes_a_file_change() {
        let root = tempfile::tempdir().expect("temporary directory");
        let (sender, receiver) = mpsc::channel();
        let mut watcher = FilesystemWatcher::polling(Duration::from_millis(20), move |event| {
            sender.send(event).expect("send watch event");
        })
        .expect("polling watcher");
        watcher
            .watch(root.path(), WatchMode::Recursive)
            .expect("register root");

        let file = root.path().join("A.php");
        fs::write(&file, b"content").expect("write watched file");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut observed = false;
        while Instant::now() < deadline {
            let Ok(event) = receiver.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            let event = event.expect("filesystem notification");
            if event.paths.contains(&file) {
                observed = true;

                break;
            }
        }

        watcher.close();
        assert!(observed);
    }

    #[cfg(unix)]
    #[test]
    fn repeated_native_close_releases_descriptors() {
        let root = tempfile::tempdir().expect("temporary directory");
        let descriptor_directory = if cfg!(target_os = "linux") {
            Path::new("/proc/self/fd")
        } else {
            Path::new("/dev/fd")
        };
        let before = fs::read_dir(descriptor_directory)
            .expect("descriptor directory")
            .count();

        for _ in 0..8 {
            let mut watcher = FilesystemWatcher::recommended(|_| {}).expect("native watcher");
            watcher
                .watch(root.path(), WatchMode::NonRecursive)
                .expect("register root");
            watcher.close();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let after = fs::read_dir(descriptor_directory)
                .expect("descriptor directory")
                .count();
            if after <= before + 2 {
                break;
            }
            assert!(Instant::now() < deadline, "watch descriptors remain open");
            thread::sleep(Duration::from_millis(20));
        }
    }
}
