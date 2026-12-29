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
use super::{
    MAGO_VERSION, ProjectSourcePolicy, SourceError, SourceFactPolicy, TokenQuery,
    parse_project_file, project_file_tokens, source_fingerprint,
};

/// Reading `1 . 1 . 1` calls a function per operator, so a file with a long expression needs more
/// than the 2 MiB a thread gets by default.
const PARSER_STACK_BYTES: usize = 16 << 20;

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
                .stack_size(PARSER_STACK_BYTES)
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
                projects: Vec::new(),
                next_revision: 1,
                index_limit: limit,
                project_limit: limit.saturating_mul(8).max(64),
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
        let root_name = root.path.to_str().ok_or_else(|| SourceError::NonUtf8Path {
            path: root.path.clone(),
            description: "project root",
        })?;
        let key = ProjectKey {
            root: root.path.clone(),
            vendor_scope,
        };
        let gate = self.gate_for(&key)?;
        let _guard = gate.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project index gate",
        })?;
        let sources = ProjectSources::list(&root, vendor_scope, &self.project_policy)?;
        let request_fingerprint =
            self.request_fingerprint(vendor_scope, project_descriptor_fingerprint);

        let mut known = self.state()?.take(&key);
        let cached = known
            .as_mut()
            .and_then(|project| project.index.take())
            .filter(|_| !rebuild);

        if let Some(index) = cached {
            let (identities, errors) =
                sources.read(self.pool(), |path, contents| SourceFileIdentityRecord {
                    path: path.to_string(),
                    source_fingerprint: source_fingerprint(&contents),
                });

            if project_fingerprint(&request_fingerprint, &identities, &errors)
                == index.fingerprint()
            {
                self.state()?.keep(key, index.clone());

                return Ok(index);
            }
        }

        let index = self.parse(root_name, &sources, &request_fingerprint, known)?;
        self.state()?.keep(key, index.clone());

        Ok(index)
    }

    fn parse(
        &self,
        root: &str,
        sources: &ProjectSources,
        request_fingerprint: &str,
        known: Option<KnownProject>,
    ) -> Result<ProjectIndex, SourceError> {
        let (files, errors) = sources.read(self.pool(), |path, contents| ParsedFile {
            path: path.to_string(),
            payload: parse_project_file(path, contents, &self.fact_policy),
        });
        let file_identities = files
            .iter()
            .map(|file| SourceFileIdentityRecord {
                path: file.path.clone(),
                source_fingerprint: file.payload.meta.fingerprint.clone(),
            })
            .collect::<Vec<_>>();
        let fingerprint = project_fingerprint(request_fingerprint, &file_identities, &errors);
        let revision = match known {
            Some(project) if project.fingerprint == fingerprint => project.revision,
            _ => self.state()?.new_revision(root)?,
        };

        let mut index = ProjectIndexInner {
            root: root.to_string(),
            file_identities,
            revision,
            fingerprint,
            files: Vec::with_capacity(files.len()),
            declarations: Vec::with_capacity(total(&files, |file| file.declarations.len())),
            types: Vec::with_capacity(total(&files, |file| file.types.len())),
            nodes: Vec::with_capacity(total(&files, |file| file.nodes.len())),
            references: Vec::with_capacity(total(&files, |file| file.references.len())),
            source_facts: Vec::with_capacity(total(&files, |file| file.source_facts.len())),
            errors,
        };
        for file in files {
            index.add(file);
        }

        Ok(ProjectIndex(Arc::new(index)))
    }

    fn pool(&self) -> Option<&ThreadPool> {
        self.pool.as_deref().map(Deref::deref)
    }

    fn state(&self) -> Result<MutexGuard<'_, ProjectCacheState>, SourceError> {
        self.state.lock().map_err(|_| SourceError::CachePoisoned {
            resource: "project cache state",
        })
    }

    fn request_fingerprint(
        &self,
        vendor_scope: VendorScope,
        project_descriptor_fingerprint: Option<&str>,
    ) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"vendor\0");
        hasher.update(&[u8::from(vendor_scope.includes_vendor())]);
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
    /// Least recently used first.
    projects: Vec<KnownProject>,
    next_revision: u64,
    index_limit: usize,
    project_limit: usize,
}

#[derive(Debug)]
struct KnownProject {
    key: ProjectKey,
    fingerprint: String,
    revision: u64,
    /// Only the `index_limit` projects used last keep theirs.
    index: Option<ProjectIndex>,
}

impl ProjectCacheState {
    fn take(&mut self, key: &ProjectKey) -> Option<KnownProject> {
        let position = self
            .projects
            .iter()
            .position(|project| project.key == *key)?;

        Some(self.projects.remove(position))
    }

