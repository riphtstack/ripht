use std::collections::BTreeSet;
use std::fmt;

use super::error::ExtensionError;

const MAX_NAME_LENGTH: usize = 64;

/// The length rule, spelled out so it can be a `&'static str`. The assertion
/// keeps the text and [`MAX_NAME_LENGTH`] from drifting apart.
const TOO_LONG: &str = "must be at most 64 bytes";

const _: () = assert!(MAX_NAME_LENGTH == 64, "TOO_LONG spells out MAX_NAME_LENGTH");

/// Registry API revision targeted by [`ExtensionDescriptor::new`].
///
/// [`ExtensionSet::build`](super::ExtensionSet::build) rejects any extension
/// targeting a different revision before registration runs.
pub const REGISTRY_API: u32 = 1;

/// Validated identifier for a Ripht Rust extension.
///
/// Must be 1 to 64 bytes of lowercase ASCII letters (`a`–`z`), digits (`0`–`9`),
/// `-`, and `_`, starting with a lowercase letter.
///
/// ```
/// use ripht::extension::ExtensionName;
///
/// let name = ExtensionName::new("my-extension_1")?;
/// assert_eq!(name.as_str(), "my-extension_1");
/// assert!(ExtensionName::new("BadName").is_err());
/// # Ok::<(), ripht::extension::ExtensionError>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtensionName(String);

impl ExtensionName {
    /// Validates and wraps an extension name.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidName`] describing the rule that `name`
    /// violated.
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

    /// Returns the validated name string.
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

/// Semantic version of an [`EngineExtension`](super::EngineExtension).
///
/// Compatibility matches Cargo's `^` rules for `0.x` and `>=1.0`: a version
/// satisfies a `minimum` when it is `>= minimum` and stays within the same
/// compatible series (same `major` for `1.0.0+`; same `major` and `minor` for
/// `0.x`). For example, `1.9.0` satisfies `1.2.0`, `2.0.0` does not, `0.1.5`
/// satisfies `0.1.0`, and `0.2.0` does not satisfy `0.1.9`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtensionVersion {
    /// Breaking-change version counter.
    pub major: u32,
    /// Backward-compatible feature version counter.
    pub minor: u32,
    /// Backward-compatible bug-fix version counter.
    pub patch: u32,
}

impl ExtensionVersion {
    /// Creates a semantic version from `major`, `minor`, and `patch`.
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Returns `true` when this version is compatible with and at least as new
    /// as `minimum`.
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

/// One category of server or worker functionality an extension declares.
///
/// Declare every capability your extension registers via
/// [`ExtensionDescriptor::declares`]. Calling a registry method for an
/// undeclared capability returns [`ExtensionError::UndeclaredCapability`].
///
/// `Commands` and `Build` are reserved and currently rejected with
/// [`ExtensionError::UnsupportedCapability`].
///
/// Variants iterate in declaration order (`Host`, `PhpNative`, `Commands`,
/// `Build`, `Duplex`, `Offload`, `HostCall`) from [`CapabilitySet::iter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Capability {
    /// Mounts Axum HTTP routes under a URL prefix beside PHP (requires the
    /// `serve` feature).
    Host,
    /// Registers native PHP functions in each PHP worker (requires the
    /// `native-functions` feature).
    PhpNative,
    /// Reserved for CLI command registration.
    Commands,
    /// Reserved for build-time hooks.
    Build,
    /// Registers named bidirectional byte channels PHP opens with
    /// `ripht_duplex_open` (requires the `native-functions` feature).
    Duplex,
    /// Registers named worker-local background Rust jobs PHP calls with
    /// `ripht_offload_call` (requires the `native-functions` feature).
    Offload,
    /// Registers named async handlers running on the HTTP server's Tokio
    /// runtime that PHP calls with `Ripht\Host\Native\call` (requires `serve`
    /// in the host and `native-functions` in workers).
    HostCall,
}

impl Capability {
    /// Returns the lowercase machine-readable capability identifier.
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

/// Deduplicated set of [`Capability`] values declared by an extension.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CapabilitySet(BTreeSet<Capability>);

impl CapabilitySet {
    /// Returns `true` if `capability` is in this set.
    #[must_use]
    pub fn contains(&self, capability: Capability) -> bool {
        self.0.contains(&capability)
    }

    /// Iterates over the declared capabilities in [`Capability`] declaration order.
    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }

    fn insert(&mut self, capability: Capability) {
        self.0.insert(capability);
    }
}

/// A declared dependency on another extension in the same [`ExtensionSet`](super::ExtensionSet).
///
/// Add requirements using [`ExtensionDescriptor::requires`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ExtensionRequirement {
    /// Name of the required extension.
    pub name: ExtensionName,
    /// Minimum acceptable version within the required compatible series.
    pub minimum: ExtensionVersion,
}

/// Metadata returned by [`EngineExtension::descriptor`](super::EngineExtension::descriptor):
/// the extension's name, version, declared capabilities, and dependencies.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExtensionDescriptor {
    name: ExtensionName,
    version: ExtensionVersion,
    registry_api: u32,
    capabilities: CapabilitySet,
    requirements: Vec<ExtensionRequirement>,
}

impl ExtensionDescriptor {
    /// Creates a descriptor targeting the current [`REGISTRY_API`].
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

    /// Declares a [`Capability`] that this extension will register inside
    /// [`EngineExtension::register`](super::EngineExtension::register).
    #[must_use]
    pub fn declares(mut self, capability: Capability) -> Self {
        self.capabilities.insert(capability);

        self
    }

    /// Declares a dependency on extension `name` at version `minimum` or a
    /// newer compatible version.
    ///
    /// Required extensions are always registered before extensions that depend
    /// on them.
    #[must_use]
    pub fn requires(mut self, name: ExtensionName, minimum: ExtensionVersion) -> Self {
        self.requirements
            .push(ExtensionRequirement { name, minimum });

        self
    }

    /// Overrides the registry API revision recorded on this descriptor.
    ///
    /// Primarily useful in tests; [`ExtensionSet::build`](super::ExtensionSet::build)
    /// rejects any revision other than [`REGISTRY_API`].
    #[must_use]
    pub fn targeting_registry_api(mut self, revision: u32) -> Self {
        self.registry_api = revision;

        self
    }

    /// Returns the extension's validated name.
    #[must_use]
    pub fn name(&self) -> &ExtensionName {
        &self.name
    }

    /// Returns the extension's semantic version.
    #[must_use]
    pub fn version(&self) -> ExtensionVersion {
        self.version
    }

    /// Returns the registry API revision this descriptor targets.
    #[must_use]
    pub fn registry_api(&self) -> u32 {
        self.registry_api
    }

    /// Returns all capabilities declared by this extension.
    #[must_use]
    pub fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    /// Returns all dependencies declared by this extension.
    #[must_use]
    pub fn requirements(&self) -> &[ExtensionRequirement] {
        &self.requirements
    }
}
