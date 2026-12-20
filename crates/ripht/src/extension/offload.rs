//! The offload job registry.
//!
//! An offload job is a name the worker's PHP can call with one input string and
//! await one reply string. The call runs the job's Rust function on a pool thread
//! inside the worker; the function never enters the PHP engine. The bytes in and
//! out are opaque here: the registry maps a name to a function and knows nothing
//! of what either carries. Which jobs exist, and what their inputs mean, is the
//! policy of the extensions that register them.
//!
//! A job name follows the extension-name rule, 1 to 64 bytes of lowercase ASCII
//! letters, digits, `-`, and `_`, starting with a letter, and a refusal reports
//! the same rule text. A name belongs to the first extension that registers it in
//! the set's registration order; a later registration of it, from any extension
//! including the owner, is a [`ExtensionError::RegistrationConflict`], never a
//! replacement. Job names and duplex endpoint names are separate namespaces, so
//! one name may be both.
//!
//! Jobs are registered while the set builds, before any PHP runs, and the built
//! set is immutable, so the job table is fixed for the life of the process that
//! built it. The registry exists with the `native-functions` feature; without
//! it an `Offload` declaration is [`ExtensionError::CapabilityNotCompiled`].

use std::collections::BTreeMap;
use std::fmt;

use super::descriptor::{Capability, ExtensionName, name_problem};
use super::error::ExtensionError;
use super::set::ExtensionRegistry;

/// Runs one offload call: the input PHP passed, in; the reply bytes or an error
/// message, out.
///
/// The function runs on a pool thread inside the worker and must not call into
/// the PHP engine. A returned error reaches PHP as a thrown
/// `Ripht\Offload\JobFailed` carrying the message; a panic is contained on the
/// pool thread and reaches PHP as a host fault.
///
/// On Unix the pool thread blocks every signal except the synchronous faults. A
/// process the function starts inherits that mask, so `SIGTERM` and Ctrl-C do not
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
pub type OffloadJob = fn(&[u8]) -> Result<Vec<u8>, String>;

/// Registers named offload jobs the worker's PHP can call.
///
/// Obtained from [`ExtensionRegistry::offload`], which requires the extension to
/// have declared [`Capability::Offload`].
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
    /// Serves `name` with `job`.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] when `name` breaks the
    /// extension-name rule, with that rule's text as the reason, and
    /// [`ExtensionError::RegistrationConflict`] when any extension, this one
    /// included, already registered `name` as a job.
    pub fn job(&mut self, name: &str, job: OffloadJob) -> Result<(), ExtensionError> {
        if let Some(reason) = name_problem(name) {
            return Err(ExtensionError::InvalidRegistration {
                extension: self.extension.clone(),
                capability: Capability::Offload,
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
    /// Returns the offload job registry.
    ///
    /// The handle borrows the registry mutably, so it is taken one at a time: an
    /// extension that also opens duplex endpoints takes [`duplex`](Self::duplex)
    /// and this handle in sequence, not together.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::Offload`].
    pub fn offload(&mut self) -> Result<OffloadRegistry<'_>, ExtensionError> {
        self.require(Capability::Offload)?;

        let (extension, registrations) = self.offload_parts();

        Ok(OffloadRegistry {
            extension,
            registrations,
        })
    }
}
