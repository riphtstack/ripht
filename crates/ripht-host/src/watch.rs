//! Filesystem observation and content identity for host applications.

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

/// The filesystem operation reported by a watcher backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilesystemKind {
    /// A path appeared.
    Created,
    /// A path's content or metadata changed.
    Changed,
    /// A path's name changed.
    Renamed,
    /// A path disappeared.
    Deleted,
    /// A path was accessed without a reported mutation.
    Accessed,
    /// A descriptor opened for writing was closed; mutation is not guaranteed.
    WriteClosed,
    /// The backend could not classify the operation further.
    Other,
}

/// An owned filesystem notification. A rescan can accompany any event kind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilesystemEvent {
    /// The backend's operation classification.
    pub kind: FilesystemKind,
    /// Paths supplied by the backend, relative or absolute as registered.
    pub paths: Vec<PathBuf>,
    /// Whether the backend requires a full rescan.
    pub rescan: bool,
}

impl FilesystemEvent {
    /// Construct an owned event, including in tests and custom watch backends.
    pub fn new(kind: FilesystemKind, paths: Vec<PathBuf>) -> Self {
        Self {
            kind,
            paths,
            rescan: false,
        }
    }

    /// Mark this event as requiring a full rescan.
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

/// A watcher failure with the backend's affected paths retained.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchError {
    kind: WatchErrorKind,
    message: String,
    /// Paths associated with the failure, if the backend supplied them.
    pub paths: Vec<PathBuf>,
}

impl WatchError {
    /// Construct a synthetic missing-path failure.
    pub fn missing_path(paths: Vec<PathBuf>) -> Self {
        Self {
            kind: WatchErrorKind::MissingPath,
            message: "watch path is unavailable".to_string(),
            paths,
        }
    }

    /// Construct a synthetic backend failure.
    pub fn other(message: impl Into<String>, paths: Vec<PathBuf>) -> Self {
        Self {
            kind: WatchErrorKind::Backend,
            message: message.into(),
            paths,
        }
    }

    /// Whether the failure was a missing path or an I/O NotFound error.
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

/// Whether a backend observes a directory recursively.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatchMode {
    /// Observe the path and all descendants.
    Recursive,
    /// Observe only the registered path.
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

/// A single-owner watcher. Close waits for callback delivery already in progress.
pub struct FilesystemWatcher {
    backend: Option<Backend>,
    callback: CallbackGate,
    not_transferable: PhantomData<Rc<()>>,
}

impl FilesystemWatcher {
    /// Create the platform's recommended watcher backend.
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

    /// Create a content-comparing polling watcher for controlled environments.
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

    /// Register a path with the selected recursion mode.
    pub fn watch(&mut self, path: &Path, mode: WatchMode) -> Result<(), WatchError> {
        self.backend
            .as_mut()
            .ok_or_else(WatchError::closed)?
            .watch(path, mode)
            .map_err(WatchError::from)
    }

    /// Remove an existing registration.
    pub fn unwatch(&mut self, path: &Path) -> Result<(), WatchError> {
        self.backend
            .as_mut()
            .ok_or_else(WatchError::closed)?
            .unwatch(path)
            .map_err(WatchError::from)
    }

    /// Register a canonical directory only while its device and inode remain exact.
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

    /// Disable callback delivery, wait for in-flight delivery, and release the backend.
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

/// Device and inode identity of a canonical directory.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectoryIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
impl DirectoryIdentity {
    /// Capture a canonical directory's exact device and inode.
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

    /// Reject a directory that changed, vanished, or became a symlink.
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

/// Return a relative path only when every component remains below `root`.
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

/// An application-visible change after backend-specific classification.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WatchChangeKind {
    /// A path appeared.
    Created,
    /// A path changed.
    Changed,
    /// A path disappeared.
    Deleted,
}

/// A relative path and its latest reported change.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WatchChange {
    /// The normalized path relative to the watched root.
    pub path: PathBuf,
    /// The latest operation reported for the path.
    pub kind: WatchChangeKind,
}

/// A deterministic set of changes, with an independent rescan request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchBatch {
    /// Changes sorted by relative path.
    pub events: Vec<WatchChange>,
    /// Whether the backend requested a full rescan.
    pub rescan: bool,
}

/// Path-deduplicated trailing debounce with a hard deadline.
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
    /// Set the trailing quiet window and maximum window for each batch.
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

    /// Replace any prior classification for the same relative path.
    pub fn record(&mut self, path: PathBuf, kind: WatchChangeKind, arrival: Instant) {
        self.events.insert(path, kind);
        self.extend_deadline(arrival);
    }

    /// Queue a full rescan even when no path accompanies the notification.
    pub fn request_rescan(&mut self, arrival: Instant) {
        self.rescan = true;
        self.extend_deadline(arrival);
    }

    /// Extend a pending batch after a notification without a relevant path.
    pub fn extend_pending(&mut self, arrival: Instant) {
        if !self.is_empty() {
            self.extend_deadline(arrival);
        }
    }

    /// Whether the quiet or hard deadline has elapsed.
    pub fn is_due(&self, now: Instant) -> bool {
        self.quiet_deadline.is_some_and(|deadline| now >= deadline)
            || self.hard_deadline.is_some_and(|deadline| now >= deadline)
    }

    /// The earlier of the quiet and hard deadlines, if work is pending.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.quiet_deadline
            .into_iter()
            .chain(self.hard_deadline)
            .min()
    }

    /// Take the completed batch and reset its deadlines.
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

    /// Discard every pending path, rescan request, and deadline.
    pub fn clear(&mut self) {
        self.events.clear();
        self.quiet_deadline = None;
        self.hard_deadline = None;
        self.rescan = false;
    }

    /// Whether no path or rescan request is pending.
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

/// An opaque content identity suitable for comparing two observations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContentFingerprint(FingerprintValue);

impl ContentFingerprint {
    /// Capture a path's content, link target, or filesystem metadata identity.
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
