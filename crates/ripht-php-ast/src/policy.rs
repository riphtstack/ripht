//! Rules controlling which project files are indexed and which structural facts are extracted.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path};

use crate::names::short_name;
use crate::records::VendorScope;

/// Controls which PHP files and directories are visited during project indexing.
///
/// Project traversal uses these explicit rules instead of reading `.gitignore`, so indexing
/// behaves consistently whether or not a directory is a Git repository.
///
/// [`ProjectSourcePolicy::common()`] (also [`Default`]) indexes `.php` files and skips hidden
/// entries, dependencies, and the build and cache directories below the project root.
///
/// # Example
///
/// ```rust
/// use std::path::Path;
/// use ripht_php_ast::{ProjectSourcePolicy, VendorScope};
///
/// let policy = ProjectSourcePolicy::common()
///     .including_extension("phtml")
///     .ignoring("fixtures");
///
/// assert!(policy.includes_source_file(Path::new("src/App.php"), VendorScope::Exclude));
/// assert!(policy.includes_source_file(Path::new("views/home.phtml"), VendorScope::Exclude));
/// assert!(!policy.includes_source_file(Path::new("tests/fixtures/Sample.php"), VendorScope::Exclude));
///
/// // By default, `vendor/` follows the `VendorScope` passed to `index()`.
/// assert!(!policy.includes_source_file(Path::new("vendor/pkg/Lib.php"), VendorScope::Exclude));
/// assert!(policy.includes_source_file(Path::new("vendor/pkg/Lib.php"), VendorScope::Include));
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectSourcePolicy {
    extensions: BTreeSet<OsString>,
    include_hidden: bool,
    ignored_components: BTreeSet<OsString>,
    ignored_below_root: BTreeSet<OsString>,
    vendor_override: Option<VendorScope>,
}

impl ProjectSourcePolicy {
    /// Creates an empty policy with no file extensions and no ignored directory names.
    ///
    /// Add at least one extension with [`including_extension`](Self::including_extension) before
    /// indexing, otherwise no source files will match.
    pub fn empty() -> Self {
        Self {
            extensions: BTreeSet::new(),
            include_hidden: false,
            ignored_components: BTreeSet::new(),
            ignored_below_root: BTreeSet::new(),
            vendor_override: None,
        }
    }

    /// Creates the default policy for typical PHP projects.
    ///
    /// Includes `.php` files and skips:
    ///
    /// - `vendor`, `node_modules`, and `__pycache__` at any depth
    /// - `build`, `cache`, `coverage`, `dist`, `storage`, `target`, `tmp`, and `var` directly
    ///   below the project root, so `src/cache/Store.php` is indexed
    /// - every file and directory whose name starts with a dot
    ///
    /// Index a skipped name with [`including`](Self::including) and skip more with
    /// [`ignoring`](Self::ignoring). Unless one of them names `vendor`, the [`VendorScope`] passed
    /// to an indexing call decides whether it is skipped.
    pub fn common() -> Self {
        Self {
            extensions: [OsString::from("php")].into_iter().collect(),
            include_hidden: false,
            ignored_components: IGNORED.iter().map(OsString::from).collect(),
            ignored_below_root: IGNORED_BELOW_ROOT.iter().map(OsString::from).collect(),
            vendor_override: None,
        }
    }

    /// Adds a file extension (without a leading dot, such as `"php"` or `"phtml"`) to the set of
    /// indexed PHP source files.
    pub fn including_extension(mut self, extension: impl Into<OsString>) -> Self {
        self.extensions.insert(extension.into());
        self
    }

    /// Removes a file extension from the set of indexed PHP source files.
    pub fn excluding_extension(mut self, extension: impl AsRef<OsStr>) -> Self {
        self.extensions.remove(extension.as_ref());
        self
    }

    /// Allows traversal into dot-prefixed hidden files and directories unless their name is
    /// explicitly listed in the ignored set. [`common`](Self::common) lists `.git`, `.cache`,
    /// `.tmp`, `.phpunit.cache`, `.phpstan.cache`, `.phpstan-cache`, `.idea`, `.vscode`, `.fleet`,
    /// `.next`, `.nuxt`, and `.svelte-kit`, so each of them also needs
    /// [`including`](Self::including).
    pub fn including_hidden_entries(mut self) -> Self {
        self.include_hidden = true;
        self
    }

