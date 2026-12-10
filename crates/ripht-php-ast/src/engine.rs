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

/// A caller-owned PHP parser, project cache, and bounded worker pool.
///
/// Construct a new engine in each process after `fork`. Direct parsing remains available on an
/// inherited value, but project indexing returns [`SourceError::ForeignProcess`] before touching
/// the inherited pool or cache.
#[derive(Clone, Debug)]
pub struct SourceEngine {
    process_id: u32,
    default_source_name: String,
    fact_policy: Arc<SourceFactPolicy>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    project_cache: ProjectIndexCache,
}

impl SourceEngine {
    /// Starts configuring an engine with common project exclusions and no framework conventions.
    pub fn builder() -> SourceEngineBuilder {
        SourceEngineBuilder::default()
    }

    /// Returns the process that constructed this engine.
    pub fn process_id(&self) -> u32 {
        self.process_id
    }

    /// Reports whether project indexing may use this engine in the calling process.
    pub fn is_current_process(&self) -> bool {
        self.process_id == std::process::id()
    }

    /// Parses PHP source bytes and maps every span back to the supplied bytes.
    pub fn parse(&self, source: &[u8], name: Option<&str>) -> ParsePayload {
        let name = name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&self.default_source_name);

        super::parse_source_bytes(source, Some(name), self.fact_policy.as_ref())
    }

    /// Parses one PHP file without starting a PHP runtime.
    pub fn parse_file(&self, path: &Path) -> Result<ParsePayload, SourceError> {
        super::parse_file_path(path, self.fact_policy.as_ref())
    }

    /// Builds or reuses an immutable project index.
    ///
    /// `descriptor_fingerprint` must be the current Composer or application-descriptor
    /// fingerprint. Changing it invalidates a cached index even when PHP source is unchanged.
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

    /// Rebuilds the project snapshot from its current files.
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

    /// Builds a JSON-compatible project summary.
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

    /// Finds declarations in an immutable project snapshot.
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

    /// Finds types in an immutable project snapshot.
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

    /// Finds lexer tokens in an immutable project snapshot.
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

    /// Finds syntax nodes in an immutable project snapshot.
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

    /// Finds symbol references in an immutable project snapshot.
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

    /// Finds structural source facts in an immutable project snapshot.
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
    /// Builds the compatibility summary for this exact immutable generation.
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

    /// Borrows declarations matching `query` from this exact generation.
    pub fn declarations_matching<'a>(
        &'a self,
        query: &'a DeclarationQuery,
    ) -> impl Iterator<Item = &'a super::records::DeclarationRecord> + 'a {
        self.all_declarations()
            .iter()
            .filter(|declaration| query.matches(declaration))
    }

    /// Builds a declaration result from this exact generation.
    pub fn query_declarations(&self, query: &DeclarationQuery) -> DeclarationQueryPayload {
        DeclarationQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            declarations: self.declarations_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Borrows types matching `query` from this exact generation.
    pub fn types_matching(&self, query: &TypeQuery) -> Vec<&super::records::TypeRecord> {
        let types_by_fqn = self.types_by_fqn();

        self.types()
            .iter()
            .filter(|record| query.matches(record, &types_by_fqn))
            .collect()
    }

    /// Builds a type result from this exact generation.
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

    /// Borrows lexer tokens matching `query` from this exact generation.
    pub fn tokens_matching<'a>(
        &'a self,
        query: &'a TokenQuery,
    ) -> impl Iterator<Item = &'a super::records::TokenRecord> + 'a {
        self.tokens().iter().filter(|token| query.matches(token))
    }

    /// Builds a token result from this exact generation.
    pub fn query_tokens(&self, query: &TokenQuery) -> TokenQueryPayload {
        TokenQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            tokens: self.tokens_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Borrows syntax nodes matching `query` from this exact generation.
    pub fn nodes_matching<'a>(
        &'a self,
        query: &'a NodeQuery,
    ) -> impl Iterator<Item = &'a super::records::CodeNodeRecord> + 'a {
        self.nodes().iter().filter(|node| query.matches(node))
    }

    /// Builds a syntax-node result from this exact generation.
    pub fn query_nodes(&self, query: &NodeQuery) -> NodeQueryPayload {
        NodeQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            nodes: self.nodes_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Borrows symbol references matching `query` from this exact generation.
    pub fn references_matching<'a>(
        &'a self,
        query: &'a ReferenceQuery,
    ) -> impl Iterator<Item = &'a super::records::ReferenceRecord> + 'a {
        self.references()
            .iter()
            .filter(|reference| query.matches(reference))
    }

    /// Builds a symbol-reference result from this exact generation.
    pub fn query_references(&self, query: &ReferenceQuery) -> ReferenceQueryPayload {
        ReferenceQueryPayload {
            meta: self.metadata(),
            ok: true,
            root: self.root().to_string(),
            references: self.references_matching(query).cloned().collect(),
            errors: self.errors().to_vec(),
        }
    }

    /// Borrows structural facts matching `query` from this exact generation.
    pub fn source_facts_matching<'a>(
        &'a self,
        query: &'a SourceFactQuery,
    ) -> impl Iterator<Item = &'a super::records::SourceFactRecord> + 'a {
        self.source_facts()
            .iter()
            .filter(|fact| query.matches(fact))
    }

    /// Builds a structural-fact result from this exact generation.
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

