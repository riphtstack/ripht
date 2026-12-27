//! Async host calls: PHP requests invoking shared Rust handlers on the HTTP
//! server's Tokio runtime (requires both `serve` and `native-functions` on
//! `ripht` for PHP workers to call them).
//!
//! While offload jobs and duplex channels run inside each PHP worker process, a
//! host call runs once in the central HTTP server process—where state shared
//! across every worker can live (connection pools, in-memory caches, counters,
//! or credentials PHP code should never read directly).
//!
//! PHP invokes a registered handler through `Ripht\Host\Native\call`:
//!
//! ```php
//! Ripht\Host\Native\call(string $name, string $payload = '', ?float $timeout = null): string
//! ```
//!
//! - **Payload limit:** Up to 1 MiB in each direction (request payload and
//!   reply bytes).
//! - **Timeouts:** PHP waits for the shortest of `$timeout` (default 5 seconds
//!   when `null`), remaining `max_execution_time` minus 50 ms, and 60 seconds.
//!   A negative, `NaN`, or infinite `$timeout` throws `\ValueError`. If PHP
//!   stops waiting, the host drops the handler future at its next `.await`.
//!   Move blocking work onto `tokio::task::spawn_blocking` so it does not stall
//!   Tokio worker threads (note that a `spawn_blocking` task still runs to
//!   completion after PHP stops waiting).
//! - **Namespaces & ownership:** Call names follow the extension-name rule
//!   (1–64 lowercase ASCII letters, digits, `-`, or `_`, starting with a
//!   letter) and belong to the first extension that registers them. Host call
//!   names, offload job names, and duplex endpoint names are separate
//!   namespaces.
//! - **Errors in PHP:** Failures throw `\RuntimeException` whose message starts
//!   with the reason string and whose `getCode()` returns the fixed reason
//!   number (1–13); see [`HostCallRegistry`] for the full error-code table.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;

use axum::body::Bytes;
use ripht_host::{HostCall, HostCalls};

use super::descriptor::{Capability, ExtensionName, name_problem};
use super::error::ExtensionError;
use super::set::{ExtensionRegistry, RegisteredExtensions};

/// Registry handle for async Rust handlers that run in the HTTP server process
/// and are called from PHP via `Ripht\Host\Native\call` (requires both `serve`
/// and `native-functions` on `ripht`).
///
/// Obtained from [`ExtensionRegistry::host_calls`] by an extension that
/// declared [`Capability::HostCall`]. See [`HostCalls`] for the server-side
/// execution guarantees.
///
/// ```rust,no_run
/// use std::sync::atomic::{AtomicU64, Ordering};
///
/// use ripht::App;
/// use ripht::advanced::extension::{Bytes, HostCall};
/// use ripht::extension::{
///     Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
///     ExtensionRegistry, ExtensionSet, ExtensionVersion,
/// };
///
/// static VISITS: AtomicU64 = AtomicU64::new(0);
///
/// struct Visits;
///
/// impl EngineExtension for Visits {
///     fn descriptor(&self) -> ExtensionDescriptor {
///         let name = ExtensionName::new("visits").expect("valid name");
///         ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0))
///             .declares(Capability::HostCall)
///     }
///
///     fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
///         registry.host_calls()?.handler("visits", |_call: HostCall| async {
///             let count = VISITS.fetch_add(1, Ordering::Relaxed) + 1;
///             Ok(Bytes::from(count.to_string()))
///         })
///     }
/// }
///
/// fn main() -> ripht::Result<()> {
///     let app = App::discover("hello")?
///         .extensions(|| ExtensionSet::default().extension(Visits).build());
///     app.serve("127.0.0.1:8747").workers(4).run()
/// }
/// ```
///
/// # PHP signature, limits, and timeouts
///
/// ```php
/// Ripht\Host\Native\call(string $name, string $payload = '', ?float $timeout = null): string
/// ```
///
/// - **Payloads:** [`HostCall::payload`] receives the raw bytes PHP passed, up
///   to **1 MiB** each way. Handler `Err(String)` messages are truncated to
///   **1 KiB**.
/// - **Timeouts:** PHP waits the shortest of `$timeout` (default `5.0` s when
///   `null`), remaining `max_execution_time` minus `50 ms`, and `60.0` s.
///   Negative, `NaN`, or infinite `$timeout` values throw `\ValueError`.
/// - **Cancellation:** When PHP stops waiting, the server drops the handler
///   future at its next `.await`. Offload blocking work to
///   `tokio::task::spawn_blocking`.
///
/// # PHP `\RuntimeException` error codes
///
/// Failed calls throw `\RuntimeException` whose message begins with
/// `<reason>: ...` and whose `getCode()` returns the stable code below:
///
/// | Code | Reason | When |
/// |---|---|---|
/// | `1` | `unknown_call` | No handler is registered under `$name` |
/// | `2` | `handler_failed` | Handler returned `Err(msg)` (truncated to 1 KiB) |
/// | `3` | `handler_panicked` | Handler panicked (worker stays alive) |
/// | `4` | `payload_too_large` | Request or reply payload exceeds 1 MiB |
/// | `5` | `invalid_name` | Name breaks the 1–64 byte lowercase ASCII / digit / `-` / `_` rule |
/// | `6` | `execution_time` | 50 ms or less of `max_execution_time` remained (nothing sent) |
/// | `7` | `timeout` | The call's own `$timeout` elapsed |
/// | `8` | `deadline_exceeded` | The HTTP request deadline passed |
/// | `9` | `client_closed` | The HTTP client disconnected |
/// | `10` | `host_abort` | The server aborted the request |
/// | `11` | `shutting_down` | The server is shutting down |
/// | `12` | `busy` | This request already has a host call waiting |
/// | `13` | `no_port` | PHP is running outside a served worker (no server to call) |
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
    /// Registers an async `handler` under `name`.
    ///
    /// Return `Ok(Bytes)` to send reply bytes (up to 1 MiB) back to PHP, or
    /// `Err(String)` to throw `\RuntimeException` with code `2`
    /// (`handler_failed`, truncated to 1 KiB).
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionError::InvalidRegistration`] if `name` breaks the
    /// extension-name rule, or [`ExtensionError::RegistrationConflict`] if any
    /// extension (including this one) already registered `name`.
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
    /// Returns the [`HostCallRegistry`] for registering async server-side
    /// handlers callable from PHP via `Ripht\Host\Native\call`.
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

/// Returns all host-call handlers collected in `registered`.
///
/// Use this when wiring a custom [`ripht_host::ServerBuilder`] directly via
/// [`ServerBuilder::host_calls`](ripht_host::ServerBuilder::host_calls).
/// `App::serve`, `App::pool`, and `ServeBuilder::extensions` do this
/// automatically.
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
