//! Expose Rust code directly to PHP without writing a C PHP extension.
//!
//! Register everything before the first [`crate::Engine::start`] or script
//! execution:
//!
//! - **Owned closures** ([`OwnedFunction`](crate::native::OwnedFunction),
//!   [`Registrations::owned_functions`](crate::native::Registrations::owned_functions)): register Rust
//!   closures that can capture `Send + Sync + 'static` state.
//! - **Final PHP classes** ([`OwnedClass`](crate::native::OwnedClass),
//!   [`Registrations::owned_classes`](crate::native::Registrations::owned_classes), or
//!   static-only [`Class`](crate::native::Class),
//!   [`Registrations::classes`](crate::native::Registrations::classes)): expose
//!   namespaced classes with static methods or instantiable objects holding
//!   one Rust value per PHP object.
//! - **Static C-ABI tables** ([`Function`](crate::native::Function),
//!   [`Registrations::functions`](crate::native::Registrations::functions)): zero-overhead entries backed by
//!   `unsafe extern "C"` handlers wrapped in [`invoke`](crate::native::invoke)
//!   or [`invoke_throwing`](crate::native::invoke_throwing).
//! - **Startup hooks** ([`configure_startup`](crate::native::configure_startup)):
//!   run a one-time callback during PHP module startup (MINIT).
//!
//! # Argument types, return values, exceptions, and panics
//!
//! - Read PHP arguments with [`Call::typed_arg`](crate::native::Call::typed_arg)
//!   and [`ZvalRef`](crate::native::ZvalRef) (`bool`, `int`, `float`, `bytes`,
//!   `string`, or deep-copied [`PhpValue`](crate::native::PhpValue)).
//! - Return scalars, raw-byte strings, lists
//!   ([`PhpValue::List`](crate::native::PhpValue::List)), ordered associative
//!   arrays ([`PhpValue::assoc`](crate::native::PhpValue::assoc)), or exact
//!   `stdClass` data maps ([`PhpValue::map`](crate::native::PhpValue::map)).
//! - Use [`invoke_throwing`](crate::native::invoke_throwing) or
//!   [`OwnedFunction::throwing`](crate::native::OwnedFunction::throwing) to
//!   return [`PhpResult`](crate::native::PhpResult)`<`[`PhpValue`](crate::native::PhpValue)`>`
//!   and throw PHP `TypeError`, `ValueError`, `ArgumentCountError`, `Error`,
//!   or any declared `Throwable` class via
//!   [`PhpException`](crate::native::PhpException).
//! - Panics inside Rust handlers never unwind across C frames: under
//!   [`invoke_throwing`](crate::native::invoke_throwing) PHP receives an
//!   `Error` with message `"native function panicked"`, and under
//!   [`invoke`](crate::native::invoke) PHP receives your fallback value;
//!   subsequent requests continue normally.

use std::any::Any;
use std::ffi::CStr;
use std::marker::PhantomData;
use std::os::raw::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::time::Duration;

use super::ffi;
use super::ffi::zend_function_entry;
use super::forget_panic_or_else;
use super::native_functions;
use thiserror::Error;

mod class;
mod exception;
mod name;
mod owned;
mod startup;

pub(crate) use class::RawClass;
pub(super) use class::refused_class;
pub use class::{Class, OwnedClass, class_name_problem};
pub use exception::{PhpException, PhpResult};
pub use name::{is_php_identifier, php_name_problem};
pub use owned::OwnedFunction;
pub(super) use owned::ensure_slot as ensure_native_slot;
pub use startup::{configure_startup, is_class_declared};

/// Native function and class registrations applied alongside [`crate::SapiConfig`]
/// before PHP starts.
#[derive(Default)]
pub struct Registrations {
    functions: &'static [Function],
    owned_functions: Vec<OwnedFunction>,
    classes: &'static [Class],
    owned_classes: Vec<OwnedClass>,
}

impl Registrations {
    /// Creates an empty registration builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a static table of raw native [`Function`] entries.
    #[must_use]
    pub fn functions(mut self, functions: &'static [Function]) -> Self {
        self.functions = functions;
        self
    }

    /// Registers [`OwnedFunction`] closures.
    #[must_use]
    pub fn owned_functions(
        mut self,
        owned_functions: Vec<OwnedFunction>,
    ) -> Self {
        self.owned_functions = owned_functions;
        self
    }

    /// Registers a static table of [`Class`] entries.
    #[must_use]
    pub fn classes(mut self, classes: &'static [Class]) -> Self {
        self.classes = classes;
        self
    }

    /// Registers [`OwnedClass`] definitions.
    #[must_use]
    pub fn owned_classes(mut self, owned_classes: Vec<OwnedClass>) -> Self {
        self.owned_classes = owned_classes;
        self
    }

    /// Validates all registrations and configures the PHP engine once before
    /// startup.
    ///
    /// Ripht appends static functions after its own built-in functions (listed
    /// by [`builtin_function_names`]). Any static table and every pointer inside
    /// it must remain valid for the life of the process.
    ///
    /// # Name collisions and reserved slots
    ///
    /// PHP registers a function table all-or-nothing. Ripht checks for
    /// duplicate names (ASCII case-insensitively) before startup and verifies
    /// after startup that no configured name collided with a PHP or extension
    /// function, failing startup with [`crate::SapiError::NativeFunctionCollision`]
    /// instead of silently dropping the table.
    ///
    /// Each non-empty table claims one of PHP's reserved function slots
    /// (`zend_get_resource_handle`) so handlers run behind Ripht's C bailout
    /// trampoline; if no slot is free, startup fails with
    /// [`crate::SapiError::NativeSlotUnavailable`].
    ///
    /// # Errors
    ///
    /// - [`crate::SapiError::InvalidNativeClass`] — a static [`Class`] name is invalid
    ///   (see [`class_name_problem`]) or repeated (ASCII case-insensitively), a
    ///   method table lacks [`Function::end`] or contains a non-static method,
    ///   or two methods on the same class share a name.
    /// - [`crate::SapiError::AlreadyInitialized`] — engine startup has already begun
    ///   (including from inside a [`configure_startup`] hook).
    /// - [`crate::SapiError::AlreadyConfigured`] — the engine was already configured.
    ///
    /// Collisions with functions or classes PHP or statically linked extensions
    /// already declare are caught at engine startup and return
    /// [`crate::SapiError::NativeFunctionCollision`] or
    /// [`crate::SapiError::NativeClassCollision`].
    pub fn configure(
        self,
        config: crate::SapiConfig,
    ) -> Result<(), crate::SapiError> {
        class::ensure_valid(self.classes)?;

        crate::Engine::configure(
            config
                .with_native_functions(self.functions)
                .with_owned_functions(self.owned_functions)
                .with_native_classes(self.classes)
                .with_owned_classes(self.owned_classes),
        )
    }
}

/// Raw C-ABI function signature PHP invokes for a native function or method.
///
/// Always implement handlers using [`invoke`] or [`invoke_throwing`] instead
/// of dereferencing `execute_data` or `return_value` manually.
pub type Callback = unsafe extern "C" fn(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
);

/// PHP's return-value slot (`zval`), populated safely by [`invoke`] or
/// [`invoke_throwing`].
pub type ReturnValue = ffi::zval;

const ARRAY_KEY_INDEX: u8 = 0;
const ARRAY_KEY_STRING: u8 = 1;
const MAX_VALUE_DEPTH: usize = 128;
const MAY_BE_ANY: u32 = (1 << (ffi::IS_RESOURCE + 1)) - (1 << ffi::IS_NULL);

/// Result alias for fallible native-bridge argument reading and value
/// conversion.
pub type NativeResult<T> = Result<T, NativeError>;

