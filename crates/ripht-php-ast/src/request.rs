//! Deserializable query filters used by the typed API and compatibility JSON protocol.

use serde::{Deserialize, Serialize};

/// One parsing, indexing, or query operation accepted by the JSON adapter.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SourceRequest {
    /// Parses source supplied directly as text or hexadecimal bytes.
    ParseSource {
        /// UTF-8 PHP source text used when `source_hex` is absent.
        source: Option<String>,
        /// Byte-exact PHP source encoded as hexadecimal; takes precedence over `source`.
        source_hex: Option<String>,
        /// Optional logical source name used in records and diagnostics.
        name: Option<String>,
    },
    /// Parses one source file from its native filesystem path.
    ParseFile {
        /// Native filesystem path to the PHP file.
        path: String,
        /// Compatibility field; standalone file parsing performs no project traversal.
        #[serde(default)]
        include_vendor: bool,
    },
    /// Indexes the PHP source beneath one project root.
    IndexProject {
        /// Project root whose PHP source is indexed.
        root: String,
        /// Whether traversal includes the top-level Composer `vendor` directory.
        #[serde(default)]
        include_vendor: bool,
        /// Current Composer or application-descriptor fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
    },
    /// Indexes a project and filters its declarations.
    QueryDeclarations {
        /// Project root whose PHP source is indexed.
        root: String,
        /// Whether traversal includes the top-level Composer `vendor` directory.
        #[serde(default)]
        include_vendor: bool,
        /// Current Composer or application-descriptor fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to the indexed records.
        #[serde(default)]
        query: DeclarationQuery,
    },
    /// Indexes a project and filters its PHP types.
    QueryTypes {
        /// Project root whose PHP source is indexed.
        root: String,
        /// Whether traversal includes the top-level Composer `vendor` directory.
        #[serde(default)]
        include_vendor: bool,
        /// Current Composer or application-descriptor fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to the indexed records.
        #[serde(default)]
        query: TypeQuery,
    },
    /// Indexes a project and filters its lexer tokens.
    QueryTokens {
        /// Project root whose PHP source is indexed.
        root: String,
        /// Whether traversal includes the top-level Composer `vendor` directory.
        #[serde(default)]
        include_vendor: bool,
        /// Current Composer or application-descriptor fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to the indexed records.
        #[serde(default)]
        query: TokenQuery,
    },
    /// Indexes a project and filters its projected syntax nodes.
    QueryNodes {
        /// Project root whose PHP source is indexed.
        root: String,
        /// Whether traversal includes the top-level Composer `vendor` directory.
        #[serde(default)]
        include_vendor: bool,
        /// Current Composer or application-descriptor fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to the indexed records.
        #[serde(default)]
        query: NodeQuery,
    },
    /// Indexes a project and filters its symbol references.
    QueryReferences {
        /// Project root whose PHP source is indexed.
        root: String,
        /// Whether traversal includes the top-level Composer `vendor` directory.
        #[serde(default)]
        include_vendor: bool,
        /// Current Composer or application-descriptor fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to the indexed records.
        #[serde(default)]
        query: ReferenceQuery,
    },
    /// Indexes a project and filters its structural facts.
    QuerySourceFacts {
        /// Project root whose PHP source is indexed.
        root: String,
        /// Whether traversal includes the top-level Composer `vendor` directory.
        #[serde(default)]
        include_vendor: bool,
        /// Current Composer or application-descriptor fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to the indexed records.
        #[serde(default)]
        query: SourceFactQuery,
    },
}

/// Optional filters applied to projected declarations.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct DeclarationQuery {
    /// Exact projected record kind to match.
    pub kind: Option<String>,
    /// Exact local or projected name to match.
    pub name: Option<String>,
    /// Exact fully qualified name to match.
    pub fqn: Option<String>,
    /// Exact project-relative source path to match.
    pub file: Option<String>,
}

/// Optional filters applied to projected PHP type declarations.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TypeQuery {
    /// Exact projected record kind to match.
    pub kind: Option<String>,
    /// Exact local or projected name to match.
    pub name: Option<String>,
    /// Exact fully qualified name to match.
    pub fqn: Option<String>,
    /// Exact namespace name to match.
    pub namespace: Option<String>,
    /// Exact project-relative source path to match.
    pub relative_file: Option<String>,
    /// Required abstract modifier state.
    #[serde(rename = "abstract")]
    pub is_abstract: Option<bool>,
    /// Required final modifier state.
    #[serde(rename = "final")]
    pub is_final: Option<bool>,
    /// Required readonly modifier state.
    #[serde(rename = "readonly")]
    pub is_readonly: Option<bool>,
    /// Required direct or transitive parent type.
    pub extends: Option<String>,
    /// Required direct or transitive implemented interface.
    pub implements: Option<String>,
    /// Required used trait.
    #[serde(rename = "trait")]
    pub trait_name: Option<String>,
    /// Required attached attribute name.
    pub attribute: Option<String>,
    /// Required declared method name.
    pub method: Option<String>,
    /// Required declared property name.
    pub property: Option<String>,
    /// Required declared constant name.
    pub constant: Option<String>,
}

/// Optional filters applied to lexer tokens.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TokenQuery {
    /// Exact projected record kind to match.
    pub kind: Option<String>,
    /// Exact token text to match.
    pub text: Option<String>,
    /// Exact project-relative source path to match.
    pub file: Option<String>,
}

/// Optional filters applied to projected syntax nodes.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct NodeQuery {
    /// Exact projected record kind to match.
    pub kind: Option<String>,
    /// Exact local or projected name to match.
    pub name: Option<String>,
    /// Exact project-relative source path to match.
    pub file: Option<String>,
    /// Exact enclosing declaration context to match.
    pub context: Option<String>,
}

/// Optional filters applied to projected symbol references.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ReferenceQuery {
    /// Exact projected record kind to match.
    pub kind: Option<String>,
    /// Exact local or projected name to match.
    pub name: Option<String>,
    /// Exact projected call receiver to match.
    pub receiver: Option<String>,
    /// Exact project-relative source path to match.
    pub file: Option<String>,
    /// Exact enclosing declaration context to match.
    pub context: Option<String>,
}

/// Optional filters applied to caller-classified structural facts.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SourceFactQuery {
    /// Exact projected record kind to match.
    pub kind: Option<String>,
    /// Exact local or projected name to match.
    pub name: Option<String>,
    /// Exact project-relative source path to match.
    pub file: Option<String>,
    /// Exact structural-fact target kind to match.
    pub target_kind: Option<String>,
    /// Exact structural-fact target name to match.
    pub target_name: Option<String>,
    /// Exact declaring type to match.
    pub declaring_type: Option<String>,
}
