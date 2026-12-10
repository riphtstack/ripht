//! Serializable records used by the typed API and compatibility JSON protocol.

use std::num::NonZeroU64;

use serde::Serialize;
use thiserror::Error;

/// Current version of the public source-intelligence projection schema.
pub const SOURCE_SCHEMA_VERSION: u32 = 1;

/// Severity assigned to a source diagnostic.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    /// The diagnostic reports incomplete analysis or a non-error condition.
    Warn,
    /// The diagnostic reports a source failure.
    Error,
}

/// A validated one-based line and column range.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticSpan {
    start_line: u32,
    start_column: u32,
    end_line: u32,
    end_column: u32,
}

impl DiagnosticSpan {
    /// Creates a range whose end is not before its start.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticLocationError`] when a line or column is zero, or when the end
    /// position precedes the start position.
    pub fn new(
        start_line: u32,
        start_column: u32,
        end_line: u32,
        end_column: u32,
    ) -> Result<Self, DiagnosticLocationError> {
        if start_line == 0 || end_line == 0 {
            return Err(DiagnosticLocationError::ZeroLine);
        }

        if start_column == 0 || end_column == 0 {
            return Err(DiagnosticLocationError::ZeroColumn);
        }

        if (end_line, end_column) < (start_line, start_column) {
            return Err(DiagnosticLocationError::EndBeforeStart);
        }

        Ok(Self {
            start_line,
            start_column,
            end_line,
            end_column,
        })
    }

    /// Returns the one-based starting line.
    pub fn start_line(&self) -> u32 {
        self.start_line
    }

    /// Returns the one-based starting column.
    pub fn start_column(&self) -> u32 {
        self.start_column
    }

    /// Returns the one-based ending line.
    pub fn end_line(&self) -> u32 {
        self.end_line
    }

    /// Returns the one-based ending column.
    pub fn end_column(&self) -> u32 {
        self.end_column
    }
}

/// A diagnostic's optional file and source range.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticLocation {
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    span: Option<DiagnosticSpan>,
}

impl DiagnosticLocation {
    /// Creates a project-level location.
    pub fn project() -> Self {
        Self::default()
    }

    /// Creates a source range without a file name.
    pub fn source(span: DiagnosticSpan) -> Self {
        Self {
            file: None,
            span: Some(span),
        }
    }

    /// Creates a file location without a source range.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticLocationError`] when `file` is empty or contains a NUL byte.
    pub fn file(file: impl Into<String>) -> Result<Self, DiagnosticLocationError> {
        Self::in_file(file, None)
    }

    /// Creates a location in a file, optionally at an exact source range.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticLocationError`] when `file` is empty or contains a NUL byte.
    pub fn in_file(
        file: impl Into<String>,
        span: Option<DiagnosticSpan>,
    ) -> Result<Self, DiagnosticLocationError> {
        let file = file.into();

        if file.is_empty() {
            return Err(DiagnosticLocationError::EmptyFile);
        }

        if file.contains('\0') {
            return Err(DiagnosticLocationError::FileContainsNul);
        }

        Ok(Self {
            file: Some(file),
            span,
        })
    }

    /// Returns the file name when this location identifies one.
    pub fn file_name(&self) -> Option<&str> {
        self.file.as_deref()
    }

    /// Returns the exact source range when this location identifies one.
    pub fn span(&self) -> Option<&DiagnosticSpan> {
        self.span.as_ref()
    }
}

/// Why a diagnostic source location could not be constructed.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum DiagnosticLocationError {
    /// A file location contained an empty path.
    #[error("diagnostic file path cannot be empty")]
    EmptyFile,
    /// A file location contained a NUL byte.
    #[error("diagnostic file path cannot contain NUL")]
    FileContainsNul,
    /// A source range used zero for a one-based line.
    #[error("diagnostic lines must be one-based")]
    ZeroLine,
    /// A source range used zero for a one-based column.
    #[error("diagnostic columns must be one-based")]
    ZeroColumn,
    /// A source range ended before it started.
    #[error("diagnostic range end precedes its start")]
    EndBeforeStart,
}

/// Source generation and content identity attached to a diagnostic.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticSource {
    generation: NonZeroU64,
    fingerprint: String,
}

impl DiagnosticSource {
    /// Creates a source identity.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] when the generation is zero or the fingerprint is empty
    /// or contains a NUL byte.
    pub fn new(
        generation: u64,
        fingerprint: impl Into<String>,
    ) -> Result<Self, DiagnosticRecordError> {
        let generation =
            NonZeroU64::new(generation).ok_or(DiagnosticRecordError::ZeroGeneration)?;
        let fingerprint = fingerprint.into();

        validate_required(&fingerprint, DiagnosticRecordField::Fingerprint)?;

        Ok(Self {
            generation,
            fingerprint,
        })
    }

    /// Returns the source generation.
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Returns the source content fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// Analyzer identity and optional analyzer-specific identifiers.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticProvenance {
    analyzer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identifier: Option<String>,
}

impl DiagnosticProvenance {
    /// Creates analyzer provenance.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] when the analyzer name is empty or contains a NUL byte.
    pub fn new(analyzer: impl Into<String>) -> Result<Self, DiagnosticRecordError> {
        let analyzer = analyzer.into();

        validate_required(&analyzer, DiagnosticRecordField::Analyzer)?;

        Ok(Self {
            analyzer,
            rule: None,
            identifier: None,
        })
    }