    /// Skips any file or directory whose path component exactly equals `component`, at any depth
    /// below the project root.
    ///
    /// Passing `"vendor"` forces `vendor/` to be skipped even when a query passes
    /// [`VendorScope::Include`]. If both `ignoring("vendor")` and `including("vendor")` are
    /// called, the last call wins.
    pub fn ignoring(mut self, component: impl Into<OsString>) -> Self {
        let component = component.into();
        if component == OsStr::new("vendor") {
            self.vendor_override = Some(VendorScope::Exclude);
        }
        self.ignored_components.insert(component);
        self
    }

    /// Indexes files and directories named `component` that the policy would skip.
    ///
    /// Passing `"vendor"` forces `vendor/` to be included even when a query passes
    /// [`VendorScope::Exclude`]. If both `ignoring("vendor")` and `including("vendor")` are
    /// called, the last call wins.
    pub fn including(mut self, component: impl AsRef<OsStr>) -> Self {
        if component.as_ref() == OsStr::new("vendor") {
            self.vendor_override = Some(VendorScope::Include);
        }
        self.ignored_components.remove(component.as_ref());
        self.ignored_below_root.remove(component.as_ref());
        self
    }

    /// Returns `true` if `relative` is a safe relative directory path that this policy allows
    /// indexing to enter.
    ///
    /// Returns `false` if any component is ignored, hidden (when hidden entries are excluded), or
    /// non-relative (`..` or a root prefix).
    pub fn includes_directory(&self, relative: &Path, vendor_scope: VendorScope) -> bool {
        self.includes_path(relative, vendor_scope)
    }

    /// Returns `true` if `relative` has a recognized source extension and every path component is
    /// permitted by this policy.
    pub fn includes_source_file(&self, relative: &Path, vendor_scope: VendorScope) -> bool {
        relative
            .extension()
            .is_some_and(|extension| self.extensions.contains(extension))
            && self.includes_path(relative, vendor_scope)
    }

