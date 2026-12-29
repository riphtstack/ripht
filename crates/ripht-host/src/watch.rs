//! Watch project directories for file edits and debounce bursts of changes.
//!
//! Development servers and reloaders often need to react when PHP source files
//! or configuration files change on disk without triggering a dozen reloads
//! for a single editor save. This module provides the two building blocks for
//! that workflow (enabled via the `watch` Cargo feature):
//!
//! - [`FilesystemWatcher`]: wraps the OS filesystem notification backend (or a
//!   content-comparing polling backend) and guarantees that
//!   [`FilesystemWatcher::close`] waits for any in-flight callback before
//!   returning.
//! - [`Batcher`]: coalesces rapid bursts of filesystem notifications into
//!   a sorted, path-deduplicated [`Batch`] using a trailing quiet window
//!   capped by a hard maximum deadline.
//!
//! # Example: debouncing a burst of edits
//!
//! ```rust
//! use std::path::PathBuf;
//! use std::time::{Duration, Instant};
//! use ripht_host::watch::{Batcher, Change, ChangeKind};
//!
//! let mut batcher = Batcher::with_windows(
//!     Duration::from_millis(200),
//!     Duration::from_secs(2),
//! );
//! let t0 = Instant::now();
//!
//! // Two rapid edits to the same file collapse to the latest change kind.
//! batcher.record(PathBuf::from("src/Router.php"), ChangeKind::Created, t0);
//! batcher.record(
//!     PathBuf::from("src/Router.php"),
//!     ChangeKind::Changed,
//!     t0 + Duration::from_millis(50),
//! );
//!
//! assert!(!batcher.is_due(t0 + Duration::from_millis(200)));
//! assert!(batcher.is_due(t0 + Duration::from_millis(250)));
//!
//! let batch = batcher.finish();
//! assert_eq!(
//!     batch.changes,
//!     vec![Change {
//!         path: PathBuf::from("src/Router.php"),
//!         kind: ChangeKind::Changed,
//!     }]
//! );
//! assert!(!batch.needs_rescan);
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{Config, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};

/// High-level filesystem operation reported by a [`FilesystemWatcher`] backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilesystemEventKind {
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
/// Check [`needs_rescan`](Self::needs_rescan) on every event: OS watcher queues can
/// overflow during large operations (such as switching Git branches) and set
/// `needs_rescan = true` on any event kind to signal that callers should re-scan the
/// watched tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilesystemEvent {
    /// What kind of filesystem operation the backend reported.
    pub kind: FilesystemEventKind,
    /// Paths involved in the event, as reported by the backend.
    pub paths: Vec<PathBuf>,
    /// `true` when the backend dropped events or cannot guarantee completeness
    /// and the caller should perform a full directory rescan.
    pub needs_rescan: bool,
}

impl FilesystemEvent {
    /// Creates an event with [`needs_rescan`](Self::needs_rescan) set to `false`.
    ///
    /// Useful in tests or when building custom watch pipelines.
    pub fn new(kind: FilesystemEventKind, paths: Vec<PathBuf>) -> Self {
        Self {
            kind,
            paths,
            needs_rescan: false,
        }
    }
}

impl From<notify::Event> for FilesystemEvent {
    fn from(event: notify::Event) -> Self {
        let needs_rescan = event.need_rescan();
        let kind = match event.kind {
            EventKind::Create(_) => FilesystemEventKind::Created,
            EventKind::Modify(notify::event::ModifyKind::Name(_)) => FilesystemEventKind::Renamed,
            EventKind::Modify(_) => FilesystemEventKind::Changed,
            EventKind::Remove(_) => FilesystemEventKind::Deleted,
            EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Write,
            )) => FilesystemEventKind::WriteClosed,
            EventKind::Access(_) => FilesystemEventKind::Accessed,
            EventKind::Any | EventKind::Other => FilesystemEventKind::Other,
        };

        Self {
            kind,
            paths: event.paths,
            needs_rescan,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WatchErrorKind {
    Backend,
    MissingPath,
    Closed,
}

/// Error returned when creating, configuring, or receiving from a
/// [`FilesystemWatcher`].
///
/// Retains any affected paths reported by the underlying watcher backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error {
    kind: WatchErrorKind,
    message: String,
    /// Paths associated with the error, when reported by the backend.
    pub paths: Vec<PathBuf>,
}

