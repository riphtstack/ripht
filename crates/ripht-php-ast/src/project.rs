//! Symlink-safe project scanning, parallel parsing, and immutable [`ProjectIndex`] snapshots.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::mem::ManuallyDrop;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, FileType, MetadataExt as _, OpenOptions};
use rayon::{ThreadPool, prelude::*};

use super::records::SOURCE_SCHEMA_VERSION;
use super::records::{
    CodeNodeRecord, DeclarationRecord, ParseErrorRecord, ParsePayload, ReferenceRecord,
    SourceFactRecord, SourceFileIdentityRecord, SourceFileRecord, SpanRecord, TokenRecord,
    TypeRecord, VendorScope,
};
use super::{MAGO_VERSION, ProjectSourcePolicy, SourceError, SourceFactPolicy};
use super::{parse_project_file_payload, source_fingerprint};

#[derive(Clone, Debug)]
pub(crate) struct ProjectIndexCache {
    state: Arc<Mutex<ProjectCacheState>>,
    gates: Arc<Mutex<HashMap<ProjectKey, Weak<Mutex<()>>>>>,
    pool: Option<Arc<ProcessThreadPool>>,
    fact_policy: Arc<SourceFactPolicy>,
    project_policy: ProjectSourcePolicy,
    policy_fingerprint: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ProjectKey {
    root: PathBuf,
    vendor_scope: VendorScope,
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
            state: Arc::new(Mutex::new(ProjectCacheState {
                indexes: RecentProjects::new(limit),
                revisions: RecentProjects::new(limit.saturating_mul(8).max(64)),
                next_revision: 1,
            })),
            gates: Arc::new(Mutex::new(HashMap::new())),
            pool: pool_factory(worker_count.get())
                .map(ProcessThreadPool::new)
                .map(Arc::new),
            fact_policy,
            project_policy,
            policy_fingerprint,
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
        let key = ProjectKey {
            root: root.path.clone(),
            vendor_scope,
        };
        let gate = self.gate_for(&key)?;
        let _guard = gate.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project index gate",
        })?;
        let scan = scan_project_files(
            &root,
            vendor_scope,
            &self.project_policy,
            &self.request_fingerprint(project_descriptor_fingerprint),
        )?;

        let revision = {
            let mut state = self.state()?;
            let revision = state.revision_for(&key, &scan.fingerprint)?;
            let unchanged = state
                .indexes
                .take(&key)
                .filter(|index| !rebuild && index.fingerprint() == scan.fingerprint);

            if let Some(index) = unchanged {
                state.indexes.put(key, index.clone());

                return Ok(index);
            }

            revision
        };

        let index = build_project_index(
            &root,
            revision,
            scan,
            self.pool.as_deref().map(Deref::deref),
            self.fact_policy.as_ref(),
        )?;

        self.state()?.indexes.put(key, index.clone());

        Ok(index)
    }

    fn state(&self) -> Result<MutexGuard<'_, ProjectCacheState>, SourceError> {
        self.state.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project cache state",
        })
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

    fn gate_for(&self, key: &ProjectKey) -> Result<Arc<Mutex<()>>, SourceError> {
        let mut gates = self.gates.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project index gate registry",
        })?;

        gates.retain(|_, gate| gate.strong_count() > 0);

        if let Some(gate) = gates.get(key).and_then(Weak::upgrade) {
            return Ok(gate);
        }

        let gate = Arc::new(Mutex::new(()));
        gates.insert(key.clone(), Arc::downgrade(&gate));

        Ok(gate)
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
    indexes: RecentProjects<ProjectIndex>,
    /// Holds more projects than `indexes`, so that one whose index was dropped keeps its revision.
    revisions: RecentProjects<ProjectRevision>,
    next_revision: u64,
}

impl ProjectCacheState {
    fn revision_for(&mut self, key: &ProjectKey, fingerprint: &str) -> Result<u64, SourceError> {
        let known = self
            .revisions
            .take(key)
            .filter(|revision| revision.fingerprint == fingerprint);
        let revision = match known {
            Some(revision) => revision,
            None => {
                let number = self.next_revision;
                self.next_revision =
                    number
                        .checked_add(1)
                        .ok_or_else(|| SourceError::RevisionOverflow {
                            root: key.root.clone(),
                        })?;

                ProjectRevision {
                    fingerprint: fingerprint.to_string(),
                    number,
                }
            }
        };
        let number = revision.number;
        self.revisions.put(key.clone(), revision);

        Ok(number)
    }
}