#[derive(Debug, Error)]
#[non_exhaustive]
/// Error returned by native-bridge argument and value helpers.
///
/// Under [`invoke_throwing`] (or [`OwnedFunction::throwing`]), `NativeError`
/// converts automatically into [`PhpException`] with `?`: type mismatches
/// become `TypeError`, missing or mismatched argument counts become
/// `ArgumentCountError`, invalid UTF-8 becomes `ValueError`, and other errors
/// become `Error`. Under [`invoke`], errors write the fallback [`PhpValue`].
pub enum NativeError {
    /// PHP invoked the handler with a null `execute_data` frame pointer.
    #[error("PHP did not provide an execute_data call frame")]
    MissingCallFrame,
    /// PHP invoked the handler with a null `return_value` pointer.
    #[error("PHP did not provide a return_value slot")]
    MissingReturnValue,
    /// Requested 1-based argument index exceeds the number of arguments PHP
    /// passed.
    #[error("argument #{index} is missing")]
    MissingArgument {
        /// 1-based argument position requested.
        index: usize,
    },
    /// PHP passed a different number of arguments than [`Call::ensure_arg_count`]
    /// required.
    #[error("expected {expected} argument(s), got {actual}")]
    ArgumentCountMismatch {
        /// Argument count expected by the handler.
        expected: u32,
        /// Argument count PHP passed.
        actual: u32,
    },
    /// Argument `index` (1-based) had a different PHP type than
    /// [`Call::typed_arg`] required.
    #[error("argument #{index} must be {expected}, got {actual}")]
    TypeMismatch {
        /// 1-based argument position.
        index: usize,
        /// PHP type expected by the accessor.
        expected: &'static str,
        /// PHP type actually passed.
        actual: &'static str,
    },
    /// A [`ZvalRef`] accessor encountered an incompatible PHP type.
    #[error("PHP value must be {expected}, got {actual}")]
    ValueTypeMismatch {
        /// PHP type expected by the accessor.
        expected: &'static str,
        /// PHP type actually present.
        actual: &'static str,
    },
    /// [`ZvalRef::string`] was called on a PHP string containing invalid UTF-8
    /// (use [`ZvalRef::bytes`] for arbitrary binary PHP strings).
    #[error("PHP string is not valid UTF-8")]
    InvalidUtf8,
    /// Value has no [`PhpValue`] representation (user-defined objects,
    /// `stdClass` subclasses, closures, or PHP resources).
    #[error("PHP value type {actual} is not supported by this native bridge")]
    UnsupportedType {
        /// Name of the unsupported PHP type.
        actual: &'static str,
    },
    /// Array or map nesting exceeded the bridge depth limit (guards against
    /// circular PHP arrays).
    #[error("PHP array nesting exceeds the native bridge limit")]
    RecursionLimit,
    /// PHP reported an error while iterating an array argument.
    #[error("PHP array iteration failed")]
    ArrayIterationFailed,
    /// PHP reported an error while constructing a return array.
    #[error("PHP array write failed")]
    ArrayWriteFailed,
    /// PHP reported an error while iterating an exact `stdClass` map.
    #[error("PHP data-map iteration failed")]
    MapIterationFailed,
    /// PHP reported an error while constructing an exact `stdClass` map.
    #[error("PHP data-map write failed")]
    MapWriteFailed,
    /// The Rust handler closure panicked and was contained before returning to
    /// PHP.
    #[error("native function panicked")]
    Panic,
    /// The PHP engine could not grant callback-scoped access (engine not
    /// initialized, shut down, or called from the wrong thread).
    #[error("PHP engine is unavailable to the active native callback")]
    EngineUnavailable,
    /// A PHP fatal error already terminated the script; nothing further ran.
    #[error("a fatal error already ended the script")]
    ScriptEnded,
}

/// Key inside a [`PhpValue::Array`]: an integer index or a raw-byte string.
///
/// Implements `From<i64>`, `From<&str>`, and `From<String>`, so
/// [`PhpValue::assoc`] accepts plain string or integer keys directly.
#[derive(Clone, Debug, PartialEq)]
pub enum PhpKey {
    /// Integer array key (for example `$arr[3]` or `$arr[-1]`).
    Index(i64),
    /// String array key stored as raw bytes (PHP strings need not be UTF-8).
    /// PHP stores a decimal integer such as `"42"` as the integer key `42`.
    String(Vec<u8>),
}

impl From<&str> for PhpKey {
    fn from(value: &str) -> Self {
        Self::String(value.as_bytes().to_vec())
    }
}

impl From<String> for PhpKey {
    fn from(value: String) -> Self {
        Self::String(value.into_bytes())
    }
}

impl From<i64> for PhpKey {
    fn from(value: i64) -> Self {
        Self::Index(value)
    }
}

/// An owned PHP value converted directly across the Rust/PHP boundary without
/// JSON or serialization overhead.
///
/// | Variant | PHP equivalent |
/// |---|---|
/// | [`Null`](Self::Null) / [`Bool`](Self::Bool) / [`Int`](Self::Int) / [`Float`](Self::Float) | Matching PHP scalar or `null` |
/// | [`String`](Self::String) | PHP `string` (raw bytes; embedded NUL bytes allowed) |
/// | [`List`](Self::List) | Packed list array (`[0 => ..., 1 => ...]`) |
/// | [`Array`](Self::Array) | Ordered associative array preserving insertion order |
/// | [`Map`](Self::Map) | Exact PHP `stdClass` object with byte-string property names |
///
/// User-defined objects, `stdClass` subclasses, closures, and PHP resources
/// return [`NativeError::UnsupportedType`]. With the default `serde-json` feature
/// enabled, `PhpValue::try_from(serde_json::Value)` converts JSON values
/// directly (arrays become [`List`](Self::List) and objects become
/// [`Array`](Self::Array)).
///
/// # Examples
///
/// ```
/// use ripht_php_sapi::native::PhpValue;
///
/// let user = PhpValue::assoc([
///     ("id", PhpValue::from(42_i64)),
///     ("name", PhpValue::from("Ada")),
///     ("tags", PhpValue::List(vec![PhpValue::from("admin")])),
/// ]);
/// assert!(matches!(user, PhpValue::Array(_)));
/// ```
#[derive(Clone, Debug, PartialEq)]
pub enum PhpValue {
    /// PHP `null`.
    Null,
    /// PHP `bool`.
    Bool(bool),
    /// PHP `int` (64-bit signed integer).
    Int(i64),
    /// PHP `float`.
    Float(f64),
    /// PHP `string` stored as raw bytes.
    String(Vec<u8>),
    /// Packed list PHP `array` (`array_is_list($v) === true`).
    List(Vec<PhpValue>),
    /// Ordered PHP `array` with mixed integer or string keys.
    Array(Vec<(PhpKey, PhpValue)>),
    /// Ordered key-value map represented in PHP as an exact `stdClass` object.
    ///
    /// Keeps empty maps distinct from empty PHP arrays.
    Map(Vec<(Vec<u8>, PhpValue)>),
}

