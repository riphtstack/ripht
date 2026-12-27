//! Structured records, spans, diagnostics, and payloads returned from PHP parsing and indexing.

use std::num::NonZeroU64;

use serde::Serialize;
use thiserror::Error;

/// Current version of the JSON/record schema returned in [`SourceMetadata::schema_version`].
pub const SOURCE_SCHEMA_VERSION: u32 = 1;

/// Severity level for a [`DiagnosticRecord`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    /// A warning or incomplete-analysis notice that does not fail the run.
    Warn,
    /// A source error or failed check.
    Error,
}

/// A validated one-based line and column range used by [`DiagnosticLocation`].
///
/// Both lines and columns start at `1`, and `(end_line, end_column)` is guaranteed to be greater
/// than or equal to `(start_line, start_column)`.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticSpan {
    start_line: u32,
    start_column: u32,
    end_line: u32,
    end_column: u32,
}

impl DiagnosticSpan {
    /// Creates a validated one-based line/column range.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticLocationError::ZeroLine`] or [`DiagnosticLocationError::ZeroColumn`]
    /// if any coordinate is `0`, or [`DiagnosticLocationError::EndBeforeStart`] if the end
    /// position comes before the start position.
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

    /// Returns the one-based starting line number.
    pub fn start_line(&self) -> u32 {
        self.start_line
    }

    /// Returns the one-based starting column number.
    pub fn start_column(&self) -> u32 {
        self.start_column
    }

    /// Returns the one-based ending line number.
    pub fn end_line(&self) -> u32 {
        self.end_line
    }

    /// Returns the one-based ending column number.
    pub fn end_column(&self) -> u32 {
        self.end_column
    }
}

/// Where a [`DiagnosticRecord`] points: the whole project, a source span, a file, or a span
/// inside a file.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticLocation {
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    span: Option<DiagnosticSpan>,
}

impl DiagnosticLocation {
    /// Creates a project-wide location with no specific file or line range.
    pub fn project() -> Self {
        Self::default()
    }

    /// Creates a location pointing to a line/column range without a file path (for inline
    /// snippets).
    pub fn source(span: DiagnosticSpan) -> Self {
        Self {
            file: None,
            span: Some(span),
        }
    }

    /// Creates a location pointing to an entire file without a specific line range.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticLocationError::EmptyFile`] if `file` is empty, or
    /// [`DiagnosticLocationError::FileContainsNul`] if `file` contains a NUL byte.
    pub fn file(file: impl Into<String>) -> Result<Self, DiagnosticLocationError> {
        Self::in_file(file, None)
    }

    /// Creates a location pointing to `file`, optionally narrowed to `span`.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticLocationError::EmptyFile`] if `file` is empty, or
    /// [`DiagnosticLocationError::FileContainsNul`] if `file` contains a NUL byte.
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

    /// Returns the file path when this location points to a file.
    pub fn file_name(&self) -> Option<&str> {
        self.file.as_deref()
    }

    /// Returns the line/column range when this location includes one.
    pub fn span(&self) -> Option<&DiagnosticSpan> {
        self.span.as_ref()
    }
}

/// Validation errors returned when constructing [`DiagnosticSpan`] or [`DiagnosticLocation`].
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum DiagnosticLocationError {
    /// The supplied file path was empty (`""`).
    #[error("diagnostic file path cannot be empty")]
    EmptyFile,
    /// The supplied file path contained an interior NUL byte.
    #[error("diagnostic file path cannot contain NUL")]
    FileContainsNul,
    /// A line number was `0`; lines are one-based.
    #[error("diagnostic lines must be one-based")]
    ZeroLine,
    /// A column number was `0`; columns are one-based.
    #[error("diagnostic columns must be one-based")]
    ZeroColumn,
    /// The ending line/column preceded the starting line/column.
    #[error("diagnostic range end precedes its start")]
    EndBeforeStart,
}

/// Identifies which indexed snapshot (`generation` and `fingerprint`) a [`DiagnosticRecord`] was
/// produced against.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticSource {
    generation: NonZeroU64,
    fingerprint: String,
}

impl DiagnosticSource {
    /// Creates a validated source identity from a project's generation number and content
    /// fingerprint.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError::ZeroGeneration`] if `generation` is `0`, or
    /// [`DiagnosticRecordError::Empty`] / [`DiagnosticRecordError::ContainsNul`] if `fingerprint`
    /// is empty or contains a NUL byte.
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

