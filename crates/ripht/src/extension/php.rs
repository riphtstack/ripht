use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::OnceLock;

use ripht_php_sapi::native::{Function, builtin_function_names};

use super::descriptor::{Capability, ExtensionName};
use super::error::ExtensionError;
use super::set::{ExtensionRegistry, RegisteredExtensions};

/// Registers native PHP functions on the worker.
///
/// Obtained from [`ExtensionRegistry::php`], which requires the extension to
/// have declared [`Capability::PhpNative`]. PHP compares function names without
/// regard to ASCII case, so the registry does too, on the raw bytes of each
/// name. [`Function`] belongs to `ripht-php-sapi`, so its shape follows that
/// crate's releases.
///
/// The registry refuses `fastcgi_finish_request` whatever the SAPI's
/// `fastcgi_finish_request_compatibility` flag says. A consumer that owns its
/// `SapiConfig` and turns that flag off registers a function of that name
/// itself, through `native::configure`, outside the registry.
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
    /// The name and arginfo of each entry, and its handler, must live for the
    /// life of the process, as [`Function::new_unchecked`] requires: PHP keeps
    /// pointers to them. Nothing is registered when any entry is refused.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] for an unnamed or empty
    /// name, a name Ripht registers itself (see
    /// [`builtin_function_names`]; refused even when the SAPI's
    /// `fastcgi_finish_request_compatibility` flag is off), or a name repeated
    /// within `functions`, and
    /// [`ExtensionError::RegistrationConflict`] for a name another extension, or
    /// this one in an earlier call, already registered.
    pub fn functions(&mut self, functions: &'static [Function]) -> Result<(), ExtensionError> {
        let mut added = Vec::with_capacity(functions.len());
        let mut seen = HashSet::with_capacity(functions.len());

        for function in functions {
            let key = self.validate(function)?;

            if !seen.insert(key.clone()) {
                return Err(self.invalid("a function name repeats within one registration"));
            }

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

    /// Returns the lowercase byte key of `function`, or the reason to refuse it.
    fn validate(&self, function: &Function) -> Result<Vec<u8>, ExtensionError> {
        let Some(name) = function.name() else {
            return Err(self.invalid("a function has no name"));
        };

        if name.to_bytes().is_empty() {
            return Err(self.invalid("a function name is empty"));
        }

        if builtin_function_names()
            .any(|builtin| builtin.to_bytes().eq_ignore_ascii_case(name.to_bytes()))
        {
            return Err(self.invalid("a function name is reserved by Ripht"));
        }

        let key = name.to_bytes().to_ascii_lowercase();

        match self.registrations.owners.get(&key) {
            Some(owner) => Err(ExtensionError::RegistrationConflict {
                extension: self.extension.clone(),
                owner: owner.clone(),
                capability: Capability::PhpNative,
                key: name.to_string_lossy().into_owned(),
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
    owners: BTreeMap<Vec<u8>, ExtensionName>,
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
    /// The handle borrows the registry mutably, so it is taken one at a time:
    /// an extension that also mounts routes takes [`host`](Self::host) and this
    /// handle in sequence, not together.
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
    pub(crate) fn native_functions(&self) -> &'static [Function] {
        self.php_registrations().process_lifetime()
    }
}

/// Returns every native function `registered` collected, in registration order.
///
/// Use this when you configure the SAPI yourself, for a worker your application
/// owns; pass the slice to `ripht::advanced::execution::native::configure`
/// before the engine starts. `run_application_worker_with` does that for the
/// standard worker when the `serve` feature is on.
///
/// The registry never contains `fastcgi_finish_request`, and refuses that name
/// from an extension, whatever the SAPI's `fastcgi_finish_request_compatibility`
/// flag says. A consumer that owns its `SapiConfig` with the flag off registers
/// a function of that name itself, outside the registry.
///
/// The slice is created on the first call for each `registered` value and then
/// leaked, so it lives for the life of the process: `native::configure`
/// requires `'static`. Later calls on the same value return the same slice.
#[must_use]
pub fn native_functions(registered: &RegisteredExtensions) -> &'static [Function] {
    registered.native_functions()
}
