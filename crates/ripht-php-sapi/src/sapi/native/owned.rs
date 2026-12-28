//! Native PHP functions backed by owned Rust closures (`Send + Sync + 'static`).
//!
//! Each [`OwnedFunction`] registers behind a shared C trampoline that reads
//! the closure pointer from PHP's per-function reserved slot and dispatches
//! through [`invoke`](super::invoke) or [`invoke_throwing`](super::invoke_throwing)
//! with full panic and bailout containment.

use std::ffi::CStr;
use std::fmt;
use std::os::raw::{c_int, c_void};
use std::panic::catch_unwind;
use std::sync::Arc;

use super::{
    ArgInfo, Call, Function, NativeResult, OwnedClass, PhpException, PhpResult,
    PhpValue, ReturnValue, ffi, invoke_throwing, invoke_with_fallback,
};
use crate::SapiError;
use crate::sapi::forget_panic_or_else;

type FallingHandler = dyn for<'frame> Fn(&'frame Call<'frame>) -> NativeResult<PhpValue>
    + Send
    + Sync;

type ThrowingHandler = dyn for<'frame> Fn(&'frame Call<'frame>) -> PhpResult<PhpValue>
    + Send
    + Sync;

/// What the trampoline finds in a function's reserved slot.
enum Closure {
    Falling {
        fallback: PhpValue,
        respond: Box<FallingHandler>,
    },
    Throwing(Box<ThrowingHandler>),
}

/// A native PHP function implemented by an owned Rust closure
/// (`Fn(&Call) -> ... + Send + Sync + 'static`).
///
/// Unlike [`Function`] (which requires a stateless `unsafe extern "C"`
/// function), `OwnedFunction` lets your handler capture Rust state such as
/// configuration, channels, or shared handles. Register standalone functions
/// with [`configure_owned`], or attach them to a class with [`OwnedClass`] and
/// [`configure_owned_classes`], before PHP starts.
///
/// # Lifetime and panic containment
///
/// Registered functions live for the lifetime of the PHP engine (until process
/// exit); clones share the same underlying closure. Calls run inside
/// [`invoke`](super::invoke) or [`invoke_throwing`](super::invoke_throwing):
/// if the closure panics, the panic is contained — [`new`](Self::new) returns
/// its fallback value, [`throwing`](Self::throwing) throws PHP `Error`
/// (`"native function panicked"`), and subsequent requests keep working. Any
/// captured state should remain valid after an interrupted call.
///
/// A call made from an `opcache.preload` script is refused like any native's,
/// because the engine reports ready only once startup returns: it returns
/// `null` and raises nothing.
#[derive(Clone)]
pub struct OwnedFunction {
    name: &'static CStr,
    function: Function,
    arg_info: &'static [ArgInfo],
    closure: Arc<Closure>,
}

impl fmt::Debug for OwnedFunction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OwnedFunction")
            .field("name", &self.name)
            .field(
                "num_args",
                &self
                    .function
                    .required_num_args(),
            )
            .finish_non_exhaustive()
    }
}

impl OwnedFunction {
    /// Creates a native PHP function whose closure returns `fallback` on
    /// error, matching [`invoke`](super::invoke).
    ///
    /// `arg_info` holds row 0 (return type + required argument count) followed
    /// by `num_args` parameter rows.
    ///
    /// # Safety
    ///
    /// `arg_info` must be valid Zend-compatible [`ArgInfo`] rows: row 0 built
    /// with [`ArgInfo::return_type`], [`ArgInfo::return_type_nullable`], or
    /// [`ArgInfo::constructor`], and every parameter row built with
    /// [`ArgInfo::required`], [`ArgInfo::nullable`], [`ArgInfo::default_null`],
    /// or [`ArgInfo::optional`] using process-lifetime nul-terminated names.
    /// `new` can't tell a return-type row from a parameter row.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::InvalidNativeFunction`] if `name` fails
    /// [`php_name_problem`](super::php_name_problem), `arg_info` is empty, or
    /// `num_args` exceeds the parameter rows in `arg_info`.
    pub unsafe fn new(
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        fallback: PhpValue,
        handler: impl for<'frame> Fn(&'frame Call<'frame>) -> NativeResult<PhpValue>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, SapiError> {
        Self::build(
            name,
            arg_info,
            num_args,
            Closure::Falling {
                fallback,
                respond: Box::new(handler),
            },
        )
    }

    /// Creates a native PHP function whose closure throws [`PhpException`] on
    /// error, matching [`invoke_throwing`](super::invoke_throwing).
    ///
    /// # Safety
    ///
    /// Same `arg_info` contract as [`OwnedFunction::new`].
    ///
    /// # Errors
    ///
    /// Same as [`OwnedFunction::new`].
    pub unsafe fn throwing(
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        handler: impl for<'frame> Fn(&'frame Call<'frame>) -> PhpResult<PhpValue>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, SapiError> {
        Self::build(
            name,
            arg_info,
            num_args,
            Closure::Throwing(Box::new(handler)),
        )
    }