    fn keep(&mut self, key: ProjectKey, index: ProjectIndex) {
        self.projects.push(KnownProject {
            key,
            fingerprint: index.fingerprint().to_string(),
            revision: index.revision(),
            index: Some(index),
        });

        let surplus = self.projects.len().saturating_sub(self.project_limit);
        self.projects.drain(..surplus);

        let without_index = self.projects.len().saturating_sub(self.index_limit);
        for project in &mut self.projects[..without_index] {
            project.index = None;
        }
    }

    fn new_revision(&mut self, root: &str) -> Result<u64, SourceError> {
        let revision = self.next_revision;
        self.next_revision =
            revision
                .checked_add(1)
                .ok_or_else(|| SourceError::RevisionOverflow {
                    root: PathBuf::from(root),
                })?;

        Ok(revision)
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
/// `"src/Orders/OrderService.php"`), and all slices remain in deterministic path order. Lexer
/// tokens are the one thing the index leaves out: [`query_tokens`](Self::query_tokens) reads them
/// from the files.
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
/// let engine = SourceEngine::builder().build();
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

    /// Returns every lexer and parser error, and every file and directory that could not be read.
    pub fn errors(&self) -> &[ParseErrorRecord] {
        &self.0.errors
    }

    /// Reads the indexed files again for the tokens matching `query`, with an error for each file
    /// whose tokens cannot be those of this index.
    pub(crate) fn read_tokens(
        &self,
        query: &TokenQuery,
    ) -> Result<(Vec<TokenRecord>, Vec<ParseErrorRecord>), SourceError> {
        let root = Path::new(self.root());
        let directory =
            Dir::open_ambient_dir(root, ambient_authority()).map_err(|source| SourceError::Io {
                operation: "failed to open project root",
                path: root.to_path_buf(),
                source,
            })?;
        let mut tokens = Vec::new();
        let mut errors = Vec::new();

        for file in self.file_identities() {
            if query.file.as_ref().is_some_and(|path| *path != file.path) {
                continue;
            }

            let path = Path::new(&file.path);
            match read_project_file(&directory, path) {
                Ok(contents) if source_fingerprint(&contents) == file.source_fingerprint => {
                    tokens.extend(project_file_tokens(&file.path, contents, query));
                }
                Ok(_) => errors.push(file_error(
                    path,
                    "the file changed after the project was indexed".to_string(),
                )),
                Err(error) => errors.push(unreadable_file(path, &error)),
            }
        }

        Ok((tokens, errors))
    }
}

impl ProjectIndexInner {
    fn add(&mut self, file: ParsedFile) {
        let ParsedFile { path, payload } = file;
        let path = Arc::from(path);

        self.files.push(payload.file);
        self.errors.extend(
            payload
                .errors
                .into_iter()
                .map(|error| error.with_file(&path)),
        );
        self.declarations.extend(
            payload
                .declarations
                .into_iter()
                .map(|declaration| declaration.with_file(&path)),
        );
        self.types.extend(
            payload
                .types
                .into_iter()
                .map(|record| record.with_file(&path)),
        );
        self.nodes
            .extend(payload.nodes.into_iter().map(|node| node.with_file(&path)));
        self.references.extend(
            payload
                .references
                .into_iter()
                .map(|reference| reference.with_file(&path)),
        );
        self.source_facts.extend(
            payload
                .source_facts
                .into_iter()
                .map(|fact| fact.with_file(&path)),
        );
    }
}

#[derive(Debug)]
struct ParsedFile {
    path: String,
    payload: ParsePayload,
}

fn total(files: &[ParsedFile], count: impl Fn(&ParsePayload) -> usize) -> usize {
    files.iter().map(|file| count(&file.payload)).sum()
}

/// The PHP files an index is built from, by path below the root.
struct ProjectSources {
    directory: Dir,
    paths: Vec<String>,
    errors: Vec<ParseErrorRecord>,
}

impl ProjectSources {
    fn list(
        root: &CanonicalRoot,
        vendor_scope: VendorScope,
        policy: &ProjectSourcePolicy,
    ) -> Result<Self, SourceError> {
        let (directory, tree) = SourceTree::read(root, vendor_scope, policy)?;
        let mut paths = Vec::with_capacity(tree.php_files.len());
        let mut errors = tree.errors;

        for path in tree.php_files {
            match path.into_os_string().into_string() {
                Ok(path) => paths.push(path),
                Err(path) => errors.push(file_error(
                    Path::new(&path),
                    "the file name is not UTF-8".to_string(),
                )),
            }
        }

        Ok(Self {
            directory,
            paths,
            errors,
        })
    }

