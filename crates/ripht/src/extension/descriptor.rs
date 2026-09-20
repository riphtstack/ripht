use std::collections::BTreeSet;
use std::fmt;

use super::error::ExtensionError;

const MAX_NAME_LENGTH: usize = 64;

/// Registry API revision that [`ExtensionDescriptor::new`] targets.
///
/// An extension built against a different revision is refused before any
/// registration runs.
pub const REGISTRY_API: u32 = 1;

/// Stable identity of one extension.
///
/// A name is 1 to 64 bytes of lowercase ASCII letters, digits, `-`, and `_`,
/// and starts with a letter.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtensionName(String);

impl ExtensionName {
    /// Validates and wraps one extension name.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidName`] naming the violated rule.
    pub fn new(name: impl Into<String>) -> Result<Self, ExtensionError> {
        let name = name.into();

        match name_problem(&name) {
            Some(reason) => Err(ExtensionError::InvalidName { name, reason }),
            None => Ok(Self(name)),
        }
    }

    /// Returns the validated name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ExtensionName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("must not be empty");
    }

    if name.len() > MAX_NAME_LENGTH {
        return Some("must be at most 64 bytes");
    }

    if !name.starts_with(|first: char| first.is_ascii_lowercase()) {
        return Some("must start with a lowercase ASCII letter");
    }

    let allowed = |byte: char| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, '-' | '_')
    };

    if !name.chars().all(allowed) {
        return Some("may contain only lowercase ASCII letters, digits, '-', and '_'");
    }

    None
}

/// Version of one extension.
///
/// Compatibility follows one rule: a version satisfies a minimum when both
/// share a major version and the version is not older than the minimum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtensionVersion {
    /// Incompatible-change counter.
    pub major: u32,
    /// Backward-compatible feature counter.
    pub minor: u32,
    /// Backward-compatible fix counter.
    pub patch: u32,
}

impl ExtensionVersion {
    /// Creates a version from its three counters.
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Reports whether this version can stand in for `minimum`.
    #[must_use]
    pub fn satisfies(self, minimum: Self) -> bool {
        self.major == minimum.major && self >= minimum
    }
}

impl fmt::Display for ExtensionVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// One kind of host access an extension can declare.
///
/// `Commands` and `Build` are reserved: no registry exists for them yet, so
/// declaring either is refused with [`ExtensionError::UnsupportedCapability`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Capability {
    /// Adds routes to the HTTP host (requires the `serve` feature).
    Host,
    /// Registers native PHP functions on the worker (requires the
    /// `native-functions` feature).
    PhpNative,
    /// Reserved for application command registration.
    Commands,
    /// Reserved for build-time registration.
    Build,
}

impl Capability {
    /// Returns the stable lowercase capability name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::PhpNative => "php_native",
            Self::Commands => "commands",
            Self::Build => "build",
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// A set of declared capabilities without duplicates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapabilitySet(BTreeSet<Capability>);

impl CapabilitySet {
    /// Reports whether `capability` was declared.
    #[must_use]
    pub fn contains(&self, capability: Capability) -> bool {
        self.0.contains(&capability)
    }

    /// Iterates declared capabilities in a stable order.
    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }

    fn insert(&mut self, capability: Capability) {
        self.0.insert(capability);
    }
}

/// A dependency on another registered extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionRequirement {
    name: ExtensionName,
    minimum: ExtensionVersion,
}

impl ExtensionRequirement {
    /// Returns the required extension.
    #[must_use]
    pub fn name(&self) -> &ExtensionName {
        &self.name
    }

    /// Returns the oldest acceptable version within the required major.
    #[must_use]
    pub fn minimum(&self) -> ExtensionVersion {
        self.minimum
    }
}

/// What one extension is, what it needs, and what it may register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionDescriptor {
    name: ExtensionName,
    version: ExtensionVersion,
    registry_api: u32,
    capabilities: CapabilitySet,
    requirements: Vec<ExtensionRequirement>,
}

impl ExtensionDescriptor {
    /// Starts a descriptor that targets the current [`REGISTRY_API`].
    #[must_use]
    pub fn new(name: ExtensionName, version: ExtensionVersion) -> Self {
        Self {
            name,
            version,
            registry_api: REGISTRY_API,
            capabilities: CapabilitySet::default(),
            requirements: Vec::new(),
        }
    }

    /// Declares one capability the extension will register.
    #[must_use]
    pub fn declares(mut self, capability: Capability) -> Self {
        self.capabilities.insert(capability);

        self
    }

    /// Requires another extension at `minimum` or a newer compatible version.
    #[must_use]
    pub fn requires(mut self, name: ExtensionName, minimum: ExtensionVersion) -> Self {
        self.requirements
            .push(ExtensionRequirement { name, minimum });

        self
    }

    /// Overrides the registry API revision the extension was written against.
    #[must_use]
    pub fn targeting_registry_api(mut self, revision: u32) -> Self {
        self.registry_api = revision;

        self
    }

    /// Returns the extension name.
    #[must_use]
    pub fn name(&self) -> &ExtensionName {
        &self.name
    }

    /// Returns the extension version.
    #[must_use]
    pub fn version(&self) -> ExtensionVersion {
        self.version
    }

    /// Returns the registry API revision the extension targets.
    #[must_use]
    pub fn registry_api(&self) -> u32 {
        self.registry_api
    }

    /// Returns the declared capabilities.
    #[must_use]
    pub fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    /// Returns the declared dependencies.
    #[must_use]
    pub fn requirements(&self) -> &[ExtensionRequirement] {
        &self.requirements
    }
}