impl Error {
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
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(formatter)
    }
}

impl std::error::Error for Error {}

impl From<notify::Error> for Error {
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
pub enum Mode {
    /// Watch the registered directory and all nested subdirectories.
    Recursive,
    /// Watch only the registered path itself, ignoring nested subdirectories.
    NonRecursive,
}

impl From<Mode> for RecursiveMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Recursive => Self::Recursive,
            Mode::NonRecursive => Self::NonRecursive,
        }
    }
}

type EventCallback = Box<dyn FnMut(Result<FilesystemEvent, Error>) + Send>;
type CallbackGate = Arc<Mutex<Option<EventCallback>>>;

enum Backend {
    Recommended(RecommendedWatcher),
    Polling(PollWatcher),
}

impl Backend {
    fn watch(&mut self, path: &Path, mode: Mode) -> notify::Result<()> {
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
/// Use [`FilesystemWatcher::native`] for native OS notifications
/// (`inotify`, `FSEvents`, or `ReadDirectoryChangesW`), or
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
/// use ripht_host::watch::{FilesystemWatcher, Mode};
///
/// # fn example() -> Result<(), ripht_host::watch::Error> {
/// let mut watcher = FilesystemWatcher::native(|event| {
///     if let Ok(event) = event {
///         println!("{:?}: {:?}", event.kind, event.paths);
///     }
/// })?;
/// watcher.watch(Path::new("src"), Mode::Recursive)?;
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
    /// Returns a [`Error`] if the OS watcher backend cannot be initialized.
    pub fn native(
        callback: impl FnMut(Result<FilesystemEvent, Error>) + Send + 'static,
    ) -> Result<Self, Error> {
        let callback = Arc::new(Mutex::new(Some(Box::new(callback) as EventCallback)));
        let backend =
            RecommendedWatcher::new(forward_events(Arc::clone(&callback)), Config::default())
                .map(Backend::Recommended)
                .map_err(Error::from)?;

        Ok(Self {
            backend: Some(backend),
            callback,
            not_transferable: PhantomData,
        })
    }

    /// Creates a polling watcher that checks watched paths every `interval`
    /// and compares file contents to detect changes.
    ///
    /// Prefer [`Self::native`] for normal local development; use polling
    /// on filesystems where native kernel events are not delivered (for
    /// example, some virtualized or network mounts) or in deterministic tests.
    ///
    /// # Errors
    ///
    /// Returns a [`Error`] if the polling backend cannot be initialized.
    pub fn polling(
        interval: Duration,
        callback: impl FnMut(Result<FilesystemEvent, Error>) + Send + 'static,
    ) -> Result<Self, Error> {
        let callback = Arc::new(Mutex::new(Some(Box::new(callback) as EventCallback)));
        let config = Config::default()
            .with_poll_interval(interval)
            .with_compare_contents(true);
        let backend = PollWatcher::new(forward_events(Arc::clone(&callback)), config)
            .map(Backend::Polling)
            .map_err(Error::from)?;

        Ok(Self {
            backend: Some(backend),
            callback,
            not_transferable: PhantomData,
        })
    }

    /// Starts watching `path` with the requested [`Mode`].
    ///
    /// # Errors
    ///
    /// Returns a [`Error`] if the watcher is already closed, the path
    /// does not exist, or the OS backend refuses the registration.
    pub fn watch(&mut self, path: &Path, mode: Mode) -> Result<(), Error> {
        let backend = self.backend.as_mut().ok_or_else(Error::closed)?;
        // On Windows notify leaves the path out of this error.
        if matches!(path.try_exists(), Ok(false)) {
            return Err(notify::Error::path_not_found()
                .add_path(path.to_owned())
                .into());
        }
        backend.watch(path, mode).map_err(Error::from)
    }

    /// Stops watching a previously registered `path`.
    ///
    /// # Errors
    ///
    /// Returns a [`Error`] if the watcher is already closed or the path
    /// is not currently registered.
    pub fn unwatch(&mut self, path: &Path) -> Result<(), Error> {
        self.backend
            .as_mut()
            .ok_or_else(Error::closed)?
            .unwatch(path)
            .map_err(Error::from)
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

fn forward_events(
    callback: CallbackGate,
) -> impl FnMut(notify::Result<notify::Event>) + Send + 'static {
    move |event| {
        let mut callback = callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(callback) = callback.as_mut() {
            callback(event.map(FilesystemEvent::from).map_err(Error::from));
        }
    }
}

/// Normalized change kind stored inside a [`Change`] and [`Batch`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ChangeKind {
    /// The path was created.
    Created,
    /// The path's content or metadata changed.
    Changed,
    /// The path was deleted.
    Deleted,
}

/// One deduplicated path change returned inside a [`Batch`].
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Change {
    /// Path relative to the watched root directory.
    pub path: PathBuf,
    /// Most recent change kind recorded for this path during the batch window.
    pub kind: ChangeKind,
}

/// Coalesced set of filesystem changes produced by [`Batcher::finish`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Batch {
    /// Deduplicated path changes sorted lexicographically by [`Change::path`].
    pub changes: Vec<Change>,
    /// `true` if any notification in the batch window requested a full rescan.
    pub needs_rescan: bool,
}

