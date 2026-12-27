//! Core PHP parsing engine, builder configuration, project query methods, and JSON adapter.

use std::path::Path;
use std::sync::Arc;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::collections::BTreeMap;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::num::NonZeroUsize;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::ProjectIndex;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::ProjectSourcePolicy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::project::ProjectIndexCache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::records::{
    DeclarationQueryPayload, NodeQueryPayload, ProjectIndexPayload, ReferenceQueryPayload,
    SourceFactQueryPayload, TokenQueryPayload, TypeQueryPayload, TypeQueryWarningRecord,
};
use super::records::{ErrorPayload, ParsePayload, SourceMetadata};
use super::request::SourceRequest;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::request::{
    DeclarationQuery, NodeQuery, ReferenceQuery, SourceFactQuery, TokenQuery, TypeQuery,
};
use super::{SourceError, SourceFactPolicy};

/// Parses PHP source code and indexes PHP projects without PHP installed.
///
/// `SourceEngine` is the main entry point for reading PHP code from Rust. It parses in-memory
/// snippets and standalone files on every platform, and on macOS and Linux it indexes whole PHP
/// directories in parallel while caching immutable `ProjectIndex` snapshots.
///
/// Cloning a `SourceEngine` is cheap: on macOS and Linux, clones share the same project cache and
/// bounded Rayon worker pool.
///
/// # Example
///
/// ```rust
/// use ripht_php_ast::SourceEngine;
///
/// let engine = SourceEngine::builder().build()?;
/// let parsed = engine.parse(
///     b"<?php\nfunction sum(int $a, int $b): int { return $a + $b; }\n",
///     Some("math.php"),
/// );
///
/// assert!(!parsed.has_errors);
/// assert_eq!(parsed.declarations.len(), 1);
/// assert_eq!(parsed.declarations[0].name, "sum");
/// # Ok::<(), ripht_php_ast::SourceError>(())
/// ```
///
/// # Forked worker processes
///
/// A `SourceEngine` owns a background Rayon thread pool and records the OS process ID that
/// created it. After a Unix `fork`, construct a new `SourceEngine` in the child process instead
/// of reusing an inherited one: direct [`parse`](Self::parse) and [`parse_file`](Self::parse_file)
/// calls still work on an inherited engine, but project indexing immediately returns
/// [`SourceError::ForeignProcess`] without touching the parent's pool or cache.
#[derive(Clone, Debug)]
pub struct SourceEngine {
    process_id: u32,
    default_source_name: String,
    fact_policy: Arc<SourceFactPolicy>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    project_cache: ProjectIndexCache,
}

impl SourceEngine {
    /// Starts building a [`SourceEngine`] with default settings.
    ///
    /// Defaults skip common non-source directories (`vendor/`, `.git/`, `node_modules/`, caches,
    /// and hidden paths), enable no custom [`SourceFactPolicy`] conventions, retain up to 8
    /// cached project snapshots, and size the worker pool to available CPU parallelism.
    pub fn builder() -> SourceEngineBuilder {
        SourceEngineBuilder::default()
    }

    /// Returns the OS process ID that created this engine.
    pub fn process_id(&self) -> u32 {
        self.process_id
    }

    /// Returns `true` if this engine was created by the current OS process.
    ///
    /// When `false` (for example, in a child process after `fork`), project indexing calls return
    /// [`SourceError::ForeignProcess`].
    pub fn is_current_process(&self) -> bool {
        self.process_id == std::process::id()
    }