    /// Calls `each` with the path and contents of every file. Each file's contents are freed before
    /// the thread reads its next one. The results are in path order.
    fn read<T: Send>(
        &self,
        pool: Option<&ThreadPool>,
        each: impl Fn(&str, Vec<u8>) -> T + Sync,
    ) -> (Vec<T>, Vec<ParseErrorRecord>) {
        let read = |relative: &String| {
            let path = Path::new(relative);

            match read_project_file(&self.directory, path) {
                Ok(contents) => Some(Ok(each(relative, contents))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => Some(Err(unreadable_file(path, &error))),
            }
        };
        let results = match pool {
            Some(pool) => {
                pool.install(|| self.paths.par_iter().filter_map(read).collect::<Vec<_>>())
            }
            None => self.paths.iter().filter_map(read).collect(),
        };

        let mut files = Vec::with_capacity(results.len());
        let mut errors = self.errors.clone();
        for result in results {
            match result {
                Ok(file) => files.push(file),
                Err(error) => errors.push(error),
            }
        }
        errors.sort_by(|left, right| left.file.cmp(&right.file));

        (files, errors)
    }
}

#[derive(Debug)]
struct CanonicalRoot {
    path: PathBuf,
    device: u64,
    inode: u64,
}

/// The directories and PHP files a [`ProjectSourcePolicy`] lets through, relative to the root.
struct SourceTree<'a> {
    vendor_scope: VendorScope,
    policy: &'a ProjectSourcePolicy,
    directories: Vec<PathBuf>,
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
            directories: Vec::new(),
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

    fn walk(&mut self, directory: &Dir, path: &Path) -> io::Result<()> {
        for (name, file_type) in directory_entries(directory)? {
            self.visit(directory, path, &name, file_type);
        }

        Ok(())
    }