    /// Returns the non-zero project generation number.
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Returns the snapshot content fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// Identifies which tool or analyzer emitted a [`DiagnosticRecord`], along with its optional rule
/// name and analyzer-specific identifier.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DiagnosticProvenance {
    analyzer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identifier: Option<String>,
}

impl DiagnosticProvenance {
    /// Creates provenance naming the tool or analyzer (for example, `"phpstan"` or `"my-lint"`).
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] if `analyzer` is empty or contains a NUL byte.
    pub fn new(analyzer: impl Into<String>) -> Result<Self, DiagnosticRecordError> {
        let analyzer = analyzer.into();

        validate_required(&analyzer, DiagnosticRecordField::Analyzer)?;

        Ok(Self {
            analyzer,
            rule: None,
            identifier: None,
        })
    }

    /// Attaches the analyzer rule name that triggered the diagnostic.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] if `rule` is empty or contains a NUL byte.
    pub fn with_rule(mut self, rule: impl Into<String>) -> Result<Self, DiagnosticRecordError> {
        let rule = rule.into();

        validate_required(&rule, DiagnosticRecordField::Rule)?;

        self.rule = Some(rule);

        Ok(self)
    }

    /// Attaches an analyzer-specific diagnostic identifier.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] if `identifier` is empty or contains a NUL byte.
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

    /// Returns the rule name, if one was attached.
    pub fn rule(&self) -> Option<&str> {
        self.rule.as_deref()
    }

    /// Returns the analyzer diagnostic identifier, if one was attached.
    pub fn identifier(&self) -> Option<&str> {
        self.identifier.as_deref()
    }
}

/// A validated, tool-neutral diagnostic tied to a specific indexed snapshot.
///
/// Linters, static analyzers, and CI checks built on `ripht-php-ast` can construct
/// `DiagnosticRecord` values so findings carry consistent codes, severities, one-based locations,
/// analyzer provenance, and the exact project generation/fingerprint they were checked against.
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
    /// Creates a validated diagnostic record.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticRecordError`] if `code` or `message` is empty or contains a NUL byte.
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

    /// Returns the machine-readable diagnostic code.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Returns whether this diagnostic is a warning or an error.
    pub fn severity(&self) -> DiagnosticSeverity {
        self.severity
    }

    /// Returns the human-readable diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the file and/or line range where the diagnostic applies.
    pub fn location(&self) -> &DiagnosticLocation {
        &self.location
    }

    /// Returns the project generation and fingerprint this diagnostic was checked against.
    pub fn source(&self) -> &DiagnosticSource {
        &self.source
    }

    /// Returns which analyzer and rule produced this diagnostic.
    pub fn provenance(&self) -> &DiagnosticProvenance {
        &self.provenance
    }
}

/// Validation errors returned when constructing [`DiagnosticRecord`], [`DiagnosticSource`], or
/// [`DiagnosticProvenance`].
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum DiagnosticRecordError {
    /// A required string field was empty (`""`).
    #[error("diagnostic {field} cannot be empty")]
    Empty {
        /// Which field was empty.
        field: DiagnosticRecordField,
    },
    /// A string field contained an interior NUL byte.
    #[error("diagnostic {field} cannot contain NUL")]
    ContainsNul {
        /// Which field contained a NUL byte.
        field: DiagnosticRecordField,
    },
    /// The supplied source generation was `0`; generations start at `1`.
    #[error("diagnostic source generation must be nonzero")]
    ZeroGeneration,
}

/// Names the invalid string field in [`DiagnosticRecordError::Empty`] and
/// [`DiagnosticRecordError::ContainsNul`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagnosticRecordField {
    /// Diagnostic code passed to [`DiagnosticRecord::new`].
    Code,
    /// Human-readable message passed to [`DiagnosticRecord::new`].
    Message,
    /// Content fingerprint passed to [`DiagnosticSource::new`].
    Fingerprint,
    /// Analyzer name passed to [`DiagnosticProvenance::new`].
    Analyzer,
    /// Rule name passed to [`DiagnosticProvenance::with_rule`].
    Rule,
    /// Analyzer identifier passed to [`DiagnosticProvenance::with_identifier`].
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