    /// Parses PHP source bytes without PHP installed and returns declarations, types,
    /// references, tokens, syntax nodes, source facts, and any parse errors.
    ///
    /// If `source` does not start with a PHP opening tag (`<?php`, `<?=`, or `<? `), the engine
    /// prepends `<?php\n` internally before parsing, sets
    /// [`SourceFileRecord::wrapped`](crate::SourceFileRecord::wrapped) to `true`, and maps every
    /// byte offset and line/column span back to the original bytes in `source`.
    ///
    /// When `name` is `None` or blank, the engine uses the configured
    /// [`default_source_name`](SourceEngineBuilder::default_source_name)
    /// (`"ripht://source.php"` by default).
    ///
    /// # Example
    ///
    /// ```rust
    /// use ripht_php_ast::SourceEngine;
    ///
    /// let engine = SourceEngine::builder().build()?;
    ///
    /// // Snippets without `<?php` are accepted and spans map back to your input.
    /// let parsed = engine.parse(b"$total = computeTotal($items);", Some("snippet.php"));
    ///
    /// assert!(!parsed.has_errors);
    /// assert!(parsed.file.wrapped);
    /// assert!(parsed.references.iter().any(|r| r.kind == "function" && r.name == "computeTotal"));
    /// # Ok::<(), ripht_php_ast::SourceError>(())
    /// ```
    pub fn parse(&self, source: &[u8], name: Option<&str>) -> ParsePayload {
        let name = name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&self.default_source_name);