#[derive(Debug)]
struct ProjectRevision {
    fingerprint: String,
    number: u64,
}

/// One value for each of the `limit` projects used last.
#[derive(Debug)]
struct RecentProjects<T> {
    /// Least recently used first.
    entries: Vec<(ProjectKey, T)>,
    limit: usize,
}

impl<T> RecentProjects<T> {
    fn new(limit: usize) -> Self {
        Self {
            entries: Vec::new(),
            limit,
        }
    }

    fn take(&mut self, key: &ProjectKey) -> Option<T> {
        let position = self
            .entries
            .iter()
            .position(|(project, _)| project == key)?;

        Some(self.entries.remove(position).1)
    }

    fn put(&mut self, key: ProjectKey, value: T) {
        self.entries.push((key, value));

        let surplus = self.entries.len().saturating_sub(self.limit);
        self.entries.drain(..surplus);
    }
}

/// An immutable, cheap-to-clone snapshot of every indexed PHP file in a project.
///
/// Build a `ProjectIndex` with [`SourceEngine::index`](crate::SourceEngine::index) (or force a
/// fresh scan with [`SourceEngine::refresh_index`](crate::SourceEngine::refresh_index)). Holding
/// a `ProjectIndex` pins one consistent view of the codebase while subsequent edits create newer
/// revisions.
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
    revision: u64,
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

    /// Returns the number of this version of the project.
    ///
    /// It stays the same while the PHP files, the policies, and the descriptor fingerprint are
    /// unchanged, and grows when any of them changes. The projects of one
    /// [`SourceEngine`](crate::SourceEngine) share one counter that starts at `1`, so a project's
    /// first revision can be higher and its numbers can have gaps.
    pub fn revision(&self) -> u64 {
        self.0.revision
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

    /// Returns every lexer and parser error, and every file and folder that could not be read.
    pub fn errors(&self) -> &[ParseErrorRecord] {
        &self.0.errors
    }
}

#[derive(Debug)]
struct ProjectFile {
    identity: SourceFileIdentityRecord,
    contents: Vec<u8>,
}

#[derive(Debug)]
struct ProjectScan {
    files: Vec<ProjectFile>,
    fingerprint: String,
    errors: Vec<ParseErrorRecord>,
}

#[derive(Debug)]
struct CanonicalRoot {
    path: PathBuf,
    device: u64,
    inode: u64,
}

/// The folders and PHP files a [`ProjectSourcePolicy`] lets through, relative to the root.
struct SourceTree<'a> {
    vendor_scope: VendorScope,
    policy: &'a ProjectSourcePolicy,
    folders: Vec<PathBuf>,
    php_files: Vec<PathBuf>,
    errors: Vec<ParseErrorRecord>,
}

impl<'a> SourceTree<'a> {
    fn read(
        root: &CanonicalRoot,
        vendor_scope: VendorScope,
        policy: &'a ProjectSourcePolicy,
    ) -> Result<(Dir, Self), SourceError> {
        let directory = open_project_root(root)?;
        let mut tree = Self {
            vendor_scope,
            policy,
            folders: Vec::new(),
            php_files: Vec::new(),
            errors: Vec::new(),
        };

        tree.walk(&directory, Path::new(""))
            .map_err(|source| SourceError::Io {
                operation: "failed to read project root",
                path: root.path.clone(),
                source,
            })?;

        Ok((directory, tree))
    }

    fn walk(&mut self, directory: &Dir, folder: &Path) -> io::Result<()> {
        for (name, file_type) in folder_entries(directory)? {
            self.visit(directory, folder, &name, file_type);
        }

        Ok(())
    }

