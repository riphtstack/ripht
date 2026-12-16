//! The host call registry, and the native PHP calls it through.
//!
//! A host call is a name the worker's PHP calls with
//! `Ripht\Host\Native\call($name, $payload, $timeout)`. The host runs the async
//! handler registered under the name, in the host process, and PHP receives
//! the bytes it returns. The registry maps names to handlers; what a payload
//! means is the policy of the extension that registers it.
//!
//! A name follows the extension-name rule, and belongs to the first extension
//! that registers it; a later registration of it is a
//! [`ExtensionError::RegistrationConflict`]. Host call names, offload job names
//! and duplex endpoint names are separate namespaces.
//!
//! The registry exists with the `serve` feature, because the host runs the
//! handlers; the native registers in a worker built with `native-functions`
//! whose set declares [`Capability::HostCall`].

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;

use axum::body::Bytes;
use ripht_host::{HostCall, HostCalls};

use super::descriptor::{Capability, ExtensionName, name_problem};
use super::error::ExtensionError;
use super::set::{ExtensionRegistry, RegisteredExtensions};

/// Registers named handlers the host runs when the worker's PHP calls them.
///
/// Obtained from [`ExtensionRegistry::host_calls`], which requires the
/// extension to have declared [`Capability::HostCall`]. What a handler is
/// promised is on [`HostCalls`]; what PHP sees, a `RuntimeException` whose
/// message starts with the reason and whose code is its number, is in
/// [Host calls](https://github.com/riphtstack/ripht/blob/main/docs/extending.md#host-calls).
pub struct HostCallRegistry<'registration> {
    extension: &'registration ExtensionName,
    registrations: &'registration mut HostCallRegistrations,
}

impl fmt::Debug for HostCallRegistry<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostCallRegistry")
            .field("extension", &self.extension)
            .finish_non_exhaustive()
    }
}

impl HostCallRegistry<'_> {
    /// Serves `name` with `handler`.
    ///
    /// ```text
    /// registry.host_calls()?.handler("thumbnail", |call: HostCall| async move {
    ///     render_thumbnail(call.payload()).await.map_err(|error| error.to_string())
    /// })
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] when `name` breaks the
    /// extension-name rule, with that rule's text as the reason, and
    /// [`ExtensionError::RegistrationConflict`] when any extension, this one
    /// included, already registered `name` as a host call.
    pub fn handler<F, Fut>(&mut self, name: &str, handler: F) -> Result<(), ExtensionError>
    where
        F: Fn(HostCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Bytes, String>> + Send + 'static,
    {
        if let Some(reason) = name_problem(name) {
            return Err(ExtensionError::InvalidRegistration {
                extension: self.extension.clone(),
                capability: Capability::HostCall,
                reason,
            });
        }

        if let Some(owner) = self.registrations.owners.get(name) {
            return Err(ExtensionError::RegistrationConflict {
                extension: self.extension.clone(),
                owner: owner.clone(),
                capability: Capability::HostCall,
                key: name.to_string(),
            });
        }

        self.registrations
            .owners
            .insert(name.to_string(), self.extension.clone());
        self.registrations.calls.handler(name, handler);

        Ok(())
    }
}

/// Host calls contributed by every registered extension.
#[derive(Default)]
pub(super) struct HostCallRegistrations {
    owners: BTreeMap<String, ExtensionName>,
    calls: HostCalls,
}

impl ExtensionRegistry<'_> {
    /// Returns the host call registry.
    ///
    /// The handle borrows the registry mutably, so it is taken one at a time,
    /// as the other handles are.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::UndeclaredCapability`] unless the extension
    /// declared [`Capability::HostCall`].
    pub fn host_calls(&mut self) -> Result<HostCallRegistry<'_>, ExtensionError> {
        self.require(Capability::HostCall)?;

        let (extension, registrations) = self.host_call_parts();

        Ok(HostCallRegistry {
            extension,
            registrations,
        })
    }
}