/// Schema version, project generation, and content hash included in every parse and query
/// payload.
#[derive(Clone, Debug, Serialize)]
pub struct SourceMetadata {
    /// Payload schema version (currently `1`).
    pub schema_version: u32,
    /// Monotonic project generation number, or `None` for single-source/single-file parses.
    pub generation: Option<u64>,
    /// BLAKE3 fingerprint of the parsed source bytes (or the whole project snapshot and policy).
    pub fingerprint: String,
}

impl SourceMetadata {
    /// Creates metadata for a single-source or single-file parse (`generation: None`).
    pub fn source(fingerprint: String) -> Self {
        Self {
            schema_version: SOURCE_SCHEMA_VERSION,
            generation: None,
            fingerprint,
        }
    }

    /// Creates metadata for an indexed project snapshot at `generation`.
    pub fn project(generation: u64, fingerprint: String) -> Self {
        Self {
            schema_version: SOURCE_SCHEMA_VERSION,
            generation: Some(generation),
            fingerprint,
        }
    }
}

/// The project-relative path and BLAKE3 content hash of one indexed PHP file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceFileIdentityRecord {
    /// Project-relative path (for example, `"src/OrderService.php"`).
    pub path: String,
    /// Hex-encoded BLAKE3 hash of the raw file bytes.
    pub source_fingerprint: String,
}

/// Metadata for a PHP file or inline snippet parsed by Mago.
#[derive(Clone, Debug, Serialize)]
pub struct SourceFileRecord {
    /// Mago's internal numeric file identifier formatted as a decimal string.
    pub id: String,
    /// File path or logical source name (for example, `"src/App.php"` or `"ripht://source.php"`).
    pub name: String,
    /// `true` if `<?php\n` was prepended internally before parsing an inline snippet.
    pub wrapped: bool,
}

/// A byte-offset and one-based line/column range in a PHP source file.
///
/// For wrapped inline snippets (where [`SourceFileRecord::wrapped`] is `true`), offsets and
/// line/column coordinates are already mapped back to the caller's original input bytes.
#[derive(Clone, Debug, Serialize)]
pub struct SpanRecord {
    /// Zero-based inclusive byte offset from the start of the source.
    pub start_offset: u32,
    /// Zero-based exclusive byte offset from the start of the source.
    pub end_offset: u32,
    /// One-based starting line number.
    pub start_line: u32,
    /// One-based starting byte column within `start_line`.
    pub start_column: u32,
    /// One-based ending line number.
    pub end_line: u32,
    /// One-based ending byte column within `end_line`.
    pub end_column: u32,
}

