use std::fmt;

use axum::Router;
use ripht_host::{MountPrefix, RouteMount};

use super::descriptor::{Capability, ExtensionName};
use super::error::ExtensionError;
use super::set::{ExtensionRegistry, RegisteredExtensions};

/// Registry handle for mounting Axum HTTP routes under a URL prefix beside PHP.
///
/// Obtained from [`ExtensionRegistry::host`] by an extension that declared
/// [`Capability::Host`]. Requests matching a mounted prefix are handled in Rust
/// without touching a PHP worker; everything else still routes to PHP.
///
/// ```rust,no_run
/// use ripht::App;
/// use ripht::advanced::extension::{Router, routing};
/// use ripht::advanced::serve::MountPrefix;
/// use ripht::extension::{
///     Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
///     ExtensionRegistry, ExtensionSet, ExtensionVersion,
/// };
///
/// struct Health;
///
/// impl EngineExtension for Health {
///     fn descriptor(&self) -> ExtensionDescriptor {
///         let name = ExtensionName::new("health").expect("valid name");
///         ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0))
///             .declares(Capability::Host)
///     }
///
///     fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
///         let router = Router::new().route("/", routing::get(|| async { "ok" }));
///         registry.host()?.mount(MountPrefix::new("/healthz")?, router)
///     }
/// }
///
/// fn main() -> ripht::Result<()> {
///     let app = App::discover("hello")?
///         .extensions(|| ExtensionSet::default().extension(Health).build());
///     app.serve("127.0.0.1:8747").workers(4).run()
/// }
/// ```
///
/// Mounted prefixes cannot overlap one another or the host's built-in status
/// path; overlapping mounts fail server startup with
/// [`ServeErrorKind::Extensions`](crate::ServeErrorKind::Extensions) before
/// binding or spawning workers.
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
    /// Mounts `router` under the validated URL `prefix`.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::RegistrationConflict`] if an earlier mount
    /// (from this extension or another) has the same prefix or overlaps it at
    /// path-segment boundaries (for example, `/api` and `/api/v1`).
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
    /// Returns the [`HostRegistry`] for mounting Rust HTTP routes beside PHP.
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

/// Returns all HTTP route mounts collected in `registered`, in registration
/// order.
///
/// Use this when building a custom [`ripht_host::ServerBuilder`] directly: pass
/// each mount to [`ServerBuilder::mount`](ripht_host::ServerBuilder::mount).
/// `App::serve` and `ServeBuilder::extensions` do this automatically.
#[must_use]
pub fn route_mounts(registered: &RegisteredExtensions) -> Vec<RouteMount> {
    registered.host_mounts()
}