/// JSON compatibility access to an explicitly owned source engine.
#[derive(Clone, Copy, Debug)]
pub struct JsonSourceAdapter<'a> {
    engine: &'a SourceEngine,
}

impl<'a> JsonSourceAdapter<'a> {
    /// Borrows the engine used for typed parsing and indexing.
    pub fn new(engine: &'a SourceEngine) -> Self {
        Self { engine }
    }

    /// Executes the compatibility protocol with a generic error prefix.
    pub fn dispatch(self, request_json: &str) -> String {
        self.dispatch_named("source query", request_json)
    }

    /// Executes the compatibility protocol with a caller-owned request label.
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

/// Construction options for an explicitly owned source engine.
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
    /// Sets the number of immutable project snapshots retained by the engine.
    ///
    /// Lightweight generation identities use a separate bounded store so evicting a full
    /// snapshot does not immediately reset an unchanged project's generation.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn cache_limit(mut self, limit: NonZeroUsize) -> Self {
        self.cache_limit = limit.get();
        self
    }

    /// Sets the bounded Rayon worker count used by this engine.
    ///
    /// If Rayon cannot construct the pool, the engine remains available and indexes serially.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn worker_count(mut self, count: NonZeroUsize) -> Self {
        self.worker_count = count;
        self
    }

    /// Sets the fallback name used when source bytes have no caller-supplied name.
    pub fn default_source_name(mut self, name: impl Into<String>) -> Self {
        self.default_source_name = name.into();
        self
    }

    /// Replaces the project traversal policy.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn project_policy(mut self, policy: ProjectSourcePolicy) -> Self {
        self.project_policy = policy;
        self
    }

    /// Replaces the framework-specific structural-fact policy.
    pub fn fact_policy(mut self, policy: SourceFactPolicy) -> Self {
        self.fact_policy = policy;
        self
    }

    /// Creates a source engine with an owned cache and a bounded worker pool when available.
    ///
    /// Call this after `fork` rather than using an engine inherited from the parent process.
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

/// Runs one compatibility JSON query with a newly constructed engine.
pub fn dispatch_query_json(request_json: &str) -> String {
    match SourceEngine::builder().build() {
        Ok(engine) => JsonSourceAdapter::new(&engine).dispatch(request_json),
        Err(error) => error_json(error.to_string()),
    }
}

/// Encodes a compatibility JSON error envelope.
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