/// Debounces bursts of filesystem events into deduplicated [`Batch`]es.
///
/// Editors and build tools often write several files or perform write-and-rename
/// sequences in quick succession. `Batcher` waits for a trailing
/// `quiet_window` of inactivity before reporting a batch, while enforcing a
/// `hard_window` ceiling measured from the first event in the batch so
/// continuous writes cannot delay delivery forever.
///
/// Within one batch, repeated events for the same path collapse to the latest
/// [`ChangeKind`], and [`Batcher::finish`] returns all paths in
/// deterministic sorted order.
///
/// # Example
///
/// ```rust
/// use std::path::PathBuf;
/// use std::time::{Duration, Instant};
/// use ripht_host::watch::{Batcher, ChangeKind};
///
/// let start = Instant::now();
/// let mut batcher = Batcher::with_windows(
///     Duration::from_millis(250),
///     Duration::from_secs(2),
/// );
///
/// batcher.record(PathBuf::from("b.php"), ChangeKind::Created, start);
/// batcher.record(
///     PathBuf::from("a.php"),
///     ChangeKind::Changed,
///     start + Duration::from_millis(100),
/// );
///
/// // Quiet deadline is 250ms after the last event (start + 350ms).
/// assert_eq!(batcher.next_deadline(), Some(start + Duration::from_millis(350)));
/// assert!(batcher.is_due(start + Duration::from_millis(350)));
///
/// let batch = batcher.finish();
/// assert_eq!(batch.changes.len(), 2);
/// assert_eq!(batch.changes[0].path, PathBuf::from("a.php"));
/// assert_eq!(batch.changes[1].path, PathBuf::from("b.php"));
/// ```
#[derive(Debug)]
pub struct Batcher {
    events: BTreeMap<PathBuf, ChangeKind>,
    quiet_window: Duration,
    hard_window: Duration,
    quiet_deadline: Option<Instant>,
    hard_deadline: Option<Instant>,
    rescan: bool,
}

impl Batcher {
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
    pub fn record(&mut self, path: PathBuf, kind: ChangeKind, arrival: Instant) {
        self.events.insert(path, kind);
        self.extend_deadline(arrival);
    }