    /// Attaches an analyzer rule.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] when the rule is empty or contains a NUL byte.
    pub fn with_rule(mut self, rule: impl Into<String>) -> Result<Self, DiagnosticRecordError> {
        let rule = rule.into();

        validate_required(&rule, DiagnosticRecordField::Rule)?;

        self.rule = Some(rule);

        Ok(self)
    }

    /// Attaches an analyzer diagnostic identifier.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] when the identifier is empty or contains a NUL byte.
    pub fn with_identifier(
        mut self,
        identifier: impl Into<String>,
    ) -> Result<Self, DiagnosticRecordError> {
        let identifier = identifier.into();

        validate_required(&identifier, DiagnosticRecordField::Identifier)?;

        self.identifier = Some(identifier);

        Ok(self)
    }

    /// Returns the analyzer name.
    pub fn analyzer(&self) -> &str {
        &self.analyzer
    }

    /// Returns the analyzer rule when present.
    pub fn rule(&self) -> Option<&str> {
        self.rule.as_deref()
    }

    /// Returns the analyzer diagnostic identifier when present.
    pub fn identifier(&self) -> Option<&str> {
        self.identifier.as_deref()
    }
}

/// Analyzer-independent source diagnostic facts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DiagnosticRecord {
    code: String,
    severity: DiagnosticSeverity,
    message: String,
    location: DiagnosticLocation,
    source: DiagnosticSource,
    provenance: DiagnosticProvenance,
}

impl DiagnosticRecord {
    /// Creates a diagnostic record from validated generic facts.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] when the code or message is empty or contains a NUL
    /// byte.
    pub fn new(
        code: impl Into<String>,
        severity: DiagnosticSeverity,
        message: impl Into<String>,
        location: DiagnosticLocation,
        source: DiagnosticSource,
        provenance: DiagnosticProvenance,
    ) -> Result<Self, DiagnosticRecordError> {
        let code = code.into();
        let message = message.into();

        validate_required(&code, DiagnosticRecordField::Code)?;
        validate_required(&message, DiagnosticRecordField::Message)?;

        Ok(Self {
            code,
            severity,
            message,
            location,
            source,
            provenance,
        })
    }

    /// Returns the stable diagnostic code.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Returns the diagnostic severity.
    pub fn severity(&self) -> DiagnosticSeverity {
        self.severity
    }

    /// Returns the human-readable diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the diagnostic location.
    pub fn location(&self) -> &DiagnosticLocation {
        &self.location
    }

    /// Returns the source generation and fingerprint.
    pub fn source(&self) -> &DiagnosticSource {
        &self.source
    }

    /// Returns the analyzer provenance.
    pub fn provenance(&self) -> &DiagnosticProvenance {
        &self.provenance
    }
}

/// Why generic diagnostic facts could not be constructed.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum DiagnosticRecordError {
    /// A required diagnostic string was empty.
    #[error("diagnostic {field} cannot be empty")]
    Empty {
        /// Field containing the invalid value.
        field: DiagnosticRecordField,
    },
    /// A diagnostic string contained a NUL byte.
    #[error("diagnostic {field} cannot contain NUL")]
    ContainsNul {
        /// Field containing the invalid value.
        field: DiagnosticRecordField,
    },
    /// A source generation was zero.
    #[error("diagnostic source generation must be nonzero")]
    ZeroGeneration,
}

/// String field reported by [`DiagnosticRecordError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagnosticRecordField {
    /// Stable diagnostic code.
    Code,
    /// Human-readable diagnostic message.
    Message,
    /// Source content fingerprint.
    Fingerprint,
    /// Analyzer name.
    Analyzer,
    /// Optional analyzer rule.
    Rule,
    /// Optional analyzer diagnostic identifier.
    Identifier,
}

impl std::fmt::Display for DiagnosticRecordField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let field = match self {
            Self::Code => "code",
            Self::Message => "message",
            Self::Fingerprint => "fingerprint",
            Self::Analyzer => "analyzer",
            Self::Rule => "rule",
            Self::Identifier => "identifier",
        };

        formatter.write_str(field)
    }
}

fn validate_required(
    value: &str,
    field: DiagnosticRecordField,
) -> Result<(), DiagnosticRecordError> {
    if value.is_empty() {
        return Err(DiagnosticRecordError::Empty { field });
    }

    if value.contains('\0') {
        return Err(DiagnosticRecordError::ContainsNul { field });
    }

    Ok(())
}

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

/// A PHP declaration classification used by the Rust index API.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DeclarationKind {
    /// Class declaration.
    Class,
    /// Interface declaration.
    Interface,
    /// Trait declaration.
    Trait,
    /// Enum declaration.
    Enum,
    /// Free function declaration.
    Function,
    /// Constant declared outside a type.
    Constant,
    /// Constant declared on a type.
    ClassConstant,
    /// Method declaration.
    Method,
    /// Property declaration.
    Property,
}

impl DeclarationKind {
    /// Returns the spelling used in source records and JSON queries.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Enum => "enum",
            Self::Function => "function",
            Self::Constant => "constant",
            Self::ClassConstant => "class-constant",
            Self::Method => "method",
            Self::Property => "property",
        }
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
