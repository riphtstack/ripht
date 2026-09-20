use std::error::Error;
use std::fmt;

#[cfg(feature = "serve")]
use ripht_host::MountPrefixError;

use super::descriptor::{Capability, ExtensionName, ExtensionVersion};

/// Failures while describing, validating, or registering extensions.
///
/// Graph failures surface from [`ExtensionSet::build`](super::ExtensionSet::build)
/// before any extension registers anything.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExtensionError {
    /// An extension name broke the naming rule.
    InvalidName {
        /// The rejected text.
        name: String,
        /// The rule that the text violated.
        reason: &'static str,
    },
    /// Two extensions used one name.
    DuplicateName {
        /// The repeated name.
        extension: ExtensionName,
    },
    /// An extension targets a registry API revision this build does not offer.
    IncompatibleRegistryApi {
        /// The extension that declared the revision.
        extension: ExtensionName,
        /// The revision the extension targets.
        declared: u32,
        /// The revision this build offers.
        supported: u32,
    },
    /// An extension declared a capability that has no registry yet.
    UnsupportedCapability {
        /// The declaring extension.
        extension: ExtensionName,
        /// The reserved capability.
        capability: Capability,
    },
    /// An extension declared a capability whose Cargo feature is off.
    CapabilityNotCompiled {
        /// The declaring extension.
        extension: ExtensionName,
        /// The capability that this build lacks.
        capability: Capability,
    },
    /// An extension requested a capability it did not declare.
    UndeclaredCapability {
        /// The requesting extension.
        extension: ExtensionName,
        /// The capability that was not declared.
        capability: Capability,
    },
    /// A required extension is absent from the set.
    MissingDependency {
        /// The extension with the requirement.
        extension: ExtensionName,
        /// The absent extension.
        requires: ExtensionName,
    },
    /// A required extension is present at an incompatible version.
    IncompatibleDependency {
        /// The extension with the requirement.
        extension: ExtensionName,
        /// The required extension.
        requires: ExtensionName,
        /// The oldest acceptable version within the required major.
        minimum: ExtensionVersion,
        /// The version present in the set.
        found: ExtensionVersion,
    },
    /// Extensions require each other in a loop.
    DependencyCycle {
        /// The looping extensions, first name repeated at the end.
        path: Vec<ExtensionName>,
    },
    /// Two extensions registered the same key in one capability.
    RegistrationConflict {
        /// The extension whose registration was refused.
        extension: ExtensionName,
        /// The extension that registered the key first.
        owner: ExtensionName,
        /// The capability both registered into.
        capability: Capability,
        /// The contested key, such as a PHP function name or route prefix.
        key: String,
    },
    /// A registration broke a rule of its capability.
    InvalidRegistration {
        /// The extension whose registration was refused.
        extension: ExtensionName,
        /// The capability being registered into.
        capability: Capability,
        /// The rule that the registration violated.
        reason: &'static str,
    },
    /// A route prefix was not a valid mount prefix.
    ///
    /// Lets an extension write `MountPrefix::new("/x")?` inside `register`.
    #[cfg(feature = "serve")]
    InvalidMountPrefix(MountPrefixError),
    /// An extension refused to register, for a reason of its own.
    Rejected {
        /// The extension's explanation.
        reason: String,
    },
    /// One extension's registration failed.
    Registration {
        /// The extension that failed.
        extension: ExtensionName,
        /// The failure it returned.
        error: Box<ExtensionError>,
    },
}

impl ExtensionError {
    /// Creates the failure an extension returns to refuse registration.
    #[must_use]
    pub fn rejected(reason: impl Into<String>) -> Self {
        Self::Rejected {
            reason: reason.into(),
        }
    }

    /// Returns a stable reason code for the failure category.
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
            Self::Registration { .. } => "extension.registration_failed",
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
                "extension {extension} requires {requires} {minimum} or a newer {major}.x, found {found}",
                major = minimum.major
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
            Self::Registration { extension, error } => {
                write!(
                    formatter,
                    "extension {extension} failed to register: {error}"
                )
            }
        }
    }
}

impl Error for ExtensionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Registration { error, .. } => Some(error.as_ref()),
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