    /// Marks the current batch as requiring a full directory rescan and arms
    /// or extends the batch deadline, even if no individual paths were recorded.
    pub fn request_rescan(&mut self, arrival: Instant) {
        self.rescan = true;
        self.extend_deadline(arrival);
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

    /// Drains all pending changes into a sorted [`Batch`] and resets the
    /// batcher to an empty state.
    pub fn finish(&mut self) -> Batch {
        let events = std::mem::take(&mut self.events)
            .into_iter()
            .map(|(path, kind)| Change { path, kind })
            .collect();
        let rescan = std::mem::take(&mut self.rescan);
        self.quiet_deadline = None;
        self.hard_deadline = None;

        Batch {
            changes: events,
            needs_rescan: rescan,
        }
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use static_assertions::assert_not_impl_any;

    use super::*;

    /// Only a hang takes this long.
    const LIMIT: Duration = Duration::from_secs(20);

    #[test]
    fn backend_event_keeps_rename_and_rescan_separate() {
        let rename = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(PathBuf::from("old.php"))
        .add_path(PathBuf::from("new.php"))
        .set_flag(notify::event::Flag::Rescan);
        let event = FilesystemEvent::from(rename);

        assert_eq!(event.kind, FilesystemEventKind::Renamed);
        assert!(event.needs_rescan);
        assert_eq!(event.paths.len(), 2);

        let access = FilesystemEvent::from(
            notify::Event::new(EventKind::Access(notify::event::AccessKind::Any))
                .set_flag(notify::event::Flag::Rescan),
        );
        assert_eq!(access.kind, FilesystemEventKind::Accessed);
        assert!(access.needs_rescan);

        let write_close = FilesystemEvent::from(notify::Event::new(EventKind::Access(
            notify::event::AccessKind::Close(notify::event::AccessMode::Write),
        )));
        assert_eq!(write_close.kind, FilesystemEventKind::WriteClosed);
    }

    #[test]
    fn a_missing_path_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let absent = directory.path().join("absent");
        let mut watcher = FilesystemWatcher::native(|_| {}).unwrap();

        let error = watcher.watch(&absent, Mode::Recursive).unwrap_err();

        assert!(error.is_missing_path(), "{error}");
        assert_eq!(error.paths, [absent]);
    }

    #[test]
    fn error_retains_missing_paths() {
        let path = PathBuf::from("gone.php");
        let error = Error::from(notify::Error::path_not_found().add_path(path.clone()));

        assert!(error.is_missing_path());
        assert_eq!(error.paths, vec![path]);
        assert!(
            Error::from(notify::Error::io(io::Error::from(io::ErrorKind::NotFound)))
                .is_missing_path()
        );
        assert!(!Error::from(notify::Error::generic("backend failed")).is_missing_path());
    }

    #[test]
    fn batcher_deduplicates_and_honors_hard_deadline() {
        let start = Instant::now();
        let mut batcher = Batcher::with_windows(Duration::from_millis(250), Duration::from_secs(2));

        batcher.record(PathBuf::from("b.php"), ChangeKind::Created, start);
        batcher.record(
            PathBuf::from("a.php"),
            ChangeKind::Created,
            start + Duration::from_millis(100),
        );
        batcher.record(
            PathBuf::from("b.php"),
            ChangeKind::Changed,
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
            Batch {
                changes: vec![
                    Change {
                        path: PathBuf::from("a.php"),
                        kind: ChangeKind::Created,
                    },
                    Change {
                        path: PathBuf::from("b.php"),
                        kind: ChangeKind::Changed,
                    },
                ],
                needs_rescan: true,
            }
        );
        assert!(batcher.is_empty());
        assert_eq!(batcher.next_deadline(), None);
    }

    #[test]
    fn overflowing_positive_window_never_becomes_immediately_due() {
        let start = Instant::now();
        let mut batcher = Batcher::with_windows(Duration::MAX, Duration::MAX);
        batcher.record(PathBuf::from("A.php"), ChangeKind::Changed, start);

        assert!(
            batcher
                .next_deadline()
                .is_some_and(|deadline| deadline > start)
        );
        assert!(!batcher.is_due(start));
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
        let mut deliver = forward_events(Arc::clone(&watcher.callback));
        let callback_thread = thread::spawn(move || {
            deliver(Ok(notify::Event::new(EventKind::Any)));
            again_receiver.recv().expect("close completed");
            deliver(Ok(notify::Event::new(EventKind::Any)));
        });
        entered_receiver
            .recv_timeout(LIMIT)
            .expect("callback entered");

        // The pause lets a close that does not wait return first.
        let released = Arc::new(AtomicBool::new(false));
        let releasing = Arc::clone(&released);
        let release_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            releasing.store(true, Ordering::SeqCst);
            release_sender.send(()).expect("release callback");
        });
        watcher.close();
        assert!(released.load(Ordering::SeqCst));
        again_sender.send(()).expect("retry callback delivery");

        release_thread.join().expect("release worker");
        callback_thread.join().expect("callback worker");
        watcher.close();
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
        assert!(watcher.watch(Path::new("."), Mode::NonRecursive).is_err());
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
            .watch(root.path(), Mode::Recursive)
            .expect("register root");

        let file = root.path().join("A.php");
        fs::write(&file, b"content").expect("write watched file");
        let deadline = Instant::now() + LIMIT;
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
            let mut watcher = FilesystemWatcher::native(|_| {}).expect("native watcher");
            watcher
                .watch(root.path(), Mode::NonRecursive)
                .expect("register root");
            watcher.close();
        }

        let deadline = Instant::now() + LIMIT;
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
