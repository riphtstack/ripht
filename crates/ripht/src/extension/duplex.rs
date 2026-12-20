//! The duplex endpoint registry.
//!
//! A duplex endpoint is a name the worker's PHP can open. Opening one gives PHP
//! one end of a connected socket and hands the other end to the endpoint's
//! handler, which runs on its own OS thread inside the worker and never enters
//! the PHP engine. The bytes that cross the socket are opaque here: the
//! registry maps a name to a handler and knows nothing of what either side
//! says. Which endpoints exist, and what their frames mean, is the policy of
//! the extensions that register them.
//!
//! An endpoint name follows the extension-name rule, 1 to 64 bytes of
//! lowercase ASCII letters, digits, `-`, and `_`, starting with a letter, and
//! a refusal reports the same rule text. A name belongs to the first extension
//! that registers it in the set's registration order; a later registration of
//! it, from any extension including the owner, is a
//! [`ExtensionError::RegistrationConflict`], never a replacement. Registration
//! order is deterministic, so the reported owner does not depend on the order
//! extensions were added to the set.
//!
//! Endpoints are registered while the set builds, before any PHP runs, and the
//! built set is immutable, so the endpoint table is fixed for the life of the
//! process that built it. The registry exists wherever the `native-functions`
//! feature is compiled; without it a `Duplex` declaration is
//! [`ExtensionError::CapabilityNotCompiled`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use super::descriptor::{Capability, ExtensionName, name_problem};
use super::error::ExtensionError;
use super::floor::DuplexSocket;
use super::set::ExtensionRegistry;

/// A registered endpoint handler, shared by every endpoint opened with it.
pub(crate) type DuplexHandler = Arc<dyn Fn(DuplexSocket) + Send + Sync + 'static>;

/// Registers named duplex endpoints the worker's PHP can open.
///
/// Obtained from [`ExtensionRegistry::duplex`], which requires the extension
/// to have declared [`Capability::Duplex`].
pub struct DuplexRegistry<'registration> {
    extension: &'registration ExtensionName,
    registrations: &'registration mut DuplexRegistrations,
}

impl fmt::Debug for DuplexRegistry<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DuplexRegistry")
            .field("extension", &self.extension)
            .finish_non_exhaustive()
    }
}

impl DuplexRegistry<'_> {
    /// Serves `name` with `handler`.
    ///
    /// The handler owns its end of the socket exclusively and runs on its own OS
    /// thread inside the worker; it must not call into the PHP engine. It converts
    /// the socket with [`DuplexSocket::into_std`] or [`DuplexSocket::into_tokio`].
    /// Dropping the socket closes the endpoint, and PHP reads end-of-file.
    ///
    /// On Unix the thread blocks every signal except the synchronous faults. A
    /// process the handler starts inherits that mask, so `SIGTERM` and Ctrl-C do not
    /// end it and a shell's `wait` can hang. Clear the mask in the child:
    ///
    /// ```
    /// # #[cfg(unix)]
    /// # fn main() -> std::io::Result<()> {
    /// use std::os::unix::process::CommandExt;
    ///
    /// let mut command = std::process::Command::new("true");
    ///
    /// // SAFETY: both calls are async-signal-safe.
    /// unsafe {
    ///     command.pre_exec(|| {
    ///         let mut none: libc::sigset_t = std::mem::zeroed();
    ///         libc::sigemptyset(&raw mut none);
    ///         libc::pthread_sigmask(libc::SIG_SETMASK, &raw const none, std::ptr::null_mut());
    ///         Ok(())
    ///     });
    /// }
    /// # assert!(command.status()?.success());
    /// # Ok(())
    /// # }
    /// # #[cfg(not(unix))]
    /// # fn main() {}
    /// ```
    ///
    /// The handler may own values the host hands it: pass a closure that captures
    /// them. Every endpoint opened under `name` calls that one closure, each on its
    /// own thread, and the registry keeps it, with what it captured, for as long as
    /// the extension set is installed: the life of the process, since the PHP engine
    /// the endpoints serve is process-wide. A panic in the handler ends that
    /// endpoint's thread and leaves the handler registered, so its captured state
    /// must stay usable after a call that panics partway.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] when `name` breaks the
    /// extension-name rule, with that rule's text as the reason, and
    /// [`ExtensionError::RegistrationConflict`] when any extension, this one
    /// included, already registered `name`.
    pub fn endpoint(
        &mut self,
        name: &str,
        handler: impl Fn(DuplexSocket) + Send + Sync + 'static,
    ) -> Result<(), ExtensionError> {
        if let Some(reason) = name_problem(name) {
            return Err(ExtensionError::InvalidRegistration {
                extension: self.extension.clone(),
                capability: Capability::Duplex,
                reason,
            });
        }

        if let Some((owner, _)) = self.registrations.endpoints.get(name) {
            return Err(ExtensionError::RegistrationConflict {
                extension: self.extension.clone(),
                owner: owner.clone(),
                capability: Capability::Duplex,
                key: name.to_string(),
            });
        }

        self.registrations.endpoints.insert(
            name.to_string(),
            (self.extension.clone(), Arc::new(handler)),
        );

        Ok(())
    }
}

/// Duplex endpoints contributed by every registered extension, keyed by name.
#[derive(Default)]
pub(super) struct DuplexRegistrations {
    endpoints: BTreeMap<String, (ExtensionName, DuplexHandler)>,
}

impl DuplexRegistrations {
    /// Returns every registered handler by name, sharing each handler.
    pub(crate) fn table(&self) -> BTreeMap<String, DuplexHandler> {
        self.endpoints
            .iter()
            .map(|(name, (_, handler))| (name.clone(), Arc::clone(handler)))
            .collect()
    }
}

impl ExtensionRegistry<'_> {
    /// Returns the duplex endpoint registry.
    ///
    /// The handle borrows the registry mutably, so it is taken one at a time:
    /// an extension that also registers native functions takes
    /// [`php`](Self::php) and this handle in sequence, not together.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::Duplex`].
    pub fn duplex(&mut self) -> Result<DuplexRegistry<'_>, ExtensionError> {
        self.require(Capability::Duplex)?;

        let (extension, registrations) = self.duplex_parts();

        Ok(DuplexRegistry {
            extension,
            registrations,
        })
    }
}
