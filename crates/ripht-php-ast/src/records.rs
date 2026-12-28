//! Structured records, spans, and payloads returned from PHP parsing and indexing.

use serde::{Deserialize, Serialize};

/// Current version of the JSON/record schema returned in [`SourceMetadata::schema_version`].
pub const SOURCE_SCHEMA_VERSION: u32 = 2;

/// Schema version, project revision, and content hash included in every parse and query payload.
#[derive(Clone, Debug, Serialize)]
pub struct SourceMetadata {
    /// Payload schema version (currently `2`).
    pub schema_version: u32,
    /// Revision of the project index, or `None` for single-source/single-file parses.
    pub revision: Option<u64>,
    /// BLAKE3 fingerprint of the parsed source bytes (or the whole project snapshot and policy).
    pub fingerprint: String,
}

impl SourceMetadata {
    /// Creates metadata for a single-source or single-file parse (`revision: None`).
    pub(crate) fn source(fingerprint: String) -> Self {
        Self {
            schema_version: SOURCE_SCHEMA_VERSION,
            revision: None,
            fingerprint,
        }
    }

    /// Creates metadata for an indexed project snapshot at `revision`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn project(revision: u64, fingerprint: String) -> Self {
        Self {
            schema_version: SOURCE_SCHEMA_VERSION,
            revision: Some(revision),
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_file(mut self, file: &str) -> Self {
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// Whether project indexing and scanning include `vendor/`.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum VendorScope {
    /// Skip `vendor/` directories (default).
    #[default]
    Exclude,
    /// Include `vendor/` directories.
    Include,
}

impl VendorScope {
    /// Returns `true` when `vendor/` directories are included.
    pub const fn includes_vendor(self) -> bool {
        matches!(self, Self::Include)
    }
}

/// Kind of PHP type declaration.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TypeKind {
    /// A `class` declaration (`"class"`).
    Class,
    /// An `interface` declaration (`"interface"`).
    Interface,
    /// A `trait` declaration (`"trait"`).
    Trait,
    /// An `enum` declaration (`"enum"`).
    Enum,
}

impl TypeKind {
    /// Returns the JSON spelling for this type kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Enum => "enum",
        }
    }

    pub(crate) const fn declaration(self) -> DeclarationKind {
        match self {
            Self::Class => DeclarationKind::Class,
            Self::Interface => DeclarationKind::Interface,
            Self::Trait => DeclarationKind::Trait,
            Self::Enum => DeclarationKind::Enum,
        }
    }

    pub(crate) const fn node(self) -> CodeNodeKind {
        match self {
            Self::Class => CodeNodeKind::Class,
            Self::Interface => CodeNodeKind::Interface,
            Self::Trait => CodeNodeKind::Trait,
            Self::Enum => CodeNodeKind::Enum,
        }
    }

    pub(crate) const fn fact_target(self) -> TargetKind {
        match self {
            Self::Class => TargetKind::Class,
            Self::Interface => TargetKind::Interface,
            Self::Trait => TargetKind::Trait,
            Self::Enum => TargetKind::Enum,
        }
    }
}

/// Kind of structural PHP syntax node.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodeNodeKind {
    /// A `class` declaration.
    Class,
    /// An `interface` declaration.
    Interface,
    /// A `trait` declaration.
    Trait,
    /// An `enum` declaration.
    Enum,
    /// A standalone `function` declaration.
    Function,
    /// A method declaration.
    Method,
    /// A function call expression.
    FunctionCall,
    /// A method call expression (`->`).
    MethodCall,
    /// A null-safe method call expression (`?->`).
    NullSafeMethodCall,
    /// A static method call expression (`::`).
    StaticMethodCall,
    /// A property access expression (`->`).
    PropertyAccess,
    /// A null-safe property access expression (`?->`).
    NullSafePropertyAccess,
    /// A static property access expression (`Counter::$total`).
    StaticPropertyAccess,
    /// A class constant access expression (`::`).
    ClassConstantAccess,
}

impl CodeNodeKind {
    /// Returns the JSON spelling for this syntax node kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Enum => "enum",
            Self::Function => "function",
            Self::Method => "method",
            Self::FunctionCall => "function-call",
            Self::MethodCall => "method-call",
            Self::NullSafeMethodCall => "null-safe-method-call",
            Self::StaticMethodCall => "static-method-call",
            Self::PropertyAccess => "property-access",
            Self::NullSafePropertyAccess => "null-safe-property-access",
            Self::StaticPropertyAccess => "static-property-access",
            Self::ClassConstantAccess => "class-constant-access",
        }
    }
}

/// Kind of syntactic PHP symbol reference.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReferenceKind {
    /// A variable reference (`$name`).
    Variable,
    /// A function that is called or made into a callable, as in `strlen(...)`.
    Function,
    /// A method that is called (`->` or `?->`) or made into a callable, as in `$this->show(...)`.
    Method,
    /// A static method that is called (`::`) or made into a callable, as in `Router::get(...)`.
    StaticMethod,
    /// A constant access reference.
    Constant,
    /// A property access reference (`->`, `?->` or `::$`).
    Property,
    /// A class constant access reference (`::`).
    ClassConstant,
}

