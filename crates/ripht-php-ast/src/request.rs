//! Query filters and JSON request envelopes for parsing and searching PHP code.

use serde::{Deserialize, Serialize};

use crate::records::{
    CodeNodeKind, DeclarationKind, ReferenceKind, SourceFactKind, TargetKind, TypeKind, VendorScope,
};

/// A JSON command accepted by [`JsonSourceAdapter`](crate::JsonSourceAdapter).
///
/// Serializes with an `"op"` tag in `snake_case` (for example, `{"op": "parse_source", ...}` or
/// `{"op": "query_declarations", ...}`). A field that is not listed here is refused with an error
/// that names it and lists the ones that exist.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceRequest {
    /// Parses PHP source passed inline as UTF-8 text or hex-encoded bytes.
    ParseSource {
        /// UTF-8 PHP source text used when `source_hex` is omitted.
        source: Option<String>,
        /// Raw PHP source encoded as hexadecimal bytes; takes precedence over `source` when set.
        source_hex: Option<String>,
        /// Optional logical file name recorded in the result (defaults to `"ripht://source.php"`).
        name: Option<String>,
    },
    /// Reads and parses a single PHP file from disk.
    ParseFile {
        /// Filesystem path to the PHP file to parse.
        path: String,
    },
    /// Indexes all PHP files under a project root and returns a summary payload.
    IndexProject {
        /// Path to the PHP project root directory.
        root: String,
        /// `"include"` also indexes PHP files under `vendor/`; `"exclude"` is the default.
        #[serde(default)]
        vendor_scope: VendorScope,
        /// Optional external project fingerprint (such as a Composer lock hash) to invalidate
        /// cached indexes when metadata changes.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
    },
    /// Indexes a project and returns declarations matching `query`.
    QueryDeclarations {
        /// Path to the PHP project root directory.
        root: String,
        /// `"include"` also indexes PHP files under `vendor/`; `"exclude"` is the default.
        #[serde(default)]
        vendor_scope: VendorScope,
        /// Optional external project fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to indexed declarations.
        #[serde(default)]
        query: DeclarationQuery,
    },
    /// Indexes a project and returns classes, interfaces, traits, and enums matching `query`.
    QueryTypes {
        /// Path to the PHP project root directory.
        root: String,
        /// `"include"` also indexes PHP files under `vendor/`; `"exclude"` is the default.
        #[serde(default)]
        vendor_scope: VendorScope,
        /// Optional external project fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to indexed PHP types.
        #[serde(default)]
        query: TypeQuery,
    },
    /// Indexes a project and returns lexer tokens matching `query`.
    QueryTokens {
        /// Path to the PHP project root directory.
        root: String,
        /// `"include"` also indexes PHP files under `vendor/`; `"exclude"` is the default.
        #[serde(default)]
        vendor_scope: VendorScope,
        /// Optional external project fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to indexed lexer tokens.
        #[serde(default)]
        query: TokenQuery,
    },
    /// Indexes a project and returns syntax nodes matching `query`.
    QueryNodes {
        /// Path to the PHP project root directory.
        root: String,
        /// `"include"` also indexes PHP files under `vendor/`; `"exclude"` is the default.
        #[serde(default)]
        vendor_scope: VendorScope,
        /// Optional external project fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to indexed syntax nodes.
        #[serde(default)]
        query: NodeQuery,
    },
    /// Indexes a project and returns syntactic symbol references matching `query`.
    QueryReferences {
        /// Path to the PHP project root directory.
        root: String,
        /// `"include"` also indexes PHP files under `vendor/`; `"exclude"` is the default.
        #[serde(default)]
        vendor_scope: VendorScope,
        /// Optional external project fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to indexed symbol references.
        #[serde(default)]
        query: ReferenceQuery,
    },
    /// Indexes a project and returns attributes and custom source facts matching `query`.
    QuerySourceFacts {
        /// Path to the PHP project root directory.
        root: String,
        /// `"include"` also indexes PHP files under `vendor/`; `"exclude"` is the default.
        #[serde(default)]
        vendor_scope: VendorScope,
        /// Optional external project fingerprint for cache invalidation.
        #[serde(default)]
        descriptor_fingerprint: Option<String>,
        /// Filters applied to indexed source facts.
        #[serde(default)]
        query: SourceFactQuery,
    },
}