impl PhpValue {
    /// Builds an ordered associative PHP array ([`PhpValue::Array`]) from
    /// key/value pairs.
    pub fn assoc(
        fields: impl IntoIterator<Item = (impl Into<PhpKey>, PhpValue)>,
    ) -> Self {
        Self::Array(
            fields
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    /// Builds an exact PHP `stdClass` data map ([`PhpValue::Map`]) from
    /// byte-string property names and values.
    pub fn map(
        fields: impl IntoIterator<Item = (impl AsRef<[u8]>, PhpValue)>,
    ) -> Self {
        Self::Map(
            fields
                .into_iter()
                .map(|(key, value)| (key.as_ref().to_vec(), value))
                .collect(),
        )
    }

    /// Builds a [`PhpValue::String`] from raw bytes (PHP strings need not be
    /// UTF-8).
    pub fn string(value: impl Into<Vec<u8>>) -> Self {
        Self::String(value.into())
    }
}

impl From<bool> for PhpValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for PhpValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for PhpValue {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<u32> for PhpValue {
    fn from(value: u32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<f64> for PhpValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for PhpValue {
    fn from(value: &str) -> Self {
        Self::String(value.as_bytes().to_vec())
    }
}

impl From<String> for PhpValue {
    fn from(value: String) -> Self {
        Self::String(value.into_bytes())
    }
}

impl<T> From<Option<T>> for PhpValue
where
    T: Into<PhpValue>,
{
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

#[cfg(feature = "serde-json")]
impl TryFrom<serde_json::Value> for PhpValue {
    type Error = NativeError;

    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        match value {
            serde_json::Value::Null => Ok(Self::Null),
            serde_json::Value::Bool(value) => Ok(Self::Bool(value)),
            serde_json::Value::Number(value) => {
                if let Some(value) = value.as_i64() {
                    Ok(Self::Int(value))
                } else if let Some(value) = value.as_u64() {
                    i64::try_from(value)
                        .map(Self::Int)
                        .map_err(|_| NativeError::UnsupportedType {
                            actual: "unsigned integer larger than PHP int",
                        })
                } else if let Some(value) = value.as_f64() {
                    Ok(Self::Float(value))
                } else {
                    Err(NativeError::UnsupportedType {
                        actual: "JSON number",
                    })
                }
            }
            serde_json::Value::String(value) => {
                Ok(Self::String(value.into_bytes()))
            }
            serde_json::Value::Array(values) => values
                .into_iter()
                .map(Self::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map(Self::List),
            serde_json::Value::Object(values) => values
                .into_iter()
                .map(|(key, value)| {
                    Ok((
                        PhpKey::String(key.into_bytes()),
                        Self::try_from(value)?,
                    ))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Self::Array),
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
/// A static PHP function-table entry (`zend_function_entry`) pairing a PHP
/// function name, a C-ABI [`Callback`], and an [`ArgInfo`] table.
///
/// Store entries in a `static` slice and pass them to [`Registrations::functions`]; PHP holds
/// pointers into the table for the lifetime of the process. If you want to
/// register Rust closures that capture state, use [`OwnedFunction`] and
/// [`Registrations::owned_functions`] instead.
pub struct Function {
    entry: zend_function_entry,
}

/// Lists the built-in PHP function names Ripht registers by default (such as
/// `fastcgi_finish_request`).
///
/// Yields those names regardless of whether
/// [`SapiConfig::fastcgi_finish_request_compatibility`](crate::SapiConfig::fastcgi_finish_request_compatibility)
/// is enabled. Built-in functions provided by PHP itself or its extensions are
/// checked during startup instead (see [`Registrations::configure`]).
pub fn builtin_function_names() -> impl Iterator<Item = &'static CStr> + Clone {
    native_functions::entries()
        .iter()
        .take_while(|entry| !entry.fname.is_null())
        .map(|entry| {
            // SAFETY: the built-in names are nul-terminated literals, and
            // `take_while` stops before the terminator's null name.
            unsafe { CStr::from_ptr(entry.fname) }
        })
}

impl Function {
    /// Creates a native PHP function entry from raw Zend metadata.
    ///
    /// # Safety
    ///
    /// `fname` must point to a process-lifetime nul-terminated string.
    /// `arg_info` must point to process-lifetime Zend-compatible [`ArgInfo`]
    /// rows (or null if no arginfo is provided). `handler` is invoked through
    /// Ripht's C trampoline with PHP's active call frame and return-value slot.
    pub const unsafe fn new_unchecked(
        fname: *const c_char,
        handler: Callback,
        arg_info: *const c_void,
        num_args: u32,
    ) -> Self {
        Self {
            entry: zend_function_entry {
                fname,
                handler: Some(handler),
                arg_info,
                num_args,
                flags: 0,
                frameless_function_infos: std::ptr::null(),
                doc_comment: std::ptr::null(),
            },
        }
    }

    pub(crate) const fn entry(self) -> zend_function_entry {
        self.entry
    }

    /// Returns the total declared parameter-row count (`num_args`) stored in
    /// this entry (the minimum required argument count lives in [`ArgInfo`]
    /// row 0).
    pub const fn num_args(&self) -> u32 {
        self.entry.num_args
    }

    /// Returns the raw nul-terminated C string pointer for the registered PHP
    /// function name.
    pub const fn registered_name(&self) -> *const c_char {
        self.entry.fname
    }

    /// Returns the registered PHP function name as a `&'static CStr`, or
    /// `None` for a table terminator entry ([`Function::end`]).
    pub const fn name(&self) -> Option<&'static CStr> {
        if self.entry.fname.is_null() {
            return None;
        }

        // SAFETY: `new_unchecked` requires `fname` to point to a
        // process-lifetime nul-terminated string. The null check above covers
        // an entry with no name, which only the crate's own table terminator
        // has.
        Some(unsafe { CStr::from_ptr(self.entry.fname) })
    }
}

/// PHP parameter or return type used in [`ArgInfo`] signatures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum NativeType {
    /// PHP `mixed` (any value).
    Mixed = 16,
    /// PHP `null`.
    Null = ffi::IS_NULL,
    /// PHP `bool`.
    Bool = 18,
    /// PHP `int`.
    Int = ffi::IS_LONG,
    /// PHP `float`.
    Float = ffi::IS_DOUBLE,
    /// PHP `string`.
    String = ffi::IS_STRING,
    /// PHP `array`.
    Array = ffi::IS_ARRAY,
    /// PHP `object`.
    Object = ffi::IS_OBJECT,
    /// PHP `void` (return type only: no return value).
    Void = 14,
    /// PHP `never` (return type only: never returns normally).
    Never = 17,
}

/// Zend's packed type descriptor embedded inside each [`ArgInfo`] row.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct ZendType {
    ptr: *const c_void,
    type_mask: u32,
    _padding: u32,
}

/// One row of a native PHP function's argument and return-type signature table.
///
/// Row `0` declares the return type and required argument count
/// ([`ArgInfo::return_type`], [`ArgInfo::return_type_nullable`], or
/// [`ArgInfo::constructor`]), followed by one row per parameter
/// ([`ArgInfo::required`], [`ArgInfo::nullable`], [`ArgInfo::default_null`],
/// or [`ArgInfo::optional`]). Store the array in a `static` because PHP keeps
/// pointers to it for the life of the process.
///
/// # Examples
///
/// Declaring `slugify(string $text, ?string $sep = null): string`:
///
/// ```
/// use ripht_php_sapi::native::{ArgInfo, NativeType};
///
/// static SLUGIFY_ARGS: [ArgInfo; 3] = [
///     ArgInfo::return_type(NativeType::String, 1),
///     ArgInfo::required(c"text".as_ptr(), NativeType::String),
///     ArgInfo::default_null(c"sep".as_ptr(), NativeType::String),
/// ];
/// # assert_eq!(SLUGIFY_ARGS.len(), 3);
/// ```
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct ArgInfo {
    name: *const c_char,
    type_info: ZendType,
    default_value: *const c_char,
}

// SAFETY: arginfo rows are immutable process-lifetime static metadata.
unsafe impl Sync for ArgInfo {}

impl ArgInfo {
    /// Builds row 0 (the return-type header) of an arginfo table for a
    /// non-nullable return type.
    ///
    /// `required_num_args` is the minimum number of arguments PHP requires at
    /// call time (fewer raises `ArgumentCountError` before your Rust handler
    /// runs). Total parameter count is passed separately as `num_args` on
    /// [`Function::new_unchecked`] or [`OwnedFunction::new`].
    pub const fn return_type(
        native_type: NativeType,
        required_num_args: u32,
    ) -> Self {
        Self::return_type_nullable(native_type, false, required_num_args)
    }

    /// Builds row 0 (the return-type header) of an arginfo table, optionally
    /// allowing `null` returns. See [`Self::return_type`] for
    /// `required_num_args`.
    pub const fn return_type_nullable(
        native_type: NativeType,
        allow_null: bool,
        required_num_args: u32,
    ) -> Self {
        Self {
            // Not a pointer to anything — an integer PHP reads out of the
            // pointer-shaped slot. `without_provenance` says exactly that.
            // `ptr::dangling()` would be wrong here: for an align-1 type it is
            // the address `1`, so every function built through this
            // constructor would claim one required argument no matter what it
            // declared.
            name: ptr::without_provenance(required_num_args as usize),
            type_info: type_info(native_type, allow_null),
            default_value: ptr::null(),
        }
    }

    /// Builds row 0 for a PHP `__construct` method (constructors declare no
    /// return type in PHP). See [`Self::return_type`] for `required_num_args`.
    pub const fn constructor(required_num_args: u32) -> Self {
        Self {
            name: ptr::without_provenance(required_num_args as usize),
            type_info: ZendType {
                ptr: ptr::null(),
                type_mask: 0,
                _padding: 0,
            },
            default_value: ptr::null(),
        }
    }

    /// Builds a required, non-nullable parameter row named `name`.
    ///
    /// `name` must point to a process-lifetime nul-terminated C string (for
    /// example `c"text".as_ptr()`).
    pub const fn required(
        name: *const c_char,
        native_type: NativeType,
    ) -> Self {
        Self::nullable(name, native_type, false)
    }

    /// Builds a parameter row named `name` that optionally accepts `null`.
    ///
    /// `name` must point to a process-lifetime nul-terminated C string.
    pub const fn nullable(
        name: *const c_char,
        native_type: NativeType,
        allow_null: bool,
    ) -> Self {
        Self {
            name,
            type_info: type_info(native_type, allow_null),
            default_value: ptr::null(),
        }
    }

    /// Builds a nullable optional parameter row defaulting to PHP `null`
    /// (for example `?string $sep = null`).
    ///
    /// `name` must point to a process-lifetime nul-terminated C string.
    pub const fn default_null(
        name: *const c_char,
        native_type: NativeType,
    ) -> Self {
        Self {
            default_value: c"null".as_ptr(),
            ..Self::nullable(name, native_type, true)
        }
    }

    /// Builds a non-nullable optional parameter row whose default is the PHP
    /// constant expression `default` (such as `c"''"` or `c"0"`).
    ///
    /// PHP evaluates `default` when callers skip the argument by name, and
    /// Reflection reports it. `name` must point to a process-lifetime
    /// nul-terminated C string.
    pub const fn optional(
        name: *const c_char,
        native_type: NativeType,
        default: &'static CStr,
    ) -> Self {
        Self {
            default_value: default.as_ptr(),
            ..Self::nullable(name, native_type, false)
        }
    }
}

const fn type_info(native_type: NativeType, allow_null: bool) -> ZendType {
    ZendType {
        ptr: ptr::null(),
        type_mask: type_mask(native_type)
            | if allow_null { 1 << ffi::IS_NULL } else { 0 },
        _padding: 0,
    }
}

const fn type_mask(native_type: NativeType) -> u32 {
    match native_type {
        NativeType::Mixed => MAY_BE_ANY,
        NativeType::Bool => (1 << ffi::IS_FALSE) | (1 << ffi::IS_TRUE),
        _ => 1 << native_type as u32,
    }
}

/// Handle to the active PHP-to-Rust call frame, provided to handlers by
/// [`invoke`], [`invoke_throwing`], [`OwnedFunction`], and [`OwnedClass`].
///
/// Arguments are **1-based** (`call.arg_value(1)` is the first argument). Any
/// borrowed [`ZvalRef`] or `&[u8]` tied to `'frame` stays scoped to the
/// callback so PHP-owned memory can never escape after the call returns.
///
/// `Call` is `!Send` and `!Sync` so it cannot move to another thread:
///
/// ```compile_fail
/// use ripht_php_sapi::native::Call;
///
/// fn assert_send<T: Send>() {}
/// assert_send::<Call<'static>>();
/// ```
///
/// ```compile_fail
/// use ripht_php_sapi::native::Call;
///
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<Call<'static>>();
/// ```
pub struct Call<'frame> {
    execute_data: *mut c_void,
    num_args: u32,
    _entry: super::EngineEntry,
    _frame: PhantomData<&'frame mut ReturnValue>,
    _thread_bound: CallbackThreadBound,
}

struct CallbackThreadBound(PhantomData<Rc<()>>);

const _: () = assert!(std::mem::size_of::<CallbackThreadBound>() == 0);

impl CallbackThreadBound {
    const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<'frame> Call<'frame> {
    unsafe fn open(
        execute_data: *mut c_void,
        entry: super::EngineEntry,
    ) -> Self {
        // SAFETY: `invoke` receives the active PHP callback frame, validates it
        // before this call, and keeps `Call` inside its higher-ranked closure.
        let num_args = unsafe { ffi::call_num_args(execute_data) };

        Self {
            execute_data,
            num_args,
            _entry: entry,
            _frame: PhantomData,
            _thread_bound: CallbackThreadBound::new(),
        }
    }

    /// Returns the number of arguments PHP passed to this call.
    pub fn num_args(&self) -> u32 {
        self.num_args
    }

    fn arg_ptr(&self, n: usize) -> Option<NonNull<ReturnValue>> {
        if n == 0 || n as u32 > self.num_args {
            return None;
        }

        // SAFETY: the argument index was checked against PHP's call-frame count.
        NonNull::new(unsafe { ffi::call_arg_unchecked(self.execute_data, n) })
    }

    /// Returns a typed view of argument `n`.
    ///
    /// Arguments are **1-based**, matching PHP's call-frame convention:
    /// `arg_value(1)` is the first argument, and `arg_value(0)` fails.
    pub fn arg_value(&'frame self, n: usize) -> NativeResult<ZvalRef<'frame>> {
        self.arg_ptr(n)
            .map(ZvalRef::new)
            .ok_or(NativeError::MissingArgument { index: n })
    }

    /// Fails with [`NativeError::ArgumentCountMismatch`] unless PHP passed
    /// exactly `expected` arguments.
    pub fn ensure_arg_count(&self, expected: u32) -> NativeResult<()> {
        if self.num_args == expected {
            Ok(())
        } else {
            Err(NativeError::ArgumentCountMismatch {
                expected,
                actual: self.num_args,
            })
        }
    }

    /// Reads argument `n` (1-based) with `read`, reporting a wrong type as
    /// [`NativeError::TypeMismatch`] carrying `n`.
    ///
    /// Under [`invoke_throwing`] that error becomes PHP's own argument
    /// `TypeError` (`…(): Argument #n ($name) must be of type int, string
    /// given`), so a handler reads typed arguments with one `?` each:
    ///
    /// ```no_run
    /// use std::ffi::c_void;
    /// use ripht_php_sapi::native::{self, PhpValue, ReturnValue, ZvalRef};
    ///
    /// unsafe extern "C" fn zif_fits(
    ///     execute_data: *mut c_void,
    ///     return_value: *mut ReturnValue,
    /// ) {
    ///     // SAFETY: PHP supplies both pointers for this active invocation.
    ///     let _ = unsafe {
    ///         native::invoke_throwing(execute_data, return_value, |call| {
    ///             call.ensure_arg_count(2)?;
    ///             let key = call.typed_arg(1, ZvalRef::string)?;
    ///             let limit = call.typed_arg(2, ZvalRef::int)?;
    ///
    ///             Ok(PhpValue::Bool((key.len() as i64) <= limit))
    ///         })
    ///     };
    /// }
    /// ```
    pub fn typed_arg<T>(
        &'frame self,
        n: usize,
        read: impl FnOnce(&ZvalRef<'frame>) -> NativeResult<T>,
    ) -> NativeResult<T> {
        read(&self.arg_value(n)?).map_err(|error| match error {
            NativeError::ValueTypeMismatch { expected, actual } => {
                NativeError::TypeMismatch {
                    index: n,
                    expected,
                    actual,
                }
            }
            other => other,
        })
    }

    /// Returns argument `n` as raw bytes (1-based; see [`Call::arg_value`]).
    pub fn arg_string(&'frame self, n: usize) -> Option<&'frame [u8]> {
        self.arg_value(n)
            .ok()?
            .bytes()
            .ok()
    }

    /// Finalizes the active HTTP response while letting the PHP script keep
    /// running (the Rust equivalent of calling `fastcgi_finish_request()`).
    ///
    /// Returns `false` if no open response can be finalized. The output
    /// handlers and header callback this runs cannot switch fibers:
    /// `Fiber::start()`, `suspend()`, `resume()` and `throw()` there throw
    /// `FiberError`.
    pub fn finish_current_request(&self) -> bool {
        super::callbacks::finish_current_request()
    }

    /// Borrows request-scoped Rust state attached to this execution via
    /// [`ExecutionOptions::request_state`](crate::ExecutionOptions::request_state).
    ///
    /// Returns `None` if no state of type `T` was attached, or when running on
    /// an execute method that does not accept [`ExecutionOptions`](crate::ExecutionOptions).
    /// The returned reference is tied to `&self` so it cannot outlive the
    /// native call:
    ///
    /// ```compile_fail
    /// use std::ffi::c_void;
    /// use ripht_php_sapi::native::{self, Call, PhpValue, ReturnValue};
    ///
    /// struct Marker;
    ///
    /// let mut escaped: Option<&Marker> = None;
    /// let execute_data = std::ptr::null_mut::<c_void>();
    /// let return_value = std::ptr::null_mut::<ReturnValue>();
    ///
    /// unsafe {
    ///     let _ = native::invoke(
    ///         execute_data,
    ///         return_value,
    ///         PhpValue::Null,
    ///         |call: &Call<'_>| {
    ///             escaped = call.request_state::<Marker>();
    ///             Ok(PhpValue::Null)
    ///         },
    ///     );
    /// }
    /// ```
    pub fn request_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        // SAFETY: `Call` exists only while `invoke` holds the engine entry for
        // this native callback, and the returned borrow is bounded by `&self`,
        // which `invoke` confines to the handler. Teardown reclaims the context
        // only after `php_request_shutdown`, which cannot begin while this
        // call's frame is on PHP's stack.
        unsafe { super::callbacks::get_context() }?.request_state::<T>()
    }

    /// Returns how much time PHP's `max_execution_time` timer has left for the
    /// active request, or `None` if execution time is unlimited.
    ///
    /// Reflects live changes made by `set_time_limit()`, `ini_set()`, and
    /// per-request INI overrides. `Some(Duration::ZERO)` means that the limit
    /// expired or cannot be read: do not block.
    ///
    /// # Bounding blocking waits in native functions
    ///
    /// PHP cannot interrupt a native function, and what its timer counts depends
    /// on the platform:
    ///
    /// | Platform | Counts | Past `max_execution_time` plus `hard_timeout` (default 2 s) |
    /// |---|---|---|
    /// | Linux, Intel macOS | CPU time: a native that sleeps or waits uses none | PHP ends the process with `_exit(124)` |
    /// | Apple Silicon | wall-clock time | PHP ends the process with `_exit(124)` |
    /// | Windows | wall-clock time | the native keeps running |
    ///
    /// On Linux a native that waits forever is therefore never stopped by PHP,
    /// and this value is only an upper bound for a wait. Bound every blocking
    /// wait by both this value and
    /// [`ExecutionControl::deadline_remaining`](crate::ExecutionControl::deadline_remaining).
    pub fn execution_time_remaining(&self) -> Option<Duration> {
        let mut microseconds = 0_u64;

        // SAFETY: `Call` holds the engine entry, so the request's timeout state
        // is read serialized, and `microseconds` is valid for one `u64` write.
        let state = unsafe {
            ffi::ripht_sapi_execution_time_remaining(&mut microseconds)
        };

        match state {
            ffi::RIPHT_EXECUTION_TIME_UNLIMITED => None,
            ffi::RIPHT_EXECUTION_TIME_LIMITED => {
                Some(Duration::from_micros(microseconds))
            }
            _ => Some(Duration::ZERO),
        }
    }

    fn write_response(
        &self,
        return_value: *mut ReturnValue,
        fallback: &PhpValue,
        response: NativeResult<PhpValue>,
    ) -> NativeResult<()> {
        debug_assert!(super::current_thread_holds_engine());

        // A fatal error ended the script, and the C trampoline re-raises it
        // once the handler returns; there is nothing to write.
        // SAFETY: reads the latch the guarded C calls set.
        if unsafe { ffi::ripht_bailout_latched() } {
            return Err(NativeError::ScriptEnded);
        }

        let response = match response {
            Ok(response) => response,
            Err(error) => {
                write_fallback(return_value, fallback);
                return Err(error);
            }
        };

        let primary = forget_panic_or_else(
            // SAFETY: `return_value` is null or the slot PHP passed for this
            // call, and `Call` holds the engine entry.
            catch_unwind(AssertUnwindSafe(|| unsafe {
                set_value(return_value, &response)
            })),
            || Err(NativeError::Panic),
        );

        if let Err(error) = primary {
            write_fallback(return_value, fallback);
            return Err(error);
        }

        Ok(())
    }

    fn write_or_raise(
        &self,
        return_value: *mut ReturnValue,
        response: PhpResult<PhpValue>,
    ) -> PhpResult<()> {
        debug_assert!(super::current_thread_holds_engine());

        // As in `write_response`: nothing reaches PHP after a fatal error.
        // SAFETY: reads the latch the guarded C calls set.
        if unsafe { ffi::ripht_bailout_latched() } {
            return response.map(drop);
        }

        let mut exception = match response {
            Ok(response) => match self.write_response(
                return_value,
                &PhpValue::Null,
                Ok(response),
            ) {
                Ok(()) => return Ok(()),
                Err(error) => PhpException::from(error),
            },
            Err(exception) => {
                write_fallback(return_value, &PhpValue::Null);
                exception
            }
        };

        forget_panic_or_else(
            catch_unwind(AssertUnwindSafe(|| exception.raise(self))),
            || (),
        );

        Err(exception)
    }
}

#[derive(Clone, Copy)]
/// A borrowed, typed view of one PHP value in the active call frame.
///
/// Accessors are strict about types (except [`float`](Self::float), which
/// also accepts PHP ints); [`owned_value`](Self::owned_value) converts to
/// an owned [`PhpValue`]. The borrow cannot outlive the call.
pub struct ZvalRef<'frame> {
    value: NonNull<ReturnValue>,
    _marker: PhantomData<&'frame ReturnValue>,
}

impl<'frame> ZvalRef<'frame> {
    fn new(value: NonNull<ReturnValue>) -> Self {
        Self {
            value,
            _marker: PhantomData,
        }
    }

    /// Returns the value's raw PHP type tag.
    pub fn kind(&self) -> u32 {
        // SAFETY: the zval lives as long as `'frame`, PHP's call frame, as in
        // every read below.
        unsafe { ffi::ripht_zval_type(self.value.as_ptr()) }
    }

    /// Returns a readable name for the value's type, such as `"string"` or `"int"`.
    pub fn kind_name(&self) -> &'static str {
        kind_name(self.kind())
    }

    /// Returns `true` when the value is PHP `null`.
    pub fn is_null(&self) -> bool {
        self.kind() == ffi::IS_NULL
    }

    /// Returns the value as a bool, or [`NativeError::ValueTypeMismatch`] for
    /// any other PHP type.
    pub fn bool(&self) -> NativeResult<bool> {
        match self.kind() {
            ffi::IS_FALSE => Ok(false),
            ffi::IS_TRUE => Ok(true),
            actual => Err(NativeError::ValueTypeMismatch {
                expected: "bool",
                actual: kind_name(actual),
            }),
        }
    }

    /// Returns the value as an int, or [`NativeError::ValueTypeMismatch`] for
    /// any other PHP type.
    pub fn int(&self) -> NativeResult<i64> {
        if self.kind() != ffi::IS_LONG {
            return Err(NativeError::ValueTypeMismatch {
                expected: "int",
                actual: self.kind_name(),
            });
        }

        // SAFETY: a live zval holding an int.
        Ok(unsafe { ffi::ripht_zval_long(self.value.as_ptr()) })
    }

    /// Returns the value as a float; PHP ints are converted, and any other
    /// type is a [`NativeError::ValueTypeMismatch`].
    pub fn float(&self) -> NativeResult<f64> {
        match self.kind() {
            ffi::IS_DOUBLE => {
                // SAFETY: a live zval holding a float.
                Ok(unsafe { ffi::ripht_zval_double(self.value.as_ptr()) })
            }
            ffi::IS_LONG => {
                // SAFETY: a live zval holding an int.
                Ok(unsafe { ffi::ripht_zval_long(self.value.as_ptr()) as f64 })
            }
            actual => Err(NativeError::ValueTypeMismatch {
                expected: "float",
                actual: kind_name(actual),
            }),
        }
    }

    /// Returns the raw bytes of a PHP string argument.
    ///
    /// The borrow is tied to `'frame`, the active native call: the argument
    /// zval is owned by PHP's call frame for exactly that duration, so the
    /// slice can never outlive the zend_string it points into. Nothing
    /// mutates an argument string during the call — the bridge takes no
    /// `&mut` path to arguments.
    pub fn bytes(&self) -> NativeResult<&'frame [u8]> {
        if self.kind() != ffi::IS_STRING {
            return Err(NativeError::ValueTypeMismatch {
                expected: "string",
                actual: self.kind_name(),
            });
        }

        // SAFETY: a live zval holding a string, whose bytes PHP neither moves
        // nor frees during the call.
        Ok(unsafe {
            std::slice::from_raw_parts(
                ffi::ripht_zval_string_ptr(self.value.as_ptr()).cast::<u8>(),
                ffi::ripht_zval_string_len(self.value.as_ptr()),
            )
        })
    }

    /// Returns the value as UTF-8 text: non-strings are a
    /// [`NativeError::ValueTypeMismatch`], non-UTF-8 bytes a
    /// [`NativeError::InvalidUtf8`]. Use [`ZvalRef::bytes`] for raw bytes.
    pub fn string(&self) -> NativeResult<&'frame str> {
        std::str::from_utf8(self.bytes()?).map_err(|_| NativeError::InvalidUtf8)
    }

    /// Deep-copies the value into an owned [`PhpValue`], recursing into arrays
    /// and exact `stdClass` data maps up to a depth limit. User objects and
    /// other unsupported types are a [`NativeError::UnsupportedType`].
    pub fn owned_value(&self) -> NativeResult<PhpValue> {
        self.owned_value_at(0)
    }

    fn owned_value_at(&self, depth: usize) -> NativeResult<PhpValue> {
        if depth > MAX_VALUE_DEPTH {
            return Err(NativeError::RecursionLimit);
        }

        match self.kind() {
            ffi::IS_NULL => Ok(PhpValue::Null),
            ffi::IS_FALSE => Ok(PhpValue::Bool(false)),
            ffi::IS_TRUE => Ok(PhpValue::Bool(true)),
            ffi::IS_LONG => self.int().map(PhpValue::Int),
            ffi::IS_DOUBLE => self
                .float()
                .map(PhpValue::Float),
            ffi::IS_STRING => Ok(PhpValue::String(self.bytes()?.to_vec())),
            ffi::IS_ARRAY => self.owned_array_at(depth + 1),
            ffi::IS_OBJECT => self.owned_map_at(depth + 1),
            actual => Err(NativeError::UnsupportedType {
                actual: kind_name(actual),
            }),
        }
    }

    fn owned_array_at(&self, depth: usize) -> NativeResult<PhpValue> {
        // SAFETY: a live zval holding an array.
        let len = unsafe { ffi::ripht_array_len(self.value.as_ptr()) };
        let mut ctx = ArrayReadContext {
            depth,
            result: Ok(Vec::with_capacity(len as usize)),
        };

        // SAFETY: as above; `visit_array_value` casts the pointer back to
        // `ctx`, which outlives the visit.
        let ok = unsafe {
            ffi::ripht_array_visit(
                self.value.as_ptr(),
                Some(visit_array_value),
                (&mut ctx as *mut ArrayReadContext).cast::<c_void>(),
            )
        };

        if ok == 0 {
            return ctx
                .result
                .and(Err(NativeError::ArrayIterationFailed));
        }

        let entries = ctx.result?;

        // SAFETY: a live zval holding an array.
        if unsafe { ffi::ripht_array_is_list(self.value.as_ptr()) } != 0 {
            Ok(PhpValue::List(
                entries
                    .into_iter()
                    .map(|(_, value)| value)
                    .collect::<Vec<_>>(),
            ))
        } else {
            Ok(PhpValue::Array(entries))
        }
    }

    fn owned_map_at(&self, depth: usize) -> NativeResult<PhpValue> {
        // SAFETY: a live zval holding an object.
        if unsafe { ffi::ripht_data_map_is_exact(self.value.as_ptr()) } == 0 {
            return Err(NativeError::UnsupportedType { actual: "object" });
        }

        // SAFETY: a live zval holding a plain `stdClass` object.
        let len = unsafe { ffi::ripht_data_map_len(self.value.as_ptr()) };
        let mut ctx = MapReadContext {
            depth,
            result: Ok(Vec::with_capacity(len as usize)),
        };

        // SAFETY: as above; `visit_map_value` casts the pointer back to `ctx`,
        // which outlives the visit.
        let ok = unsafe {
            ffi::ripht_data_map_visit(
                self.value.as_ptr(),
                Some(visit_map_value),
                (&mut ctx as *mut MapReadContext).cast::<c_void>(),
            )
        };

        if ok == 0 {
            return ctx
                .result
                .and(Err(NativeError::MapIterationFailed));
        }

        ctx.result.map(PhpValue::Map)
    }
}

struct ArrayReadContext {
    depth: usize,
    result: NativeResult<Vec<(PhpKey, PhpValue)>>,
}

unsafe extern "C" fn visit_array_value(
    key_kind: u8,
    key: *const c_char,
    key_len: usize,
    index: i64,
    value: *const ReturnValue,
    ctx: *mut c_void,
) -> i32 {
    // SAFETY: The C shim provides callback-scoped context, key, and value
    // pointers. The callback copies all borrowed bytes and retains no pointer.
    unsafe {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let Some(ctx) = ctx
                .cast::<ArrayReadContext>()
                .as_mut()
            else {
                return false;
            };
            if ctx.result.is_err() || value.is_null() {
                return false;
            }

            let key = match key_kind {
                ARRAY_KEY_INDEX => PhpKey::Index(index),
                ARRAY_KEY_STRING => {
                    if key.is_null() && key_len != 0 {
                        ctx.result = Err(NativeError::ArrayIterationFailed);
                        return false;
                    }

                    PhpKey::String(
                        std::slice::from_raw_parts(key.cast::<u8>(), key_len)
                            .to_vec(),
                    )
                }
                _ => {
                    ctx.result = Err(NativeError::ArrayIterationFailed);
                    return false;
                }
            };
            let Some(value) = NonNull::new(value.cast_mut()) else {
                ctx.result = Err(NativeError::ArrayIterationFailed);
                return false;
            };
            let value = ZvalRef::new(value).owned_value_at(ctx.depth);

            match (&mut ctx.result, value) {
                (Ok(entries), Ok(value)) => entries.push((key, value)),
                (_, Err(error)) => {
                    ctx.result = Err(error);
                    return false;
                }
                (Err(_), Ok(_)) => return false,
            }

            true
        }));

        i32::from(forget_panic_or_else(result, || false))
    }
}

struct MapReadContext {
    depth: usize,
    result: NativeResult<Vec<(Vec<u8>, PhpValue)>>,
}

unsafe extern "C" fn visit_map_value(
    key: *const c_char,
    key_len: usize,
    value: *const ReturnValue,
    ctx: *mut c_void,
) -> i32 {
    // SAFETY: The C shim provides callback-scoped context, key, and value
    // pointers. The callback copies all borrowed bytes and retains no pointer.
    unsafe {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let Some(ctx) = ctx
                .cast::<MapReadContext>()
                .as_mut()
            else {
                return false;
            };
            if ctx.result.is_err() || value.is_null() {
                return false;
            }
            if key.is_null() {
                ctx.result = Err(NativeError::MapIterationFailed);
                return false;
            }

            let key =
                std::slice::from_raw_parts(key.cast::<u8>(), key_len).to_vec();
            let Some(value) = NonNull::new(value.cast_mut()) else {
                ctx.result = Err(NativeError::MapIterationFailed);
                return false;
            };
            let value = ZvalRef::new(value).owned_value_at(ctx.depth);

            match (&mut ctx.result, value) {
                (Ok(entries), Ok(value)) => entries.push((key, value)),
                (_, Err(error)) => {
                    ctx.result = Err(error);
                    return false;
                }
                (Err(_), Ok(_)) => return false,
            }

            true
        }));

        i32::from(forget_panic_or_else(result, || false))
    }
}