    /// Like [`OwnedFunction::throwing`], except PHP first checks argument
    /// counts and coerces/validates scalar parameters using the calling file's
    /// `strict_types` rules before invoking `handler`.
    ///
    /// PHP code a coercion runs, such as an object's `__toString()`, can't
    /// switch fibers: `Fiber::start()`, `suspend()`, `resume()` and `throw()`
    /// there throw `FiberError`.
    ///
    /// # Safety
    ///
    /// Same `arg_info` contract as [`OwnedFunction::new`].
    ///
    /// # Errors
    ///
    /// Same as [`OwnedFunction::new`].
    pub unsafe fn throwing_parsed(
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        handler: impl for<'frame> Fn(&'frame Call<'frame>) -> PhpResult<PhpValue>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, SapiError> {
        // SAFETY: the caller guarantees Zend-compatible arginfo. The closure
        // runs only after the table has been validated and bound to PHP.
        unsafe {
            Self::throwing(name, arg_info, num_args, move |call| {
                // No Call arguments have been borrowed when PHP parses the frame.
                let parsed = ffi::ripht_parse_native_arguments(
                    call.execute_data,
                    arg_info[1..].as_ptr(),
                    num_args,
                );
                if parsed {
                    handler(call)
                } else {
                    Ok(PhpValue::Null)
                }
            })
        }
    }

    fn build(
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        closure: Closure,
    ) -> Result<Self, SapiError> {
        let invalid = |reason| SapiError::InvalidNativeFunction {
            name: name
                .to_string_lossy()
                .into_owned(),
            reason,
        };

        if let Some(reason) = super::php_name_problem(name.to_bytes()) {
            return Err(invalid(reason));
        }

        let Some(parameter_rows) = arg_info.len().checked_sub(1) else {
            return Err(invalid("arg_info has no return-type row"));
        };

        if num_args as usize > parameter_rows {
            return Err(invalid(
                "num_args exceeds the parameter rows arg_info holds",
            ));
        }

        // SAFETY: `name` and `arg_info` are `'static`, and the table holds a
        // row 0 plus `num_args` rows after it, checked above. The callers of
        // `new` and `throwing` guarantee those rows are Zend-compatible
        // arginfo. The trampoline follows PHP's `zif_handler` convention.
        let handler = unsafe { ffi::ripht_owned_trampoline_handler() };
        let handler = handler
            .ok_or_else(|| invalid("the owned trampoline is unavailable"))?;
        let function = unsafe {
            Function::new_unchecked(
                name.as_ptr(),
                handler,
                arg_info.as_ptr().cast(),
                num_args,
            )
        };

        Ok(Self {
            name,
            function,
            arg_info,
            closure: Arc::new(closure),
        })
    }

    /// Returns the PHP function name this closure is registered under.
    pub fn name(&self) -> &'static CStr {
        self.name
    }

    pub(crate) fn function(&self) -> Function {
        self.function
    }

    /// This function as a method with `flags` (`ZEND_ACC_*`).
    pub(super) fn with_flags(
        mut self,
        flags: super::class::EntryFlags,
    ) -> Self {
        self.function.entry.flags = flags;
        self
    }

    /// Whether row 0 of the arginfo declares a return type.
    pub(super) fn declares_return_type(&self) -> bool {
        self.arg_info[0]
            .type_info
            .type_mask
            != 0
    }

    /// The address the trampoline reads back from the reserved slot. Valid
    /// while any clone of `self` lives.
    pub(crate) fn closure_ptr(&self) -> *const c_void {
        Arc::as_ptr(&self.closure).cast()
    }
}

/// Configures the PHP engine with static [`Function`] entries and owned
/// [`OwnedFunction`] closures.
///
/// Must be called once before the first [`Engine::start`](crate::Engine::start)
/// or script execution (replaces calling [`Engine::configure`](crate::Engine::configure)
/// directly). Collision checks and reserved-slot rules follow
/// [`configure`](super::configure).
///
/// # Errors
///
/// Same as [`configure`](super::configure).
pub fn configure_owned(
    config: crate::SapiConfig,
    functions: &'static [Function],
    owned: Vec<OwnedFunction>,
) -> Result<(), SapiError> {
    configure_owned_classes(config, functions, owned, Vec::new())
}

/// Configures the PHP engine with static [`Function`] entries,
/// [`OwnedFunction`] closures, and [`OwnedClass`] definitions.
///
/// Must be called once before the first [`Engine::start`](crate::Engine::start)
/// or script execution. Owned classes are registered during module startup
/// after any classes configured via [`configure_classes`](super::configure_classes),
/// and share the same reserved function slot as owned functions. Any class
/// name already declared by PHP or an extension fails startup with
/// [`SapiError::NativeClassCollision`].
///
/// # Errors
///
/// Same as [`configure`](super::configure).
pub fn configure_owned_classes(
    config: crate::SapiConfig,
    functions: &'static [Function],
    owned: Vec<OwnedFunction>,
    classes: Vec<OwnedClass>,
) -> Result<(), SapiError> {
    crate::Engine::configure(
        config
            .with_native_functions(functions)
            .with_owned_functions(owned)
            .with_owned_classes(classes),
    )
}