impl ReferenceKind {
    /// Returns the JSON spelling for this reference kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Variable => "variable",
            Self::Function => "function",
            Self::Method => "method",
            Self::StaticMethod => "static-method",
            Self::Constant => "constant",
            Self::Property => "property",
            Self::ClassConstant => "class-constant",
        }
    }
}

/// Kind of attribute or convention fact recorded in [`SourceFactRecord`].
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceFactKind {
    /// A plain PHP `#[Attribute]` usage.
    Attribute,
    /// A property marked for injection.
    InjectProperty,
    /// A parameter marked for validation.
    ValidateParameter,
    /// A configured executable method signature.
    ExecutableSignature,
    /// A configured dispatchable verb method signature.
    DispatchableVerbSignature,
}

impl SourceFactKind {
    /// Returns the JSON spelling for this fact kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attribute => "attribute",
            Self::InjectProperty => "inject_property",
            Self::ValidateParameter => "validate_parameter",
            Self::ExecutableSignature => "executable_signature",
            Self::DispatchableVerbSignature => "dispatchable_verb_signature",
        }
    }
}

/// Kind of PHP symbol a [`SourceFactRecord`] attaches to.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    /// A `class` declaration.
    Class,
    /// An `interface` declaration.
    Interface,
    /// A `trait` declaration.
    Trait,
    /// An `enum` declaration.
    Enum,
    /// A standalone `function` declaration.
    Function,
    /// A method declaration.
    Method,
    /// A property declaration.
    Property,
    /// A parameter declaration.
    Parameter,
}

impl TargetKind {
    /// Returns the JSON spelling for this target kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Enum => "enum",
            Self::Function => "function",
            Self::Method => "method",
            Self::Property => "property",
            Self::Parameter => "parameter",
        }
    }
}

/// Primary PHP visibility modifier for a property.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    /// `public`.
    Public,
    /// `protected`.
    Protected,
    /// `private`.
    Private,
}

impl Visibility {
    /// Returns the PHP keyword spelling for this visibility.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Protected => "protected",
            Self::Private => "private",
        }
    }
}

/// Asymmetric PHP property write visibility modifier.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum WriteVisibility {
    /// `public(set)`.
    #[serde(rename = "public(set)")]
    PublicSet,
    /// `protected(set)`.
    #[serde(rename = "protected(set)")]
    ProtectedSet,
    /// `private(set)`.
    #[serde(rename = "private(set)")]
    PrivateSet,
}

impl WriteVisibility {
    /// Returns the PHP modifier spelling for this write visibility.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PublicSet => "public(set)",
            Self::ProtectedSet => "protected(set)",
            Self::PrivateSet => "private(set)",
        }
    }
}

/// Declaration form of a PHP property on an `inject_property` fact.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PropertyShape {
    /// Plain property without hooks.
    Plain,
    /// Property declaring get/set hooks.
    Hooked,
}

impl PropertyShape {
    /// Returns the JSON spelling for this property shape.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Hooked => "hooked",
        }
    }
}

/// Identifies the PHP construct represented by a [`DeclarationRecord`].
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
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
    /// A property declared inside a class, interface, trait, or enum, or by a constructor
    /// parameter with a modifier or a hook (`"property"`).
    Property,
    /// A `case` of an enum (`"enum-case"`).
    EnumCase,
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
            Self::EnumCase => "enum-case",
        }
    }
}