fn kind_name(kind: u32) -> &'static str {
    match kind {
        ffi::IS_UNDEF => "undef",
        ffi::IS_NULL => "null",
        ffi::IS_FALSE | ffi::IS_TRUE => "bool",
        ffi::IS_LONG => "int",
        ffi::IS_DOUBLE => "float",
        ffi::IS_STRING => "string",
        ffi::IS_ARRAY => "array",
        ffi::IS_OBJECT => "object",
        ffi::IS_RESOURCE => "resource",
        ffi::IS_REFERENCE => "reference",
        _ => "unknown",
    }
}

/// # Safety
///
/// `return_value` must be null or point to a writable zval.
unsafe fn set_null(return_value: *mut ReturnValue) {
    if !return_value.is_null() {
        // SAFETY: not null, so writable by this function's contract.
        unsafe { ffi::ripht_zval_set_null(return_value) };
    }
}

/// # Safety
///
/// As [`write_value`], except that `return_value` may be null.
unsafe fn set_value(
    return_value: *mut ReturnValue,
    value: &PhpValue,
) -> NativeResult<()> {
    if return_value.is_null() {
        return Err(NativeError::MissingReturnValue);
    }

    validate_value_depth(value, 0)?;

    // SAFETY: not null; the rest is this function's contract.
    unsafe { write_value(return_value, value) }
}

