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

/// Registry handle for adding low-level native PHP functions to workers.
///
/// Obtained from [`ExtensionRegistry::php`] by an extension that declared
/// [`Capability::PhpNative`]. For ordinary application code, `App::function`
/// and `App::class` offer a higher-level safe API; use `PhpRegistry` when
/// packaging reusable extensions or registering raw Zend [`Function`] entries
/// and stateful closures.
///
/// Function names are compared ASCII case-insensitively, matching PHP's own
/// function table. Built-in names reserved by Ripht (including
/// `fastcgi_finish_request`) are always refused here.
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
    /// Registers a static slice of native PHP [`Function`] definitions.
    ///
    /// Each function's name, arginfo table, and handler pointer must live for
    /// `'static` because PHP retains pointers to them for the lifetime of the
    /// process. Validation is all-or-nothing: if any entry is rejected, none
    /// from `functions` are added.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] if any entry has no
    /// name, uses an invalid PHP identifier (see [`php_name_problem`]), uses a
    /// Ripht-reserved name (see [`builtin_function_names`]), or repeats a name
    /// within `functions`; returns [`ExtensionError::RegistrationConflict`] if
    /// another registration already claimed the name.
    pub fn register_functions(
        &mut self,
        functions: &'static [Function],
    ) -> Result<(), ExtensionError> {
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

    /// Registers a single native PHP function backed by a Rust closure that
    /// returns `fallback` on error or panic.
    ///
    /// The closure runs on the PHP execution thread inside [`Call`] and may
    /// capture state (kept alive for the process lifetime alongside PHP's
    /// function table). Panics are caught and return `fallback`, so captured
    /// state must remain usable if an earlier call panicked.
    ///
    /// `arg_info` holds the return-type row at index `0` followed by `num_args`
    /// parameter rows. All closure natives share one of PHP's six reserved
    /// function slots (`zend_get_resource_handle`); engine startup fails with
    /// `SapiError::NativeSlotUnavailable` if no slot is free.
    ///
    /// # Safety
    ///
    /// `arg_info` must satisfy [`OwnedFunction::new`]'s layout contract: row `0`
    /// built with [`ArgInfo::return_type`] or [`ArgInfo::return_type_nullable`],
    /// and every subsequent row built with [`ArgInfo::required`],
    /// [`ArgInfo::nullable`], [`ArgInfo::default_null`] or [`ArgInfo::optional`]
    /// pointing to `'static` NUL-terminated names.
    ///
    /// # Errors
    ///
    /// Returns the same validation and conflict errors as
    /// [`register_functions`](Self::register_functions), plus
    /// [`ExtensionError::InvalidRegistration`] if `arg_info` is missing its
    /// return-type row or has fewer than `num_args` parameter rows.
    pub unsafe fn register_function(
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

    /// Registers a single native PHP function backed by a Rust closure that
    /// throws [`PhpException`](crate::PhpException) on `Err` (or PHP `Error` on
    /// panic).
    ///
    /// PHP checks the arguments against `arg_info` before the closure runs, as it
    /// does for its own functions: a wrong type throws `TypeError`, a wrong number
    /// `ArgumentCountError`, and the calling file's `strict_types` decides which
    /// scalars are converted.
    ///
    /// Same lifetime, slot, and safety rules as [`register_function`](Self::register_function).
    ///
    /// # Safety
    ///
    /// Same `arg_info` layout contract as [`register_function`](Self::register_function).
    ///
    /// # Errors
    ///
    /// Same validation and conflict errors as [`register_function`](Self::register_function).
    pub unsafe fn function_throwing(
        &mut self,
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        handler: impl for<'f> Fn(&'f Call<'f>) -> PhpResult<PhpValue> + Send + Sync + 'static,
    ) -> Result<(), ExtensionError> {
        let key = self.validate(Some(name))?;
        // SAFETY: the caller guarantees `arg_info` meets the arginfo contract.
        let owned = unsafe { OwnedFunction::throwing_parsed(name, arg_info, num_args, handler) }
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
        // Leaked: PHP keeps the entries `native::Registrations::functions` takes.
        self.process_lifetime
            .get_or_init(|| Box::leak(self.functions.clone().into_boxed_slice()))
    }
}

impl ExtensionRegistry<'_> {
    /// Returns the [`PhpRegistry`] for registering native PHP functions in
    /// workers.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::PhpNative`].
    pub fn php(&mut self) -> Result<PhpRegistry<'_>, ExtensionError> {
        self.ensure_declared(Capability::PhpNative)?;

        Ok(self.ripht_natives())
    }

    /// The registry for natives a capability brings with it, owned by the
    /// extension that is registering, whether or not it declared
    /// [`Capability::PhpNative`].
    pub(super) fn ripht_natives(&mut self) -> PhpRegistry<'_> {
        let (extension, registrations) = self.php_parts();

        PhpRegistry {
            extension,
            registrations,
        }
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
    #[cfg(all(feature = "serve", feature = "native"))]
    pub(crate) fn php_function_owner(&self, name: &str) -> Option<&ExtensionName> {
        self.php_registrations()
            .owners
            .get(&name.as_bytes().to_ascii_lowercase())
    }
}

/// Returns all static native PHP [`Function`] definitions collected in
/// `registered`, in registration order.
///
/// Use this when configuring a custom worker SAPI yourself through
/// `ripht::advanced::execution::native::Registrations::configure` (alongside
/// [`owned_native_functions`]). The slice is leaked once per
/// `RegisteredExtensions` value to satisfy PHP's `'static` pointer lifetime.
#[must_use]
pub fn native_functions(registered: &RegisteredExtensions) -> &'static [Function] {
    registered.native_functions()
}

/// Returns all closure-backed [`OwnedFunction`] definitions collected in
/// `registered`, in registration order.
///
/// Pass alongside [`native_functions`] to
/// `ripht::advanced::execution::native::Registrations::owned_functions` before starting the
/// PHP engine.
#[must_use]
pub fn owned_native_functions(registered: &RegisteredExtensions) -> Vec<OwnedFunction> {
    registered.owned_native_functions().to_vec()
}
