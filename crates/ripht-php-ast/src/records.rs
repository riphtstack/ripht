//! Serializable records used by the typed API and compatibility JSON protocol.

use serde::Serialize;

/// Current version of the public source-intelligence projection schema.
pub const SOURCE_SCHEMA_VERSION: u32 = 1;

/// Version and identity metadata shared by source-intelligence payloads.
#[derive(Clone, Debug, Serialize)]
pub struct SourceMetadata {
    /// Version of the stable projection schema.
    pub schema_version: u32,
    /// Project generation, or `None` for a single-source parse.
    pub generation: Option<u64>,
    /// Deterministic content and policy fingerprint.
    pub fingerprint: String,
}

impl SourceMetadata {
    /// Creates metadata for a single-source parse.
    pub fn source(fingerprint: String) -> Self {
        Self {
            schema_version: SOURCE_SCHEMA_VERSION,
            generation: None,
            fingerprint,
        }
    }

    /// Creates metadata for an immutable project generation.
    pub fn project(generation: u64, fingerprint: String) -> Self {
        Self {
            schema_version: SOURCE_SCHEMA_VERSION,
            generation: Some(generation),
            fingerprint,
        }
    }
}

/// Content identity for one project-relative PHP source file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceFileIdentityRecord {
    /// Project-relative source path.
    pub path: String,
    /// BLAKE3 fingerprint of the exact source bytes.
    pub source_fingerprint: String,
}

/// The logical source file parsed by Mago.
#[derive(Clone, Debug, Serialize)]
pub struct SourceFileRecord {
    /// Mago source identifier serialized as a decimal string.
    pub id: String,
    /// Local, qualified, or logical name represented by this record.
    pub name: String,
    /// Whether Ripht added PHP opening syntax before parsing.
    pub wrapped: bool,
}

/// A byte-offset and line-column range in one PHP source file.
#[derive(Clone, Debug, Serialize)]
pub struct SpanRecord {
    /// Zero-based inclusive byte offset.
    pub start_offset: u32,
    /// Zero-based exclusive byte offset.
    pub end_offset: u32,
    /// One-based starting line.
    pub start_line: u32,
    /// One-based starting byte column.
    pub start_column: u32,
    /// One-based ending line.
    pub end_line: u32,
    /// One-based ending byte column.
    pub end_column: u32,
}