/// Returns every host call handler `registered` collected.
///
/// Use this when your application owns its `ServerBuilder`: pass the value to
/// [`ServerBuilder::host_calls`](ripht_host::ServerBuilder::host_calls).
/// `ServeBuilder::extensions`, `App::serve` and `App::pool` do that for the
/// standard host.
#[must_use]
pub fn host_calls(registered: &RegisteredExtensions) -> HostCalls {
    registered.host_call_registrations().calls.clone()
}

#[cfg(feature = "native-functions")]
pub(super) use native_call::{NATIVES, failure};

/// `Ripht\Host\Native\call`, the worker side of a host call.
#[cfg(feature = "native-functions")]
mod native_call {
    use std::ffi::c_void;
    use std::time::Duration;

    use ripht_php_sapi::native::{
        self, ArgInfo, Call, Function, NativeType, PhpException, PhpResult, PhpValue, ReturnValue,
        ZvalRef,
    };
    use ripht_php_worker::{
        DEFAULT_HOST_CALL_TIMEOUT, HostCallFailure, HostCallResult, HostPort, MAX_HOST_CALL_TIMEOUT,
    };

    use crate::extension::descriptor::name_problem;
    use crate::extension::host_control::call_timeout;

    /// `string $name, string $payload = '', ?float $timeout = null): string`.
    static ARGINFO: [ArgInfo; 4] = [
        ArgInfo::return_type(NativeType::String, 1),
        ArgInfo::required(c"name".as_ptr(), NativeType::String),
        ArgInfo::optional(c"payload".as_ptr(), NativeType::String, c"''"),
        ArgInfo::default_null(c"timeout".as_ptr(), NativeType::Float),
    ];

    /// The native a set that declares [`Capability::HostCall`] registers once.
    ///
    /// [`Capability::HostCall`]: crate::extension::Capability::HostCall
    pub(in crate::extension) static NATIVES: [Function; 1] = [
        // SAFETY: the name and arginfo point to immutable static data, the
        // arginfo has one return row and three parameter rows, and the handler
        // uses PHP's native function calling convention.
        unsafe {
            Function::new_unchecked(
                c"Ripht\\Host\\Native\\call".as_ptr(),
                zif_call,
                ARGINFO.as_ptr().cast(),
                3,
            )
        },
    ];

    unsafe extern "C" fn zif_call(execute_data: *mut c_void, return_value: *mut ReturnValue) {
        // SAFETY: PHP supplies both pointers for this active native invocation;
        // `invoke_throwing` validates them, contains Rust panics, and throws
        // the handler's error.
        let _ = unsafe { native::invoke_throwing(execute_data, return_value, call) };
    }

    /// Reads the arguments, waits for the host, and returns its bytes or throws
    /// why there are none.
    fn call(call: &Call<'_>) -> PhpResult<PhpValue> {
        let name = call.typed_arg(1, ZvalRef::bytes)?;
        let payload = match call.num_args() {
            0 | 1 => &[][..],
            _ => call.typed_arg(2, ZvalRef::bytes)?,
        };
        let requested = match call.num_args() {
            3.. if !call.arg_value(3)?.is_null() => wait(call.typed_arg(3, ZvalRef::float)?)?,
            _ => DEFAULT_HOST_CALL_TIMEOUT,
        };

        let Some(name) = std::str::from_utf8(name)
            .ok()
            .filter(|name| name_problem(name).is_none())
        else {
            return Err(failure(
                HostCallFailure::InvalidName,
                "a host call name is 1 to 64 bytes of lowercase ASCII letters, digits, '-' and \
                 '_', starting with a letter",
            ));
        };
        let Some(port) = call.request_state::<HostPort>() else {
            return Err(failure(
                HostCallFailure::NoPort,
                "this request runs without a host, so it has no host to call",
            ));
        };
        let Some(timeout) = call_timeout(requested, call.execution_time_remaining()) else {
            return Err(failure(
                HostCallFailure::ExecutionTime,
                "too little max_execution_time is left to wait for the host",
            ));
        };

        match port.call(name, payload, timeout) {
            HostCallResult::Ok { payload } => Ok(PhpValue::String(payload)),
            HostCallResult::Failed { reason, message } => Err(failure(reason, &message)),
        }
    }