/// A PHP lexer error, syntax error, or per-file read error collected during parsing or indexing.
#[derive(Clone, Debug, Serialize)]
pub struct ParseErrorRecord {
    /// Human-readable error message from Mago or the filesystem scanner.
    pub message: String,
    /// Source span where the error occurred (line 1, column 1 for whole-file read errors).
    pub span: SpanRecord,
    /// Project-relative file path when the error came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl ParseErrorRecord {
    /// Attaches a project-relative `file` path to this record.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// A single PHP lexer token and its location in source.
#[derive(Clone, Debug, Serialize)]
pub struct TokenRecord {
    /// Mago lexer token kind name (for example, `"Variable"`, `"Identifier"`, or `"Semicolon"`).
    pub kind: String,
    /// Token text decoded as UTF-8 (with U+FFFD replacement characters for invalid UTF-8 bytes).
    pub text: String,
    /// Exact byte and line/column span of the token.
    pub span: SpanRecord,
    /// Project-relative file path when the token came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl TokenRecord {
    /// Attaches a project-relative `file` path to this record.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// Identifies the PHP construct represented by a [`DeclarationRecord`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DeclarationKind {
    /// A `class` declaration (`"class"`).
    Class,
    /// An `interface` declaration (`"interface"`).
    Interface,
    /// A `trait` declaration (`"trait"`).
    Trait,
    /// An `enum` declaration (`"enum"`).
    Enum,
    /// A standalone `function` declaration (`"function"`).
    Function,
    /// A namespace or global `const` declaration (`"constant"`).
    Constant,
    /// A `const` declared inside a class, interface, trait, or enum (`"class-constant"`).
    ClassConstant,
    /// A method declared inside a class, interface, trait, or enum (`"method"`).
    Method,
    /// A property declared inside a class, interface, trait, or enum (`"property"`).
    Property,
}

impl DeclarationKind {
    /// Returns the string spelling stored in [`DeclarationRecord::kind`] and matched by
    /// [`DeclarationQuery::kind`](crate::DeclarationQuery::kind).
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

/// A declared PHP class, interface, trait, enum, function, constant, method, or property.
#[derive(Clone, Debug, Serialize)]
pub struct DeclarationRecord {
    /// Declaration kind string matching [`DeclarationKind::as_str`] (for example, `"class"`,
    /// `"function"`, or `"method"`).
    pub kind: &'static str,
    /// Short name as declared (for example, `"Greeter"`, `"greet"`, or `"$count"`).
    pub name: String,
    /// Enclosing namespace without a leading `\`, or `None` in the global namespace.
    pub namespace: Option<String>,
    /// Fully qualified enclosing type for methods, properties, and class constants (for example,
    /// `"App\\Greeter"`), or `None` for top-level declarations.
    pub declaring_type: Option<String>,
    /// Fully qualified name without a leading `\` (for example, `"App\\Greeter"` or
    /// `"App\\Greeter::greet"`).
    pub fqn: String,
    /// Span covering the full declaration.
    pub span: SpanRecord,
    /// Span covering only the declared identifier (or property variable).
    pub name_span: SpanRecord,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl DeclarationRecord {
    /// Attaches a project-relative `file` path to this record.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// Detailed metadata for a PHP `class`, `interface`, `trait`, or `enum`.
///
/// Type names in `extends`, `implements`, `traits`, and `attributes` are resolved against the
/// file's `namespace` and `use` imports (without a leading `\`). The `traits`, `attributes`,
/// `methods`, `properties`, and `constants` lists are sorted alphabetically.
#[derive(Clone, Debug, Serialize)]
pub struct TypeRecord {
    /// Type kind: `"class"`, `"interface"`, `"trait"`, or `"enum"`.
    pub kind: &'static str,
    /// Short type name (for example, `"OrderService"`).
    pub name: String,
    /// Enclosing namespace without a leading `\`, or `None` in the global namespace.
    pub namespace: Option<String>,
    /// Fully qualified type name without a leading `\` (for example, `"App\\OrderService"`).
    pub fqn: String,
    /// Span covering the full type declaration.
    pub span: SpanRecord,
    /// Span covering only the type's identifier.
    pub name_span: SpanRecord,
    /// `true` if declared with the `abstract` modifier.
    pub is_abstract: bool,
    /// `true` if declared with the `final` modifier.
    pub is_final: bool,
    /// `true` if declared with the `readonly` modifier.
    pub is_readonly: bool,
    /// Resolved fully qualified parent classes or parent interfaces directly listed in `extends`.
    pub extends: Vec<String>,
    /// Resolved fully qualified interfaces directly listed in `implements`.
    pub implements: Vec<String>,
    /// Resolved fully qualified traits directly imported with `use` inside the type body.
    pub traits: Vec<String>,
    /// Resolved fully qualified PHP attributes attached directly to the type declaration.
    pub attributes: Vec<String>,
    /// Names of methods declared directly on this type.
    pub methods: Vec<String>,
    /// Names of properties declared directly on this type (including leading `$`, such as
    /// `"$id"`).
    pub properties: Vec<String>,
    /// Names of class constants declared directly on this type, plus enum case names for enums.
    pub constants: Vec<String>,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_file: Option<String>,
}

impl TypeRecord {
    /// Attaches a project-relative `file` path to this record.
    pub fn with_relative_file(mut self, file: &str) -> Self {
        self.relative_file = Some(file.to_string());
        self
    }
}

/// A structural PHP syntax node collected for declarations, calls, and member accesses.
#[derive(Clone, Debug, Serialize)]
pub struct CodeNodeRecord {
    /// Syntax node kind: `"class"`, `"interface"`, `"trait"`, `"enum"`, `"function"`, `"method"`,
    /// `"function-call"`, `"method-call"`, `"null-safe-method-call"`, `"static-method-call"`,
    /// `"property-access"`, `"null-safe-property-access"`, or `"class-constant-access"`.
    pub kind: &'static str,
    /// Identifier name associated with the node (for example, `"greet"` or `"findByEmail"`).
    pub name: Option<String>,
    /// Span covering the full syntax node.
    pub span: SpanRecord,
    /// Fully qualified enclosing declaration (for example, `"App\\OrderService::create"`), or
    /// `None` at file/namespace top level.
    pub context: Option<String>,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl CodeNodeRecord {
    /// Attaches a project-relative `file` path to this record.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// A syntactic occurrence of a variable, function call, method call, property access, or constant
/// in PHP source.
///
/// References are purely syntactic: they record the written name, receiver expression text, and
/// enclosing declaration without cross-file symbol resolution or type inference.
#[derive(Clone, Debug, Serialize)]
pub struct ReferenceRecord {
    /// Reference kind: `"variable"`, `"function"`, `"method"` (`->` and `?->`),
    /// `"static-method"`, `"constant"`, `"property"` (`->` and `?->`), or `"class-constant"`.
    pub kind: &'static str,
    /// Referenced symbol or member name as written in source (for example, `"$email"`,
    /// `"sprintf"`, `"findByEmail"`, or `"STATUS_OPEN"`).
    pub name: String,
    /// Source text of the object or class expression before `->`, `?->`, or `::` (for example,
    /// `"$this"`, `"$repo"`, or `"Order"`), or `None` for bare variables, functions, and
    /// constants.
    pub receiver: Option<String>,
    /// Span of the referenced identifier or variable.
    pub span: SpanRecord,
    /// Fully qualified enclosing declaration (for example, `"App\\AuthService::login"`), or
    /// `None` at file/namespace top level.
    pub context: Option<String>,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl ReferenceRecord {
    /// Attaches a project-relative `file` path to this record.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// One parameter in a method signature recorded on a [`SourceFactRecord`].
#[derive(Clone, Debug, Serialize)]
pub struct SignatureParameterRecord {
    /// Parameter variable name including the leading `$` (for example, `"$orderId"`).
    pub name: String,
    /// Span covering the full parameter declaration.
    pub span: SpanRecord,
    /// PHP type declaration as written in source (for example, `"?string"` or `"int|string"`),
    /// or `None` when untyped.
    pub type_hint: Option<String>,
    /// `true` if declared with `...` (variadic parameter).
    pub variadic: bool,
    /// `true` if declared with `&` (passed by reference).
    pub by_reference: bool,
    /// `true` if the parameter has a default value expression.
    pub has_default: bool,
}

/// A PHP attribute record or [`SourceFactPolicy`](crate::SourceFactPolicy)-classified structural
/// fact.
///
/// Plain PHP `#[Attribute]` usages are always recorded with `kind == "attribute"`. Additional
/// kinds (`"inject_property"`, `"validate_parameter"`, `"executable_signature"`, and
/// `"dispatchable_verb_signature"`) are emitted when configured on
/// [`SourceFactPolicy`](crate::SourceFactPolicy).
#[derive(Clone, Debug, Serialize)]
pub struct SourceFactRecord {
    /// Fact kind: `"attribute"`, `"inject_property"`, `"validate_parameter"`,
    /// `"executable_signature"`, or `"dispatchable_verb_signature"`.
    pub kind: &'static str,
    /// Attribute name (for attribute/injection/validation facts) or method name (for signature
    /// facts).
    pub name: String,
    /// Source span of the attribute or method identifier.
    pub span: SpanRecord,
    /// Kind of PHP symbol the fact attaches to: `"class"`, `"interface"`, `"trait"`, `"enum"`,
    /// `"function"`, `"method"`, `"property"`, or `"parameter"`.
    pub target_kind: &'static str,
    /// Fully qualified name of the target symbol (for example, `"App\\OrdersHandler::$orders"` or
    /// `"App\\OrdersHandler::handleRequest"`).
    pub target_name: String,
    /// Fully qualified declaring class, interface, trait, or enum when the target is a member or
    /// method parameter.
    pub declaring_type: Option<String>,
    /// Parameter variable name (including `$`) when `target_kind == "parameter"`.
    pub parameter: Option<String>,
    /// Property variable name (including `$`) for `"inject_property"` facts.
    pub property: Option<String>,
    /// PHP type declaration as written in source for parameter and property facts.
    pub type_hint: Option<String>,
    /// Return type declaration as written in source for method signature facts.
    pub return_type: Option<String>,
    /// Parameter list for `"executable_signature"` and `"dispatchable_verb_signature"` facts.
    pub parameters: Vec<SignatureParameterRecord>,
    /// Primary visibility modifier (`"public"`, `"protected"`, or `"private"`) for property
    /// facts.
    pub visibility: Option<&'static str>,
    /// Property read visibility (defaults to `"public"` when only asymmetric write visibility is
    /// written).
    pub read_visibility: Option<&'static str>,
    /// Asymmetric property write visibility (`"public(set)"`, `"protected(set)"`, or
    /// `"private(set)"`), when present.
    pub write_visibility: Option<&'static str>,
    /// Whether the target property has the `static` modifier (populated on `"inject_property"`).
    pub is_static: Option<bool>,
    /// Whether the target property has the `readonly` modifier (populated on
    /// `"inject_property"`).
    pub is_readonly: Option<bool>,
    /// Property declaration form (`"plain"` or `"hooked"`) on `"inject_property"` facts.
    pub property_shape: Option<&'static str>,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    pub file: Option<String>,
}

impl SourceFactRecord {
    /// Attaches a project-relative `file` path to this record.
    pub fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// The complete parsed result returned by [`SourceEngine::parse`](crate::SourceEngine::parse) and
/// [`SourceEngine::parse_file`](crate::SourceEngine::parse_file).
#[derive(Debug, Serialize)]
pub struct ParsePayload {
    /// Schema version and BLAKE3 fingerprint of the parsed source bytes.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful parse payload (even when PHP syntax errors were found).
    pub ok: bool,
    /// Logical file metadata for the parsed PHP input.
    pub file: SourceFileRecord,
    /// `true` if Mago reported any lexer or syntax errors.
    pub has_errors: bool,
    /// Deduplicated lexer and parser errors found in the source.
    pub errors: Vec<ParseErrorRecord>,
    /// All lexer tokens in source order.
    pub tokens: Vec<TokenRecord>,
    /// All declarations found in the source.
    pub declarations: Vec<DeclarationRecord>,
    /// All classes, interfaces, traits, and enums found in the source.
    pub types: Vec<TypeRecord>,
    /// All structural syntax nodes collected from the source.
    pub nodes: Vec<CodeNodeRecord>,
    /// All syntactic symbol references collected from the source.
    pub references: Vec<ReferenceRecord>,
    /// All PHP attribute records and [`SourceFactPolicy`](crate::SourceFactPolicy) facts.
    pub source_facts: Vec<SourceFactRecord>,
}

/// JSON error envelope returned by [`JsonSourceAdapter`](crate::JsonSourceAdapter),
/// [`dispatch_query_json`](crate::dispatch_query_json), and [`error_json`](crate::error_json).
#[derive(Debug, Serialize)]
pub struct ErrorPayload {
    /// Schema version and error placeholder metadata.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `false` for error envelopes.
    pub ok: bool,
    /// Human-readable description of what failed.
    pub message: String,
}

/// High-level summary of an indexed project snapshot, returned by `ProjectIndex::summary` and
/// `SourceEngine::index_project`.
#[derive(Debug, Serialize)]
pub struct ProjectIndexPayload {
    /// Schema version, project generation, and snapshot fingerprint.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful summary payload.
    pub ok: bool,
    /// Canonical project root directory path.
    pub root: String,
    /// Project-relative path and BLAKE3 hash for every indexed PHP file.
    pub file_identities: Vec<SourceFileIdentityRecord>,
    /// File metadata for every indexed PHP file.
    pub files: Vec<SourceFileRecord>,
    /// Total number of indexed PHP files.
    pub file_count: usize,
    /// Total number of indexed declarations.
    pub declaration_count: usize,
    /// Total number of indexed classes, interfaces, traits, and enums.
    pub type_count: usize,
    /// Total number of indexed lexer tokens.
    pub token_count: usize,
    /// Total number of indexed syntax nodes.
    pub node_count: usize,
    /// Total number of indexed syntactic symbol references.
    pub reference_count: usize,
    /// Total number of indexed attributes and source facts.
    pub source_fact_count: usize,
    /// Parser, lexer, and per-file read errors recorded across the project.
    pub errors: Vec<ParseErrorRecord>,
}

/// Result payload returned by declaration queries against a project snapshot.
#[derive(Debug, Serialize)]
pub struct DeclarationQueryPayload {
    /// Schema version, project generation, and snapshot fingerprint.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful query payload.
    pub ok: bool,
    /// Canonical project root directory path.
    pub root: String,
    /// Declarations matching the query.
    pub declarations: Vec<DeclarationRecord>,
    /// Parser, lexer, and per-file read errors recorded in the snapshot.
    pub errors: Vec<ParseErrorRecord>,
}

/// Result payload returned by type queries against a project snapshot.
#[derive(Debug, Serialize)]
pub struct TypeQueryPayload {
    /// Schema version, project generation, and snapshot fingerprint.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful query payload.
    pub ok: bool,
    /// Canonical project root directory path.
    pub root: String,
    /// Classes, interfaces, traits, and enums matching the query.
    pub types: Vec<TypeRecord>,
    /// Non-fatal warnings emitted when `types` is empty and a relationship filter named a type
    /// that was not indexed.
    pub warnings: Vec<TypeQueryWarningRecord>,
    /// Parser, lexer, and per-file read errors recorded in the snapshot.
    pub errors: Vec<ParseErrorRecord>,
}

/// Warning emitted in [`TypeQueryPayload::warnings`] when a query returns no matches and a
/// relationship filter (`extends`, `implements`, `trait`, or `attribute`) refers to a type not
/// present in the index (for example, a vendor interface when `include_vendor` is `false`).
#[derive(Debug, Serialize)]
pub struct TypeQueryWarningRecord {
    /// Machine-readable warning code (currently `"type_target_not_indexed"`).
    pub code: &'static str,
    /// Human-readable warning message explaining which target was missing.
    pub message: String,
    /// Query filter that named the unindexed type (`"extends"`, `"implements"`, `"trait"`, or
    /// `"attribute"`).
    pub filter: &'static str,
    /// The missing fully qualified type name from the query.
    pub target: String,
}

/// Result payload returned by lexer-token queries against a project snapshot.
#[derive(Debug, Serialize)]
pub struct TokenQueryPayload {
    /// Schema version, project generation, and snapshot fingerprint.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful query payload.
    pub ok: bool,
    /// Canonical project root directory path.
    pub root: String,
    /// Lexer tokens matching the query.
    pub tokens: Vec<TokenRecord>,
    /// Parser, lexer, and per-file read errors recorded in the snapshot.
    pub errors: Vec<ParseErrorRecord>,
}

/// Result payload returned by syntax-node queries against a project snapshot.
#[derive(Debug, Serialize)]
pub struct NodeQueryPayload {
    /// Schema version, project generation, and snapshot fingerprint.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful query payload.
    pub ok: bool,
    /// Canonical project root directory path.
    pub root: String,
    /// Syntax nodes matching the query.
    pub nodes: Vec<CodeNodeRecord>,
    /// Parser, lexer, and per-file read errors recorded in the snapshot.
    pub errors: Vec<ParseErrorRecord>,
}

/// Result payload returned by symbol-reference queries against a project snapshot.
#[derive(Debug, Serialize)]
pub struct ReferenceQueryPayload {
    /// Schema version, project generation, and snapshot fingerprint.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful query payload.
    pub ok: bool,
    /// Canonical project root directory path.
    pub root: String,
    /// Syntactic symbol references matching the query.
    pub references: Vec<ReferenceRecord>,
    /// Parser, lexer, and per-file read errors recorded in the snapshot.
    pub errors: Vec<ParseErrorRecord>,
}

/// Result payload returned by source-fact queries against a project snapshot.
#[derive(Debug, Serialize)]
pub struct SourceFactQueryPayload {
    /// Schema version, project generation, and snapshot fingerprint.
    #[serde(flatten)]
    pub meta: SourceMetadata,
    /// Always `true` on a successful query payload.
    pub ok: bool,
    /// Canonical project root directory path.
    pub root: String,
    /// Attribute records and custom source facts matching the query.
    pub source_facts: Vec<SourceFactRecord>,
    /// Parser, lexer, and per-file read errors recorded in the snapshot.
    pub errors: Vec<ParseErrorRecord>,
}
