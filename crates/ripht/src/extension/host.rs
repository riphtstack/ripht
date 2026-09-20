use std::fmt;

use axum::Router;
use ripht_host::{MountPrefix, RouteMount};

use super::descriptor::{Capability, ExtensionName};
use super::error::ExtensionError;
use super::set::{ExtensionRegistry, RegisteredExtensions};

/// Adds routes to the HTTP host.
///
/// Obtained from [`ExtensionRegistry::host`], which requires the extension to
/// have declared [`Capability::Host`]. Extension routes are served beside the
/// PHP application. A prefix must not overlap a route the host already owns,
/// such as its status path; `ServeBuilder::start` refuses an overlap with a
/// typed error before any worker starts. [`Router`] is axum's router, so
/// its version follows the `axum` release `ripht` depends on.
pub struct HostRegistry<'registration> {
    extension: &'registration ExtensionName,
    registrations: &'registration mut HostRegistrations,
}

impl fmt::Debug for HostRegistry<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostRegistry")
            .field("extension", &self.extension)
            .finish_non_exhaustive()
    }
}

impl HostRegistry<'_> {
    /// Serves `router` under `prefix`.
    ///
    /// `prefix` is a validated [`MountPrefix`], so a malformed one is refused
    /// when it is built, not here.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::RegistrationConflict`] when another extension
    /// mounted the same prefix or one that contains or is contained by it.
    pub fn mount(&mut self, prefix: MountPrefix, router: Router) -> Result<(), ExtensionError> {
        if let Some(owner) = self.registrations.owner_of_overlap(&prefix) {
            return Err(ExtensionError::RegistrationConflict {
                extension: self.extension.clone(),
                owner: owner.clone(),
                capability: Capability::Host,
                key: prefix.to_string(),
            });
        }

        self.registrations.mounts.push(Mount {
            owner: self.extension.clone(),
            route: RouteMount::new(prefix, router),
        });

        Ok(())
    }
}

struct Mount {
    owner: ExtensionName,
    route: RouteMount,
}

/// Routes contributed by every registered extension.
#[derive(Default)]
pub(super) struct HostRegistrations {
    mounts: Vec<Mount>,
}

impl HostRegistrations {
    fn owner_of_overlap(&self, prefix: &MountPrefix) -> Option<&ExtensionName> {
        self.mounts
            .iter()
            .find(|mount| mount.route.prefix().overlaps(prefix.as_str()))
            .map(|mount| &mount.owner)
    }
}

impl ExtensionRegistry<'_> {
    /// Returns the HTTP host route registry.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::Host`].
    pub fn host(&mut self) -> Result<HostRegistry<'_>, ExtensionError> {
        self.require(Capability::Host)?;

        let (extension, registrations) = self.host_parts();

        Ok(HostRegistry {
            extension,
            registrations,
        })
    }
}

impl RegisteredExtensions {
    /// Returns each route mount in registration order.
    pub(crate) fn host_mounts(&self) -> Vec<RouteMount> {
        self.host_registrations()
            .mounts
            .iter()
            .map(|mount| mount.route.clone())
            .collect()
    }
}
