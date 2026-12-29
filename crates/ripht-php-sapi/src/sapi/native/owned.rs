//! Native PHP functions backed by owned Rust closures (`Send + Sync + 'static`).
//!
//! Each [`OwnedFunction`] registers behind a shared C trampoline that reads
//! the closure pointer from PHP's per-function reserved slot and dispatches
//! through [`invoke`](super::invoke) with full panic and bailout containment.

use std::ffi::CStr;
use std::fmt;
use std::os::raw::{c_int, c_void};
use std::panic::catch_unwind;
use std::sync::Arc;

use super::{
    ArgInfo, Call, Function, PhpException, PhpResult, PhpValue, ReturnValue,
    ffi, invoke,
};
use crate::SapiError;
use crate::sapi::forget_panic_or_else;

/// What the trampoline finds in a function's reserved slot, which holds a thin
/// pointer.
type Closure = Box<
    dyn for<'frame> Fn(&'frame Call<'frame>) -> PhpResult<PhpValue>
        + Send
        + Sync,
>;

/// A native PHP function implemented by an owned Rust closure
/// (`Fn(&Call) -> PhpResult<PhpValue> + Send + Sync + 'static`).
///
/// Unlike [`Function`] (which requires a stateless `unsafe extern "C"`
/// function), `OwnedFunction` lets your handler capture Rust state such as
/// configuration, channels, or shared handles. Register standalone functions
/// with [`Registrations::owned_functions`](super::Registrations::owned_functions),
/// or attach them to a class with [`OwnedClass`](super::OwnedClass) and
/// [`Registrations::owned_classes`](super::Registrations::owned_classes), before PHP starts.
///
/// To PHP it behaves like one of PHP's own functions: PHP checks the arguments
/// before the closure runs, and an `Err` or a panic is thrown as an exception
/// ([`new`](Self::new)).
///
/// Registered functions live for the lifetime of the PHP engine (until process
/// exit); clones share the same underlying closure.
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
            .field("num_args", &self.function.num_args())
            .finish_non_exhaustive()
    }
}

impl OwnedFunction {
    /// Creates the native PHP function or class method `name`, implemented by
    /// `handler`.
    ///
    /// `arg_info` holds row 0 (return type + required argument count) followed
    /// by `num_args` parameter rows.
    ///
    /// PHP checks the arguments before `handler` runs, as it does for its own
    /// functions: a wrong number throws `ArgumentCountError`, a wrong type
    /// throws `TypeError`, and the calling file's `strict_types` decides
    /// which scalars are converted. A call that fails the check never reaches
    /// `handler`. PHP code a conversion runs, such as an object's
    /// `__toString()`, cannot switch fibers: `Fiber::start()`, `suspend()`,
    /// `resume()` and `throw()` there throw `FiberError`.
    ///
    /// An `Err` from `handler` is thrown as the [`PhpException`] it describes. A
    /// panic is contained and thrown as `Error` (`"native function panicked"`);
    /// later calls run `handler` again, so its captured state should remain
    /// valid after an interrupted call.
    ///
    /// # Safety
    ///
    /// `arg_info` must be valid Zend-compatible [`ArgInfo`] rows: row 0 built
    /// with [`ArgInfo::return_type`], [`ArgInfo::return_type_nullable`], or
    /// [`ArgInfo::constructor`], and every parameter row built with
    /// [`ArgInfo::required`], [`ArgInfo::nullable`], [`ArgInfo::default_null`],
    /// or [`ArgInfo::optional`] using process-lifetime nul-terminated names.
    /// `new` cannot tell a return-type row from a parameter row.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::InvalidNativeFunction`] if `name` is neither a PHP
    /// identifier nor a name [`php_name_problem`](super::php_name_problem)
    /// accepts, `arg_info` is empty, or `num_args` exceeds the parameter rows in
    /// `arg_info`. A keyword such as `list` is a name for methods only, and
    /// [`Engine::start`](crate::Engine::start) refuses a function that has it.
    pub unsafe fn new(
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
        num_args: u32,
        handler: impl for<'frame> Fn(&'frame Call<'frame>) -> PhpResult<PhpValue>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, SapiError> {
        let invalid = |reason| SapiError::InvalidNativeFunction {
            name: name
                .to_string_lossy()
                .into_owned(),
            reason,
        };

        if !super::is_php_identifier(name.to_bytes())
            && let Some(reason) = super::php_name_problem(name.to_bytes())
        {
            return Err(invalid(reason));
        }

        let Some((_, parameters)) = arg_info.split_first() else {
            return Err(invalid("arg_info has no return-type row"));
        };

        if num_args as usize > parameters.len() {
            return Err(invalid(
                "num_args exceeds the parameter rows arg_info holds",
            ));
        }

        // SAFETY: returns the address of a C function; no state is read.
        let trampoline = unsafe { ffi::ripht_owned_trampoline_handler() };
        let trampoline = trampoline
            .ok_or_else(|| invalid("the owned trampoline is unavailable"))?;
        // SAFETY: `name` and `arg_info` are `'static`, and the table holds a
        // row 0 plus `num_args` rows after it, checked above. The caller
        // guarantees those rows are Zend-compatible arginfo. The trampoline
        // follows PHP's `zif_handler` convention.
        let function = unsafe {
            Function::new_unchecked(
                name.as_ptr(),
                trampoline,
                arg_info.as_ptr().cast(),
                num_args,
            )
        };
        let closure: Closure = Box::new(move |call| {
            // SAFETY: `call` holds the frame of the active invocation, no
            // argument of it is borrowed yet, and `parameters` holds
            // `num_args` rows, checked above.
            let passed = unsafe {
                ffi::ripht_parse_native_arguments(
                    call.execute_data,
                    parameters.as_ptr(),
                    num_args,
                )
            };

            if passed {
                handler(call)
            } else {
                // PHP has thrown, or a fatal error is latched.
                Ok(PhpValue::Null)
            }
        });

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

/// Refuses startup when raw or owned natives are configured but MINIT found no
/// reserved slot for them.
///
/// # Safety
///
/// PHP module startup must have returned.
pub(crate) unsafe fn ensure_slot(wanted: bool) -> Result<(), SapiError> {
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
    let raw_methods = resolved
        .native_classes
        .iter()
        .flat_map(|class| {
            class
                .handlers()
                .map(|(name, handler)| (Some(class.name), name, handler))
        });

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

    // SAFETY: PHP supplies both pointers for the active invocation, and neither
    // the closure nor the refusal retains them.
    let _ = unsafe {
        invoke(execute_data, return_value, |call| match closure {
            Some(closure) => closure(call),
            None => {
                Err(PhpException::error("native function has no bound handler"))
            }
        })
    };
}