/// Runs one PHP native callback under a callback-scoped engine capability.
///
/// Errors become `fallback`, never an exception. A handler that should throw
/// — a wrong argument type as `TypeError`, a bad value as `ValueError` — uses
/// [`invoke_throwing`] instead.
///
/// The wrapper validates the PHP pointers, claims serialized inner engine
/// access, contains handler and return-write panics, and holds [`Call`] until
/// the final PHP return value is written. Handler errors and malformed call
/// frames write `fallback` under the same engine authority and are returned to
/// the raw handler for optional diagnostics. If engine authority itself cannot
/// be acquired, no PHP value is mutated and [`NativeError::EngineUnavailable`]
/// is returned.
///
/// A fatal error PHP raises under the call, from the output handlers
/// [`Call::finish_current_request`] runs, ends the script, as does a write
/// those output buffers make after a web client has gone. `invoke` returns
/// with it latched, and the C trampoline the function is registered behind
/// re-raises it once the handler returns, so no `longjmp` crosses a Rust frame.
/// Once a fatal error is latched, `invoke` runs nothing and returns
/// [`NativeError::ScriptEnded`].
///
/// # Safety
///
/// `execute_data` and `return_value` must be the pointers PHP supplied to the
/// active invocation. Neither pointer may be retained by `respond`.
///
/// ```compile_fail
/// use std::ffi::c_void;
/// use ripht_php_sapi::native::{self, Call, PhpValue, ReturnValue};
///
/// let mut escaped: Option<&Call<'_>> = None;
/// let execute_data = std::ptr::null_mut::<c_void>();
/// let return_value = std::ptr::null_mut::<ReturnValue>();
///
/// unsafe {
///     let _ = native::invoke(
///         execute_data,
///         return_value,
///         PhpValue::Null,
///         |call| {
///             escaped = Some(call);
///             Ok(PhpValue::Null)
///         },
///     );
/// }
/// ```
pub unsafe fn invoke<F>(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
    fallback: PhpValue,
    respond: F,
) -> NativeResult<()>
where
    F: for<'frame> FnOnce(&'frame Call<'frame>) -> NativeResult<PhpValue>,
{
    // SAFETY: forwarded from this function's caller.
    unsafe {
        invoke_with_fallback(execute_data, return_value, &fallback, respond)
    }
}