    fn includes_component(&self, component: &OsStr, vendor_scope: VendorScope) -> bool {
        if component == OsStr::new("vendor") {
            return self
                .vendor_override
                .unwrap_or(vendor_scope)
                .includes_vendor();
        }

        (self.include_hidden || !component.as_encoded_bytes().starts_with(b"."))
            && !self.ignored_components.contains(component)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn fingerprint(&self) -> String {
        let mut hasher = blake3::Hasher::new();

        hasher.update(b"extensions\0");
        for extension in &self.extensions {
            hasher.update(extension.as_encoded_bytes());
            hasher.update(&[0]);
        }

        hasher.update(b"include-hidden\0");
        hasher.update(&[u8::from(self.include_hidden)]);
        hasher.update(b"ignored-components\0");
        for component in &self.ignored_components {
            hasher.update(component.as_encoded_bytes());
            hasher.update(&[0]);
        }
        hasher.update(b"ignored-below-root\0");
        for component in &self.ignored_below_root {
            hasher.update(component.as_encoded_bytes());
            hasher.update(&[0]);
        }
        if let Some(vendor_scope) = self.vendor_override {
            hasher.update(b"vendor-override\0");
            hasher.update(&[u8::from(vendor_scope.includes_vendor())]);
        }

        hasher.finalize().to_hex().to_string()
    }

    fn includes_path(&self, relative: &Path, vendor_scope: VendorScope) -> bool {
        let mut below_root = true;

        relative.components().all(|component| match component {
            Component::CurDir => true,
            Component::Normal(component) => {
                let ignored = below_root && self.ignored_below_root.contains(component);
                below_root = false;

                !ignored && self.includes_component(component, vendor_scope)
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => false,
        })
    }
}

impl Default for ProjectSourcePolicy {
    fn default() -> Self {
        Self::common()
    }
}

/// Caller-defined conventions for extracting extra [`SourceFactRecord`](crate::SourceFactRecord)
/// entries from PHP attributes, methods, and dispatch tables.
///
/// By default (`SourceFactPolicy::default()`), every PHP `#[Attribute]` on classes, interfaces,
/// traits, enums, functions, methods, properties, and parameters is recorded with
/// `kind == "attribute"`. Configure a `SourceFactPolicy` on
/// [`SourceEngineBuilder::fact_policy`](crate::SourceEngineBuilder::fact_policy) when your tool
/// also wants Ripht to classify specific attributes or entrypoint signatures during parsing.
///
/// Name an attribute or interface in full, as in `App\Attributes\Inject`, to match that one
/// however a file imports it. A name without a `\`, as in `Inject`, matches it in every namespace.
/// Letter case doesn't matter, as in PHP. Write `\Inject` for a class outside any namespace.
///
/// # Example
///
/// ```rust
/// use ripht_php_ast::{SourceEngine, SourceFactKind, SourceFactPolicy};
///
/// let policy = SourceFactPolicy::default()
///     .injection_attribute("Inject")
///     .executable_method("handleRequest");
///
/// let engine = SourceEngine::builder().fact_policy(policy).build()?;
/// let parsed = engine.parse(
///     br#"<?php
/// namespace App;
///
/// final class OrdersHandler {
///     #[Inject]
///     private OrderRepo $orders;
///
///     public function handleRequest(int $orderId): array {
///         return [];
///     }
/// }
/// "#,
///     Some("src/OrdersHandler.php"),
/// );
///
/// assert!(parsed.source_facts.iter().any(|fact| {
///     fact.kind == SourceFactKind::InjectProperty && fact.property.as_deref() == Some("$orders")
/// }));
/// assert!(parsed.source_facts.iter().any(|fact| {
///     fact.kind == SourceFactKind::ExecutableSignature
///         && fact.name == "handleRequest"
///         && fact.return_type.as_deref() == Some("array")
/// }));
/// # Ok::<(), ripht_php_ast::SourceError>(())
/// ```
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SourceFactPolicy {
    injection_attributes: BTreeSet<String>,
    validation_attributes: BTreeSet<String>,
    executable_methods: BTreeSet<String>,
    dispatchable_interfaces: BTreeMap<String, Option<String>>,
    table_class_suffix: Option<String>,
    table_factory_method: Option<String>,
    table_assignment_method: Option<String>,
}

impl SourceFactPolicy {
    /// Marks a PHP attribute (by full or short name) as property dependency injection.
    ///
    /// Properties carrying a matching attribute emit an additional
    /// [`SourceFactRecord`](crate::SourceFactRecord) with `kind == "inject_property"`, including
    /// the property type hint, visibility, `static`/`readonly` modifiers, and shape (`"plain"` or
    /// `"hooked"`).
    pub fn injection_attribute(mut self, name: impl Into<String>) -> Self {
        self.injection_attributes.insert(name.into());
        self
    }

    /// Marks a PHP attribute (by full or short name) as parameter validation metadata.
    ///
    /// Function and method parameters carrying a matching attribute emit an additional
    /// [`SourceFactRecord`](crate::SourceFactRecord) with `kind == "validate_parameter"` and the
    /// parameter name and type hint.
    pub fn validation_attribute(mut self, name: impl Into<String>) -> Self {
        self.validation_attributes.insert(name.into());
        self
    }

    /// Marks a method name (such as `"execute"` or `"handleRequest"`) as an executable
    /// entrypoint.
    ///
    /// Matching methods emit a [`SourceFactRecord`](crate::SourceFactRecord) with
    /// `kind == "executable_signature"` containing the method's parameter list and return type.
    pub fn executable_method(mut self, name: impl Into<String>) -> Self {
        self.executable_methods.insert(name.into());
        self
    }

    /// Marks an interface (by full or short name) as a dispatchable contract whose implementing
    /// classes expose callable verb methods through a dispatch table property.
    ///
    /// Pass `table_property` (without a leading `$`) to name the property holding the dispatch
    /// table on implementing classes. Interfaces extending this interface also contribute their
    /// declared property names as dispatch table properties.
    pub fn dispatchable_interface(
        mut self,
        name: impl Into<String>,
        table_property: Option<String>,
    ) -> Self {
        self.dispatchable_interfaces
            .insert(name.into(), table_property);
        self
    }

    /// Recognizes static factory calls like `DispatchTable::from([...])` when inspecting dispatch
    /// table properties on classes implementing a
    /// [`dispatchable_interface`](Self::dispatchable_interface).
    ///
    /// Matches any static call whose short class name ends with `class_suffix` and whose method
    /// name equals `method`. First-class callable entries (`$this->method(...)`) found in the
    /// factory's array arguments emit `kind == "dispatchable_verb_signature"` facts.
    pub fn table_factory(
        mut self,
        class_suffix: impl Into<String>,
        method: impl Into<String>,
    ) -> Self {
        self.table_class_suffix = Some(class_suffix.into());
        self.table_factory_method = Some(method.into());
        self
    }

    /// Inspects `$this->tableProperty = ...` assignments inside `method` (for example,
    /// `"__construct"`) in addition to PHP 8.4 property hooks when discovering dispatchable verb
    /// methods.
    pub fn table_assignment_method(mut self, method: impl Into<String>) -> Self {
        self.table_assignment_method = Some(method.into());
        self
    }

    pub(crate) fn is_injection_attribute(&self, name: &str) -> bool {
        self.injection_attributes
            .iter()
            .any(|attribute| names_class(attribute, name))
    }

    pub(crate) fn is_validation_attribute(&self, name: &str) -> bool {
        self.validation_attributes
            .iter()
            .any(|attribute| names_class(attribute, name))
    }

    pub(crate) fn is_executable_method(&self, name: &str) -> bool {
        self.executable_methods.contains(name)
    }

    pub(crate) fn dispatch_table_properties(&self, interface: &str) -> impl Iterator<Item = &str> {
        self.dispatchable_interfaces
            .iter()
            .filter(move |(dispatchable, _)| names_class(dispatchable, interface))
            .filter_map(|(_, property)| property.as_deref())
    }

    pub(crate) fn is_dispatchable_interface(&self, interface: &str) -> bool {
        self.dispatchable_interfaces
            .keys()
            .any(|dispatchable| names_class(dispatchable, interface))
    }

    pub(crate) fn is_table_factory(&self, class: &str, method: &str) -> bool {
        self.table_class_suffix
            .as_deref()
            .is_some_and(|suffix| short_name(class).ends_with(suffix))
            && self.table_factory_method.as_deref() == Some(method)
    }

    pub(crate) fn table_assignment_method_name(&self) -> Option<&str> {
        self.table_assignment_method.as_deref()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn fingerprint(&self) -> String {
        let mut hasher = blake3::Hasher::new();

        hasher.update(b"injection-attributes\0");
        update_names(&mut hasher, &self.injection_attributes);
        hasher.update(b"validation-attributes\0");
        update_names(&mut hasher, &self.validation_attributes);
        hasher.update(b"executable-methods\0");
        update_names(&mut hasher, &self.executable_methods);

        hasher.update(b"dispatchable-interfaces\0");
        for (interface, property) in &self.dispatchable_interfaces {
            hasher.update(interface.as_bytes());
            hasher.update(&[0]);
            if let Some(property) = property {
                hasher.update(property.as_bytes());
            }
            hasher.update(&[0]);
        }

        for (label, value) in [
            (
                b"table-class-suffix\0".as_slice(),
                self.table_class_suffix.as_deref(),
            ),
            (
                b"table-factory-method\0".as_slice(),
                self.table_factory_method.as_deref(),
            ),
            (
                b"table-assignment-method\0".as_slice(),
                self.table_assignment_method.as_deref(),
            ),
        ] {
            hasher.update(label);
            if let Some(value) = value {
                hasher.update(value.as_bytes());
            }
            hasher.update(&[0]);
        }

        hasher.finalize().to_hex().to_string()
    }
}

const IGNORED: &[&str] = &[
    "vendor",
    "node_modules",
    "__pycache__",
    ".git",
    ".cache",
    ".tmp",
    ".phpunit.cache",
    ".phpstan.cache",
    ".phpstan-cache",
    ".idea",
    ".vscode",
    ".fleet",
    ".next",
    ".nuxt",
    ".svelte-kit",
];

/// Ordinary names for a namespace folder, as in `src/cache`, so only the ones below the root hold
/// generated files.
const IGNORED_BELOW_ROOT: &[&str] = &[
    "build", "cache", "coverage", "dist", "storage", "target", "tmp", "var",
];

/// Whether a policy that names `configured` means the class with the full name `class`.
fn names_class(configured: &str, class: &str) -> bool {
    match configured.strip_prefix('\\') {
        Some(full_name) => full_name.eq_ignore_ascii_case(class),
        None if configured.contains('\\') => configured.eq_ignore_ascii_case(class),
        None => configured.eq_ignore_ascii_case(short_name(class)),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn update_names(hasher: &mut blake3::Hasher, names: &BTreeSet<String>) {
    for name in names {
        hasher.update(name.as_bytes());
        hasher.update(&[0]);
    }
}