/// Refuses startup when raw or owned natives are configured but MINIT found no
/// reserved slot for them.
///
/// # Safety
///
/// PHP module startup must have returned.
pub(crate) unsafe fn require_slot(wanted: bool) -> Result<(), SapiError> {
    // SAFETY: reads a C static MINIT wrote; module startup has returned.
    if wanted && unsafe { ffi::ripht_native_slot_index() } < 0 {
        return Err(SapiError::NativeSlotUnavailable);
    }

    Ok(())
}

/// Writes each owned function's closure, and each raw native's handler, into its
/// reserved slot.
///
/// `csrc/ripht_module.c` calls this from the `zend_post_startup_cb` it chains
/// in MINIT, once a slot was taken. That runs inside `php_module_startup`
/// after `additional_functions` registered and `disable_functions` removed
/// natives, and before opcache preloads (`accel_post_startup` calls the
/// callback it replaced before `accel_finish_startup`), so preloaded PHP
/// already reaches the closures.
///
/// A function PHP does not have is skipped, and so is one registered under
/// another handler: the startup collision check reports that name once
/// `php_module_startup` returns.
///
/// Returns 1 once the closures are bound, or 0 when binding panicked: the
/// callback then fails module startup rather than start with unbound slots.
#[unsafe(no_mangle)]
extern "C" fn ripht_bind_owned_natives() -> c_int {
    forget_panic_or_else(
        catch_unwind(|| {
            bind_owned_natives();
            1
        }),
        || 0,
    )
}

fn bind_owned_natives() {
    let Some(resolved) = crate::sapi::RESOLVED_CONFIG.get() else {
        return;
    };

    let functions = resolved
        .owned_functions
        .iter()
        .map(|function| (None, function));
    let methods = resolved
        .owned_classes
        .iter()
        .flat_map(|class| {
            class
                .methods()
                .iter()
                .map(|method| (Some(class.name()), method))
        });

    for (class, function) in functions.chain(methods) {
        let name = function.name();
        let (class_name, class_len) = class
            .map_or((std::ptr::null(), 0), |class| {
                (class.as_ptr(), class.to_bytes().len())
            });

        // SAFETY: each name is valid for its length; module startup holds the
        // function and class tables on this thread; the resolved
        // configuration lives in a process static, so every written pointer
        // outlives the calls that read it.
        unsafe {
            ffi::ripht_bind_owned_function(
                class_name,
                class_len,
                name.as_ptr(),
                name.to_bytes().len(),
                function.closure_ptr(),
            );
        }
    }

    let raw_functions = resolved
        .raw_functions
        .iter()
        .map(|(name, handler)| (None, *name, *handler));
    let raw_methods = super::raw_methods()
        .iter()
        .map(|method| (Some(method.class), method.name, method.handler));

    for (class, name, handler) in raw_functions.chain(raw_methods) {
        let (class_name, class_len) = class
            .map_or((std::ptr::null(), 0), |class| {
                (class.as_ptr(), class.to_bytes().len())
            });

        // SAFETY: as above; `handler` is a function pointer.
        unsafe {
            ffi::ripht_bind_raw_function(
                class_name,
                class_len,
                name.as_ptr(),
                name.to_bytes().len(),
                handler,
            );
        }
    }
}

/// Called by `ripht_owned_trampoline` with the closure from the active
/// function's reserved slot, or null when that slot was never written.
#[unsafe(no_mangle)]
unsafe extern "C" fn ripht_owned_dispatch(
    closure: *const c_void,
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: a non-null `closure` is the `Arc<Closure>` address `bind` wrote
    // into a slot index no other module holds, and the resolved configuration
    // keeps that `Arc` for the life of the process.
    let closure = unsafe {
        closure
            .cast::<Closure>()
            .as_ref()
    };

    match closure {
        Some(Closure::Falling { fallback, respond }) => {
            // SAFETY: PHP supplies both pointers for the active invocation,
            // and `respond` retains neither.
            let _ = unsafe {
                invoke_with_fallback(
                    execute_data,
                    return_value,
                    fallback,
                    |call| respond(call),
                )
            };
        }
        Some(Closure::Throwing(respond)) => {
            // SAFETY: as above.
            let _ = unsafe {
                invoke_throwing(execute_data, return_value, |call| {
                    respond(call)
                })
            };
        }
        None => {
            // SAFETY: as above; the handler reads neither pointer.
            let _ = unsafe {
                invoke_throwing(execute_data, return_value, |_| {
                    Err(PhpException::error(
                        "native function has no bound handler",
                    ))
                })
            };
        }
    }
}