/// Filters for finding PHP declarations across an indexed project.
///
/// Every `Some(...)` field must match exactly (fields are combined with logical AND). Leaving all
/// fields `None` matches every declaration in the index.
///
/// Valid `kind` values match [`DeclarationKind::as_str`](crate::DeclarationKind::as_str):
/// `"class"`, `"interface"`, `"trait"`, `"enum"`, `"function"`, `"constant"`,
/// `"class-constant"`, `"method"`, `"property"`, and `"enum-case"`.
///
/// # Example
///
/// ```rust
/// # #[cfg(any(target_os = "linux", target_os = "macos"))]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let dir = tempfile::tempdir()?;
/// # std::fs::create_dir_all(dir.path().join("src"))?;
/// # std::fs::write(
/// #     dir.path().join("src/OrderService.php"),
/// #     "<?php\nnamespace App;\nclass OrderService { public function createOrder(): void {} }\n",
/// # )?;
/// # let project_root = dir.path();
/// use ripht_php_ast::{DeclarationKind, DeclarationQuery, SourceEngine, VendorScope};
///
/// let engine = SourceEngine::builder().build();
/// let index = engine.index(project_root, VendorScope::Exclude, None)?;
///
/// let query = DeclarationQuery {
///     kind: Some(DeclarationKind::Method),
///     name: Some("createOrder".to_string()),
///     ..DeclarationQuery::default()
/// };
/// let result = index.query_declarations(&query);
///
/// assert_eq!(result.declarations.len(), 1);
/// assert_eq!(result.declarations[0].fqn, "App\\OrderService::createOrder");
/// assert_eq!(result.declarations[0].file.as_deref(), Some("src/OrderService.php"));
/// # Ok(())
/// # }
/// # #[cfg(not(any(target_os = "linux", target_os = "macos")))]
/// # fn main() {}
/// ```
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeclarationQuery {
    /// Exact declaration kind.
    pub kind: Option<DeclarationKind>,
    /// Exact short name (for example, `"OrderService"`, `"createOrder"`, or `"$total"`).
    pub name: Option<String>,
    /// Exact fully qualified name without a leading `\` (for example,
    /// `"App\\OrderService::createOrder"`).
    pub fqn: Option<String>,
    /// Exact project-relative file path (for example, `"src/OrderService.php"`).
    pub file: Option<String>,
}

