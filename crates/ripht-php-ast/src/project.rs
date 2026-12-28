//! Symlink-safe project scanning, parallel parsing, and immutable [`ProjectIndex`] snapshots.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, CString, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use rayon::{ThreadPool, prelude::*};

use super::parse_project_file_payload;
use super::records::SOURCE_SCHEMA_VERSION;
use super::records::{
    CodeNodeRecord, DeclarationRecord, ParseErrorRecord, ParsePayload, ReferenceRecord,
    SourceFactRecord, SourceFileIdentityRecord, SourceFileRecord, SpanRecord, TokenRecord,
    TypeRecord, VendorScope,
};
use super::{MAGO_VERSION, ProjectSourcePolicy, SourceError, SourceFactPolicy};

#[derive(Clone, Debug)]
pub(crate) struct ProjectIndexCache {
    state: Arc<Mutex<ProjectCacheState>>,
    gates: Arc<Mutex<HashMap<ProjectIdentityKey, Weak<Mutex<()>>>>>,
    pool: Option<Arc<ProcessThreadPool>>,
    limit: usize,
    fact_policy: Arc<SourceFactPolicy>,
    project_policy: ProjectSourcePolicy,
    policy_fingerprint: String,
    identity_limit: usize,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ProjectCacheKey {
    root: PathBuf,
    vendor_scope: VendorScope,
    policy_fingerprint: String,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ProjectIdentityKey {
    root: PathBuf,
    vendor_scope: VendorScope,
}

impl ProjectCacheKey {
    fn new(root: PathBuf, vendor_scope: VendorScope, policy_fingerprint: String) -> Self {
        Self {
            root,
            vendor_scope,
            policy_fingerprint,
        }
    }
}

impl ProjectIndexCache {
    pub(crate) fn new(
        limit: usize,
        worker_count: NonZeroUsize,
        project_policy: ProjectSourcePolicy,
        fact_policy: Arc<SourceFactPolicy>,
    ) -> Self {
        Self::new_with_pool_factory(limit, worker_count, project_policy, fact_policy, |count| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(count)
                .build()
                .ok()
        })
    }

    fn new_with_pool_factory(
        limit: usize,
        worker_count: NonZeroUsize,
        project_policy: ProjectSourcePolicy,
        fact_policy: Arc<SourceFactPolicy>,
        pool_factory: impl FnOnce(usize) -> Option<ThreadPool>,
    ) -> Self {
        let policy_fingerprint = analysis_policy_fingerprint(&project_policy, fact_policy.as_ref());

        Self {
            state: Arc::new(Mutex::new(ProjectCacheState::default())),
            gates: Arc::new(Mutex::new(HashMap::new())),
            pool: pool_factory(worker_count.get())
                .map(ProcessThreadPool::new)
                .map(Arc::new),
            limit,
            fact_policy,
            project_policy,
            policy_fingerprint,
            identity_limit: limit.saturating_mul(8).max(64),
        }
    }

    pub(crate) fn index(
        &self,
        root: &Path,
        vendor_scope: VendorScope,
        project_descriptor_fingerprint: Option<&str>,
        rebuild: bool,
    ) -> Result<ProjectIndex, SourceError> {
        let root = normalize_root(root)?;
        let request_fingerprint = self.request_fingerprint(project_descriptor_fingerprint);
        let cache_key =
            ProjectCacheKey::new(root.path.clone(), vendor_scope, request_fingerprint.clone());
        let identity_key = ProjectIdentityKey {
            root: root.path.clone(),
            vendor_scope,
        };
        let gate = self.gate_for(&identity_key)?;
        let _guard = gate.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project index gate",
        })?;
        let scan = scan_project_files(
            &root,
            vendor_scope,
            &self.project_policy,
            &request_fingerprint,
        )?;

        let generation = {
            let mut state = self.state.lock().map_err(|_| SourceError::CachePoisoned {
                resource: "project cache state",
            })?;

            let generation = state.revision_for(
                &identity_key,
                &scan.fingerprint,
                &root.path,
                self.identity_limit,
            )?;

            if !rebuild
                && let Some(index) = state.entries.get(&cache_key)
                && index.fingerprint() == scan.fingerprint
                && index.revision() == generation
            {
                return Ok(index.clone());
            }

            generation
        };

        let index = build_project_index(
            &root,
            generation,
            scan,
            self.pool.as_deref().map(Deref::deref),
            self.fact_policy.as_ref(),
        )?;

        self.store(cache_key, index.clone())?;

        Ok(index)
    }

    fn request_fingerprint(&self, project_descriptor_fingerprint: Option<&str>) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.policy_fingerprint.as_bytes());
        hasher.update(&[0]);
        hasher.update(b"project-descriptor\0");
        if let Some(fingerprint) = project_descriptor_fingerprint {
            hasher.update(fingerprint.as_bytes());
        }

        hasher.finalize().to_hex().to_string()
    }

    fn gate_for(&self, identity_key: &ProjectIdentityKey) -> Result<Arc<Mutex<()>>, SourceError> {
        let mut gates = self.gates.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project index gate registry",
        })?;

        gates.retain(|_, gate| gate.strong_count() > 0);

        if let Some(gate) = gates.get(identity_key).and_then(Weak::upgrade) {
            return Ok(gate);
        }

        let gate = Arc::new(Mutex::new(()));
        gates.insert(identity_key.clone(), Arc::downgrade(&gate));

        Ok(gate)
    }

    fn store(&self, cache_key: ProjectCacheKey, index: ProjectIndex) -> Result<(), SourceError> {
        let mut state = self.state.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project cache state",
        })?;

        if !state.entries.contains_key(&cache_key) && state.entries.len() >= self.limit {
            let evicted = state.entries.keys().min().cloned();

            if let Some(evicted) = evicted {
                state.entries.remove(&evicted);
            }
        }

        state.entries.insert(cache_key, index);

        Ok(())
    }
}

#[derive(Debug)]
struct ProcessThreadPool {
    process_id: u32,
    pool: ManuallyDrop<ThreadPool>,
}

impl ProcessThreadPool {
    fn new(pool: ThreadPool) -> Self {
        Self {
            process_id: std::process::id(),
            pool: ManuallyDrop::new(pool),
        }
    }
}

impl Deref for ProcessThreadPool {
    type Target = ThreadPool;

    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

impl Drop for ProcessThreadPool {
    fn drop(&mut self) {
        if self.process_id == std::process::id() {
            // SAFETY: this is the process that constructed the pool, and `drop` runs once for
            // the uniquely held `ManuallyDrop` value after the final `Arc` is released.
            unsafe { ManuallyDrop::drop(&mut self.pool) };
        }
    }
}

#[derive(Debug)]
struct ProjectCacheState {
    entries: HashMap<ProjectCacheKey, ProjectIndex>,
    identities: HashMap<ProjectIdentityKey, ProjectIdentity>,
    identity_order: VecDeque<ProjectIdentityKey>,
    next_generation: u64,
}

impl Default for ProjectCacheState {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            identities: HashMap::new(),
            identity_order: VecDeque::new(),
            next_generation: 1,
        }
    }
}

