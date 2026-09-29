use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path};

/// Caller-defined rules for finding PHP source beneath a project root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectSourcePolicy {
    extensions: BTreeSet<OsString>,
    include_hidden: bool,
    ignored_components: BTreeSet<OsString>,
    vendor_override: Option<bool>,
}

impl ProjectSourcePolicy {
    /// Starts with no recognized source extensions or ignored components.
    pub fn empty() -> Self {
        Self {
            extensions: BTreeSet::new(),
            include_hidden: false,
            ignored_components: BTreeSet::new(),
            vendor_override: None,
        }
    }

    /// Starts with the common generated, dependency, cache, and editor directories.
    pub fn common() -> Self {
        Self {
            extensions: [OsString::from("php")].into_iter().collect(),
            include_hidden: false,
            ignored_components: COMMON_IGNORED.iter().map(OsString::from).collect(),
            vendor_override: None,
        }
    }

    /// Includes files whose final extension exactly matches `extension`.
    pub fn including_extension(mut self, extension: impl Into<OsString>) -> Self {
        self.extensions.insert(extension.into());
        self
    }

    /// Removes an extension from the recognized source set.
    pub fn excluding_extension(mut self, extension: impl AsRef<OsStr>) -> Self {
        self.extensions.remove(extension.as_ref());
        self
    }

    /// Includes hidden entries unless their names are explicitly ignored.
    pub fn including_hidden_entries(mut self) -> Self {
        self.include_hidden = true;
        self
    }

    /// Excludes a file or directory name wherever it appears below the root.
    /// For `vendor`, this overrides the query's `include_vendor` flag.
    pub fn ignoring(mut self, component: impl Into<OsString>) -> Self {
        let component = component.into();
        if component == OsStr::new("vendor") {
            self.vendor_override = Some(false);
        }
        self.ignored_components.insert(component);
        self
    }

    /// Removes a name from the ignored-component set.
    /// For `vendor`, this overrides the query's `include_vendor` flag.
    /// The last explicit `including` or `ignoring` call takes precedence.
    pub fn including(mut self, component: impl AsRef<OsStr>) -> Self {
        if component.as_ref() == OsStr::new("vendor") {
            self.vendor_override = Some(true);
        }
        self.ignored_components.remove(component.as_ref());
        self
    }

    /// Returns whether a relative directory may be traversed.
    pub fn includes_directory(&self, relative: &Path, include_vendor: bool) -> bool {
        self.includes_path(relative, include_vendor)
    }

    /// Returns whether a relative path names an included source file.
    pub fn includes_source_file(&self, relative: &Path, include_vendor: bool) -> bool {
        relative
            .extension()
            .is_some_and(|extension| self.extensions.contains(extension))
            && self.includes_path(relative, include_vendor)
    }

    pub(crate) fn includes_component(&self, component: &OsStr, include_vendor: bool) -> bool {
        if component == OsStr::new("vendor") {
            return self.vendor_override.unwrap_or(include_vendor);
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
        if let Some(include_vendor) = self.vendor_override {
            hasher.update(b"vendor-override\0");
            hasher.update(&[u8::from(include_vendor)]);
        }

        hasher.finalize().to_hex().to_string()
    }

    fn includes_path(&self, relative: &Path, include_vendor: bool) -> bool {
        relative.components().all(|component| match component {
            Component::CurDir => true,
            Component::Normal(component) => self.includes_component(component, include_vendor),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => false,
        })
    }
}

impl Default for ProjectSourcePolicy {
    fn default() -> Self {
        Self::common()
    }
}

/// Caller-defined PHP framework conventions used to derive structural source facts.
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
    /// Classifies an attribute as property injection metadata.
    pub fn injection_attribute(mut self, name: impl Into<String>) -> Self {
        self.injection_attributes.insert(name.into());
        self
    }

    /// Classifies an attribute as parameter validation metadata.
    pub fn validation_attribute(mut self, name: impl Into<String>) -> Self {
        self.validation_attributes.insert(name.into());
        self
    }

    /// Classifies a method name as an executable entrypoint signature.
    pub fn executable_method(mut self, name: impl Into<String>) -> Self {
        self.executable_methods.insert(name.into());
        self
    }

    /// Classifies an interface as dispatchable and optionally names its dispatch table property.
    pub fn dispatchable_interface(
        mut self,
        name: impl Into<String>,
        table_property: Option<String>,
    ) -> Self {
        self.dispatchable_interfaces
            .insert(name.into(), table_property);
        self
    }

    /// Enables dispatch-table factory calls for classes ending in `class_suffix`.
    pub fn table_factory(
        mut self,
        class_suffix: impl Into<String>,
        method: impl Into<String>,
    ) -> Self {
        self.table_class_suffix = Some(class_suffix.into());
        self.table_factory_method = Some(method.into());
        self
    }

    /// Enables dispatch-table assignments performed inside the named method.
    pub fn table_assignment_method(mut self, method: impl Into<String>) -> Self {
        self.table_assignment_method = Some(method.into());
        self
    }

    pub(crate) fn is_injection_attribute(&self, name: &str) -> bool {
        matches_name(&self.injection_attributes, name)
    }

    pub(crate) fn is_validation_attribute(&self, name: &str) -> bool {
        matches_name(&self.validation_attributes, name)
    }

    pub(crate) fn is_executable_method(&self, name: &str) -> bool {
        self.executable_methods.contains(name)
    }

    pub(crate) fn dispatch_table_property(&self, interface: &str) -> Option<&str> {
        policy_value(&self.dispatchable_interfaces, interface).and_then(Option::as_deref)
    }

    pub(crate) fn is_dispatchable_interface(&self, interface: &str) -> bool {
        policy_value(&self.dispatchable_interfaces, interface).is_some()
    }

    pub(crate) fn is_table_factory(&self, class: &str, method: &str) -> bool {
        self.table_class_suffix.as_deref().is_some_and(|suffix| {
            class
                .rsplit('\\')
                .next()
                .is_some_and(|name| name.ends_with(suffix))
        }) && self.table_factory_method.as_deref() == Some(method)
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

const COMMON_IGNORED: &[&str] = &[
    ".git",
    "vendor",
    "node_modules",
    "target",
    "dist",
    "build",
    "var",
    "storage",
    "cache",
    ".cache",
    "tmp",
    ".tmp",
    "coverage",
    ".phpunit.cache",
    ".phpstan.cache",
    ".phpstan-cache",
    ".idea",
    ".vscode",
    ".fleet",
    ".next",
    ".nuxt",
    ".svelte-kit",
    "__pycache__",
];

fn matches_name(names: &BTreeSet<String>, candidate: &str) -> bool {
    names.contains(candidate)
        || candidate
            .rsplit('\\')
            .next()
            .is_some_and(|short| names.contains(short))
}

fn policy_value<'a, T>(values: &'a BTreeMap<String, T>, candidate: &str) -> Option<&'a T> {
    values.get(candidate).or_else(|| {
        candidate
            .rsplit('\\')
            .next()
            .and_then(|short| values.get(short))
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn update_names(hasher: &mut blake3::Hasher, names: &BTreeSet<String>) {
    for name in names {
        hasher.update(name.as_bytes());
        hasher.update(&[0]);
    }
}