/// Filters for finding PHP classes, interfaces, traits, and enums across an indexed project.
///
/// Every `Some(...)` field must match (fields are combined with logical AND). Type names in
/// `fqn`, `extends`, `implements`, `trait_name`, and `attribute` use resolved fully qualified
/// names without a leading `\` (for example, `"App\\Contracts\\Notifier"`).
///
/// - `extends` checks only **direct** parents declared on the type.
/// - `implements` walks `implements` and `extends` chains **transitively** across every type in
///   the index.
///
/// # Example
///
/// ```rust
/// # #[cfg(any(target_os = "linux", target_os = "macos"))]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let dir = tempfile::tempdir()?;
/// # std::fs::create_dir_all(dir.path().join("src"))?;
/// # std::fs::write(
/// #     dir.path().join("src/Contracts.php"),
/// #     "<?php\nnamespace App;\ninterface Notifier {}\ninterface EmailNotifier extends Notifier {}\nfinal class SmtpNotifier implements EmailNotifier {}\n",
/// # )?;
/// # let project_root = dir.path();
/// use ripht_php_ast::{SourceEngine, TypeKind, TypeQuery, VendorScope};
///
/// let engine = SourceEngine::builder().build();
/// let index = engine.index(project_root, VendorScope::Exclude, None)?;
///
/// let query = TypeQuery {
///     kind: Some(TypeKind::Class),
///     is_final: Some(true),
///     implements: Some("App\\Notifier".to_string()),
///     ..TypeQuery::default()
/// };
/// let result = index.query_types(&query);
///
/// assert_eq!(result.types.len(), 1);
/// assert_eq!(result.types[0].fqn, "App\\SmtpNotifier");
/// # Ok(())
/// # }
/// # #[cfg(not(any(target_os = "linux", target_os = "macos")))]
/// # fn main() {}
/// ```
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TypeQuery {
    /// Exact type kind.
    pub kind: Option<TypeKind>,
    /// Exact short type name (for example, `"SmtpNotifier"`).
    pub name: Option<String>,
    /// Exact fully qualified type name without a leading `\` (for example,
    /// `"App\\SmtpNotifier"`).
    pub fqn: Option<String>,
    /// Exact namespace without a leading `\` (for example, `"App\\Mail"`).
    pub namespace: Option<String>,
    /// Exact project-relative file path (for example, `"src/SmtpNotifier.php"`).
    pub file: Option<String>,
    /// Matches types with (`Some(true)`) or without (`Some(false)`) the `abstract` modifier.
    #[serde(rename = "abstract")]
    pub is_abstract: Option<bool>,
    /// Matches types with (`Some(true)`) or without (`Some(false)`) the `final` modifier.
    #[serde(rename = "final")]
    pub is_final: Option<bool>,
    /// Matches types with (`Some(true)`) or without (`Some(false)`) the `readonly` modifier.
    #[serde(rename = "readonly")]
    pub is_readonly: Option<bool>,
    /// Matches types that directly extend this fully qualified parent class or interface. This and
    /// the three filters below ignore letter case, as PHP does for class names.
    pub extends: Option<String>,
    /// Matches types that implement this fully qualified interface directly or transitively
    /// through parent classes or parent interfaces in the index.
    pub implements: Option<String>,
    /// Matches types that directly `use` this fully qualified trait.
    #[serde(rename = "trait")]
    pub trait_name: Option<String>,
    /// Matches types carrying this resolved fully qualified PHP attribute.
    pub attribute: Option<String>,
    /// Matches types declaring a method with this exact name.
    pub method: Option<String>,
    /// Matches types declaring a property with this exact name (including leading `$`, such as
    /// `"$id"`).
    pub property: Option<String>,
    /// Matches types declaring a class constant or enum case with this exact name.
    pub constant: Option<String>,
}

/// Filters for finding PHP lexer tokens across an indexed project.
///
/// Every `Some(...)` field must match exactly.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenQuery {
    /// Exact Mago lexer token kind string (such as `"Variable"` or `"Identifier"`).
    pub kind: Option<String>,
    /// Exact token source text (such as `"$user"` or `"return"`).
    pub text: Option<String>,
    /// Exact project-relative file path.
    pub file: Option<String>,
}

/// Filters for finding structural syntax nodes across an indexed project.
///
/// Every `Some(...)` field must match exactly. Recorded `kind` values include declaration nodes
/// (`"class"`, `"interface"`, `"trait"`, `"enum"`, `"function"`, `"method"`) and call/access
/// nodes (`"function-call"`, `"method-call"`, `"null-safe-method-call"`, `"static-method-call"`,
/// `"property-access"`, `"null-safe-property-access"`, `"static-property-access"`,
/// `"class-constant-access"`).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeQuery {
    /// Exact syntax node kind.
    pub kind: Option<CodeNodeKind>,
    /// Exact identifier name associated with the node (for example, `"findByEmail"`).
    pub name: Option<String>,
    /// Exact project-relative file path.
    pub file: Option<String>,
    /// Exact fully qualified enclosing declaration (for example, `"App\\UserService::register"`).
    pub context: Option<String>,
}

