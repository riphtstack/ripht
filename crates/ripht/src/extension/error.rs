use std::error::Error;
use std::fmt;

#[cfg(feature = "serve")]
use ripht_host::MountPrefixError;

use super::descriptor::{Capability, ExtensionName, ExtensionVersion};

/// Error returned when validating an [`ExtensionName`], building an
/// [`ExtensionSet`](super::ExtensionSet), or registering capabilities inside
/// [`EngineExtension::register`](super::EngineExtension::register).
///
/// Descriptor and dependency errors are returned by
/// [`ExtensionSet::build`](super::ExtensionSet::build) before any extension's
/// `register` method runs.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExtensionError {
    /// An [`ExtensionName`] broke the naming rule (1–64 lowercase ASCII letters,
    /// digits, `-`, or `_`, starting with a letter).
    #[non_exhaustive]
    InvalidName {
        /// The rejected name string.
        name: String,
        /// The naming rule that was violated.
        reason: String,
    },
    /// Two extensions in the same [`ExtensionSet`](super::ExtensionSet) used
    /// the same name.
    #[non_exhaustive]
    DuplicateName {
        /// The repeated extension name.
        extension: ExtensionName,
    },
    /// An extension targets a [`REGISTRY_API`](super::REGISTRY_API) revision
    /// other than the one compiled into this build.
    #[non_exhaustive]
    IncompatibleRegistryApi {
        /// The extension with the mismatched revision.
        extension: ExtensionName,
        /// The revision declared by the extension.
        declared: u32,
        /// The revision supported by this build.
        supported: u32,
    },
    /// An extension declared a reserved capability (`Commands` or `Build`) that
    /// has no registry implementation.
    #[non_exhaustive]
    UnsupportedCapability {
        /// The extension that declared the capability.
        extension: ExtensionName,
        /// The unsupported capability.
        capability: Capability,
    },
    /// An extension declared a capability whose Cargo feature (`serve` or
    /// `native-functions`) is disabled in this build.
    #[non_exhaustive]
    CapabilityNotCompiled {
        /// The extension that declared the capability.
        extension: ExtensionName,
        /// The uncompiled capability.
        capability: Capability,
    },
    /// An extension called a registry accessor for a capability it did not
    /// declare on its [`ExtensionDescriptor`](super::ExtensionDescriptor).
    #[non_exhaustive]
    UndeclaredCapability {
        /// The extension that attempted the registration.
        extension: ExtensionName,
        /// The missing capability declaration.
        capability: Capability,
    },
    /// A required extension was not added to the [`ExtensionSet`](super::ExtensionSet).
    #[non_exhaustive]
    MissingDependency {
        /// The extension declaring the requirement.
        extension: ExtensionName,
        /// The missing dependency name.
        requires: ExtensionName,
    },
    /// A required extension is present, but its version does not satisfy the
    /// required compatible series and minimum version.
    #[non_exhaustive]
    IncompatibleDependency {
        /// The extension declaring the requirement.
        extension: ExtensionName,
        /// The required dependency name.
        requires: ExtensionName,
        /// The minimum compatible version required.
        minimum: ExtensionVersion,
        /// The version actually present in the set.
        found: ExtensionVersion,
    },
    /// Two or more extensions depend on each other in a cycle.
    #[non_exhaustive]
    DependencyCycle {
        /// Extension names forming the cycle, with the starting name repeated at the end.
        path: Vec<ExtensionName>,
    },
    /// Two registrations claimed the same route prefix, host call name, PHP
    /// function name, offload job name, or duplex endpoint name.
    #[non_exhaustive]
    RegistrationConflict {
        /// The extension whose registration was rejected.
        extension: ExtensionName,
        /// The extension that already registered `key`.
        owner: ExtensionName,
        /// The capability in which the conflict occurred.
        capability: Capability,
        /// The conflicting key (route prefix, function name, call name, etc.).
        key: String,
    },
    /// A registration violated a capability-specific rule (such as an invalid
    /// name, a reserved PHP function name, or a mismatched arginfo table).
    #[non_exhaustive]
    InvalidRegistration {
        /// The extension whose registration was rejected.
        extension: ExtensionName,
        /// The capability being registered into.
        capability: Capability,
        /// Description of the violated rule.
        reason: &'static str,
    },
    /// A URL prefix passed to `MountPrefix::new` was invalid.
    ///
    /// Exists so extensions can use `?` on `MountPrefix::new("/prefix")` inside
    /// `register`.
    #[cfg(feature = "serve")]
    InvalidMountPrefix(MountPrefixError),
    /// Custom error returned by an extension via [`ExtensionError::rejected`]
    /// to refuse registration.
    ///
    /// [`ExtensionSet::build`](super::ExtensionSet::build) wraps this in
    /// [`ExtensionError::RegistrationFailed`] with the extension's name.
    #[non_exhaustive]
    Rejected {
        /// The extension's explanation for refusing registration.
        reason: String,
    },
    /// Wraps an error returned inside `register` that did not already identify
    /// which extension failed (`Rejected`, `InvalidName`, or
    /// `InvalidMountPrefix`).
    #[non_exhaustive]
    RegistrationFailed {
        /// The extension whose `register` call failed.
        extension: ExtensionName,
        /// The underlying error returned by `register`.
        error: Box<ExtensionError>,
    },
}

impl ExtensionError {
    /// Creates a custom rejection error to return from
    /// [`EngineExtension::register`](super::EngineExtension::register).
    #[must_use]
    pub fn rejected(reason: impl Into<String>) -> Self {
        Self::Rejected {
            reason: reason.into(),
        }
    }

