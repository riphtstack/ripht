//! Worker-local background Rust jobs (`ripht_offload_call`) invoked from PHP.
//!
//! When PHP calls `ripht_offload_call('shout', $bytes)`, Ripht copies the input
//! bytes, queues the named Rust function on a worker-local thread pool, and
//! immediately returns a pollable handle (`ripht_fd_*`) for PHP to read the
//! reply from. The reply starts with a single status byte: `0` followed by
//! reply bytes (`Ok`), `1` followed by a UTF-8 error message (`Err`), or `2` if
//! the job panicked.
//!
//! Offload jobs run inside each PHP worker (never entering the PHP engine) and
//! require
//! [`RuntimeFloorExtension`](crate::advanced::extension::RuntimeFloorExtension)
//! in the same [`ExtensionSet`](super::ExtensionSet). For work that needs state
//! shared across all workers on the HTTP server's Tokio runtime, use
//! [`Capability::HostCall`] instead.

use std::collections::BTreeMap;
use std::fmt;

use super::descriptor::{Capability, ExtensionName, name_problem};
use super::error::ExtensionError;
use super::set::ExtensionRegistry;

/// Function pointer signature for a worker-local background offload job.
///
/// Receives a copy of the raw input bytes PHP passed to `ripht_offload_call`
/// and returns reply bytes (`Ok`) or an error message (`Err`). Runs on a
/// worker-local thread pool and must never call into the PHP engine. Panics are
/// caught on the pool thread and reported back to PHP as status byte `2`.
///
/// **Spawning subprocesses on Unix:** Pool threads block all asynchronous
/// signals so PHP's signal handling stays predictable. Clear the signal mask in
/// `pre_exec` before launching a child process so `SIGTERM` and `Ctrl-C` still
/// terminate it:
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
pub type OffloadJob = fn(&[u8]) -> Result<Vec<u8>, String>;

/// Registry handle for registering worker-local background Rust jobs that PHP
/// calls with `ripht_offload_call`.
///
/// Obtained from [`ExtensionRegistry::offload`] by an extension that declared
/// [`Capability::Offload`]. Pair with
/// [`RuntimeFloorExtension`](crate::advanced::extension::RuntimeFloorExtension)
/// in the same [`ExtensionSet`](super::ExtensionSet).
///
/// ```
/// use ripht::advanced::extension::RuntimeFloorExtension;
/// use ripht::extension::{
///     Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName,
///     ExtensionRegistry, ExtensionSet, ExtensionVersion,
/// };
///
/// fn shout(input: &[u8]) -> Result<Vec<u8>, String> {
///     Ok(input.to_ascii_uppercase())
/// }
///
/// struct Shout;
///
/// impl Extension for Shout {
///     fn descriptor(&self) -> ExtensionDescriptor {
///         let name = ExtensionName::new("shout").expect("valid name");
///         ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0))
///             .declares(Capability::Offload)
///     }
///
///     fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
///         registry.offload()?.register("shout", shout)
///     }
/// }
///
/// let registered = ExtensionSet::default()
///     .add(RuntimeFloorExtension)
///     .add(Shout)
///     .build()?;
/// assert_eq!(registered.descriptors().len(), 2);
/// # Ok::<(), ExtensionError>(())
/// ```
pub struct OffloadRegistry<'registration> {
    extension: &'registration ExtensionName,
    registrations: &'registration mut OffloadRegistrations,
}

impl fmt::Debug for OffloadRegistry<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OffloadRegistry")
            .field("extension", &self.extension)
            .finish_non_exhaustive()
    }
}

impl OffloadRegistry<'_> {
    /// Registers background job `job` under `name`.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] if `name` breaks the
    /// extension-name rule, or [`ExtensionError::RegistrationConflict`] if any
    /// extension (including this one) already registered `name`.
    pub fn register(&mut self, name: &str, job: OffloadJob) -> Result<(), ExtensionError> {
        if let Some(reason) = name_problem(name) {
            return Err(ExtensionError::InvalidRegistration {
                extension: self.extension.clone(),
                capability: Capability::Offload,
                key: name.to_string(),
                reason,
            });
        }

        if let Some((owner, _)) = self.registrations.jobs.get(name) {
            return Err(ExtensionError::RegistrationConflict {
                extension: self.extension.clone(),
                owner: owner.clone(),
                capability: Capability::Offload,
                key: name.to_string(),
            });
        }

        self.registrations
            .jobs
            .insert(name.to_string(), (self.extension.clone(), job));

        Ok(())
    }
}

/// Offload jobs contributed by every registered extension, keyed by name.
#[derive(Default)]
pub(super) struct OffloadRegistrations {
    jobs: BTreeMap<String, (ExtensionName, OffloadJob)>,
}

impl OffloadRegistrations {
    /// Returns every registered job by name.
    pub(crate) fn table(&self) -> BTreeMap<String, OffloadJob> {
        self.jobs
            .iter()
            .map(|(name, (_, job))| (name.clone(), *job))
            .collect()
    }
}

impl ExtensionRegistry<'_> {
    /// Returns the [`OffloadRegistry`] for registering worker-local background
    /// Rust jobs PHP calls with `ripht_offload_call`.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::Offload`].
    pub fn offload(&mut self) -> Result<OffloadRegistry<'_>, ExtensionError> {
        self.ensure_declared(Capability::Offload)?;

        let (extension, registrations) = self.offload_parts();

        Ok(OffloadRegistry {
            extension,
            registrations,
        })
    }
}
