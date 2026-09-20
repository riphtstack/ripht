use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use ripht_php_sapi::native::Function;

use super::descriptor::{Capability, ExtensionName};
use super::error::ExtensionError;
use super::set::{ExtensionRegistry, RegisteredExtensions};

/// Function names Ripht registers for itself before any extension.
const RESERVED_FUNCTION_NAMES: [&str; 1] = ["fastcgi_finish_request"];

/// Registers native PHP functions on the worker.
///
/// Obtained from [`ExtensionRegistry::php`], which requires the extension to
/// have declared [`Capability::PhpNative`]. PHP compares function names without
/// regard to ASCII case, so the registry does too. [`Function`] belongs to
/// `ripht-php-sapi`, so its shape follows that crate's releases.
pub struct PhpRegistry<'registration> {
    extension: &'registration ExtensionName,
    registrations: &'registration mut PhpRegistrations,
}

impl fmt::Debug for PhpRegistry<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PhpRegistry")
            .field("extension", &self.extension)
            .finish_non_exhaustive()
    }
}

impl PhpRegistry<'_> {
    /// Adds native functions.
    ///
    /// Each entry keeps its name, arginfo, and handler alive for the life of
    /// the process, as [`Function::new_unchecked`] requires. Nothing is
    /// registered when any entry is refused.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] for an unnamed or
    /// reserved name, or a name repeated within `functions`, and
    /// [`ExtensionError::RegistrationConflict`] for a name another extension
    /// already registered.
    pub fn functions(&mut self, functions: &'static [Function]) -> Result<(), ExtensionError> {
        let mut added = Vec::with_capacity(functions.len());

        for function in functions {
            let key = self.claim(function, &added)?;

            added.push(key);
        }

        for (key, function) in added.into_iter().zip(functions) {
            self.registrations
                .owners
                .insert(key, self.extension.clone());
            self.registrations.functions.push(*function);
        }

        Ok(())
    }

    fn claim(&self, function: &Function, added: &[String]) -> Result<String, ExtensionError> {
        let Some(name) = function.name() else {
            return Err(self.invalid("a function has no name"));
        };
        let key = name.to_string_lossy().to_ascii_lowercase();

        if key.is_empty() {
            return Err(self.invalid("a function name is empty"));
        }

        if RESERVED_FUNCTION_NAMES.contains(&key.as_str()) {
            return Err(self.invalid("a function name is reserved by Ripht"));
        }

        if added.contains(&key) {
            return Err(self.invalid("a function name repeats within one registration"));
        }

        match self.registrations.owners.get(&key) {
            Some(owner) => Err(ExtensionError::RegistrationConflict {
                extension: self.extension.clone(),
                owner: owner.clone(),
                capability: Capability::PhpNative,
                key,
            }),
            None => Ok(key),
        }
    }

    fn invalid(&self, reason: &'static str) -> ExtensionError {
        ExtensionError::InvalidRegistration {
            extension: self.extension.clone(),
            capability: Capability::PhpNative,
            reason,
        }
    }
}

/// Native functions contributed by every registered extension.
#[derive(Default)]
pub(super) struct PhpRegistrations {
    functions: Vec<Function>,
    owners: BTreeMap<String, ExtensionName>,
    process_lifetime: OnceLock<&'static [Function]>,
}

impl PhpRegistrations {
    fn process_lifetime(&self) -> &'static [Function] {
        self.process_lifetime
            .get_or_init(|| Box::leak(self.functions.clone().into_boxed_slice()))
    }
}

impl ExtensionRegistry<'_> {
    /// Returns the native PHP function registry.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::PhpNative`].
    pub fn php(&mut self) -> Result<PhpRegistry<'_>, ExtensionError> {
        self.require(Capability::PhpNative)?;

        let (extension, registrations) = self.php_parts();

        Ok(PhpRegistry {
            extension,
            registrations,
        })
    }
}

impl RegisteredExtensions {
    /// Returns every registered native function in registration order.
    ///
    /// The slice lives for the life of the process, which is how
    /// `ripht::advanced::execution::native::configure` requires it. It
    /// is created on first call and reused afterward. Use it when you
    /// configure the SAPI yourself; `run_application_worker_with` does so for
    /// you when the `serve` feature is on.
    #[must_use]
    pub fn native_functions(&self) -> &'static [Function] {
        self.php_registrations().process_lifetime()
    }
}