/// [`invoke`] with the fallback borrowed, so an owned native keeps one value
/// for every call instead of cloning it per call. A fatal error stays latched
/// for the C trampoline to re-raise.
///
/// # Safety
///
/// As [`invoke`].
unsafe fn invoke_with_fallback<F>(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
    fallback: &PhpValue,
    respond: F,
) -> NativeResult<()>
where
    F: for<'frame> FnOnce(&'frame Call<'frame>) -> NativeResult<PhpValue>,
{
    // SAFETY: reads the latch the guarded C calls set.
    if unsafe { ffi::ripht_bailout_latched() } {
        return Err(NativeError::ScriptEnded);
    }

    forget_panic_or_else(
        catch_unwind(AssertUnwindSafe(|| {
            if return_value.is_null() {
                return Err(NativeError::MissingReturnValue);
            }

            let entry = super::enter_native_callback()
                .map_err(|_| NativeError::EngineUnavailable)?;

            if execute_data.is_null() {
                debug_assert!(super::current_thread_holds_engine());
                write_fallback(return_value, fallback);
                drop(entry);
                return Err(NativeError::MissingCallFrame);
            }

            // SAFETY: guaranteed by this function's caller and checked for null
            // above. The entry moves into `Call` before PHP's frame is read.
            let call = unsafe { Call::open(execute_data, entry) };

            let response = forget_panic_or_else(
                catch_unwind(AssertUnwindSafe(|| respond(&call))),
                || Err(NativeError::Panic),
            );
            let outcome = call.write_response(return_value, fallback, response);

            drop(call);

            outcome
        })),
        || Err(NativeError::Panic),
    )
}