impl std::fmt::Display for DeclarationKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A declared PHP class, interface, trait, enum, function, constant, method, property, or enum
/// case, at any depth in the file.
///
/// An anonymous class has the name PHP gives it: `App\Base@anonymous` after the class it extends
/// or the first interface it implements, and `class@anonymous` without either. Several of them can
/// share a name, so tell them apart by `span`.
#[derive(Clone, Debug, Serialize)]
pub struct DeclarationRecord {
    /// Declaration kind (for example, [`DeclarationKind::Class`] or [`DeclarationKind::Method`]).
    pub kind: DeclarationKind,
    /// Short name as declared (for example, `"Greeter"`, `"greet"`, or `"$count"`).
    pub name: String,
    /// Enclosing namespace without a leading `\`, or `None` in the global namespace.
    pub namespace: Option<String>,
    /// Fully qualified enclosing type for methods, properties, class constants, and enum cases (for
    /// example, `"App\\Greeter"`), or `None` for every other declaration.
    pub declaring_type: Option<String>,
    /// Fully qualified name without a leading `\` (for example, `"App\\Greeter"` or
    /// `"App\\Greeter::greet"`).
    pub fqn: String,
    /// Span covering the full declaration.
    pub span: SpanRecord,
    /// Span covering only the declared identifier (or property variable), or the `class` keyword of
    /// an anonymous class.
    pub name_span: SpanRecord,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl DeclarationRecord {
    /// Attaches a project-relative `file` path to this record.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_file(mut self, file: &str) -> Self {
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
    /// Type kind ([`TypeKind::Class`], [`TypeKind::Interface`], [`TypeKind::Trait`], or [`TypeKind::Enum`]).
    pub kind: TypeKind,
    /// Short type name (for example, `"OrderService"`).
    pub name: String,
    /// Enclosing namespace without a leading `\`, or `None` in the global namespace.
    pub namespace: Option<String>,
    /// Fully qualified type name without a leading `\` (for example, `"App\\OrderService"`).
    pub fqn: String,
    /// Span covering the full type declaration.
    pub span: SpanRecord,
    /// Span covering only the type's identifier, or the `class` keyword of an anonymous class.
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
    /// Names of properties declared directly on this type, promoted constructor parameters
    /// included (with the leading `$`, such as `"$id"`).
    pub properties: Vec<String>,
    /// Names of class constants declared directly on this type, plus enum case names for enums.
    pub constants: Vec<String>,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl TypeRecord {
    /// Attaches a project-relative `file` path to this record.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_file(mut self, file: &str) -> Self {
        self.file = Some(file.to_string());
        self
    }
}

/// A structural PHP syntax node collected for declarations, calls, and member accesses.
#[derive(Clone, Debug, Serialize)]
pub struct CodeNodeRecord {
    /// Syntax node kind.
    pub kind: CodeNodeKind,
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_file(mut self, file: &str) -> Self {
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
    /// Reference kind.
    pub kind: ReferenceKind,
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_file(mut self, file: &str) -> Self {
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
    pub kind: SourceFactKind,
    /// Fully qualified attribute name without a leading `\` (for attribute/injection/validation
    /// facts) or method name (for signature facts).
    pub name: String,
    /// Source span of the attribute or method identifier.
    pub span: SpanRecord,
    /// Kind of PHP symbol the fact attaches to: `"class"`, `"interface"`, `"trait"`, `"enum"`,
    /// `"function"`, `"method"`, `"property"`, or `"parameter"`.
    pub target_kind: TargetKind,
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
    pub visibility: Option<Visibility>,
    /// Property read visibility (defaults to `"public"` when only asymmetric write visibility is
    /// written).
    pub read_visibility: Option<Visibility>,
    /// Asymmetric property write visibility (`"public(set)"`, `"protected(set)"`, or
    /// `"private(set)"`), when present.
    pub write_visibility: Option<WriteVisibility>,
    /// Whether the target property has the `static` modifier (populated on `"inject_property"`).
    pub is_static: Option<bool>,
    /// Whether the target property has the `readonly` modifier (populated on
    /// `"inject_property"`).
    pub is_readonly: Option<bool>,
    /// Property declaration form (`"plain"` or `"hooked"`) on `"inject_property"` facts.
    pub property_shape: Option<PropertyShape>,
    /// Project-relative file path when the record came from a project index; `None` for
    /// single-source parses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl SourceFactRecord {
    /// Attaches a project-relative `file` path to this record.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_file(mut self, file: &str) -> Self {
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

/// The JSON [`JsonSourceAdapter`](crate::JsonSourceAdapter) returns for a failed request.
#[derive(Debug, Serialize)]
pub(crate) struct ErrorPayload {
    #[serde(flatten)]
    pub(crate) meta: SourceMetadata,
    pub(crate) ok: bool,
    pub(crate) message: String,
}

/// High-level summary of an indexed project snapshot, returned by `ProjectIndex::summary` and
/// `SourceEngine::project_summary`.
#[derive(Debug, Serialize)]
pub struct ProjectIndexPayload {
    /// Schema version, project revision, and snapshot fingerprint.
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
    /// Schema version, project revision, and snapshot fingerprint.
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
    /// Schema version, project revision, and snapshot fingerprint.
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

/// Relationship filter named in a [`TypeQueryWarningRecord`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeQueryFilter {
    /// Filter matching types extending a named parent class or interface.
    Extends,
    /// Filter matching types implementing a named interface.
    Implements,
    /// Filter matching types using a named trait.
    Trait,
    /// Filter matching types carrying a named attribute.
    Attribute,
}

impl TypeQueryFilter {
    /// Returns the wire string for this filter.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Extends => "extends",
            Self::Implements => "implements",
            Self::Trait => "trait",
            Self::Attribute => "attribute",
        }
    }
}

/// Warning emitted in [`TypeQueryPayload::warnings`] when a query returns no matches and a
/// relationship filter (`extends`, `implements`, `trait`, or `attribute`) refers to a type not
/// present in the index (for example, a vendor interface when [`VendorScope::Exclude`] is used).
#[derive(Debug, Serialize)]
pub struct TypeQueryWarningRecord {
    /// Machine-readable warning code (currently `"type_target_not_indexed"`).
    pub code: &'static str,
    /// Human-readable warning message explaining which target was missing.
    pub message: String,
    /// Query filter that named the unindexed type.
    pub filter: TypeQueryFilter,
    /// The missing fully qualified type name from the query.
    pub target: String,
}

/// Result payload returned by lexer-token queries against a project snapshot.
#[derive(Debug, Serialize)]
pub struct TokenQueryPayload {
    /// Schema version, project revision, and snapshot fingerprint.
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
    /// Schema version, project revision, and snapshot fingerprint.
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
    /// Schema version, project revision, and snapshot fingerprint.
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
    /// Schema version, project revision, and snapshot fingerprint.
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
