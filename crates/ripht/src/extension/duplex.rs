//! Bidirectional byte channels (`ripht_duplex_open`) between PHP and worker-side
//! Rust handler threads.
//!
//! When PHP opens a named duplex endpoint (`ripht_duplex_open('echo')`), Ripht
//! creates a connected socket pair inside the worker process, gives PHP an
//! opaque integer handle, and spawns the registered Rust handler on its own OS
//! thread with the other end ([`DuplexSocket`]). The handler never enters the
//! PHP engine, and Ripht treats the bytes flowing across the channel as opaque.
//!
//! Duplex endpoints require
//! [`RuntimeFloorExtension`](crate::advanced::extension::RuntimeFloorExtension)
//! in the same [`ExtensionSet`](super::ExtensionSet). Endpoint names follow the
//! extension-name rule (1–64 lowercase ASCII letters, digits, `-`, or `_`,
//! starting with a letter) and are distinct from offload job and host call
//! namespaces.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use super::descriptor::{Capability, ExtensionName, name_problem};
use super::error::ExtensionError;
use super::floor::DuplexSocket;
use super::set::ExtensionRegistry;

/// A registered endpoint handler, shared by every endpoint opened with it.
pub(crate) type DuplexEndpoint = Arc<dyn Fn(DuplexSocket) + Send + Sync + 'static>;

/// Registry handle for registering named duplex byte-channel endpoints that PHP
/// can open with `ripht_duplex_open`.
///
/// Obtained from [`ExtensionRegistry::duplex`] by an extension that declared
/// [`Capability::Duplex`]. Pair with
/// [`RuntimeFloorExtension`](crate::advanced::extension::RuntimeFloorExtension)
/// in the same [`ExtensionSet`](super::ExtensionSet).
///
/// ```
/// use std::io::{Read, Write};
///
/// use ripht::advanced::extension::{DuplexSocket, RuntimeFloorExtension};
/// use ripht::extension::{
///     Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName,
///     ExtensionRegistry, ExtensionSet, ExtensionVersion,
/// };
///
/// fn echo(socket: DuplexSocket) {
///     let Ok(mut stream) = socket.into_std() else { return };
///     let mut received = Vec::new();
///     if stream.read_to_end(&mut received).is_ok() {
///         let _ = stream.write_all(&received);
///     }
/// }
///
/// struct Echo;
///
/// impl Extension for Echo {
///     fn descriptor(&self) -> ExtensionDescriptor {
///         let name = ExtensionName::new("echo").expect("valid name");
///         ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0))
///             .declares(Capability::Duplex)
///     }
///
///     fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
///         registry.duplex()?.register("echo", echo)
///     }
/// }
///
/// let registered = ExtensionSet::default()
///     .add(RuntimeFloorExtension)
///     .add(Echo)
///     .build()?;
/// assert_eq!(registered.descriptors().len(), 2);
/// # Ok::<(), ExtensionError>(())
/// ```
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
    /// Registers `handler` under endpoint `name`.
    ///
    /// Each time PHP calls `ripht_duplex_open(name)`, Ripht invokes `handler`
    /// on a dedicated OS thread inside the worker with its [`DuplexSocket`] end
    /// (convert via [`DuplexSocket::into_std`] or [`DuplexSocket::into_tokio`]).
    /// Never call into the PHP engine from `handler`. Dropping the socket closes
    /// the channel so PHP reads EOF.
    ///
    /// Captured state in `handler` lives for the process lifetime and is shared
    /// across concurrent opens of `name`. A panic inside `handler` is caught on
    /// that thread (closing its socket) while leaving `handler` registered, so
    /// captured state must remain usable after a panic.
    ///
    /// **Spawning subprocesses on Unix:** Handler threads block all
    /// asynchronous signals so PHP's signal handling stays predictable. Any
    /// subprocess started via `std::process::Command` inherits that blocked
    /// mask—meaning `SIGTERM` and `Ctrl-C` will not terminate it. Clear the
    /// signal mask in `pre_exec`:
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
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] if `name` breaks the
    /// extension-name rule, or [`ExtensionError::RegistrationConflict`] if any
    /// extension (including this one) already registered `name`.
    pub fn register(
        &mut self,
        name: &str,
        handler: impl Fn(DuplexSocket) + Send + Sync + 'static,
    ) -> Result<(), ExtensionError> {
        if let Some(reason) = name_problem(name) {
            return Err(ExtensionError::InvalidRegistration {
                extension: self.extension.clone(),
                capability: Capability::Duplex,
                key: name.to_string(),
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
    endpoints: BTreeMap<String, (ExtensionName, DuplexEndpoint)>,
}

impl DuplexRegistrations {
    /// Returns every registered handler by name, sharing each handler.
    pub(crate) fn table(&self) -> BTreeMap<String, DuplexEndpoint> {
        self.endpoints
            .iter()
            .map(|(name, (_, handler))| (name.clone(), Arc::clone(handler)))
            .collect()
    }
}

impl ExtensionRegistry<'_> {
    /// Returns the [`DuplexRegistry`] for registering named bidirectional byte
    /// channels PHP opens with `ripht_duplex_open`.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::Duplex`].
    pub fn duplex(&mut self) -> Result<DuplexRegistry<'_>, ExtensionError> {
        self.ensure_declared(Capability::Duplex)?;

        let (extension, registrations) = self.duplex_parts();

        Ok(DuplexRegistry {
            extension,
            registrations,
        })
    }
}