/// Filters for finding syntactic symbol references across an indexed project.
///
/// Every `Some(...)` field must match exactly. References are **syntactic**: they match what was
/// written in source (function name, method name, receiver expression text, and enclosing
/// declaration) without cross-file call resolution or variable type inference.
///
/// Recorded `kind` values are `"variable"`, `"function"`, `"method"` (covers both `->` and
/// `?->`), `"static-method"`, `"constant"`, `"property"` (covers `->`, `?->` and
/// `::$`), and `"class-constant"`. A callable such as `strlen(...)` or `$this->show(...)` counts as
/// a use of its function or method.
///
/// # Example
///
/// ```rust
/// # #[cfg(any(target_os = "linux", target_os = "macos"))]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let dir = tempfile::tempdir()?;
/// # std::fs::create_dir_all(dir.path().join("src"))?;
/// # std::fs::write(
/// #     dir.path().join("src/AuthService.php"),
/// #     "<?php\nnamespace App;\nclass AuthService {\n    public function login(string $email): void {\n        $this->users->findByEmail($email);\n    }\n}\n",
/// # )?;
/// # let project_root = dir.path();
/// use ripht_php_ast::{ReferenceKind, ReferenceQuery, SourceEngine, VendorScope};
///
/// let engine = SourceEngine::builder().build();
/// let index = engine.index(project_root, VendorScope::Exclude, None)?;
///
/// let query = ReferenceQuery {
///     kind: Some(ReferenceKind::Method),
///     name: Some("findByEmail".to_string()),
///     ..ReferenceQuery::default()
/// };
/// let result = index.query_references(&query);
///
/// assert_eq!(result.references.len(), 1);
/// assert_eq!(result.references[0].receiver.as_deref(), Some("$this->users"));
/// assert_eq!(result.references[0].context.as_deref(), Some("App\\AuthService::login"));
/// # Ok(())
/// # }
/// # #[cfg(not(any(target_os = "linux", target_os = "macos")))]
/// # fn main() {}
/// ```
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceQuery {
    /// Exact reference kind.
    pub kind: Option<ReferenceKind>,
    /// Exact referenced name (for example, `"greet"`, `"findByEmail"`, or `"$email"`).
    pub name: Option<String>,
    /// Exact source text of the receiver expression for member accesses and calls (for example,
    /// `"$this"`, `"$this->users"`, or `"Order"`).
    pub receiver: Option<String>,
    /// Exact project-relative file path.
    pub file: Option<String>,
    /// Exact fully qualified enclosing declaration (for example, `"App\\AuthService::login"`).
    pub context: Option<String>,
}

/// Filters for finding PHP attribute records and
/// [`SourceFactPolicy`](crate::SourceFactPolicy)-classified structural facts across an indexed
/// project.
///
/// Every `Some(...)` field must match exactly. Recorded `kind` values are `"attribute"` (always
/// collected) plus `"inject_property"`, `"validate_parameter"`, `"executable_signature"`, and
/// `"dispatchable_verb_signature"` (collected when configured on
/// [`SourceFactPolicy`](crate::SourceFactPolicy)).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceFactQuery {
    /// Exact fact kind.
    pub kind: Option<SourceFactKind>,
    /// Exact fact name (such as the attribute name or method name).
    pub name: Option<String>,
    /// Exact project-relative file path.
    pub file: Option<String>,
    /// Exact kind of PHP symbol the fact attaches to (`"class"`, `"interface"`, `"trait"`,
    /// `"enum"`, `"function"`, `"method"`, `"property"`, or `"parameter"`).
    pub target_kind: Option<TargetKind>,
    /// Exact fully qualified name of the target symbol (for example, `"App\\User::$email"`).
    pub target_name: Option<String>,
    /// Exact fully qualified declaring class, interface, trait, or enum when the fact belongs to
    /// a member.
    pub declaring_type: Option<String>,
}