impl ProjectCacheState {
    fn revision_for(
        &mut self,
        key: &ProjectIdentityKey,
        fingerprint: &str,
        root: &Path,
        identity_limit: usize,
    ) -> Result<u64, SourceError> {
        if let Some(identity) = self.identities.get(key)
            && identity.fingerprint == fingerprint
        {
            return Ok(identity.generation);
        }

        let generation = self.next_generation;
        self.next_generation =
            generation
                .checked_add(1)
                .ok_or_else(|| SourceError::RevisionOverflow {
                    root: root.to_path_buf(),
                })?;

        self.identities.insert(
            key.clone(),
            ProjectIdentity {
                fingerprint: fingerprint.to_string(),
                generation,
            },
        );
        self.identity_order.retain(|candidate| candidate != key);
        self.identity_order.push_back(key.clone());

        while self.identities.len() > identity_limit {
            if let Some(evicted) = self.identity_order.pop_front() {
                self.identities.remove(&evicted);
            }
        }

        Ok(generation)
    }
}

#[derive(Debug)]
struct ProjectIdentity {
    fingerprint: String,
    generation: u64,
}

/// An immutable, cheap-to-clone snapshot of every indexed PHP file in a project.
///
/// Build a `ProjectIndex` with [`SourceEngine::index`](crate::SourceEngine::index) (or force a
/// fresh scan with [`SourceEngine::refresh_index`](crate::SourceEngine::refresh_index)). Holding
/// a `ProjectIndex` pins one consistent view of the codebase while subsequent edits create newer
/// generations.
///
/// Every record inside the index carries its project-relative file path (such as
/// `"src/Orders/OrderService.php"`), and all slices remain in deterministic path order.
///
/// Available on macOS and Linux.
///
/// # Example
///
/// ```rust
/// # let dir = tempfile::tempdir()?;
/// # std::fs::create_dir_all(dir.path().join("src"))?;
/// # std::fs::write(
/// #     dir.path().join("src/UserRepo.php"),
/// #     "<?php\nnamespace App;\nfinal class UserRepo {\n    public function findByEmail(string $email): ?array { return null; }\n}\n",
/// # )?;
/// # let project_root = dir.path();
/// use ripht_php_ast::{DeclarationKind, SourceEngine, VendorScope};
///
/// let engine = SourceEngine::builder().build()?;
/// let index = engine.index(project_root, VendorScope::Exclude, None)?;
///
/// assert_eq!(index.revision(), 1);
/// assert_eq!(index.files().len(), 1);
/// assert!(index.errors().is_empty());
///
/// let methods = index.declarations_of_kind(DeclarationKind::Method);
/// assert_eq!(methods.len(), 1);
/// assert_eq!(methods[0].fqn, "App\\UserRepo::findByEmail");
///
/// // Calling `index` again while files are unchanged reuses the same snapshot.
/// let cached = engine.index(project_root, VendorScope::Exclude, None)?;
/// assert_eq!(cached.revision(), index.revision());
/// assert_eq!(cached.fingerprint(), index.fingerprint());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug)]
pub struct ProjectIndex(Arc<ProjectIndexInner>);

#[derive(Debug)]
struct ProjectIndexInner {
    root: String,
    file_identities: Vec<SourceFileIdentityRecord>,
    generation: u64,
    fingerprint: String,
    files: Vec<SourceFileRecord>,
    declarations: Vec<DeclarationRecord>,
    types: Vec<TypeRecord>,
    tokens: Vec<TokenRecord>,
    nodes: Vec<CodeNodeRecord>,
    references: Vec<ReferenceRecord>,
    source_facts: Vec<SourceFactRecord>,
    errors: Vec<ParseErrorRecord>,
}

impl ProjectIndex {
    /// Returns the canonical UTF-8 project root directory path.
    pub fn root(&self) -> &str {
        &self.0.root
    }

    /// Returns the monotonic generation number for this project inside the [`SourceEngine`](crate::SourceEngine).
    ///
    /// Starts at `1` and stays the same while the scanned PHP files, policy, and descriptor
    /// fingerprint are unchanged. Increments whenever any indexed input changes.
    pub fn revision(&self) -> u64 {
        self.0.generation
    }