    fn visit(&mut self, directory: &Dir, folder: &Path, name: &OsStr, file_type: FileType) {
        let path = folder.join(name);

        if file_type.is_file() {
            if self.policy.includes_source_file(&path, self.vendor_scope) {
                self.php_files.push(path);
            }

            return;
        }

        if !file_type.is_dir() || !self.policy.includes_directory(&path, self.vendor_scope) {
            return;
        }

        let walked = directory
            .open_dir_nofollow(name)
            .and_then(|child| self.walk(&child, &path));

        match walked {
            Ok(()) => self.folders.push(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => self.errors.push(file_error(
                &path,
                format!("the folder can't be read: {error}"),
            )),
        }
    }
}

/// The entries of `directory` by name. The listing is closed when this returns, so a deep project
/// holds one open folder per level.
fn folder_entries(directory: &Dir) -> io::Result<Vec<(OsString, FileType)>> {
    let mut entries = Vec::new();

    for entry in directory.entries()? {
        let entry = entry?;
        let mut file_type = entry.file_type()?;

        // Some filesystems leave the type out of a folder's listing.
        if !file_type.is_dir() && !file_type.is_file() && !file_type.is_symlink() {
            file_type = match entry.metadata() {
                Ok(metadata) => metadata.file_type(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
        }

        entries.push((entry.file_name(), file_type));
    }

    entries.sort_by(|(left, _), (right, _)| left.cmp(right));

    Ok(entries)
}

/// Reads one file below `root`. No part of its path may be a symlink.
fn read_project_file(root: &Dir, relative: &Path) -> io::Result<Vec<u8>> {
    let mut folder = None;

    for name in relative.parent().into_iter().flat_map(Path::components) {
        folder = Some(folder.as_ref().unwrap_or(root).open_dir_nofollow(name)?);
    }

    let name = relative.file_name().unwrap_or_default();
    let mut options = OpenOptions::new();
    // Opening a pipe without `nonblock` waits for a program to write to it.
    options.read(true).follow(FollowSymlinks::No).nonblock(true);

    let mut file = folder.as_ref().unwrap_or(root).open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("it isn't a regular file"));
    }

    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;

    Ok(contents)
}

#[derive(Debug)]
struct IndexedFilePayload {
    ordinal: usize,
    relative: String,
    payload: ParsePayload,
}

fn absolute_root(root: &Path) -> Result<PathBuf, SourceError> {
    if root.is_absolute() {
        return Ok(root.to_path_buf());
    }

    std::env::current_dir()
        .map(|directory| directory.join(root))
        .map_err(|source| SourceError::InvalidRoot {
            path: root.to_path_buf(),
            reason: super::InvalidRootReason::CurrentDirectory(source),
        })
}

fn normalize_root(root: &Path) -> Result<CanonicalRoot, SourceError> {
    if root.as_os_str().is_empty() {
        return Err(SourceError::InvalidRoot {
            path: root.to_path_buf(),
            reason: super::InvalidRootReason::Empty,
        });
    }

    let path = absolute_root(root)?;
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
        device: metadata.dev(),
        inode: metadata.ino(),
        path,
    })
}