    /// The wait `$timeout` asks for, at most [`MAX_HOST_CALL_TIMEOUT`].
    fn wait(seconds: f64) -> PhpResult<Duration> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(PhpException::argument_value(
                3,
                "must be a finite number of seconds, 0 or more",
            ));
        }

        Ok(Duration::from_secs_f64(
            seconds.min(MAX_HOST_CALL_TIMEOUT.as_secs_f64()),
        ))
    }

    /// The `RuntimeException` PHP sees: the reason starts the message and its
    /// number is the code.
    pub(in crate::extension) fn failure(reason: HostCallFailure, message: &str) -> PhpException {
        PhpException::of_class("RuntimeException", format!("{}: {message}", reason.code()))
            .with_code(reason.number())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_failure_message_starts_with_the_reason_and_its_code_is_the_number() {
            let exception = failure(HostCallFailure::Timeout, "the host did not answer");

            assert_eq!(exception.message(), "timeout: the host did not answer");
            assert_eq!(exception.code(), 7);
        }

        #[test]
        fn the_requested_wait_is_capped_and_refused_when_not_a_duration() {
            assert_eq!(
                wait(0.5).expect("half a second"),
                Duration::from_millis(500)
            );
            assert_eq!(wait(3_600.0).expect("an hour"), MAX_HOST_CALL_TIMEOUT);

            for refused in [-0.1, f64::NAN, f64::INFINITY] {
                assert!(wait(refused).is_err(), "{refused}");
            }
        }

        /// PHP keeps this entry: three parameter rows under the namespaced name.
        #[test]
        fn the_native_declares_three_parameters_under_its_namespace() {
            assert_eq!(NATIVES[0].required_num_args(), 3);
            assert_eq!(
                NATIVES[0].name().map(|name| name.to_bytes()),
                Some(&b"Ripht\\Host\\Native\\call"[..])
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::{EngineExtension, ExtensionDescriptor, ExtensionSet, ExtensionVersion};

    struct Calls(&'static str, &'static [&'static str]);

    impl EngineExtension for Calls {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(
                ExtensionName::new(self.0).expect("a valid name"),
                ExtensionVersion::new(1, 0, 0),
            )
            .declares(Capability::HostCall)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            let mut calls = registry.host_calls()?;

            for name in self.1 {
                calls.handler(name, |_| async { Ok(Bytes::new()) })?;
            }

            Ok(())
        }
    }

    #[test]
    fn a_name_belongs_to_the_first_extension_that_registers_it() {
        let error = ExtensionSet::default()
            .extension(Calls("alpha", &["thumbnail"]))
            .extension(Calls("beta", &["thumbnail"]))
            .build()
            .expect_err("a second registration conflicts");

        assert!(matches!(
            error,
            ExtensionError::RegistrationConflict { extension, owner, capability: Capability::HostCall, key }
                if extension.as_str() == "beta" && owner.as_str() == "alpha" && key == "thumbnail"
        ));
    }

    #[test]
    fn a_name_outside_the_rule_is_refused() {
        let error = ExtensionSet::default()
            .extension(Calls("alpha", &["Thumbnail"]))
            .build()
            .expect_err("an invalid name");

        assert!(matches!(
            error,
            ExtensionError::InvalidRegistration {
                capability: Capability::HostCall,
                ..
            }
        ));
    }

    /// Two extensions that declare host calls share the one native.
    #[cfg(feature = "native-functions")]
    #[test]
    fn the_native_registers_once_for_every_extension_that_declares_host_calls() {
        let registered = ExtensionSet::default()
            .extension(Calls("alpha", &["one"]))
            .extension(Calls("beta", &["two"]))
            .build()
            .expect("the set builds");
        let natives = registered
            .native_functions()
            .iter()
            .filter(|function| {
                function
                    .name()
                    .is_some_and(|name| name.to_bytes() == b"Ripht\\Host\\Native\\call")
            })
            .count();

        assert_eq!(natives, 1);
    }
}