    /// Returns a machine-readable error code identifying this failure variant
    /// (for example, `"extension.registration_conflict"`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidName { .. } => "extension.invalid_name",
            Self::DuplicateName { .. } => "extension.duplicate_name",
            Self::IncompatibleRegistryApi { .. } => "extension.incompatible_registry_api",
            Self::UnsupportedCapability { .. } => "extension.unsupported_capability",
            Self::CapabilityNotCompiled { .. } => "extension.capability_not_compiled",
            Self::UndeclaredCapability { .. } => "extension.undeclared_capability",
            Self::MissingDependency { .. } => "extension.missing_dependency",
            Self::IncompatibleDependency { .. } => "extension.incompatible_dependency",
            Self::DependencyCycle { .. } => "extension.dependency_cycle",
            Self::RegistrationConflict { .. } => "extension.registration_conflict",
            Self::InvalidRegistration { .. } => "extension.invalid_registration",
            #[cfg(feature = "serve")]
            Self::InvalidMountPrefix(_) => "extension.invalid_mount_prefix",
            Self::Rejected { .. } => "extension.rejected",
            Self::RegistrationFailed { .. } => "extension.registration_failed",
        }
    }

    /// Reports whether the failure leaves out which extension it concerns.
    ///
    /// Every variant is listed, so adding one forces a decision here.
    const fn names_no_extension(&self) -> bool {
        match self {
            Self::InvalidName { .. } | Self::Rejected { .. } => true,
            #[cfg(feature = "serve")]
            Self::InvalidMountPrefix(_) => true,
            Self::DuplicateName { .. }
            | Self::IncompatibleRegistryApi { .. }
            | Self::UnsupportedCapability { .. }
            | Self::CapabilityNotCompiled { .. }
            | Self::UndeclaredCapability { .. }
            | Self::MissingDependency { .. }
            | Self::IncompatibleDependency { .. }
            | Self::DependencyCycle { .. }
            | Self::RegistrationConflict { .. }
            | Self::InvalidRegistration { .. }
            | Self::RegistrationFailed { .. } => false,
        }
    }

    /// Names `extension` on a failure that does not name one.
    ///
    /// A failure that already names its extension is returned unchanged, so its
    /// message and [`code`](Self::code) are the specific ones.
    pub(super) fn attributed_to(self, extension: &ExtensionName) -> Self {
        if !self.names_no_extension() {
            return self;
        }

        Self::RegistrationFailed {
            extension: extension.clone(),
            error: Box::new(self),
        }
    }
}

impl fmt::Display for ExtensionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName { name, reason } => {
                write!(formatter, "extension name {name:?} {reason}")
            }
            Self::DuplicateName { extension } => {
                write!(
                    formatter,
                    "extension {extension} is registered more than once"
                )
            }
            Self::IncompatibleRegistryApi {
                extension,
                declared,
                supported,
            } => write!(
                formatter,
                "extension {extension} targets registry API {declared}; this build offers {supported}"
            ),
            Self::UnsupportedCapability {
                extension,
                capability,
            } => write!(
                formatter,
                "extension {extension} declares the {capability} capability, which has no registry yet"
            ),
            Self::CapabilityNotCompiled {
                extension,
                capability,
            } => write!(
                formatter,
                "extension {extension} declares the {capability} capability, which this build does not compile"
            ),
            Self::UndeclaredCapability {
                extension,
                capability,
            } => write!(
                formatter,
                "extension {extension} used the {capability} capability without declaring it"
            ),
            Self::MissingDependency {
                extension,
                requires,
            } => write!(
                formatter,
                "extension {extension} requires {requires}, which is not registered"
            ),
            Self::IncompatibleDependency {
                extension,
                requires,
                minimum,
                found,
            } => write!(
                formatter,
                "extension {extension} requires {requires} {minimum} or a newer {series}.x, found {found}",
                series = compatible_series(*minimum)
            ),
            Self::DependencyCycle { path } => {
                write!(formatter, "extension dependency cycle: ")?;

                for (position, extension) in path.iter().enumerate() {
                    if position > 0 {
                        formatter.write_str(" -> ")?;
                    }

                    write!(formatter, "{extension}")?;
                }

                Ok(())
            }
            Self::RegistrationConflict {
                extension,
                owner,
                capability,
                key,
            } => write!(
                formatter,
                "extension {extension} cannot register {key:?} in {capability}: {owner} already did"
            ),
            Self::InvalidRegistration {
                extension,
                capability,
                reason,
            } => write!(
                formatter,
                "extension {extension} made an invalid {capability} registration: {reason}"
            ),
            #[cfg(feature = "serve")]
            Self::InvalidMountPrefix(error) => write!(formatter, "{error}"),
            Self::Rejected { reason } => {
                write!(formatter, "extension refused to register: {reason}")
            }
            Self::RegistrationFailed { extension, error } => {
                write!(
                    formatter,
                    "extension {extension} failed to register: {error}"
                )
            }
        }
    }
}

/// Names the version prefix every compatible version shares with `minimum`.
fn compatible_series(minimum: ExtensionVersion) -> String {
    if minimum.major > 0 {
        return minimum.major.to_string();
    }

    format!("0.{}", minimum.minor)
}

impl Error for ExtensionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::RegistrationFailed { error, .. } => Some(error.as_ref()),
            #[cfg(feature = "serve")]
            Self::InvalidMountPrefix(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(feature = "serve")]
impl From<MountPrefixError> for ExtensionError {
    fn from(error: MountPrefixError) -> Self {
        Self::InvalidMountPrefix(error)
    }
}