    /// Returns the BLAKE3 fingerprint covering all scanned file hashes, scan errors, traversal
    /// policy, fact policy, parser version, and descriptor fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.0.fingerprint
    }

    /// Returns the project-relative path and BLAKE3 content hash for every indexed PHP file.
    pub fn file_identities(&self) -> &[SourceFileIdentityRecord] {
        &self.0.file_identities
    }

    /// Returns metadata for every PHP file parsed in this snapshot.
    pub fn files(&self) -> &[SourceFileRecord] {
        &self.0.files
    }

    /// Returns all declarations across every indexed file (classes, interfaces, traits, enums,
    /// functions, constants, class constants, methods, properties, and enum cases).
    pub fn declarations(&self) -> &[DeclarationRecord] {
        &self.0.declarations
    }

    /// Returns declarations matching a single [`DeclarationKind`](crate::DeclarationKind), such as
    /// all classes or all functions in the project.
    pub fn declarations_of_kind(&self, kind: crate::DeclarationKind) -> Vec<&DeclarationRecord> {
        self.declarations()
            .iter()
            .filter(|declaration| declaration.kind == kind)
            .collect()
    }

    /// Returns all indexed classes, interfaces, traits, and enums with their modifiers, parents,
    /// interfaces, traits, attributes, and member lists.
    pub fn types(&self) -> &[TypeRecord] {
        &self.0.types
    }

    /// Returns all lexer tokens collected across every indexed file.
    pub fn tokens(&self) -> &[TokenRecord] {
        &self.0.tokens
    }

    /// Returns all structural syntax nodes collected across every indexed file.
    pub fn nodes(&self) -> &[CodeNodeRecord] {
        &self.0.nodes
    }

    /// Returns all syntactic symbol references (variables, calls, property/constant accesses)
    /// collected across every indexed file.
    pub fn references(&self) -> &[ReferenceRecord] {
        &self.0.references
    }

    /// Returns all PHP attribute records and [`SourceFactPolicy`](crate::SourceFactPolicy) facts
    /// collected across every indexed file.
    pub fn source_facts(&self) -> &[SourceFactRecord] {
        &self.0.source_facts
    }

    /// Returns all parser, lexer, and per-file read errors recorded while building this snapshot.
    pub fn errors(&self) -> &[ParseErrorRecord] {
        &self.0.errors
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FileIdentity {
    path: PathBuf,
    source_fingerprint: String,
}

#[derive(Clone, Debug)]
struct ProjectFile {
    relative: PathBuf,
    contents: Vec<u8>,
    identity: FileIdentity,
}

#[derive(Clone, Debug)]
struct PublishedProjectFile {
    relative: String,
    contents: Vec<u8>,
}

#[derive(Clone, Debug)]
struct ProjectFileError {
    path: PathBuf,
    message: String,
}

#[derive(Clone, Debug)]
struct ProjectScan {
    files: Vec<ProjectFile>,
    file_identities: Vec<FileIdentity>,
    fingerprint: String,
    errors: Vec<ProjectFileError>,
}

#[derive(Debug)]
struct CanonicalRoot {
    path: PathBuf,
    identity: FilesystemIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FilesystemIdentity {
    device: u64,
    inode: u64,
}

impl FilesystemIdentity {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

#[derive(Debug)]
struct ProjectSourceTree {
    php_files: Vec<PathBuf>,
    watch_directories: BTreeSet<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceEntryKind {
    Directory,
    PhpFile,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceTraversalPoint {
    BeforeInspection,
    AfterInspection(SourceEntryKind),
}

struct DirectoryStream(*mut libc::DIR);

impl DirectoryStream {
    fn open(directory: RawFd) -> io::Result<Self> {
        // SAFETY: `directory` is borrowed for the duration of this call, and `dup` creates an
        // independently owned descriptor for `fdopendir`.
        let duplicate = unsafe { libc::dup(directory) };
        if duplicate == -1 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `duplicate` is a valid owned directory descriptor. On success `fdopendir`
        // takes ownership; on failure ownership remains here and is closed below.
        let stream = unsafe { libc::fdopendir(duplicate) };
        if stream.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `duplicate` is still owned by this function.
            unsafe { libc::close(duplicate) };

            return Err(error);
        }

        Ok(Self(stream))
    }

    fn next_name(&mut self) -> io::Result<Option<OsString>> {
        set_errno(0);

        // SAFETY: `self.0` is a live DIR pointer owned by this value, and calls are serialized
        // through `&mut self`.
        let entry = unsafe { libc::readdir(self.0) };
        if entry.is_null() {
            let errno = current_errno();

            return if errno == 0 {
                Ok(None)
            } else {
                Err(io::Error::from_raw_os_error(errno))
            };
        }

        // SAFETY: `readdir` returned a live dirent whose nul-terminated name remains valid until
        // the next stream operation. The bytes are copied into an owned `OsString` immediately.
        let name = unsafe {
            CStr::from_ptr((*entry).d_name.as_ptr().cast::<libc::c_char>())
                .to_bytes()
                .to_vec()
        };

        Ok(Some(OsString::from_vec(name)))
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the uniquely owned DIR pointer returned by `fdopendir`.
        unsafe { libc::closedir(self.0) };
    }
}

#[derive(Debug)]
struct IndexedFilePayload {
    ordinal: usize,
    relative: String,
    payload: ParsePayload,
}

fn normalize_root(root: &Path) -> Result<CanonicalRoot, SourceError> {
    if root.as_os_str().is_empty() {
        return Err(SourceError::InvalidRoot {
            path: root.to_path_buf(),
            reason: super::InvalidRootReason::Empty,
        });
    }

    let path = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| SourceError::InvalidRoot {
                path: root.to_path_buf(),
                reason: super::InvalidRootReason::CurrentDirectory(source),
            })?
            .join(root)
    };

    let path = path
        .canonicalize()
        .map_err(|source| SourceError::InvalidRoot {
            path: path.clone(),
            reason: super::InvalidRootReason::Canonicalize(source),
        })?;
    let metadata = path
        .symlink_metadata()
        .map_err(|source| SourceError::InvalidRoot {
            path: path.clone(),
            reason: super::InvalidRootReason::Canonicalize(source),
        })?;

    if !metadata.is_dir() {
        return Err(SourceError::InvalidRoot {
            path,
            reason: super::InvalidRootReason::NotDirectory,
        });
    }

    Ok(CanonicalRoot {
        path,
        identity: FilesystemIdentity::from_metadata(&metadata),
    })
}

fn scan_project_files(
    root: &CanonicalRoot,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
    policy_fingerprint: &str,
) -> Result<ProjectScan, SourceError> {
    scan_project_files_with_hook(
        root,
        vendor_scope,
        policy,
        policy_fingerprint,
        &mut |_, _| {},
    )
}

fn scan_project_files_with_hook(
    root: &CanonicalRoot,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
    policy_fingerprint: &str,
    traversal_hook: &mut impl FnMut(&Path, SourceTraversalPoint),
) -> Result<ProjectScan, SourceError> {
    let mut files = Vec::new();
    let mut errors = Vec::new();

    walk_project_source_tree(
        root,
        &root.path,
        vendor_scope,
        policy,
        &mut |_| {},
        &mut |directory, name, path| {
            let relative = path.strip_prefix(&root.path).unwrap_or(path).to_path_buf();

            let contents = match read_project_file_at(directory, name, path) {
                Ok(Some(contents)) => contents,
                Ok(None) => return Ok(()),
                Err(error) => {
                    errors.push(ProjectFileError {
                        path: relative,
                        message: error.to_string(),
                    });

                    return Ok(());
                }
            };

            let content_fingerprint = content_fingerprint(&contents);

            files.push(ProjectFile {
                relative: relative.clone(),
                contents,
                identity: FileIdentity {
                    path: relative,
                    source_fingerprint: content_fingerprint,
                },
            });

            Ok(())
        },
        traversal_hook,
    )?;

    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    errors.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.message.cmp(&right.message))
    });

    let file_identities = files
        .iter()
        .map(|file| file.identity.clone())
        .collect::<Vec<_>>();
    let fingerprint =
        project_fingerprint(&file_identities, &errors, vendor_scope, policy_fingerprint);

    Ok(ProjectScan {
        files,
        file_identities,
        fingerprint,
        errors,
    })
}

/// Lists all PHP source files under `root` allowed by `policy`, sorted by path.
///
/// Every directory and file is opened relative to its parent directory descriptor with
/// `O_NOFOLLOW`, so symbolic links are never traversed or read. Files that disappear mid-scan are
/// skipped rather than failing the walk. Traversal uses `policy` explicitly and ignores
/// `.gitignore`.
///
/// Available on macOS and Linux.
///
/// # Errors
///
/// Returns [`SourceError::InvalidRoot`] if `root` is empty, missing, or not a directory, or
/// [`SourceError::Io`] / [`SourceError::NotRegularFile`] if opening a directory or source file
/// fails.
pub fn project_php_files(
    root: &Path,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
) -> Result<Vec<PathBuf>, SourceError> {
    project_source_tree(root, vendor_scope, policy).map(|tree| tree.php_files)
}

/// Lists all directories under `root` (including `root` itself) that a file watcher should
/// monitor to detect changes affecting [`project_php_files`] or
/// [`SourceEngine::index`](crate::SourceEngine::index).
///
/// Uses the exact same symlink-safe traversal and [`ProjectSourcePolicy`] rules as
/// [`project_php_files`], so watched directories match indexed directories.
///
/// Available on macOS and Linux.
///
/// # Errors
///
/// Returns the same [`SourceError`] variants as [`project_php_files`].
pub fn project_watch_directories(
    root: &Path,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
) -> Result<BTreeSet<PathBuf>, SourceError> {
    project_source_tree(root, vendor_scope, policy).map(|tree| tree.watch_directories)
}

fn project_source_tree(
    root: &Path,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
) -> Result<ProjectSourceTree, SourceError> {
    project_source_tree_with_hook(root, vendor_scope, policy, &mut |_, _| {})
}

