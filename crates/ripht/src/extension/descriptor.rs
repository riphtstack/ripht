use std::collections::BTreeSet;
use std::fmt;

use super::error::ExtensionError;

const MAX_NAME_LENGTH: usize = 64;

/// The length rule, spelled out so it can be a `&'static str`. The assertion
/// keeps the text and [`MAX_NAME_LENGTH`] from drifting apart.
const TOO_LONG: &str = "must be at most 64 bytes";

const _: () = assert!(MAX_NAME_LENGTH == 64, "TOO_LONG spells out MAX_NAME_LENGTH");

/// Registry API revision that [`ExtensionDescriptor::new`] targets.
///
/// An extension whose descriptor targets a different revision is refused before
/// any registration runs. An extension is linked statically against one
/// `ripht`, so it can differ from this revision only through
/// [`ExtensionDescriptor::targeting_registry_api`].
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
            Some(reason) => Err(ExtensionError::InvalidName {
                name,
                reason: reason.to_string(),
            }),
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

/// Returns the naming rule `name` breaks, or `None` when it is a valid name.
///
/// One rule serves every name the registry validates: extension names here,
/// duplex endpoint names in the duplex registry, and offload job names in the
/// offload registry, which report the same text.
pub(super) fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("must not be empty");
    }

    if name.len() > MAX_NAME_LENGTH {
        return Some(TOO_LONG);
    }

    if !name.starts_with(|first: char| first.is_ascii_lowercase()) {
        return Some("must start with a lowercase ASCII letter");
    }

    let allowed = |character: char| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '-' | '_')
    };

    if !name.chars().all(allowed) {
        return Some("may contain only lowercase ASCII letters, digits, '-', and '_'");
    }

    None
}

/// Version of one extension.
///
/// Compatibility follows Cargo's rule for `0.x` versions, without pinning the
/// patch of a `0.0.x` version: a version satisfies a minimum when it is not
/// older than the minimum and shares its compatible series. The series is the
/// major version from `1.0.0` on and the major and minor version pair under
/// `0.x`, so `1.9.0` satisfies `1.2.0`, `2.0.0` does not, `0.1.5` satisfies
/// `0.1.0`, and `0.2.0` does not satisfy `0.1.9`.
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
    ///
    /// True when both share a major version, both share a minor version if that
    /// major version is `0`, and this version is not older than `minimum`.
    #[must_use]
    pub fn satisfies(self, minimum: Self) -> bool {
        let same_series =
            self.major == minimum.major && (self.major > 0 || self.minor == minimum.minor);

        same_series && self >= minimum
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
///
/// Capabilities order by declaration: `Host`, `PhpNative`, `Commands`, `Build`,
/// `Duplex`, `Offload`, `HostCall`.
/// [`CapabilitySet::iter`] yields them in that order, and a new capability is
/// appended after the last one, so an existing order never changes.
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
    /// Registers named duplex endpoints the worker's PHP can open (requires the
    /// `native-functions` feature on Linux or macOS).
    Duplex,
    /// Registers named offload jobs the worker's PHP can call (requires the
    /// `native-functions` feature).
    Offload,
    /// Registers named async handlers in the host that the worker's PHP calls
    /// with `Ripht\Host\Native\call` (requires the `serve` feature, and
    /// `native-functions` in the worker).
    HostCall,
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
            Self::Duplex => "duplex",
            Self::Offload => "offload",
            Self::HostCall => "host_call",
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// A set of declared capabilities without duplicates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CapabilitySet(BTreeSet<Capability>);

impl CapabilitySet {
    /// Reports whether `capability` was declared.
    #[must_use]
    pub fn contains(&self, capability: Capability) -> bool {
        self.0.contains(&capability)
    }

    /// Iterates declared capabilities in [`Capability`] declaration order.
    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }

    fn insert(&mut self, capability: Capability) {
        self.0.insert(capability);
    }
}

/// A dependency on another registered extension.
///
/// The two fields carry no invariant beyond what [`ExtensionName`] already
/// enforces, so they are public. The struct is non-exhaustive: read it, and add
/// one through [`ExtensionDescriptor::requires`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ExtensionRequirement {
    /// The required extension.
    pub name: ExtensionName,
    /// The oldest acceptable version within the required compatible series.
    pub minimum: ExtensionVersion,
}

/// What one extension is, what it needs, and what it may register.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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
    ///
    /// The revision is the compatibility check described on [`REGISTRY_API`]. A
    /// statically linked extension differs from the current revision only
    /// through this setter, and
    /// [`ExtensionSet::build`](super::ExtensionSet::build) refuses it then.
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