        super::parse_source_bytes(source, Some(name), self.fact_policy.as_ref())
    }

    /// Reads and parses a single PHP file from disk without starting PHP or scanning surrounding
    /// directories.
    ///
    /// Unlike [`parse`](Self::parse), file contents are parsed as-is without adding an opening
    /// `<?php` tag.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::NonUtf8Path`] if `path` is not valid UTF-8, or
    /// [`SourceError::SourceRead`] if the file cannot be read.
    pub fn parse_file(&self, path: &Path) -> Result<ParsePayload, SourceError> {
        super::parse_file_path(path, self.fact_policy.as_ref())
    }

    /// Indexes all PHP files under `root`, or returns a cached [`ProjectIndex`] when unchanged.
    ///
    /// Set `include_vendor` to `false` to skip the `vendor/` directory (useful when inspecting a
    /// project before running `composer install`, or to focus only on application code). Files
    /// are filtered by the engine's [`ProjectSourcePolicy`].
    ///
    /// Pass `descriptor_fingerprint` when you want changes to external project metadata (such as
    /// `composer.json` or an application descriptor) to invalidate the cached snapshot even when
    /// PHP files themselves did not change.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::ForeignProcess`] if called after `fork` on an inherited engine,
    /// [`SourceError::InvalidRoot`] if `root` cannot be resolved to a directory, or
    /// [`SourceError::Io`] / [`SourceError::NonUtf8Path`] if directory traversal fails.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn index(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
    ) -> Result<ProjectIndex, SourceError> {
        self.check_process()?;
        self.project_cache
            .index(root, include_vendor, descriptor_fingerprint, false)
    }

    /// Re-reads and reparses all PHP files under `root`, bypassing any cached snapshot.
    ///
    /// If the scanned files and `descriptor_fingerprint` produce the same content hash as the
    /// previous snapshot, the rebuilt [`ProjectIndex`] keeps the same
    /// [`generation`](ProjectIndex::generation); otherwise the generation increments.
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn refresh_index(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
    ) -> Result<ProjectIndex, SourceError> {
        self.check_process()?;
        self.project_cache
            .index(root, include_vendor, descriptor_fingerprint, true)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn check_process(&self) -> Result<(), SourceError> {
        check_engine_process(self.process_id, std::process::id())
    }

    /// Indexes `root` (reusing the cache when unchanged) and returns a serializable summary of
    /// counts, indexed files, and parse errors.
    ///
    /// Equivalent to calling [`index`](Self::index) followed by [`ProjectIndex::summary`].
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn index_project(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
    ) -> Result<ProjectIndexPayload, SourceError> {
        Ok(self
            .index(root, include_vendor, descriptor_fingerprint)?
            .summary())
    }

    /// Indexes `root` (reusing the cache when unchanged) and returns declarations matching `query`.
    ///
    /// Equivalent to calling [`index`](Self::index) followed by
    /// [`ProjectIndex::query_declarations`].
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn query_declarations(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
        query: &DeclarationQuery,
    ) -> Result<DeclarationQueryPayload, SourceError> {
        Ok(self
            .index(root, include_vendor, descriptor_fingerprint)?
            .query_declarations(query))
    }

    /// Indexes `root` (reusing the cache when unchanged) and returns PHP types matching `query`.
    ///
    /// Equivalent to calling [`index`](Self::index) followed by [`ProjectIndex::query_types`].
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn query_types(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
        query: &TypeQuery,
    ) -> Result<TypeQueryPayload, SourceError> {
        Ok(self
            .index(root, include_vendor, descriptor_fingerprint)?
            .query_types(query))
    }

    /// Indexes `root` (reusing the cache when unchanged) and returns lexer tokens matching `query`.
    ///
    /// Equivalent to calling [`index`](Self::index) followed by [`ProjectIndex::query_tokens`].
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn query_tokens(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
        query: &TokenQuery,
    ) -> Result<TokenQueryPayload, SourceError> {
        Ok(self
            .index(root, include_vendor, descriptor_fingerprint)?
            .query_tokens(query))
    }

    /// Indexes `root` (reusing the cache when unchanged) and returns syntax nodes matching `query`.
    ///
    /// Equivalent to calling [`index`](Self::index) followed by [`ProjectIndex::query_nodes`].
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn query_nodes(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
        query: &NodeQuery,
    ) -> Result<NodeQueryPayload, SourceError> {
        Ok(self
            .index(root, include_vendor, descriptor_fingerprint)?
            .query_nodes(query))
    }

    /// Indexes `root` (reusing the cache when unchanged) and returns syntactic references
    /// matching `query`.
    ///
    /// Equivalent to calling [`index`](Self::index) followed by
    /// [`ProjectIndex::query_references`].
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn query_references(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
        query: &ReferenceQuery,
    ) -> Result<ReferenceQueryPayload, SourceError> {
        Ok(self
            .index(root, include_vendor, descriptor_fingerprint)?
            .query_references(query))
    }

    /// Indexes `root` (reusing the cache when unchanged) and returns structural facts matching
    /// `query`.
    ///
    /// Equivalent to calling [`index`](Self::index) followed by
    /// [`ProjectIndex::query_source_facts`].
    ///
    /// # Errors
    ///
    /// Returns the same [`SourceError`] variants as [`index`](Self::index).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn query_source_facts(
        &self,
        root: &Path,
        include_vendor: bool,
        descriptor_fingerprint: Option<&str>,
        query: &SourceFactQuery,
    ) -> Result<SourceFactQueryPayload, SourceError> {
        Ok(self
            .index(root, include_vendor, descriptor_fingerprint)?
            .query_source_facts(query))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dispatch(&self, request: SourceRequest) -> Result<String, SourceError> {
        match request {
            SourceRequest::ParseSource {
                source,
                source_hex,
                name,
            } => {
                let source = super::source_bytes(source, source_hex).map_err(SourceError::from)?;

                Ok(super::encode_json(&self.parse(&source, name.as_deref())))
            }
            SourceRequest::ParseFile { path, .. } => self
                .parse_file(Path::new(&path))
                .map(|value| super::encode_json(&value)),
            SourceRequest::IndexProject {
                root,
                include_vendor,
                descriptor_fingerprint,
            } => self
                .index_project(
                    Path::new(&root),
                    include_vendor,
                    descriptor_fingerprint.as_deref(),
                )
                .map(|value| super::encode_json(&value)),
            SourceRequest::QueryDeclarations {
                root,
                include_vendor,
                descriptor_fingerprint,
                query,
            } => self
                .query_declarations(
                    Path::new(&root),
                    include_vendor,
                    descriptor_fingerprint.as_deref(),
                    &query,
                )
                .map(|value| super::encode_json(&value)),
            SourceRequest::QueryTypes {
                root,
                include_vendor,
                descriptor_fingerprint,
                query,
            } => self
                .query_types(
                    Path::new(&root),
                    include_vendor,
                    descriptor_fingerprint.as_deref(),
                    &query,
                )
                .map(|value| super::encode_json(&value)),
            SourceRequest::QueryTokens {
                root,
                include_vendor,
                descriptor_fingerprint,
                query,
            } => self
                .query_tokens(
                    Path::new(&root),
                    include_vendor,
                    descriptor_fingerprint.as_deref(),
                    &query,
                )
                .map(|value| super::encode_json(&value)),
            SourceRequest::QueryNodes {
                root,
                include_vendor,
                descriptor_fingerprint,
                query,
            } => self
                .query_nodes(
                    Path::new(&root),
                    include_vendor,
                    descriptor_fingerprint.as_deref(),
                    &query,
                )
                .map(|value| super::encode_json(&value)),
            SourceRequest::QueryReferences {
                root,
                include_vendor,
                descriptor_fingerprint,
                query,
            } => self
                .query_references(
                    Path::new(&root),
                    include_vendor,
                    descriptor_fingerprint.as_deref(),
                    &query,
                )
                .map(|value| super::encode_json(&value)),
            SourceRequest::QuerySourceFacts {
                root,
                include_vendor,
                descriptor_fingerprint,
                query,
            } => self
                .query_source_facts(
                    Path::new(&root),
                    include_vendor,
                    descriptor_fingerprint.as_deref(),
                    &query,
                )
                .map(|value| super::encode_json(&value)),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn dispatch(&self, request: SourceRequest) -> Result<String, SourceError> {
        match request {
            SourceRequest::ParseSource {
                source,
                source_hex,
                name,
            } => {
                let source = super::source_bytes(source, source_hex).map_err(SourceError::from)?;

                Ok(super::encode_json(&self.parse(&source, name.as_deref())))
            }
            SourceRequest::ParseFile { path, .. } => self
                .parse_file(Path::new(&path))
                .map(|value| super::encode_json(&value)),
            SourceRequest::IndexProject { .. }
            | SourceRequest::QueryDeclarations { .. }
            | SourceRequest::QueryTypes { .. }
            | SourceRequest::QueryTokens { .. }
            | SourceRequest::QueryNodes { .. }
            | SourceRequest::QueryReferences { .. }
            | SourceRequest::QuerySourceFacts { .. } => Err(SourceError::UnsupportedPlatform),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_engine_process(created: u32, current: u32) -> Result<(), SourceError> {
    if created != current {
        return Err(SourceError::ForeignProcess { created, current });
    }

    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ProjectIndex {
    /// Builds a serializable [`ProjectIndexPayload`] summarizing file counts, record counts,
    /// file hashes, and parse errors for this snapshot.
    pub fn summary(&self) -> ProjectIndexPayload {
        ProjectIndexPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            file_identities: self.file_identities().to_vec(),
            file_count: self.files().len(),
            declaration_count: self.all_declarations().len(),
            type_count: self.types().len(),
            token_count: self.tokens().len(),
            node_count: self.nodes().len(),
            reference_count: self.references().len(),
            source_fact_count: self.source_facts().len(),
            files: self.files().to_vec(),
            errors: self.errors().to_vec(),
        }
    }

    /// Iterates over borrowed declarations matching `query` without cloning records.
    pub fn declarations_matching<'a>(
        &'a self,
        query: &'a DeclarationQuery,
    ) -> impl Iterator<Item = &'a super::records::DeclarationRecord> + 'a {
        self.all_declarations()
            .iter()
            .filter(|declaration| query.matches(declaration))
    }

    /// Returns a serializable [`DeclarationQueryPayload`] containing all declarations matching
    /// `query`.
    pub fn query_declarations(&self, query: &DeclarationQuery) -> DeclarationQueryPayload {
        DeclarationQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            declarations: self.declarations_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Returns borrowed PHP type records matching `query` without cloning them.
    ///
    /// Relationship filters such as [`TypeQuery::implements`] walk `implements` and `extends`
    /// chains across every type in this snapshot.
    pub fn types_matching(&self, query: &TypeQuery) -> Vec<&super::records::TypeRecord> {
        let types_by_fqn = self.types_by_fqn();

        self.types()
            .iter()
            .filter(|record| query.matches(record, &types_by_fqn))
            .collect()
    }

    /// Returns a serializable [`TypeQueryPayload`] containing all PHP types matching `query`.
    ///
    /// When no types match and a relationship filter (`extends`, `implements`, `trait_name`, or
    /// `attribute`) names a type that is not in this index (for example, an interface inside
    /// `vendor/` when `include_vendor` is `false`), `warnings` includes a
    /// [`TypeQueryWarningRecord`] explaining which target was missing.
    pub fn query_types(&self, query: &TypeQuery) -> TypeQueryPayload {
        let types_by_fqn = self.types_by_fqn();
        let types = self
            .types()
            .iter()
            .filter(|record| query.matches(record, &types_by_fqn))
            .cloned()
            .collect::<Vec<_>>();
        let warnings = if types.is_empty() {
            type_query_warnings(query, &types_by_fqn)
        } else {
            Vec::new()
        };

        TypeQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            types,
            warnings,
            errors: self.errors().to_vec(),
        }
    }

    /// Iterates over borrowed lexer tokens matching `query` without cloning records.
    pub fn tokens_matching<'a>(
        &'a self,
        query: &'a TokenQuery,
    ) -> impl Iterator<Item = &'a super::records::TokenRecord> + 'a {
        self.tokens().iter().filter(|token| query.matches(token))
    }

    /// Returns a serializable [`TokenQueryPayload`] containing all lexer tokens matching `query`.
    pub fn query_tokens(&self, query: &TokenQuery) -> TokenQueryPayload {
        TokenQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            tokens: self.tokens_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Iterates over borrowed syntax nodes matching `query` without cloning records.
    pub fn nodes_matching<'a>(
        &'a self,
        query: &'a NodeQuery,
    ) -> impl Iterator<Item = &'a super::records::CodeNodeRecord> + 'a {
        self.nodes().iter().filter(|node| query.matches(node))
    }

    /// Returns a serializable [`NodeQueryPayload`] containing all syntax nodes matching `query`.
    pub fn query_nodes(&self, query: &NodeQuery) -> NodeQueryPayload {
        NodeQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            nodes: self.nodes_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Iterates over borrowed syntactic symbol references matching `query` without cloning
    /// records.
    pub fn references_matching<'a>(
        &'a self,
        query: &'a ReferenceQuery,
    ) -> impl Iterator<Item = &'a super::records::ReferenceRecord> + 'a {
        self.references()
            .iter()
            .filter(|reference| query.matches(reference))
    }

    /// Returns a serializable [`ReferenceQueryPayload`] containing all syntactic symbol
    /// references matching `query`.
    pub fn query_references(&self, query: &ReferenceQuery) -> ReferenceQueryPayload {
        ReferenceQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            references: self.references_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Iterates over borrowed structural source facts matching `query` without cloning records.
    pub fn source_facts_matching<'a>(
        &'a self,
        query: &'a SourceFactQuery,
    ) -> impl Iterator<Item = &'a super::records::SourceFactRecord> + 'a {
        self.source_facts()
            .iter()
            .filter(|fact| query.matches(fact))
    }

    /// Returns a serializable [`SourceFactQueryPayload`] containing all structural source facts
    /// matching `query`.
    pub fn query_source_facts(&self, query: &SourceFactQuery) -> SourceFactQueryPayload {
        SourceFactQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            source_facts: self.source_facts_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    fn metadata(&self) -> SourceMetadata {
        SourceMetadata::project(self.generation(), self.fingerprint().to_string())
    }

    fn types_by_fqn(&self) -> BTreeMap<&str, &super::records::TypeRecord> {
        self.types()
            .iter()
            .map(|record| (record.fqn.as_str(), record))
            .collect()
    }
}

/// Dispatches JSON-encoded [`SourceRequest`] queries against a borrowed [`SourceEngine`].
///
/// Use this adapter when driving `ripht-php-ast` over a JSON boundary (such as a CLI subcommand,
/// language server, or IPC pipe) while still reusing the engine's cached project indexes.
#[derive(Clone, Copy, Debug)]
pub struct JsonSourceAdapter<'a> {
    engine: &'a SourceEngine,
}

impl<'a> JsonSourceAdapter<'a> {
    /// Creates an adapter backed by `engine`.
    pub fn new(engine: &'a SourceEngine) -> Self {
        Self { engine }
    }

    /// Parses `request_json` as a [`SourceRequest`], runs it against the engine, and returns the
    /// serialized JSON response.
    ///
    /// Malformed requests and runtime failures are returned as JSON [`ErrorPayload`] envelopes
    /// with `"ok": false` rather than panicking.
    pub fn dispatch(self, request_json: &str) -> String {
        self.dispatch_named("source query", request_json)
    }

    /// Same as [`dispatch`](Self::dispatch), but prefixes JSON parse error messages with `label`
    /// (producing `"invalid <label> request: ..."`).
    pub fn dispatch_named(self, label: &str, request_json: &str) -> String {
        let request = match serde_json::from_str::<SourceRequest>(request_json) {
            Ok(request) => request,
            Err(error) => return error_json(format!("invalid {label} request: {error}")),
        };

        match self.engine.dispatch(request) {
            Ok(payload) => payload,
            Err(error) => error_json(error.to_string()),
        }
    }
}

/// Configures and builds a [`SourceEngine`].
///
/// Start with [`SourceEngine::builder()`] (or [`SourceEngineBuilder::default()`]), adjust any
/// options, and call [`build`](Self::build).
#[derive(Clone, Debug)]
pub struct SourceEngineBuilder {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    cache_limit: usize,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    worker_count: NonZeroUsize,
    default_source_name: String,
    fact_policy: SourceFactPolicy,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    project_policy: ProjectSourcePolicy,
}

impl SourceEngineBuilder {
    /// Sets the maximum number of full [`ProjectIndex`] snapshots kept in memory at once.
    ///
    /// Defaults to `8`. Lightweight generation records are tracked in a separate bounded table so
    /// evicting a full snapshot does not immediately reset an unchanged project's
    /// [`generation`](ProjectIndex::generation).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn cache_limit(mut self, limit: NonZeroUsize) -> Self {
        self.cache_limit = limit.get();
        self
    }

    /// Sets the number of Rayon worker threads used to parse PHP files in parallel during project
    /// indexing.
    ///
    /// Defaults to `std::thread::available_parallelism()`. If the OS refuses to spawn the thread
    /// pool, the engine still builds and parses project files serially.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn worker_count(mut self, count: NonZeroUsize) -> Self {
        self.worker_count = count;
        self
    }

    /// Sets the logical file name used by [`SourceEngine::parse`] when the caller passes `None`
    /// or a blank name.
    ///
    /// Defaults to `"ripht://source.php"`.
    pub fn default_source_name(mut self, name: impl Into<String>) -> Self {
        self.default_source_name = name.into();
        self
    }

    /// Sets the [`ProjectSourcePolicy`] controlling which extensions and directories are
    /// traversed during project indexing.
    ///
    /// Defaults to [`ProjectSourcePolicy::common()`].
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn project_policy(mut self, policy: ProjectSourcePolicy) -> Self {
        self.project_policy = policy;
        self
    }

    /// Sets the [`SourceFactPolicy`] used to classify custom PHP attributes, executable methods,
    /// and dispatchable interfaces into [`SourceFactRecord`](crate::SourceFactRecord) entries.
    ///
    /// Defaults to [`SourceFactPolicy::default()`] (no custom conventions; plain PHP attributes
    /// are still recorded).
    pub fn fact_policy(mut self, policy: SourceFactPolicy) -> Self {
        self.fact_policy = policy;
        self
    }

    /// Builds the configured [`SourceEngine`].
    ///
    /// On macOS and Linux this allocates the engine's project cache and bounded Rayon worker
    /// pool. In a process created with `fork`, call this inside the child process rather than
    /// reusing a parent engine.
    pub fn build(self) -> Result<SourceEngine, SourceError> {
        let fact_policy = Arc::new(self.fact_policy);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let project_cache = ProjectIndexCache::new(
            self.cache_limit,
            self.worker_count,
            self.project_policy,
            Arc::clone(&fact_policy),
        );

        Ok(SourceEngine {
            process_id: std::process::id(),
            default_source_name: self.default_source_name,
            fact_policy,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            project_cache,
        })
    }
}

impl Default for SourceEngineBuilder {
    fn default() -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let worker_count = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);

        Self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            cache_limit: 8,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            worker_count,
            default_source_name: "ripht://source.php".to_string(),
            fact_policy: SourceFactPolicy::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            project_policy: ProjectSourcePolicy::default(),
        }
    }
}