fn project_source_tree_with_hook(
    root: &Path,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
    traversal_hook: &mut impl FnMut(&Path, SourceTraversalPoint),
) -> Result<ProjectSourceTree, SourceError> {
    let display_root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| SourceError::InvalidRoot {
                path: root.to_path_buf(),
                reason: super::InvalidRootReason::CurrentDirectory(source),
            })?
            .join(root)
    };
    let root = normalize_root(root)?;
    let mut tree = ProjectSourceTree {
        php_files: Vec::new(),
        watch_directories: BTreeSet::new(),
    };

    walk_project_source_tree(
        &root,
        &display_root,
        vendor_scope,
        policy,
        &mut |directory| {
            tree.watch_directories.insert(directory.to_path_buf());
        },
        &mut |directory, name, path| {
            if open_project_file_at(directory, name, path)?.is_some() {
                tree.php_files.push(path.to_path_buf());
            }

            Ok(())
        },
        traversal_hook,
    )?;
    tree.php_files.sort();

    Ok(tree)
}

fn walk_project_source_tree<OnDirectory, OnPhpFile, AfterInspection>(
    root: &CanonicalRoot,
    display_root: &Path,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
    on_directory: &mut OnDirectory,
    on_php_file: &mut OnPhpFile,
    traversal_hook: &mut AfterInspection,
) -> Result<(), SourceError>
where
    OnDirectory: FnMut(&Path),
    OnPhpFile: FnMut(RawFd, &CStr, &Path) -> Result<(), SourceError>,
    AfterInspection: FnMut(&Path, SourceTraversalPoint),
{
    let root_directory = open_project_root(root)?;
    let traversal = TraversalPolicy {
        root: display_root,
        vendor_scope,
        source_policy: policy,
    };
    on_directory(display_root);

    walk_open_directory(
        root_directory.as_raw_fd(),
        display_root,
        &traversal,
        on_directory,
        on_php_file,
        traversal_hook,
    )
}

struct TraversalPolicy<'a> {
    root: &'a Path,
    vendor_scope: VendorScope,
    source_policy: &'a ProjectSourcePolicy,
}

fn walk_open_directory<OnDirectory, OnPhpFile, AfterInspection>(
    directory: RawFd,
    directory_path: &Path,
    traversal: &TraversalPolicy<'_>,
    on_directory: &mut OnDirectory,
    on_php_file: &mut OnPhpFile,
    traversal_hook: &mut AfterInspection,
) -> Result<(), SourceError>
where
    OnDirectory: FnMut(&Path),
    OnPhpFile: FnMut(RawFd, &CStr, &Path) -> Result<(), SourceError>,
    AfterInspection: FnMut(&Path, SourceTraversalPoint),
{
    let mut entries = DirectoryStream::open(directory).map_err(|source| SourceError::Io {
        operation: "failed to read project directory",
        path: directory_path.to_path_buf(),
        source,
    })?;

    while let Some(entry_name) = entries.next_name().map_err(|source| SourceError::Io {
        operation: "failed to read project entry in",
        path: directory_path.to_path_buf(),
        source,
    })? {
        if entry_name.as_bytes() == b"." || entry_name.as_bytes() == b".." {
            continue;
        }

        let name =
            CString::new(entry_name.as_bytes()).map_err(|_| SourceError::PathContainsNul {
                path: directory_path.join(&entry_name),
            })?;
        let path = directory_path.join(&entry_name);
        let relative = path.strip_prefix(traversal.root).unwrap_or(&path);
        traversal_hook(&path, SourceTraversalPoint::BeforeInspection);
        let file_type = match inspect_project_entry(directory, &name) {
            Ok(file_type) => file_type,
            Err(error) if is_transient_disappearance(&error) => continue,
            Err(error) => {
                return Err(SourceError::Io {
                    operation: "failed to inspect project entry",
                    path,
                    source: error,
                });
            }
        };

        if file_type == libc::S_IFDIR {
            if !traversal
                .source_policy
                .includes_directory(relative, traversal.vendor_scope)
            {
                continue;
            }

            traversal_hook(
                &path,
                SourceTraversalPoint::AfterInspection(SourceEntryKind::Directory),
            );
            let child = match open_project_directory_at(directory, &name) {
                Ok(child) => child,
                Err(error) if is_transient_disappearance(&error) => continue,
                Err(error) => {
                    return Err(SourceError::Io {
                        operation: "failed to open project directory without following symlinks",
                        path,
                        source: error,
                    });
                }
            };
            on_directory(&path);
            walk_open_directory(
                child.as_raw_fd(),
                &path,
                traversal,
                on_directory,
                on_php_file,
                traversal_hook,
            )?;

            continue;
        }

        if file_type == libc::S_IFREG
            && traversal
                .source_policy
                .includes_source_file(relative, traversal.vendor_scope)
        {
            traversal_hook(
                &path,
                SourceTraversalPoint::AfterInspection(SourceEntryKind::PhpFile),
            );
            on_php_file(directory, &name, &path)?;
        }
    }

    Ok(())
}

