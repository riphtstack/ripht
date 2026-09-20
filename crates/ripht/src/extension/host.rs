use std::fmt;

use axum::Router;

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
    /// A prefix starts with `/`, names at least one segment, has no trailing
    /// `/`, no empty segment, and no `{`, `}`, `*`, `:`, or whitespace.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] for a malformed prefix
    /// and [`ExtensionError::RegistrationConflict`] when another extension
    /// mounted the same prefix or one that contains or is contained by it.
    pub fn mount(&mut self, prefix: &str, router: Router) -> Result<(), ExtensionError> {
        if let Some(reason) = prefix_problem(prefix) {
            return Err(ExtensionError::InvalidRegistration {
                extension: self.extension.clone(),
                capability: Capability::Host,
                reason,
            });
        }

        if let Some(owner) = self.registrations.owner_of_overlap(prefix) {
            return Err(ExtensionError::RegistrationConflict {
                extension: self.extension.clone(),
                owner: owner.clone(),
                capability: Capability::Host,
                key: prefix.to_string(),
            });
        }

        self.registrations.mounts.push(Mount {
            owner: self.extension.clone(),
            prefix: prefix.to_string(),
            router,
        });

        Ok(())
    }
}

fn prefix_problem(prefix: &str) -> Option<&'static str> {
    if !prefix.starts_with('/') || prefix.len() == 1 {
        return Some("a route prefix must start with '/' and name a segment");
    }

    if prefix.ends_with('/') || prefix.contains("//") {
        return Some("a route prefix must not end with '/' or contain an empty segment");
    }

    if prefix
        .chars()
        .any(|character| character.is_whitespace() || matches!(character, '{' | '}' | '*' | ':'))
    {
        return Some("a route prefix must not contain whitespace, '{', '}', '*', or ':'");
    }

    None
}

struct Mount {
    owner: ExtensionName,
    prefix: String,
    router: Router,
}

/// Routes contributed by every registered extension.
#[derive(Default)]
pub(super) struct HostRegistrations {
    mounts: Vec<Mount>,
}

impl HostRegistrations {
    fn owner_of_overlap(&self, prefix: &str) -> Option<&ExtensionName> {
        self.mounts
            .iter()
            .find(|mount| overlaps(&mount.prefix, prefix))
            .map(|mount| &mount.owner)
    }
}

/// Two prefixes overlap when they are equal or one contains the other as
/// whole leading segments.
pub(crate) fn overlaps(left: &str, right: &str) -> bool {
    left == right
        || left
            .strip_prefix(right)
            .is_some_and(|rest| rest.starts_with('/'))
        || right
            .strip_prefix(left)
            .is_some_and(|rest| rest.starts_with('/'))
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
    /// Returns each mounted route prefix and router in registration order.
    pub(crate) fn host_mounts(&self) -> Vec<(String, Router)> {
        self.host_registrations()
            .mounts
            .iter()
            .map(|mount| (mount.prefix.clone(), mount.router.clone()))
            .collect()
    }
}