    fn visit(&mut self, directory: &Dir, parent: &Path, name: &OsStr, file_type: FileType) {
        let path = parent.join(name);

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
            Ok(()) => self.directories.push(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => self
                .errors
                .push(file_error(&path, format!("cannot read directory: {error}"))),
        }
    }
}

/// The entries of `directory` by name. The listing is closed when this returns, so a deep project
/// holds one open directory per level.
fn directory_entries(directory: &Dir) -> io::Result<Vec<(OsString, FileType)>> {
    let mut entries = Vec::new();

    for entry in directory.entries()? {
        let entry = entry?;
        let mut file_type = entry.file_type()?;

        // Some filesystems leave the type out of a directory's listing.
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
    let mut directory = None;

    for name in relative.parent().into_iter().flat_map(Path::components) {
        directory = Some(directory.as_ref().unwrap_or(root).open_dir_nofollow(name)?);
    }

    let name = relative.file_name().unwrap_or_default();
    let mut options = OpenOptions::new();
    // Opening a pipe without `nonblock` waits for a program to write to it.
    options.read(true).follow(FollowSymlinks::No).nonblock(true);

    let mut file = directory
        .as_ref()
        .unwrap_or(root)
        .open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }

    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;

    Ok(contents)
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

/// Lists all PHP source files under `root` allowed by `policy`, sorted by path.
///
/// Symlinks are never followed and never listed. A directory that cannot be read is left out;
/// [`SourceEngine::index`](crate::SourceEngine::index) lists it in [`ProjectIndex::errors`].
/// Traversal uses `policy` explicitly and ignores `.gitignore`.
///
/// Available on macOS and Linux.
///
/// # Errors
///
/// Returns [`SourceError::InvalidRoot`] if `root` is empty, missing, or not a directory, or
/// [`SourceError::Io`] if it cannot be read.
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
    let mut directories = tree
        .directories
        .iter()
        .map(|relative| root.join(relative))
        .collect::<BTreeSet<_>>();
    directories.insert(root);

    Ok(directories)
}

/// Opens the root once by its whole path, because a directory above it may refuse to be listed. The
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

fn project_fingerprint(
    request_fingerprint: &str,
    files: &[SourceFileIdentityRecord],
    errors: &[ParseErrorRecord],
) -> String {
    let mut hasher = blake3::Hasher::new();

    hasher.update(request_fingerprint.as_bytes());
    hasher.update(&[0]);

    for file in files {
        hasher.update(file.path.as_bytes());
        hasher.update(&[0]);
        hasher.update(file.source_fingerprint.as_bytes());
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

fn unreadable_file(path: &Path, error: &io::Error) -> ParseErrorRecord {
    file_error(path, format!("cannot read file: {error}"))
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
        file: Some(path.to_string_lossy().into()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::num::NonZeroUsize;
    use std::path::{Path, PathBuf};
    use std::process::Command;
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
        let directory = TempDir::new().expect("create directory");
        for project in ["a", "b", "c"] {
            write_source(
                &directory,
                &format!("{project}/App.php"),
                "<?php class App {}",
            );
        }
        let cache = cache(2);
        let index = |project| {
            cache
                .index(
                    &directory.path().join(project),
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
        assert_eq!(state.projects.len(), 2);
        assert!(state.projects[0].index.is_none());
        assert!(state.projects[1].index.is_some());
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
        cache.state().expect("lock cache").project_limit = 2;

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
        assert_eq!(state.projects.len(), 2);
        assert!(state.projects[0].index.is_none());
        assert!(state.projects[1].index.is_some());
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
            directories: Vec::new(),
            php_files: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn a_directory_replaced_by_a_symlink_is_an_error() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        let outside = TempDir::new().expect("create outside root");
        write_source(&root, "src/Inside.php", "<?php final class Inside {}");
        write_source(&outside, "Outside.php", "<?php final class Outside {}");
        let directory =
            Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open project root");
        let [(name, file_type)] = directory_entries(&directory)
            .expect("list project root")
            .try_into()
            .expect("one entry");
        fs::rename(root.path().join("src"), root.path().join("kept")).expect("keep directory");
        symlink(outside.path(), root.path().join("src")).expect("replace directory");
        let policy = ProjectSourcePolicy::default();
        let mut tree = source_tree(&policy);

        tree.visit(&directory, Path::new(""), &name, file_type);

        assert!(tree.php_files.is_empty());
        assert!(tree.directories.is_empty());
        assert_eq!(tree.errors.len(), 1);
        assert_eq!(tree.errors[0].file.as_deref(), Some("src"));
    }

    #[test]
    fn a_directory_deleted_after_it_was_listed_is_left_out() {
        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        let directory =
            Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open project root");
        let [(name, file_type)] = directory_entries(&directory)
            .expect("list project root")
            .try_into()
            .expect("one entry");
        fs::remove_dir_all(root.path().join("src")).expect("delete directory");
        let policy = ProjectSourcePolicy::default();
        let mut tree = source_tree(&policy);

        tree.visit(&directory, Path::new(""), &name, file_type);

        assert!(tree.directories.is_empty());
        assert!(tree.errors.is_empty());
    }

    #[test]
    fn a_file_deleted_or_replaced_after_it_was_listed_is_not_read() {
        let root = TempDir::new().expect("create project root");
        for name in ["App.php", "Deleted.php", "Pipe.php"] {
            write_source(&root, name, "<?php");
        }
        let sources = ProjectSources::list(
            &normalize_root(root.path()).expect("project root"),
            VendorScope::Exclude,
            &ProjectSourcePolicy::default(),
        )
        .expect("list project");
        fs::remove_file(root.path().join("Deleted.php")).expect("delete file");
        let pipe = root.path().join("Pipe.php");
        fs::remove_file(&pipe).expect("delete file");
        let created = Command::new("mkfifo").arg(&pipe).status();
        assert!(created.expect("run mkfifo").success());

        let (read, errors) = sources.read(None, |path, _| path.to_string());

        assert_eq!(read, ["App.php"]);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].file.as_deref(), Some("Pipe.php"));
        assert_eq!(errors[0].message, "cannot read file: not a regular file");
    }

    #[test]
    fn a_file_is_read_only_when_no_part_of_its_path_is_a_symlink() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("create project root");
        write_source(&root, "src/App.php", "<?php final class App {}");
        symlink("src", root.path().join("linked")).expect("link directory");
        symlink("App.php", root.path().join("src/Linked.php")).expect("link file");
        fs::create_dir(root.path().join("src/Directory.php")).expect("create directory");
        let directory =
            Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open project root");
        let read = |relative| read_project_file(&directory, Path::new(relative));

        assert_eq!(
            read("src/App.php").expect("read file"),
            b"<?php final class App {}"
        );
        assert!(read("linked/App.php").is_err());
        assert!(read("src/Linked.php").is_err());
        assert!(read("src/Directory.php").is_err());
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
    fn a_directory_that_becomes_unreadable_changes_the_fingerprint() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().expect("create project root");
        let locked = root.path().join("data");
        write_source(&root, "src/App.php", "<?php final class App {}");
        fs::create_dir(&locked).expect("create directory");
        let cache = cache(8);
        let index = || cache.index(root.path(), VendorScope::Exclude, None, false);

        let readable = index().expect("index project");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock directory");
        let unreadable = index();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock directory");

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