/// Runs one PHP native callback whose errors are thrown as PHP exceptions.
///
/// The throwing counterpart of [`invoke`], under the same engine, frame, and
/// panic containment. Where [`invoke`] answers an error with a fallback value,
/// this throws: an `Err` from `respond` becomes the [`PhpException`] it
/// describes, and the return slot holds `null` as PHP expects beside a thrown
/// exception. A [`NativeError`] converts with `?`, so an argument read through
/// [`Call::typed_arg`] that meets the wrong type throws PHP's standard
/// `TypeError`:
///
/// ```text
/// Host\Registry::slot(): Argument #2 ($limit) must be of type int, string given
/// ```
///
/// A panic in `respond` throws `Error` (`native function panicked`), and a
/// value the bridge cannot write back throws `Error` naming why.
///
/// An exception already pending becomes the new one's `previous`, except the
/// exit `exit()` throws while it unwinds the request, which nothing replaces.
///
/// A fatal error the named class's constructor raises ends the script: it is
/// latched, and the C trampoline re-raises it once the handler returns, as for
/// [`invoke`].
///
/// Returns the exception for diagnostics. [`PhpException::is_raised`] is `false`
/// when nothing was thrown: the engine refused the callback, PHP supplied no
/// call frame or return slot, or an exit was unwinding the request.
/// [`PhpException::is_fallback`] is `true` when PHP received a different
/// exception than the one built.
///
/// # Safety
///
/// `execute_data` and `return_value` must be the pointers PHP supplied to the
/// active invocation. Neither pointer may be retained by `respond`.
///
/// ```compile_fail
/// use std::ffi::c_void;
/// use ripht_php_sapi::native::{self, Call, PhpValue, ReturnValue};
///
/// let mut escaped: Option<&Call<'_>> = None;
/// let execute_data = std::ptr::null_mut::<c_void>();
/// let return_value = std::ptr::null_mut::<ReturnValue>();
///
/// unsafe {
///     let _ = native::invoke_throwing(execute_data, return_value, |call| {
///         escaped = Some(call);
///         Ok(PhpValue::Null)
///     });
/// }
/// ```
pub unsafe fn invoke_throwing<F>(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
    respond: F,
) -> PhpResult<()>
where
    F: for<'frame> FnOnce(&'frame Call<'frame>) -> PhpResult<PhpValue>,
{
    // SAFETY: reads the latch the guarded C calls set.
    if unsafe { ffi::ripht_bailout_latched() } {
        return Err(NativeError::ScriptEnded.into());
    }

    forget_panic_or_else(
        catch_unwind(AssertUnwindSafe(|| {
            if return_value.is_null() {
                return Err(NativeError::MissingReturnValue.into());
            }

            let entry = super::enter_native_callback()
                .map_err(|_| NativeError::EngineUnavailable)?;

            if execute_data.is_null() {
                debug_assert!(super::current_thread_holds_engine());
                write_fallback(return_value, &PhpValue::Null);
                drop(entry);
                return Err(NativeError::MissingCallFrame.into());
            }

            // SAFETY: guaranteed by this function's caller and checked for null
            // above. The entry moves into `Call` before PHP's frame is read.
            let call = unsafe { Call::open(execute_data, entry) };

            let response = forget_panic_or_else(
                catch_unwind(AssertUnwindSafe(|| respond(&call))),
                || Err(NativeError::Panic.into()),
            );
            let outcome = call.write_or_raise(return_value, response);

            drop(call);

            outcome
        })),
        || Err(NativeError::Panic.into()),
    )
}