/// One parser diagnostic and its source range.
#[derive(Clone, Debug, Serialize)]
pub struct ParseErrorRecord {
    /// Human-readable diagnostic or warning.
    pub message: String,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Project-relative source path when the record belongs to an index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl ParseErrorRecord {
    /// Associates this record with a project-relative source path.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// One lexer token and its source range.
#[derive(Clone, Debug, Serialize)]
pub struct TokenRecord {
    /// Stable projected kind name.
    pub kind: String,
    /// Token text decoded as UTF-8 with replacement characters for invalid bytes.
    pub text: String,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Project-relative source path when the record belongs to an index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl TokenRecord {
    /// Associates this record with a project-relative source path.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// A projected PHP declaration.
#[derive(Clone, Debug, Serialize)]
pub struct DeclarationRecord {
    /// Stable projected kind name.
    pub kind: &'static str,
    /// Local, qualified, or logical name represented by this record.
    pub name: String,
    /// Declaring namespace without a leading separator.
    pub namespace: Option<String>,
    /// Fully qualified declaring type when the record is a member.
    pub declaring_type: Option<String>,
    /// Fully qualified declaration name.
    pub fqn: String,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Exact source range containing the declared name.
    pub name_span: SpanRecord,
    /// Project-relative source path when the record belongs to an index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl DeclarationRecord {
    /// Associates this record with a project-relative source path.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// A projected class, interface, trait, or enum declaration.
#[derive(Clone, Debug, Serialize)]
pub struct TypeRecord {
    /// Stable projected kind name.
    pub kind: &'static str,
    /// Local, qualified, or logical name represented by this record.
    pub name: String,
    /// Declaring namespace without a leading separator.
    pub namespace: Option<String>,
    /// Fully qualified declaration name.
    pub fqn: String,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Exact source range containing the declared name.
    pub name_span: SpanRecord,
    /// Whether the type has the `abstract` modifier.
    pub is_abstract: bool,
    /// Whether the type has the `final` modifier.
    pub is_final: bool,
    /// Whether the declaration has the `readonly` modifier.
    pub is_readonly: bool,
    /// Direct parent types.
    pub extends: Vec<String>,
    /// Directly implemented interfaces.
    pub implements: Vec<String>,
    /// Traits used directly by the type.
    pub traits: Vec<String>,
    /// Attributes attached directly to the declaration.
    pub attributes: Vec<String>,
    /// Methods declared directly by the type.
    pub methods: Vec<String>,
    /// Properties declared directly by the type.
    pub properties: Vec<String>,
    /// Constants declared directly by the type.
    pub constants: Vec<String>,
    /// Project-relative path containing the type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_file: Option<String>,
}

impl TypeRecord {
    /// Associates this type with a project-relative source path.
    pub fn with_relative_file(mut self, file: &str) -> Self {
        self.relative_file = Some(file.to_string());
        self
    }
}

/// A projected syntax node used by structural queries.
#[derive(Clone, Debug, Serialize)]
pub struct CodeNodeRecord {
    /// Stable projected kind name.
    pub kind: &'static str,
    /// Local, qualified, or logical name represented by this record.
    pub name: Option<String>,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Fully qualified enclosing declaration context.
    pub context: Option<String>,
    /// Project-relative source path when the record belongs to an index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl CodeNodeRecord {
    /// Associates this record with a project-relative source path.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// A projected symbol or member reference.
#[derive(Clone, Debug, Serialize)]
pub struct ReferenceRecord {
    /// Stable projected kind name.
    pub kind: &'static str,
    /// Local, qualified, or logical name represented by this record.
    pub name: String,
    /// Projected receiver for a member reference.
    pub receiver: Option<String>,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Fully qualified enclosing declaration context.
    pub context: Option<String>,
    /// Project-relative source path when the record belongs to an index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl ReferenceRecord {
    /// Associates this record with a project-relative source path.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// One projected function or method parameter.
#[derive(Clone, Debug, Serialize)]
pub struct SignatureParameterRecord {
    /// Local, qualified, or logical name represented by this record.
    pub name: String,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Projected PHP type hint.
    pub type_hint: Option<String>,
    /// Whether the parameter accepts variadic arguments.
    pub variadic: bool,
    /// Whether the parameter is passed by reference.
    pub by_reference: bool,
    /// Whether the parameter declares a default value.
    pub has_default: bool,
}

/// One structural fact classified by the caller-owned policy.
#[derive(Clone, Debug, Serialize)]
pub struct SourceFactRecord {
    /// Stable projected kind name.
    pub kind: &'static str,
    /// Local, qualified, or logical name represented by this record.
    pub name: String,
    /// Exact source range for this record.
    pub span: SpanRecord,
    /// Kind of declaration or member described by the fact.
    pub target_kind: &'static str,
    /// Fully qualified declaration or member described by the fact.
    pub target_name: String,
    /// Fully qualified declaring type when the record is a member.
    pub declaring_type: Option<String>,
    /// Parameter name when the fact describes a parameter.
    pub parameter: Option<String>,
    /// Property name when the fact describes a property.
    pub property: Option<String>,
    /// Projected PHP type hint.
    pub type_hint: Option<String>,
    /// Projected return type for a callable fact.
    pub return_type: Option<String>,
    /// Projected callable parameters.
    pub parameters: Vec<SignatureParameterRecord>,
    /// Declared member visibility.
    pub visibility: Option<&'static str>,
    /// Declared property read visibility.
    pub read_visibility: Option<&'static str>,
    /// Declared property write visibility.
    pub write_visibility: Option<&'static str>,
    /// Static modifier state when applicable.
    pub is_static: Option<bool>,
    /// Whether the declaration has the `readonly` modifier.
    pub is_readonly: Option<bool>,
    /// Projected ordinary, hooked, or promoted property shape.
    pub property_shape: Option<&'static str>,
    /// Project-relative source path when the record belongs to an index.
    pub file: Option<String>,
}

impl SourceFactRecord {
    /// Associates this record with a project-relative source path.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// The complete typed result of parsing one PHP source.
#[derive(Debug, Serialize)]
pub struct ParsePayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Logical source file parsed by this operation.
    pub file: SourceFileRecord,
    /// Whether Mago reported parser errors.
    pub has_errors: bool,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
    /// Projected lexer tokens.
    pub tokens: Vec<TokenRecord>,
    /// Projected declarations.
    pub declarations: Vec<DeclarationRecord>,
    /// Projected PHP type declarations.
    pub types: Vec<TypeRecord>,
    /// Projected syntax nodes.
    pub nodes: Vec<CodeNodeRecord>,
    /// Projected symbol references.
    pub references: Vec<ReferenceRecord>,
    /// Caller-classified structural facts.
    pub source_facts: Vec<SourceFactRecord>,
}

/// A JSON-compatible operation error.
#[derive(Debug, Serialize)]
pub struct ErrorPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Human-readable diagnostic or warning.
    pub message: String,
}

/// A summary of one immutable project index generation.
#[derive(Debug, Serialize)]
pub struct ProjectIndexPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Canonical project root.
    pub root: String,
    /// Content identities for all indexed files.
    pub file_identities: Vec<SourceFileIdentityRecord>,
    /// Logical files included in the result.
    pub files: Vec<SourceFileRecord>,
    /// Number of indexed source files.
    pub file_count: usize,
    /// Number of projected declarations.
    pub declaration_count: usize,
    /// Number of projected PHP types.
    pub type_count: usize,
    /// Number of projected lexer tokens.
    pub token_count: usize,
    /// Number of projected syntax nodes.
    pub node_count: usize,
    /// Number of projected symbol references.
    pub reference_count: usize,
    /// Number of projected structural facts.
    pub source_fact_count: usize,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
}

/// Declarations matching one query in an immutable project generation.
#[derive(Debug, Serialize)]
pub struct DeclarationQueryPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Canonical project root.
    pub root: String,
    /// Projected declarations.
    pub declarations: Vec<DeclarationRecord>,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
}

/// PHP types matching one query in an immutable project generation.
#[derive(Debug, Serialize)]
pub struct TypeQueryPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Canonical project root.
    pub root: String,
    /// Projected PHP type declarations.
    pub types: Vec<TypeRecord>,
    /// Non-fatal query warnings.
    pub warnings: Vec<TypeQueryWarningRecord>,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
}

/// A warning produced when a type relationship target is absent.
#[derive(Debug, Serialize)]
pub struct TypeQueryWarningRecord {
    /// Stable machine-readable warning code.
    pub code: &'static str,
    /// Human-readable diagnostic or warning.
    pub message: String,
    /// Query filter that referenced the missing target.
    pub filter: &'static str,
    /// Missing target supplied by the query.
    pub target: String,
}

/// Lexer tokens matching one query in an immutable project generation.
#[derive(Debug, Serialize)]
pub struct TokenQueryPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Canonical project root.
    pub root: String,
    /// Projected lexer tokens.
    pub tokens: Vec<TokenRecord>,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
}

/// Syntax nodes matching one query in an immutable project generation.
#[derive(Debug, Serialize)]
pub struct NodeQueryPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Canonical project root.
    pub root: String,
    /// Projected syntax nodes.
    pub nodes: Vec<CodeNodeRecord>,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
}

/// Symbol references matching one query in an immutable project generation.
#[derive(Debug, Serialize)]
pub struct ReferenceQueryPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Canonical project root.
    pub root: String,
    /// Projected symbol references.
    pub references: Vec<ReferenceRecord>,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
}

/// Structural facts matching one query in an immutable project generation.
#[derive(Debug, Serialize)]
pub struct SourceFactQueryPayload {
    /// Schema and immutable content identity metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Whether the operation produced a valid typed result.
    pub ok: bool,
    /// Canonical project root.
    pub root: String,
    /// Caller-classified structural facts.
    pub source_facts: Vec<SourceFactRecord>,
    /// Parser and filesystem diagnostics retained by the result.
    pub errors: Vec<ParseErrorRecord>,
}
