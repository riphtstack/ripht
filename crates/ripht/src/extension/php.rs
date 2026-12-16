use std::collections::{BTreeMap, HashSet};
use std::ffi::CStr;
use std::fmt;
use std::sync::OnceLock;

use ripht_php_sapi::SapiError;
use ripht_php_sapi::native::{
    ArgInfo, Call, Function, NativeResult, OwnedFunction, PhpResult, PhpValue,
    builtin_function_names, php_name_problem,
};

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
    /// Returns [`ExtensionError::InvalidRegistration`] for an unnamed entry, a
    /// name a PHP script could not declare (see [`php_name_problem`]), a name Ripht
    /// registers itself (see
    /// [`builtin_function_names`]; refused even when the SAPI's
    /// `fastcgi_finish_request_compatibility` flag is off), or a name repeated
    /// within `functions`, and
    /// [`ExtensionError::RegistrationConflict`] for a name another extension, or
    /// this one in an earlier call, already registered.
    pub fn functions(&mut self, functions: &'static [Function]) -> Result<(), ExtensionError> {
        let mut added = Vec::with_capacity(functions.len());
        let mut seen = HashSet::with_capacity(functions.len());

        for function in functions {
            let key = self.validate(function.name())?;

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

    /// Adds one native function whose handler is a closure.
    ///
    /// The handler may own values the host hands it: pass a closure that
    /// captures them. PHP calls it for every call of `name`, on the thread that
    /// runs PHP, inside a [`Call`] that ends with the call. An `Err` from the
    /// handler, or a panic, makes the call return `fallback`.
    ///
    /// `arg_info` is the function's whole arginfo table: the return-type row
    /// first, then one row per parameter. `num_args` is how many parameter rows
    /// follow, as on [`Function::new_unchecked`].
    ///
    /// The registry keeps the closure, with what it captured, for as long as the
    /// extension set is installed, and the engine keeps it for the life of the
    /// process: PHP's function table is process-wide and never forgets a
    /// function. A panic in the handler is contained as in any native and
    /// leaves the closure registered, so its captured state must stay usable
    /// after a call that panics partway. A fork child spawned by
    /// `ripht_process_run` builds its own extension set, and with it its own
    /// closure.
    ///
    /// Closure natives together take one of the six reserved function slots PHP
    /// hands out per process (`zend_get_resource_handle`). When none is free at
    /// startup, the engine refuses to start with
    /// `SapiError::NativeSlotUnavailable`.
    ///
    /// # Safety
    ///
    /// `arg_info` must meet the arginfo contract of
    /// [`Function::new_unchecked`], spelled out on
    /// [`OwnedFunction::new`](ripht_php_sapi::native::OwnedFunction::new): row 0
    /// a return-type row ([`ArgInfo::return_type`] or
    /// [`ArgInfo::return_type_nullable`]), every later row a parameter row
    /// ([`ArgInfo::required`] or [`ArgInfo::nullable`]) whose name points to a
    /// process-lifetime nul-terminated string.
    ///
    /// # Errors
    ///
    /// As [`functions`](Self::functions), and
    /// [`ExtensionError::InvalidRegistration`] when `arg_info` has no
    /// return-type row or fewer parameter rows than `num_args`.
    pub unsafe fn function(
        &mut self,
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        fallback: PhpValue,
        handler: impl for<'f> Fn(&'f Call<'f>) -> NativeResult<PhpValue> + Send + Sync + 'static,
    ) -> Result<(), ExtensionError> {
        let key = self.validate(Some(name))?;
        // SAFETY: the caller guarantees `arg_info` meets the arginfo contract.
        let owned = unsafe { OwnedFunction::new(name, arg_info, num_args, fallback, handler) }
            .map_err(|error| self.refused(error))?;

        self.add_owned(key, owned);

        Ok(())
    }

    /// Adds one native function whose handler is a closure that throws its
    /// errors as PHP exceptions.
    ///
    /// [`function`](Self::function) with a handler returning [`PhpResult`]: an
    /// `Err` is thrown as the exception it describes, and a panic throws `Error`.
    ///
    /// # Safety
    ///
    /// As [`function`](Self::function).
    ///
    /// # Errors
    ///
    /// As [`function`](Self::function).
    pub unsafe fn function_throwing(
        &mut self,
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        handler: impl for<'f> Fn(&'f Call<'f>) -> PhpResult<PhpValue> + Send + Sync + 'static,
    ) -> Result<(), ExtensionError> {
        let key = self.validate(Some(name))?;
        // SAFETY: the caller guarantees `arg_info` meets the arginfo contract.
        let owned = unsafe { OwnedFunction::throwing(name, arg_info, num_args, handler) }
            .map_err(|error| self.refused(error))?;

        self.add_owned(key, owned);

        Ok(())
    }

    fn add_owned(&mut self, key: Vec<u8>, owned: OwnedFunction) {
        self.registrations
            .owners
            .insert(key, self.extension.clone());
        self.registrations.owned.push(owned);
    }

    fn refused(&self, error: SapiError) -> ExtensionError {
        match error {
            SapiError::InvalidNativeFunction { reason, .. } => self.invalid(reason),
            _ => self.invalid("the function cannot be built"),
        }
    }

    /// Returns the lowercase byte key of `name`, or the reason to refuse it.
    fn validate(&self, name: Option<&CStr>) -> Result<Vec<u8>, ExtensionError> {
        let Some(name) = name else {
            return Err(self.invalid("a function has no name"));
        };

        if let Some(reason) = php_name_problem(name.to_bytes()) {
            return Err(self.invalid(reason));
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
    owned: Vec<OwnedFunction>,
    owners: BTreeMap<Vec<u8>, ExtensionName>,
    process_lifetime: OnceLock<&'static [Function]>,
}

impl PhpRegistrations {
    fn process_lifetime(&self) -> &'static [Function] {
        // Leaked: `native::configure_owned` takes `&'static [Function]`
        // (ripht-php-sapi `sapi/native/owned.rs:247`), since PHP keeps the entries.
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

#[cfg(feature = "serve")]
impl ExtensionRegistry<'_> {
    /// Registers natives a capability brings with it, owned by the extension
    /// that is registering, whether or not it declared
    /// [`Capability::PhpNative`].
    pub(super) fn ripht_natives(
        &mut self,
        functions: &'static [Function],
    ) -> Result<(), ExtensionError> {
        let (extension, registrations) = self.php_parts();

        PhpRegistry {
            extension,
            registrations,
        }
        .functions(functions)
    }
}

impl RegisteredExtensions {
    /// Returns every registered native function in registration order.
    pub(crate) fn native_functions(&self) -> &'static [Function] {
        self.php_registrations().process_lifetime()
    }

    /// Returns every registered closure native in registration order.
    pub(crate) fn owned_native_functions(&self) -> &[OwnedFunction] {
        &self.php_registrations().owned
    }

    /// The extension that registered a native function PHP keys as `name`.
    #[cfg(all(feature = "serve", feature = "native-functions"))]
    pub(crate) fn php_function_owner(&self, name: &str) -> Option<&ExtensionName> {
        self.php_registrations()
            .owners
            .get(&name.as_bytes().to_ascii_lowercase())
    }
}

/// Returns every native function `registered` collected, in registration order.
///
/// Use this when you configure the SAPI yourself, for a worker your application
/// owns; pass the slice to `ripht::advanced::execution::native::configure`
/// before the engine starts. `run_application_worker_with` does that for the
/// standard worker when the `serve` feature is on.
///
/// Functions registered with [`PhpRegistry::function`] or
/// [`PhpRegistry::function_throwing`] are not in this slice:
/// [`owned_native_functions`] returns them, for
/// `ripht::advanced::execution::native::configure_owned`.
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

/// Returns every closure native `registered` collected, in registration order.
///
/// The counterpart of [`native_functions`] for functions registered with
/// [`PhpRegistry::function`] and [`PhpRegistry::function_throwing`]. Pass both
/// to `ripht::advanced::execution::native::configure_owned` before the engine
/// starts. Each returned value shares its closure with the registry.
#[must_use]
pub fn owned_native_functions(registered: &RegisteredExtensions) -> Vec<OwnedFunction> {
    registered.owned_native_functions().to_vec()
}