fn open_project_root(root: &CanonicalRoot) -> Result<OwnedFd, SourceError> {
    let slash = c"/";

    // SAFETY: `slash` is a valid nul-terminated path, and the returned descriptor is checked
    // before ownership is transferred.
    let root_fd = unsafe {
        libc::open(
            slash.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    let mut directory = owned_fd(root_fd).map_err(|source| SourceError::Io {
        operation: "failed to open filesystem root",
        path: PathBuf::from("/"),
        source,
    })?;

    for component in root.path.components() {
        let Component::Normal(component) = component else {
            continue;
        };
        let name =
            CString::new(component.as_bytes()).map_err(|_| SourceError::PathContainsNul {
                path: root.path.clone(),
            })?;

        directory = open_project_directory_at(directory.as_raw_fd(), &name).map_err(|source| {
            SourceError::Io {
                operation: "failed to open project root without following symlinks",
                path: root.path.clone(),
                source,
            }
        })?;
    }

    let metadata = File::from(directory.try_clone().map_err(|source| SourceError::Io {
        operation: "failed to duplicate opened project root",
        path: root.path.clone(),
        source,
    })?)
    .metadata()
    .map_err(|source| SourceError::Io {
        operation: "failed to inspect opened project root",
        path: root.path.clone(),
        source,
    })?;

    if FilesystemIdentity::from_metadata(&metadata) != root.identity {
        return Err(SourceError::InvalidRoot {
            path: root.path.clone(),
            reason: super::InvalidRootReason::Replaced,
        });
    }

    Ok(directory)
}

fn inspect_project_entry(directory: RawFd, name: &CStr) -> io::Result<libc::mode_t> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();

    // SAFETY: `directory` is an open directory descriptor, `name` is nul-terminated, and `stat`
    // points to writable storage initialized by a successful `fstatat` call.
    let result = unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `fstatat` succeeded and initialized every field of `stat`.
    let stat = unsafe { stat.assume_init() };

    Ok(stat.st_mode & libc::S_IFMT)
}

fn open_project_directory_at(directory: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `directory` is an open directory descriptor and `name` is nul-terminated. The
    // returned descriptor is checked before ownership is transferred.
    let child = unsafe {
        libc::openat(
            directory,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };

    owned_fd(child)
}

fn open_project_file_at(
    directory: RawFd,
    name: &CStr,
    path: &Path,
) -> Result<Option<File>, SourceError> {
    // SAFETY: `directory` is an open directory descriptor and `name` is nul-terminated. The
    // returned descriptor is checked before ownership is transferred.
    let file = unsafe {
        libc::openat(
            directory,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    let file = match owned_fd(file) {
        Ok(file) => File::from(file),
        Err(error) if is_transient_disappearance(&error) => return Ok(None),
        Err(error) => {
            return Err(SourceError::Io {
                operation: "failed to open PHP source file without following symlinks",
                path: path.to_path_buf(),
                source: error,
            });
        }
    };
    let metadata = file.metadata().map_err(|source| SourceError::Io {
        operation: "failed to inspect opened PHP source file",
        path: path.to_path_buf(),
        source,
    })?;

    if !metadata.is_file() {
        return Err(SourceError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }

    Ok(Some(file))
}

fn read_project_file_at(
    directory: RawFd,
    name: &CStr,
    path: &Path,
) -> Result<Option<Vec<u8>>, SourceError> {
    let Some(mut file) = open_project_file_at(directory, name, path)? else {
        return Ok(None);
    };
    let mut contents = Vec::new();

    if let Err(error) = file.read_to_end(&mut contents) {
        if is_transient_disappearance(&error) {
            return Ok(None);
        }

        return Err(SourceError::SourceRead {
            path: path.to_path_buf(),
            source: error,
        });
    }

    Ok(Some(contents))
}

fn is_transient_disappearance(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ENOENT)
}

fn owned_fd(descriptor: RawFd) -> io::Result<OwnedFd> {
    if descriptor == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: the successful libc open call returned a fresh descriptor whose ownership is
    // transferred exactly once into `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: libc exposes a valid thread-local errno pointer for the calling thread.
    unsafe { libc::__errno_location() }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: libc exposes a valid thread-local errno pointer for the calling thread.
    unsafe { libc::__error() }
}

fn set_errno(value: libc::c_int) {
    // SAFETY: `errno_location` returns the calling thread's valid writable errno pointer.
    unsafe { *errno_location() = value };
}

fn current_errno() -> libc::c_int {
    // SAFETY: `errno_location` returns the calling thread's valid readable errno pointer.
    unsafe { *errno_location() }
}

fn build_project_index(
    root: &CanonicalRoot,
    generation: u64,
    scan: ProjectScan,
    pool: Option<&ThreadPool>,
    fact_policy: &SourceFactPolicy,
) -> Result<ProjectIndex, SourceError> {
    let root_path = root.path.clone();
    let root = publish_path(&root_path, "project root")?;
    let files = scan
        .files
        .into_iter()
        .map(|file| {
            Ok(PublishedProjectFile {
                relative: publish_path(&file.relative, "project source path")?,
                contents: file.contents,
            })
        })
        .collect::<Result<Vec<_>, SourceError>>()?;
    let file_identities = scan
        .file_identities
        .into_iter()
        .map(|identity| {
            Ok(SourceFileIdentityRecord {
                path: publish_path(&identity.path, "project source path")?,
                source_fingerprint: identity.source_fingerprint,
            })
        })
        .collect::<Result<Vec<_>, SourceError>>()?;
    let errors = scan
        .errors
        .into_iter()
        .map(|error| {
            Ok(file_error(
                publish_path(&error.path, "project source path")?,
                error.message,
            ))
        })
        .collect::<Result<Vec<_>, SourceError>>()?;
    let mut indexed = ProjectIndexInner {
        root,
        file_identities,
        generation,
        fingerprint: scan.fingerprint,
        files: Vec::new(),
        declarations: Vec::new(),
        types: Vec::new(),
        tokens: Vec::new(),
        nodes: Vec::new(),
        references: Vec::new(),
        source_facts: Vec::new(),
        errors,
    };

    for file in parse_project_files(files, pool, fact_policy) {
        merge_file_payload(&mut indexed, file);
    }

    Ok(ProjectIndex(Arc::new(indexed)))
}

fn publish_path(path: &Path, description: &'static str) -> Result<String, SourceError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| SourceError::NonUtf8Path {
            path: path.to_path_buf(),
            description,
        })
}

fn parse_project_files(
    files: Vec<PublishedProjectFile>,
    pool: Option<&ThreadPool>,
    fact_policy: &SourceFactPolicy,
) -> Vec<IndexedFilePayload> {
    if files.len() < 2 {
        return files
            .into_iter()
            .enumerate()
            .map(|file| parse_indexed_project_file(file, fact_policy))
            .collect();
    }

    let Some(pool) = pool else {
        return files
            .into_iter()
            .enumerate()
            .map(|file| parse_indexed_project_file(file, fact_policy))
            .collect();
    };

    let mut results = pool.install(|| {
        files
            .into_par_iter()
            .enumerate()
            .map(|file| parse_indexed_project_file(file, fact_policy))
            .collect::<Vec<_>>()
    });

    results.sort_by_key(|file| file.ordinal);
    results
}

fn parse_indexed_project_file(
    (ordinal, file): (usize, PublishedProjectFile),
    fact_policy: &SourceFactPolicy,
) -> IndexedFilePayload {
    let payload = parse_project_file_payload(&file.relative, file.contents, fact_policy);

    IndexedFilePayload {
        ordinal,
        relative: file.relative,
        payload,
    }
}

fn merge_file_payload(indexed: &mut ProjectIndexInner, file: IndexedFilePayload) {
    let relative = file.relative;
    let payload = file.payload;

    indexed.files.push(payload.file);

    indexed.errors.extend(
        payload
            .errors
            .into_iter()
            .map(|error| error.with_file(&relative)),
    );

    indexed.tokens.extend(
        payload
            .tokens
            .into_iter()
            .map(|token| token.with_file(&relative)),
    );

    indexed.declarations.extend(
        payload
            .declarations
            .into_iter()
            .map(|declaration| declaration.with_file(&relative)),
    );

    indexed.types.extend(
        payload
            .types
            .into_iter()
            .map(|type_record| type_record.with_file(&relative)),
    );

    indexed.nodes.extend(
        payload
            .nodes
            .into_iter()
            .map(|node| node.with_file(&relative)),
    );

    indexed.references.extend(
        payload
            .references
            .into_iter()
            .map(|reference| reference.with_file(&relative)),
    );

    indexed.source_facts.extend(
        payload
            .source_facts
            .into_iter()
            .map(|source_fact| source_fact.with_file(&relative)),
    );
}

fn content_fingerprint(contents: &[u8]) -> String {
    blake3::hash(contents).to_hex().to_string()
}

fn project_fingerprint(
    file_identities: &[FileIdentity],
    errors: &[ProjectFileError],
    vendor_scope: VendorScope,
    policy_fingerprint: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();

    hasher.update(format!("include_vendor={}", vendor_scope.includes_vendor()).as_bytes());
    hasher.update(&[0]);
    hasher.update(policy_fingerprint.as_bytes());
    hasher.update(&[0]);

    for file in file_identities {
        hasher.update(file.path.as_os_str().as_bytes());
        hasher.update(&[0]);
        hasher.update(file.source_fingerprint.as_bytes());
        hasher.update(&[0]);
    }

    for error in errors {
        hasher.update(error.path.as_os_str().as_bytes());
        hasher.update(&[0]);
        hasher.update(error.message.as_bytes());
        hasher.update(&[0]);
    }

    hasher.finalize().to_hex().to_string()
}

fn analysis_policy_fingerprint(
    project_policy: &ProjectSourcePolicy,
    fact_policy: &SourceFactPolicy,
) -> String {
    let mut hasher = blake3::Hasher::new();

    hasher.update(b"source-schema\0");
    hasher.update(SOURCE_SCHEMA_VERSION.to_string().as_bytes());
    hasher.update(&[0]);
    hasher.update(b"mago-version\0");
    hasher.update(MAGO_VERSION.as_bytes());
    hasher.update(&[0]);
    hasher.update(b"project-policy\0");
    hasher.update(project_policy.fingerprint().as_bytes());
    hasher.update(&[0]);
    hasher.update(b"fact-policy\0");
    hasher.update(fact_policy.fingerprint().as_bytes());
    hasher.update(&[0]);
    hasher.finalize().to_hex().to_string()
}

fn file_error(file: String, message: String) -> ParseErrorRecord {
    ParseErrorRecord {
        message,
        span: SpanRecord {
            start_offset: 0,
            end_offset: 0,
            start_line: 1,
            start_column: 1,
            end_line: 1,
            end_column: 1,
        },
        file: Some(file),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::num::NonZeroUsize;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};
    use std::thread;

    use tempfile::TempDir;

    use super::*;

    fn cache(limit: usize) -> ProjectIndexCache {
        ProjectIndexCache::new(
            limit,
            NonZeroUsize::new(2).expect("nonzero worker count"),
            ProjectSourcePolicy::default(),
            Arc::new(SourceFactPolicy::default()),
        )
    }

    fn write_source(root: &TempDir, relative: &str, contents: &str) {
        let path = root.path().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create source parent");
        }
        fs::write(path, contents).expect("write source fixture");
    }

    fn concurrent_indexes(
        cache: &ProjectIndexCache,
        root: &TempDir,
        worker_count: usize,
    ) -> Vec<ProjectIndex> {
        let barrier = Arc::new(Barrier::new(worker_count));
        let handles = (0..worker_count)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                let cache = cache.clone();
                let root = root.path().to_path_buf();
                thread::spawn(move || {
                    barrier.wait();
                    cache
                        .index(&root, VendorScope::Exclude, None, false)
                        .expect("index project")
                })
            })
            .collect::<Vec<_>>();

        handles
            .into_iter()
            .map(|handle| handle.join().expect("join index worker"))
            .collect()
    }

    fn relative_paths(root: &Path, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        paths
            .into_iter()
            .map(|path| {
                path.strip_prefix(root)
                    .expect("path beneath root")
                    .to_path_buf()
            })
            .collect()
    }

    #[test]
    fn concurrent_same_key_indexes_publish_stable_generations() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let cache = cache(8);
        let initial = concurrent_indexes(&cache, &root, 8);

        assert!(initial.iter().all(|index| {
            index.revision() == 1 && index.fingerprint() == initial[0].fingerprint()
        }));
        assert!(
            initial
                .iter()
                .all(|index| Arc::ptr_eq(&index.0, &initial[0].0))
        );

        write_source(
            &root,
            "src/App.php",
            "<?php final class App { public const int VERSION = 2; }",
        );
        let changed = concurrent_indexes(&cache, &root, 8);

        assert!(changed.iter().all(|index| {
            index.revision() == 2 && index.fingerprint() == changed[0].fingerprint()
        }));
        assert_ne!(changed[0].fingerprint(), initial[0].fingerprint());
    }

    #[test]
    fn entry_eviction_preserves_lightweight_project_identity() {
        let first = TempDir::new().expect("create first project");
        let second = TempDir::new().expect("create second project");
        write_source(&first, "src/App.php", "<?php final class App {}");
        write_source(&second, "src/Other.php", "<?php final class Other {}");
        let cache = cache(1);
        let initial = cache
            .index(first.path(), VendorScope::Exclude, None, false)
            .expect("index first");

        let second = cache
            .index(second.path(), VendorScope::Exclude, None, false)
            .expect("evict first entry");
        let rebuilt = cache
            .index(first.path(), VendorScope::Exclude, None, false)
            .expect("rebuild first");

        assert_eq!(initial.revision(), 1);
        assert_eq!(second.revision(), 2);
        assert_eq!(rebuilt.revision(), 1);
        assert_eq!(rebuilt.fingerprint(), initial.fingerprint());
        let state = cache.state.lock().expect("lock cache");
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.identities.len(), 2);
    }

    #[test]
    fn changed_content_after_eviction_advances_generation() {
        let first = TempDir::new().expect("create first project");
        let second = TempDir::new().expect("create second project");
        write_source(&first, "src/App.php", "<?php final class App {}");
        write_source(&second, "src/Other.php", "<?php final class Other {}");
        let cache = cache(1);
        let initial = cache
            .index(first.path(), VendorScope::Exclude, None, false)
            .expect("index first");

        cache
            .index(second.path(), VendorScope::Exclude, None, false)
            .expect("evict first entry");
        write_source(
            &first,
            "src/App.php",
            "<?php final class App { public const int VERSION = 2; }",
        );
        let changed = cache
            .index(first.path(), VendorScope::Exclude, None, false)
            .expect("rebuild first");

        assert_eq!(changed.revision(), 3);
        assert_ne!(changed.fingerprint(), initial.fingerprint());
    }

    #[test]
    fn lightweight_project_identity_storage_is_bounded() {
        let first = TempDir::new().expect("create first project");
        let second = TempDir::new().expect("create second project");
        let third = TempDir::new().expect("create third project");
        write_source(&first, "First.php", "<?php final class First {}");
        write_source(&second, "Second.php", "<?php final class Second {}");
        write_source(&third, "Third.php", "<?php final class Third {}");
        let mut cache = cache(1);
        cache.identity_limit = 2;

        let held = cache
            .index(first.path(), VendorScope::Exclude, None, false)
            .expect("index first");
        cache
            .index(second.path(), VendorScope::Exclude, None, false)
            .expect("index second");
        cache
            .index(third.path(), VendorScope::Exclude, None, false)
            .expect("index third");
        write_source(
            &first,
            "First.php",
            "<?php final class First { public const int VERSION = 2; }",
        );
        let rebuilt = cache
            .index(first.path(), VendorScope::Exclude, None, false)
            .expect("reindex evicted project");

        let state = cache.state.lock().expect("lock cache");
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.identities.len(), 2);
        assert_eq!(state.identity_order.len(), 2);
        assert!(rebuilt.revision() > held.revision());
    }

    #[test]
    fn traversal_uses_explicit_policy_instead_of_gitignore() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/Visible.php", "<?php final class Visible {}");
        write_source(&root, "src/Ignored.php", "<?php final class Ignored {}");
        write_source(
            &root,
            "target/Generated.php",
            "<?php final class Generated {}",
        );
        write_source(&root, ".hidden/Hidden.php", "<?php final class Hidden {}");
        write_source(
            &root,
            "vendor/package/Dependency.php",
            "<?php final class Dependency {}",
        );
        fs::write(root.path().join(".gitignore"), "src/Ignored.php\n")
            .expect("write ignore fixture");

        let application = relative_paths(
            root.path(),
            project_php_files(
                root.path(),
                VendorScope::Exclude,
                &ProjectSourcePolicy::default(),
            )
            .expect("enumerate application source"),
        );
        let dependencies = relative_paths(
            root.path(),
            project_php_files(
                root.path(),
                VendorScope::Include,
                &ProjectSourcePolicy::default(),
            )
            .expect("enumerate dependency source"),
        );

        assert_eq!(
            application,
            [
                PathBuf::from("src/Ignored.php"),
                PathBuf::from("src/Visible.php")
            ]
        );
        assert_eq!(
            dependencies,
            [
                PathBuf::from("src/Ignored.php"),
                PathBuf::from("src/Visible.php"),
                PathBuf::from("vendor/package/Dependency.php"),
            ]
        );
    }

    #[test]
    fn enumeration_and_watch_directories_share_path_policy() {
        let root = TempDir::new().expect("create project root");
        for relative in [
            "src/App.php",
            "src/cache/Cached.php",
            "target/Generated.php",
            "vendor/package/Dependency.php",
            ".hidden/Hidden.php",
        ] {
            write_source(&root, relative, "<?php\n");
        }
        let policy = ProjectSourcePolicy::default();

        for vendor_scope in [VendorScope::Exclude, VendorScope::Include] {
            let files = project_php_files(root.path(), vendor_scope, &policy)
                .expect("enumerate source files")
                .into_iter()
                .collect::<BTreeSet<_>>();
            let directories = project_watch_directories(root.path(), vendor_scope, &policy)
                .expect("enumerate watch directories");

            for relative in ["src", "src/cache", "target", "vendor", ".hidden"] {
                assert_eq!(
                    directories.contains(&root.path().join(relative)),
                    policy.includes_directory(Path::new(relative), vendor_scope),
                );
            }
            for relative in [
                "src/App.php",
                "src/cache/Cached.php",
                "target/Generated.php",
                "vendor/package/Dependency.php",
                ".hidden/Hidden.php",
            ] {
                assert_eq!(
                    files.contains(&root.path().join(relative)),
                    policy.includes_source_file(Path::new(relative), vendor_scope),
                );
            }
        }
    }

    #[test]
    fn traversal_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        let outside = TempDir::new().expect("create outside root");
        write_source(&outside, "External.php", "<?php final class External {}");
        fs::create_dir_all(root.path().join("src")).expect("create source directory");
        symlink(
            outside.path().join("External.php"),
            root.path().join("src/Linked.php"),
        )
        .expect("create file symlink");
        symlink(outside.path(), root.path().join("linked-directory"))
            .expect("create directory symlink");

        assert!(
            project_php_files(
                root.path(),
                VendorScope::Exclude,
                &ProjectSourcePolicy::default()
            )
            .expect("enumerate PHP files")
            .is_empty()
        );
        assert!(
            !project_watch_directories(
                root.path(),
                VendorScope::Exclude,
                &ProjectSourcePolicy::default()
            )
            .expect("enumerate watch directories")
            .contains(&root.path().join("linked-directory"))
        );
    }

    #[test]
    fn directory_replaced_by_symlink_is_refused() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        let outside = TempDir::new().expect("create outside root");
        write_source(&root, "src/Inside.php", "<?php final class Inside {}");
        write_source(&outside, "Outside.php", "<?php final class Outside {}");
        let source = root.path().join("src");
        let preserved = root.path().join("src-preserved");
        let mut swapped = false;

        let error = project_source_tree_with_hook(
            root.path(),
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            &mut |path, point| {
                if !swapped
                    && point == SourceTraversalPoint::AfterInspection(SourceEntryKind::Directory)
                    && path == source
                {
                    fs::rename(&source, &preserved).expect("preserve directory");
                    symlink(outside.path(), &source).expect("replace directory");
                    swapped = true;
                }
            },
        )
        .expect_err("replacement symlink must fail");

        assert!(swapped);
        let message = error.to_string();
        assert!(message.contains("without following symlinks"));
        assert!(!message.contains(&outside.path().display().to_string()));
    }

    #[test]
    fn file_replaced_by_symlink_is_not_read() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        let outside = TempDir::new().expect("create outside root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        write_source(&outside, "Outside.php", "<?php final class Outside {}");
        let canonical = normalize_root(root.path()).expect("normalize root");
        let source = canonical.path.join("src/App.php");
        let preserved = canonical.path.join("src/App-preserved.txt");
        let outside_source = outside.path().join("Outside.php");
        let mut swapped = false;

        let scan = scan_project_files_with_hook(
            &canonical,
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            "test-policy",
            &mut |path, point| {
                if !swapped
                    && point == SourceTraversalPoint::AfterInspection(SourceEntryKind::PhpFile)
                    && path == source
                {
                    fs::rename(&source, &preserved).expect("preserve source");
                    symlink(&outside_source, &source).expect("replace source");
                    swapped = true;
                }
            },
        )
        .expect("refuse replacement file without failing project");

        assert!(swapped);
        assert!(scan.files.is_empty());
        assert_eq!(scan.errors.len(), 1);
        assert!(
            scan.errors[0]
                .message
                .contains("without following symlinks")
        );
        assert!(!scan.errors[0].message.contains("Outside.php"));
    }

    #[test]
    fn deleted_child_is_a_transient_disappearance() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/Vanishing.php", "<?php final class Vanishing {}");
        let source = root.path().join("src/Vanishing.php");
        let mut deleted = false;

        let tree = project_source_tree_with_hook(
            root.path(),
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            &mut |path, point| {
                if !deleted && point == SourceTraversalPoint::BeforeInspection && path == source {
                    fs::remove_file(&source).expect("delete source");
                    deleted = true;
                }
            },
        )
        .expect("treat disappearance as transient");

        assert!(deleted);
        assert!(tree.php_files.is_empty());
        assert!(tree.watch_directories.contains(&root.path().join("src")));
    }

    #[test]
    fn directory_disappearing_after_inspection_is_transient() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/Vanishing.php", "<?php final class Vanishing {}");
        let directory = root.path().join("src");
        let mut deleted = false;

        let tree = project_source_tree_with_hook(
            root.path(),
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            &mut |path, point| {
                if !deleted
                    && point == SourceTraversalPoint::AfterInspection(SourceEntryKind::Directory)
                    && path == directory
                {
                    fs::remove_dir_all(&directory).expect("delete inspected directory");
                    deleted = true;
                }
            },
        )
        .expect("treat inspected directory disappearance as transient");

        assert!(deleted);
        assert!(tree.php_files.is_empty());
        assert!(!tree.watch_directories.contains(&directory));
    }

    #[test]
    fn php_file_disappearing_after_inspection_is_transient() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/Vanishing.php", "<?php final class Vanishing {}");
        let canonical = normalize_root(root.path()).expect("normalize root");
        let source = canonical.path.join("src/Vanishing.php");
        let mut deleted = false;

        let scan = scan_project_files_with_hook(
            &canonical,
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            "test-policy",
            &mut |path, point| {
                if !deleted
                    && point == SourceTraversalPoint::AfterInspection(SourceEntryKind::PhpFile)
                    && path == source
                {
                    fs::remove_file(&source).expect("delete inspected source");
                    deleted = true;
                }
            },
        )
        .expect("treat inspected source disappearance as transient");

        assert!(deleted);
        assert!(scan.files.is_empty());
        assert!(scan.errors.is_empty());
    }

    #[test]
    fn same_name_directory_replacement_uses_replacement_descriptor() {
        let root = TempDir::new().expect("create project root");
        let outside = TempDir::new().expect("create preservation root");
        write_source(&root, "src/Original.php", "<?php final class Original {}");
        let directory = root.path().join("src");
        let preserved = outside.path().join("preserved");
        let mut replaced = false;

        let tree = project_source_tree_with_hook(
            root.path(),
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            &mut |path, point| {
                if !replaced
                    && point == SourceTraversalPoint::AfterInspection(SourceEntryKind::Directory)
                    && path == directory
                {
                    fs::rename(&directory, &preserved).expect("preserve inspected directory");
                    fs::create_dir(&directory).expect("create replacement directory");
                    fs::write(
                        directory.join("Replacement.php"),
                        "<?php final class Replacement {}",
                    )
                    .expect("write replacement source");
                    replaced = true;
                }
            },
        )
        .expect("walk replacement directory descriptor");

        assert!(replaced);
        assert_eq!(tree.php_files, vec![directory.join("Replacement.php")]);
    }

    #[test]
    fn traversal_errors_are_explicit() {
        let root = TempDir::new().expect("create project root");
        let missing = root.path().join("missing");

        let error = project_watch_directories(
            &missing,
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
        )
        .expect_err("missing directory must fail");

        assert!(matches!(
            error,
            SourceError::InvalidRoot {
                path,
                reason: super::super::InvalidRootReason::Canonicalize(_),
            } if path == missing
        ));
    }

    #[test]
    fn poisoned_cache_state_is_explicit() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let cache = cache(8);
        let state = Arc::clone(&cache.state);
        let poisoner = thread::spawn(move || {
            let _guard = state.lock().expect("lock state");
            panic!("poison state");
        });
        assert!(poisoner.join().is_err());

        let error = cache
            .index(root.path(), VendorScope::Exclude, None, false)
            .expect_err("poisoned state fails");

        assert!(matches!(
            error,
            SourceError::CachePoisoned {
                resource: "project cache state"
            }
        ));
    }

    #[test]
    fn poisoned_same_key_gate_is_explicit() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let cache = cache(8);
        let root_path = root.path().to_path_buf();
        let canonical = normalize_root(&root_path).expect("normalize root");
        let key = ProjectIdentityKey {
            root: canonical.path,
            vendor_scope: VendorScope::Exclude,
        };
        let gate = cache.gate_for(&key).expect("create gate");
        let poisoned_gate = Arc::clone(&gate);
        let poisoner = thread::spawn(move || {
            let _guard = poisoned_gate.lock().expect("lock gate");
            panic!("poison gate");
        });
        assert!(poisoner.join().is_err());

        let error = cache
            .index(&root_path, VendorScope::Exclude, None, false)
            .expect_err("poisoned gate fails");

        assert!(matches!(
            error,
            SourceError::CachePoisoned {
                resource: "project index gate"
            }
        ));
    }

    #[test]
    fn generation_overflow_is_explicit() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let cache = cache(8);
        cache.state.lock().expect("lock state").next_generation = u64::MAX;

        let error = cache
            .index(root.path(), VendorScope::Exclude, None, false)
            .expect_err("overflow must fail");

        assert!(matches!(error, SourceError::RevisionOverflow { .. }));
    }

    #[test]
    fn canonical_root_replacement_is_refused() {
        let root = TempDir::new().expect("create project root");
        let canonical = normalize_root(root.path()).expect("freeze root identity");
        let preserved = root.path().with_extension("preserved");

        fs::rename(root.path(), &preserved).expect("preserve original root");
        fs::create_dir(root.path()).expect("replace project root");

        let error = open_project_root(&canonical).expect_err("replacement must fail");

        fs::remove_dir(root.path()).expect("remove replacement root");
        fs::rename(&preserved, root.path()).expect("restore original root");

        assert!(matches!(
            error,
            SourceError::InvalidRoot {
                reason: super::super::InvalidRootReason::Replaced,
                ..
            }
        ));
    }

    #[test]
    fn scan_errors_participate_in_project_identity() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        let outside = TempDir::new().expect("create outside root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        write_source(&root, "src/Zed.php", "<?php final class Zed {}");
        write_source(&outside, "Outside.php", "<?php final class Outside {}");
        let canonical = normalize_root(root.path()).expect("normalize root");
        let clean = scan_project_files(
            &canonical,
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            "policy",
        )
        .expect("scan clean project");
        let outside_source = outside.path().join("Outside.php");
        let failed = scan_project_files_with_hook(
            &canonical,
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
            "policy",
            &mut |path, point| {
                if point == SourceTraversalPoint::AfterInspection(SourceEntryKind::PhpFile) {
                    let preserved = path.with_extension("preserved");
                    fs::rename(path, &preserved).expect("preserve source");
                    symlink(&outside_source, path).expect("replace source");
                }
            },
        )
        .expect("record source error");

        assert_eq!(failed.errors.len(), 2);
        assert_eq!(failed.errors[0].path, PathBuf::from("src/App.php"));
        assert_eq!(failed.errors[1].path, PathBuf::from("src/Zed.php"));
        assert_ne!(clean.fingerprint, failed.fingerprint);
    }

    #[test]
    fn cache_clones_share_one_bounded_pool() {
        let cache = cache(8);
        let clone = cache.clone();

        let pool = cache.pool.as_ref().expect("parallel pool");
        let cloned_pool = clone.pool.as_ref().expect("cloned parallel pool");
        assert_eq!(pool.current_num_threads(), 2);
        assert!(Arc::ptr_eq(pool, cloned_pool));
    }

    #[test]
    fn worker_pool_construction_failure_uses_persistent_serial_indexing() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        write_source(&root, "src/Other.php", "<?php final class Other {}");
        let cache = ProjectIndexCache::new_with_pool_factory(
            8,
            NonZeroUsize::new(2).expect("nonzero worker count"),
            ProjectSourcePolicy::default(),
            Arc::new(SourceFactPolicy::default()),
            |_| None,
        );

        let first = cache
            .index(root.path(), VendorScope::Exclude, None, false)
            .expect("serial index");
        let second = cache
            .index(root.path(), VendorScope::Exclude, None, false)
            .expect("reuse serial index");

        assert!(cache.pool.is_none());
        assert_eq!(first.types().len(), 2);
        assert!(Arc::ptr_eq(&first.0, &second.0));
    }

    #[test]
    fn native_paths_remain_distinct_until_utf8_publication() {
        use std::os::unix::ffi::OsStringExt;

        let first = PathBuf::from(OsString::from_vec(b"source-\x80.php".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"source-\x81.php".to_vec()));
        let first_key =
            ProjectCacheKey::new(first.clone(), VendorScope::Exclude, "policy".to_string());
        let second_key = ProjectCacheKey::new(second, VendorScope::Exclude, "policy".to_string());

        assert_ne!(first_key, second_key);
        assert!(publish_path(&first, "project source path").is_err());
    }

    #[test]
    fn whitespace_in_project_root_is_preserved() {
        let parent = TempDir::new().expect("create project parent");
        let root = parent.path().join(" workspace ");
        fs::create_dir(&root).expect("create whitespace root");
        fs::write(root.join("App.php"), "<?php final class App {}").expect("write source");

        let index = cache(8)
            .index(&root, VendorScope::Exclude, None, false)
            .expect("index project");

        assert_eq!(
            index.root(),
            root.canonicalize()
                .expect("canonical whitespace root")
                .to_str()
                .expect("UTF-8 whitespace root")
        );
    }
}
