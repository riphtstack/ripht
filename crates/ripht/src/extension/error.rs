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
    #[non_exhaustive]
    InvalidName {
        /// The rejected text.
        name: String,
        /// The rule that the text violated.
        reason: String,
    },
    /// Two extensions used one name.
    #[non_exhaustive]
    DuplicateName {
        /// The repeated name.
        extension: ExtensionName,
    },
    /// An extension targets a registry API revision this build does not offer.
    #[non_exhaustive]
    IncompatibleRegistryApi {
        /// The extension that declared the revision.
        extension: ExtensionName,
        /// The revision the extension targets.
        declared: u32,
        /// The revision this build offers.
        supported: u32,
    },
    /// An extension declared a capability that has no registry yet.
    #[non_exhaustive]
    UnsupportedCapability {
        /// The declaring extension.
        extension: ExtensionName,
        /// The reserved capability.
        capability: Capability,
    },
    /// An extension declared a capability whose Cargo feature is off.
    #[non_exhaustive]
    CapabilityNotCompiled {
        /// The declaring extension.
        extension: ExtensionName,
        /// The capability that this build lacks.
        capability: Capability,
    },
    /// An extension requested a capability it did not declare.
    #[non_exhaustive]
    UndeclaredCapability {
        /// The requesting extension.
        extension: ExtensionName,
        /// The capability that was not declared.
        capability: Capability,
    },
    /// A required extension is absent from the set.
    #[non_exhaustive]
    MissingDependency {
        /// The extension with the requirement.
        extension: ExtensionName,
        /// The absent extension.
        requires: ExtensionName,
    },
    /// A required extension is present at an incompatible version.
    #[non_exhaustive]
    IncompatibleDependency {
        /// The extension with the requirement.
        extension: ExtensionName,
        /// The required extension.
        requires: ExtensionName,
        /// The oldest acceptable version within the required compatible series.
        minimum: ExtensionVersion,
        /// The version present in the set.
        found: ExtensionVersion,
    },
    /// Extensions require each other in a loop.
    #[non_exhaustive]
    DependencyCycle {
        /// The looping extensions, first name repeated at the end.
        path: Vec<ExtensionName>,
    },
    /// Two extensions registered the same key in one capability.
    #[non_exhaustive]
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
    #[non_exhaustive]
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
    ///
    /// [`ExtensionSet::build`](super::ExtensionSet::build) returns it wrapped in
    /// [`ExtensionError::RegistrationFailed`].
    #[non_exhaustive]
    Rejected {
        /// The extension's explanation.
        reason: String,
    },
    /// Wraps a failure that does not name its extension.
    ///
    /// [`ExtensionSet::build`](super::ExtensionSet::build) wraps only the
    /// failures an extension can return without naming itself: [`Rejected`],
    /// [`InvalidName`], and, with the `serve` feature, `InvalidMountPrefix`.
    /// Every other failure already names the extension and keeps its own
    /// [`code`](ExtensionError::code).
    ///
    /// [`Rejected`]: ExtensionError::Rejected
    /// [`InvalidName`]: ExtensionError::InvalidName
    #[non_exhaustive]
    RegistrationFailed {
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