/// Runs a single JSON-encoded [`SourceRequest`] using a fresh default [`SourceEngine`].
///
/// For repeated queries against the same project, build one [`SourceEngine`] and reuse
/// [`JsonSourceAdapter`] so cached project indexes are shared across requests.
pub fn dispatch_query_json(request_json: &str) -> String {
    match SourceEngine::builder().build() {
        Ok(engine) => JsonSourceAdapter::new(&engine).dispatch(request_json),
        Err(error) => error_json(error.to_string()),
    }
}

/// Encodes `message` as a JSON [`ErrorPayload`] with `"ok": false`.
pub fn error_json(message: impl Into<String>) -> String {
    serde_json::to_string(&ErrorPayload {
        meta: SourceMetadata::source("error".to_string()),
        ok: false,
        message: message.into(),
    })
    .unwrap_or_else(|_| "{\"ok\":false,\"message\":\"failed to encode error\"}".to_string())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn type_query_warnings(
    query: &TypeQuery,
    types_by_fqn: &BTreeMap<&str, &super::records::TypeRecord>,
) -> Vec<TypeQueryWarningRecord> {
    [
        ("extends", query.extends.as_deref()),
        ("implements", query.implements.as_deref()),
        ("trait", query.trait_name.as_deref()),
        ("attribute", query.attribute.as_deref()),
    ]
    .into_iter()
    .filter_map(|(filter, target)| {
        let target = target?;

        if target.is_empty() || types_by_fqn.contains_key(target) {
            return None;
        }

        Some(TypeQueryWarningRecord {
            code: "type_target_not_indexed",
            message: format!("`{filter}` target `{target}` was not found in indexed source"),
            filter,
            target: target.to_string(),
        })
    })
    .collect()
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn inherited_engine_identity_is_rejected_before_project_state() {
        let error = check_engine_process(41, 42).expect_err("foreign process must fail");

        assert!(matches!(
            error,
            SourceError::ForeignProcess {
                created: 41,
                current: 42
            }
        ));
        assert!(check_engine_process(42, 42).is_ok());
    }

    #[test]
    fn inherited_engine_rejects_indexing_before_project_cache_access() {
        let mut engine = SourceEngine::builder()
            .build()
            .expect("build source engine");
        engine.process_id = engine.process_id.wrapping_add(1);

        let error = engine
            .index(Path::new(""), false, None)
            .expect_err("inherited engine must fail before validating the root");

        assert!(matches!(error, SourceError::ForeignProcess { .. }));
    }
}