fn scan_project_files(
    root: &CanonicalRoot,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
    policy_fingerprint: &str,
) -> Result<ProjectScan, SourceError> {
    let (directory, tree) = SourceTree::read(root, vendor_scope, policy)?;
    let mut files = Vec::new();
    let mut errors = tree.errors;

    for relative in tree.php_files {
        let Some(path) = relative.to_str() else {
            errors.push(file_error(
                &relative,
                "the file name isn't UTF-8".to_string(),
            ));

            continue;
        };

        match read_project_file(&directory, &relative) {
            Ok(contents) => files.push(ProjectFile {
                identity: SourceFileIdentityRecord {
                    path: path.to_string(),
                    source_fingerprint: source_fingerprint(&contents),
                },
                contents,
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                errors.push(file_error(
                    &relative,
                    format!("the file can't be read: {error}"),
                ));
            }
        }
    }

    errors.sort_by(|left, right| left.file.cmp(&right.file));

    let fingerprint = project_fingerprint(&files, &errors, vendor_scope, policy_fingerprint);

    Ok(ProjectScan {
        files,
        fingerprint,
        errors,
    })
}

/// Lists all PHP source files under `root` allowed by `policy`, sorted by path.
///
/// Symlinks are never followed and never listed. A folder that can't be read is left out;
/// [`SourceEngine::index`](crate::SourceEngine::index) lists it in [`ProjectIndex::errors`].
/// Traversal uses `policy` explicitly and ignores `.gitignore`.
///
/// Available on macOS and Linux.
///
/// # Errors
///
/// Returns [`SourceError::InvalidRoot`] if `root` is empty, missing, or not a directory, or
/// [`SourceError::Io`] if it can't be read.
pub fn project_php_files(
    root: &Path,
    vendor_scope: VendorScope,
    policy: &ProjectSourcePolicy,
) -> Result<Vec<PathBuf>, SourceError> {
    let (_, tree) = SourceTree::read(&normalize_root(root)?, vendor_scope, policy)?;
    let root = absolute_root(root)?;

    Ok(tree
        .php_files
        .iter()
        .map(|relative| root.join(relative))
        .collect())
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
    let (_, tree) = SourceTree::read(&normalize_root(root)?, vendor_scope, policy)?;
    let root = absolute_root(root)?;
    let mut folders = tree
        .folders
        .iter()
        .map(|relative| root.join(relative))
        .collect::<BTreeSet<_>>();
    folders.insert(root);

    Ok(folders)
}

/// Opens the root once by its whole path, because a folder above it may refuse to be listed. The
/// device and inode show whether something else took its place since [`normalize_root`].
fn open_project_root(root: &CanonicalRoot) -> Result<Dir, SourceError> {
    let open = || {
        let directory = Dir::open_ambient_dir(&root.path, ambient_authority())?;
        let metadata = directory.dir_metadata()?;

        Ok((directory, metadata))
    };
    let (directory, metadata) = open().map_err(|source| SourceError::Io {
        operation: "failed to open project root",
        path: root.path.clone(),
        source,
    })?;

    if (metadata.dev(), metadata.ino()) != (root.device, root.inode) {
        return Err(SourceError::InvalidRoot {
            path: root.path.clone(),
            reason: super::InvalidRootReason::Replaced,
        });
    }

    Ok(directory)
}

fn build_project_index(
    root: &CanonicalRoot,
    revision: u64,
    scan: ProjectScan,
    pool: Option<&ThreadPool>,
    fact_policy: &SourceFactPolicy,
) -> Result<ProjectIndex, SourceError> {
    let root = root
        .path
        .to_str()
        .ok_or_else(|| SourceError::NonUtf8Path {
            path: root.path.clone(),
            description: "project root",
        })?
        .to_string();
    let mut indexed = ProjectIndexInner {
        root,
        file_identities: scan
            .files
            .iter()
            .map(|file| file.identity.clone())
            .collect(),
        revision,
        fingerprint: scan.fingerprint,
        files: Vec::new(),
        declarations: Vec::new(),
        types: Vec::new(),
        tokens: Vec::new(),
        nodes: Vec::new(),
        references: Vec::new(),
        source_facts: Vec::new(),
        errors: scan.errors,
    };

    for file in parse_project_files(scan.files, pool, fact_policy) {
        merge_file_payload(&mut indexed, file);
    }

    Ok(ProjectIndex(Arc::new(indexed)))
}

fn parse_project_files(
    files: Vec<ProjectFile>,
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
    (ordinal, file): (usize, ProjectFile),
    fact_policy: &SourceFactPolicy,
) -> IndexedFilePayload {
    let relative = file.identity.path;
    let payload = parse_project_file_payload(&relative, file.contents, fact_policy);

    IndexedFilePayload {
        ordinal,
        relative,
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

fn project_fingerprint(
    files: &[ProjectFile],
    errors: &[ParseErrorRecord],
    vendor_scope: VendorScope,
    policy_fingerprint: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();

    hasher.update(b"vendor\0");
    hasher.update(&[u8::from(vendor_scope.includes_vendor())]);
    hasher.update(policy_fingerprint.as_bytes());
    hasher.update(&[0]);

    for file in files {
        hasher.update(file.identity.path.as_bytes());
        hasher.update(&[0]);
        hasher.update(file.identity.source_fingerprint.as_bytes());
        hasher.update(&[0]);
    }

    for error in errors {
        hasher.update(error.file.as_deref().unwrap_or_default().as_bytes());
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

fn file_error(path: &Path, message: String) -> ParseErrorRecord {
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
        file: Some(path.to_string_lossy().into_owned()),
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
    fn concurrent_indexes_of_one_project_share_a_revision() {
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
    fn the_least_recently_used_index_leaves_the_cache() {
        let folder = TempDir::new().expect("create folder");
        for project in ["a", "b", "c"] {
            write_source(&folder, &format!("{project}/App.php"), "<?php class App {}");
        }
        let cache = cache(2);
        let index = |project| {
            cache
                .index(
                    &folder.path().join(project),
                    VendorScope::Exclude,
                    None,
                    false,
                )
                .expect("index project")
        };

        let first = index("a");
        let second = index("b");
        index("a");
        index("c");

        assert!(Arc::ptr_eq(&index("a").0, &first.0));
        assert!(!Arc::ptr_eq(&index("b").0, &second.0));
    }

    #[test]
    fn a_changed_descriptor_replaces_the_index_of_its_project() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let cache = cache(8);
        let index = |descriptor| {
            cache
                .index(root.path(), VendorScope::Exclude, Some(descriptor), false)
                .expect("index project")
        };

        let replaced = Arc::downgrade(&index("composer-a").0);
        let current = index("composer-b");

        assert_eq!(current.revision(), 2);
        assert!(replaced.upgrade().is_none());
    }

    #[test]
    fn a_project_whose_index_was_dropped_keeps_its_revision() {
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
        let state = cache.state().expect("lock cache");
        assert_eq!(state.indexes.entries.len(), 1);
        assert_eq!(state.revisions.entries.len(), 2);
    }

    #[test]
    fn a_changed_project_whose_index_was_dropped_gets_a_new_revision() {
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
    fn the_number_of_kept_revisions_is_bounded() {
        let first = TempDir::new().expect("create first project");
        let second = TempDir::new().expect("create second project");
        let third = TempDir::new().expect("create third project");
        write_source(&first, "First.php", "<?php final class First {}");
        write_source(&second, "Second.php", "<?php final class Second {}");
        write_source(&third, "Third.php", "<?php final class Third {}");
        let cache = cache(1);
        cache.state().expect("lock cache").revisions.limit = 2;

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

        let state = cache.state().expect("lock cache");
        assert_eq!(state.indexes.entries.len(), 1);
        assert_eq!(state.revisions.entries.len(), 2);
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

    fn source_tree(policy: &ProjectSourcePolicy) -> SourceTree<'_> {
        SourceTree {
            vendor_scope: VendorScope::Exclude,
            policy,
            folders: Vec::new(),
            php_files: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn a_folder_replaced_by_a_symlink_is_an_error() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        let outside = TempDir::new().expect("create outside root");
        write_source(&root, "src/Inside.php", "<?php final class Inside {}");
        write_source(&outside, "Outside.php", "<?php final class Outside {}");
        let directory =
            Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open project root");
        let [(name, file_type)] = folder_entries(&directory)
            .expect("list project root")
            .try_into()
            .expect("one entry");
        fs::rename(root.path().join("src"), root.path().join("kept")).expect("keep folder");
        symlink(outside.path(), root.path().join("src")).expect("replace folder");
        let policy = ProjectSourcePolicy::default();
        let mut tree = source_tree(&policy);

        tree.visit(&directory, Path::new(""), &name, file_type);

        assert!(tree.php_files.is_empty());
        assert!(tree.folders.is_empty());
        assert_eq!(tree.errors.len(), 1);
        assert_eq!(tree.errors[0].file.as_deref(), Some("src"));
    }

    #[test]
    fn a_folder_deleted_after_it_was_listed_is_left_out() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let directory =
            Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open project root");
        let [(name, file_type)] = folder_entries(&directory)
            .expect("list project root")
            .try_into()
            .expect("one entry");
        fs::remove_dir_all(root.path().join("src")).expect("delete folder");
        let policy = ProjectSourcePolicy::default();
        let mut tree = source_tree(&policy);

        tree.visit(&directory, Path::new(""), &name, file_type);

        assert!(tree.folders.is_empty());
        assert!(tree.errors.is_empty());
    }

    #[test]
    fn a_file_is_read_only_when_no_part_of_its_path_is_a_symlink() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        symlink("src", root.path().join("folder")).expect("link folder");
        symlink("App.php", root.path().join("src/Linked.php")).expect("link file");
        fs::create_dir(root.path().join("src/Folder.php")).expect("create folder");
        let directory =
            Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open project root");
        let read = |relative| read_project_file(&directory, Path::new(relative));

        assert_eq!(
            read("src/App.php").expect("read file"),
            b"<?php final class App {}"
        );
        assert!(read("folder/App.php").is_err());
        assert!(read("src/Linked.php").is_err());
        assert!(read("src/Folder.php").is_err());
        assert_eq!(
            read("src/Deleted.php").expect_err("missing file").kind(),
            io::ErrorKind::NotFound
        );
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
        let key = ProjectKey {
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
    fn revision_overflow_is_explicit() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let cache = cache(8);
        cache.state().expect("lock state").next_revision = u64::MAX;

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
    fn a_folder_that_becomes_unreadable_changes_the_fingerprint() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().expect("create project root");
        let locked = root.path().join("data");
        write_source(&root, "src/App.php", "<?php final class App {}");
        fs::create_dir(&locked).expect("create folder");
        let cache = cache(8);
        let index = || cache.index(root.path(), VendorScope::Exclude, None, false);

        let readable = index().expect("index project");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock folder");
        let unreadable = index();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock folder");

        assert_ne!(
            readable.fingerprint(),
            unreadable.expect("index project").fingerprint()
        );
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