fn write_fallback(return_value: *mut ReturnValue, fallback: &PhpValue) {
    debug_assert!(super::current_thread_holds_engine());

    let written = forget_panic_or_else(
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `return_value` is null or the slot PHP passed for this
            // call, and the callback holds the engine entry.
            unsafe { set_value(return_value, fallback) }
        })),
        || Err(NativeError::Panic),
    );

    if written.is_err() {
        forget_panic_or_else(
            catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: as above.
                unsafe { set_null(return_value) };
            })),
            || (),
        );
    }
}

/// Writes `value` into `target`, building arrays and maps child by child.
///
/// # Safety
///
/// `target` must point to a writable zval that holds no value yet, and the
/// caller must hold the engine entry.
unsafe fn write_value(
    target: *mut ReturnValue,
    value: &PhpValue,
) -> NativeResult<()> {
    // SAFETY: `target` is writable by this function's contract, and so is each
    // `child`, a fresh zval of its own whose value the array takes over. Every
    // byte pointer is read with its length and not kept.
    unsafe {
        match value {
            PhpValue::Null => ffi::ripht_zval_set_null(target),
            PhpValue::Bool(value) => {
                ffi::ripht_zval_set_bool(target, u8::from(*value))
            }
            PhpValue::Int(value) => ffi::ripht_zval_set_long(target, *value),
            PhpValue::Float(value) => {
                ffi::ripht_zval_set_double(target, *value)
            }
            PhpValue::String(value) => ffi::ripht_zval_set_stringl(
                target,
                value
                    .as_ptr()
                    .cast::<c_char>(),
                value.len(),
            ),
            PhpValue::List(values) => {
                ffi::ripht_array_init(target, values.len() as u32);
                for value in values {
                    let mut child = uninit_zval();
                    write_value(&mut child, value)?;
                    if ffi::ripht_array_add_next_zval(target, &mut child) == 0 {
                        return Err(NativeError::ArrayWriteFailed);
                    }
                }
            }
            PhpValue::Array(entries) => {
                ffi::ripht_array_init(target, entries.len() as u32);
                for (key, value) in entries {
                    let mut child = uninit_zval();
                    write_value(&mut child, value)?;
                    let added = match key {
                        PhpKey::Index(index) => {
                            ffi::ripht_array_add_index_zval(
                                target, *index, &mut child,
                            )
                        }
                        PhpKey::String(key) => ffi::ripht_array_add_assoc_zval(
                            target,
                            key.as_ptr().cast::<c_char>(),
                            key.len(),
                            &mut child,
                        ),
                    };
                    if added == 0 {
                        return Err(NativeError::ArrayWriteFailed);
                    }
                }
            }
            PhpValue::Map(entries) => {
                if ffi::ripht_data_map_init(target, entries.len() as u32) == 0 {
                    return Err(NativeError::MapWriteFailed);
                }
                for (key, value) in entries {
                    let mut child = uninit_zval();
                    write_value(&mut child, value)?;
                    if ffi::ripht_data_map_add_zval(
                        target,
                        key.as_ptr().cast::<c_char>(),
                        key.len(),
                        &mut child,
                    ) == 0
                    {
                        return Err(NativeError::MapWriteFailed);
                    }
                }
            }
        }
    }

    Ok(())
}

fn validate_value_depth(value: &PhpValue, depth: usize) -> NativeResult<()> {
    if depth > MAX_VALUE_DEPTH {
        return Err(NativeError::RecursionLimit);
    }

    match value {
        PhpValue::List(values) => {
            for value in values {
                validate_value_depth(value, depth + 1)?;
            }
        }
        PhpValue::Array(entries) => {
            for (_, value) in entries {
                validate_value_depth(value, depth + 1)?;
            }
        }
        PhpValue::Map(entries) => {
            for (_, value) in entries {
                validate_value_depth(value, depth + 1)?;
            }
        }
        PhpValue::Null
        | PhpValue::Bool(_)
        | PhpValue::Int(_)
        | PhpValue::Float(_)
        | PhpValue::String(_) => {}
    }

    Ok(())
}

fn uninit_zval() -> ReturnValue {
    ReturnValue {
        value: ffi::zend_value { lval: 0 },
        type_info: ffi::IS_UNDEF,
        _u2: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn fake_handler(
        _execute_data: *mut c_void,
        _return_value: *mut ReturnValue,
    ) {
    }

    #[test]
    fn function_wraps_static_zend_metadata() {
        let name = b"ripht_test_native\0";

        // SAFETY: the function name is static, this test does not invoke the handler,
        // and a null arginfo pointer is enough to validate metadata wrapping.
        let function = unsafe {
            Function::new_unchecked(
                name.as_ptr() as *const c_char,
                fake_handler,
                std::ptr::null(),
                2,
            )
        };

        let entry = function.entry();

        assert_eq!(entry.fname, name.as_ptr() as *const c_char);
        assert_eq!(entry.num_args, 2);
        assert!(entry.handler.is_some());
        assert!(entry.arg_info.is_null());
        assert_eq!(function.num_args(), 2);
    }

    #[test]
    fn function_name_is_none_for_an_entry_without_one() {
        let terminator = Function {
            entry: zend_function_entry::end(),
        };

        assert_eq!(terminator.name(), None);
    }

    #[test]
    fn function_name_returns_the_registered_name() {
        // SAFETY: the function name is static, this test does not invoke the
        // handler, and the null arginfo pointer is never read.
        let function = unsafe {
            Function::new_unchecked(
                c"ripht_test_native".as_ptr(),
                fake_handler,
                std::ptr::null(),
                0,
            )
        };

        assert_eq!(function.name(), Some(c"ripht_test_native"));
    }

    #[test]
    fn builtin_function_names_lists_fastcgi_finish_request() {
        let names = builtin_function_names();

        assert_eq!(names.collect::<Vec<_>>(), vec![c"fastcgi_finish_request"]);
    }

    #[test]
    fn call_bounds_arguments_against_php_frame_count() {
        let _test = super::super::ENGINE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut frame = (0..7)
            .map(|_| ffi::zval {
                value: ffi::zend_value { lval: 0 },
                type_info: 0,
                _u2: 0,
            })
            .collect::<Vec<_>>();

        frame[2]._u2 = 2;

        for (zval, number) in frame[5..]
            .iter_mut()
            .zip([10, 20])
        {
            zval.value.lval = number;
            zval.type_info = ffi::IS_LONG;
        }

        // `frame` is laid out to satisfy the limited call-frame offsets used
        // by `Call` for num_args and argument lookup. This unit test constructs
        // the capability directly because public construction is intentionally
        // impossible; dropping the synthetic entry restores idle occupancy.
        let call = Call {
            execute_data: frame
                .as_mut_ptr()
                .cast::<c_void>(),
            num_args: 2,
            _entry: super::super::EngineEntry { from_php: false },
            _frame: PhantomData,
            _thread_bound: CallbackThreadBound::new(),
        };

        assert_eq!(call.num_args(), 2);
        assert!(matches!(
            call.arg_value(0),
            Err(NativeError::MissingArgument { index: 0 })
        ));
        assert_eq!(
            call.arg_value(1)
                .unwrap()
                .int()
                .unwrap(),
            10
        );
        assert_eq!(
            call.arg_value(2)
                .unwrap()
                .int()
                .unwrap(),
            20
        );
        assert!(matches!(
            call.arg_value(3),
            Err(NativeError::MissingArgument { index: 3 })
        ));
    }

    #[test]
    fn php_value_write_depth_is_bounded_before_zval_mutation() {
        let mut value = PhpValue::Null;

        for _ in 0..=MAX_VALUE_DEPTH {
            value = PhpValue::List(vec![value]);
        }

        assert!(matches!(
            validate_value_depth(&value, 0),
            Err(NativeError::RecursionLimit)
        ));
    }

    #[cfg(feature = "serde-json")]
    #[test]
    fn serde_json_objects_project_as_php_arrays() {
        let value = PhpValue::try_from(serde_json::json!({"name": "ripht"}))
            .expect("JSON object should convert");

        assert!(matches!(value, PhpValue::Array(_)));
    }
}
