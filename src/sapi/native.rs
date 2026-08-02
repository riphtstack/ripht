//! Low-level native PHP function integration.
//!
//! Hosts can register native functions before PHP startup, while argument and
//! return helpers keep the call-frame assumptions centralized in ripht.

use std::marker::PhantomData;
use std::os::raw::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::{self, NonNull};

use super::ffi;
use super::ffi::zend_function_entry;
use super::ffi::zend_string;
use thiserror::Error;

pub type Handler = unsafe extern "C" fn(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
);

pub type ReturnValue = ffi::zval;

const ARRAY_KEY_INDEX: u8 = 0;
const ARRAY_KEY_STRING: u8 = 1;
const MAX_VALUE_DEPTH: usize = 128;
const MAY_BE_ANY: u32 = (1 << 18) - 1;

pub type NativeResult<T> = Result<T, NativeError>;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NativeError {
    #[error("PHP did not provide an execute_data call frame")]
    MissingCallFrame,
    #[error("PHP did not provide a return_value slot")]
    MissingReturnValue,
    #[error("argument #{index} is missing")]
    MissingArgument { index: usize },
    #[error("expected {expected} argument(s), got {actual}")]
    ArgumentCountMismatch { expected: u32, actual: u32 },
    #[error("argument #{index} must be {expected}, got {actual}")]
    TypeMismatch {
        index: usize,
        expected: &'static str,
        actual: &'static str,
    },
    #[error("PHP value must be {expected}, got {actual}")]
    ValueTypeMismatch {
        expected: &'static str,
        actual: &'static str,
    },
    #[error("PHP string is not valid UTF-8")]
    InvalidUtf8,
    #[error("PHP value type {actual} is not supported by this native bridge")]
    UnsupportedType { actual: &'static str },
    #[error("PHP array nesting exceeds the native bridge limit")]
    RecursionLimit,
    #[error("PHP array iteration failed")]
    ArrayIterationFailed,
    #[error("PHP array write failed")]
    ArrayWriteFailed,
    #[error("native function panicked")]
    Panic,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PhpKey {
    Index(u64),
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

impl From<u64> for PhpKey {
    fn from(value: u64) -> Self {
        Self::Index(value)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PhpValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(Vec<u8>),
    List(Vec<PhpValue>),
    Array(Vec<(PhpKey, PhpValue)>),
}

impl PhpValue {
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

#[cfg(feature = "serde")]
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
pub struct Function {
    entry: zend_function_entry,
}

impl Function {
    /// Creates a native PHP function entry from raw Zend metadata.
    ///
    /// # Safety
    ///
    /// `fname` must point to a process-lifetime nul-terminated string.
    /// `arg_info` must point to process-lifetime Zend-compatible arginfo.
    /// `handler` must obey PHP's `zif_handler` calling convention.
    pub const unsafe fn new_unchecked(
        fname: *const c_char,
        handler: Handler,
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

    pub const fn required_num_args(&self) -> u32 {
        self.entry.num_args
    }

    /// The name this entry registers the function under.
    ///
    /// Lets a host assert that its own name table and the entries it built from
    /// that table still agree — the kind of index slip that otherwise registers
    /// a handler under a neighbour's name and compiles cleanly.
    pub const fn registered_name(&self) -> *const c_char {
        self.entry.fname
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum NativeType {
    Mixed = 16,
    Null = ffi::IS_NULL,
    Bool = 18,
    Int = ffi::IS_LONG,
    Float = ffi::IS_DOUBLE,
    String = ffi::IS_STRING,
    Array = ffi::IS_ARRAY,
    Object = ffi::IS_OBJECT,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct ZendType {
    ptr: *const c_void,
    type_mask: u32,
    _padding: u32,
}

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
    pub const fn return_type(native_type: NativeType) -> Self {
        Self::return_type_nullable(native_type, false)
    }

    pub const fn return_type_nullable(
        native_type: NativeType,
        allow_null: bool,
    ) -> Self {
        Self {
            name: ptr::dangling::<c_char>(),
            type_info: type_info(native_type, allow_null),
            default_value: ptr::null(),
        }
    }

    pub const fn required(
        name: *const c_char,
        native_type: NativeType,
    ) -> Self {
        Self::nullable(name, native_type, false)
    }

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

pub struct Call<'frame> {
    execute_data: *mut c_void,
    num_args: u32,
    _marker: PhantomData<&'frame ReturnValue>,
}

impl<'frame> Call<'frame> {
    /// Opens a borrowed view over PHP's current call frame.
    ///
    /// # Safety
    ///
    /// `execute_data` must be the valid call-frame pointer PHP passed to the
    /// active native function. The returned value must not outlive that call.
    pub unsafe fn from_execute_data(execute_data: *mut c_void) -> Self {
        // SAFETY: guaranteed by the caller.
        let num_args = unsafe { ffi::call_num_args(execute_data) };

        Self {
            execute_data,
            num_args,
            _marker: PhantomData,
        }
    }

    /// Opens a checked borrowed view over PHP's current call frame.
    ///
    /// # Safety
    ///
    /// `execute_data` must be the valid call-frame pointer PHP passed to the
    /// active native function. The returned value must not outlive that call.
    pub unsafe fn try_from_execute_data(
        execute_data: *mut c_void,
    ) -> NativeResult<Self> {
        if execute_data.is_null() {
            return Err(NativeError::MissingCallFrame);
        }

        Ok(unsafe { Self::from_execute_data(execute_data) })
    }

    pub fn num_args(&self) -> u32 {
        self.num_args
    }

    /// Returns the raw slot for argument `n`.
    ///
    /// Arguments are **1-based**, matching PHP's call-frame convention:
    /// `arg(1)` is the first argument, and `arg(0)` always returns `None`.
    pub fn arg(&self, n: usize) -> Option<NonNull<ReturnValue>> {
        if n == 0 || n as u32 > self.num_args {
            return None;
        }

        // SAFETY: the argument index was checked against PHP's call-frame count.
        NonNull::new(unsafe { ffi::call_arg_unchecked(self.execute_data, n) })
    }

    /// Returns a typed view of argument `n` (1-based; see [`Call::arg`]).
    pub fn arg_value(&'frame self, n: usize) -> NativeResult<ZvalRef<'frame>> {
        self.arg(n)
            .map(ZvalRef::new)
            .ok_or(NativeError::MissingArgument { index: n })
    }

    /// Fails with [`NativeError::ArgumentCountMismatch`] unless PHP passed
    /// exactly `expected` arguments.
    pub fn expect_argc(&self, expected: u32) -> NativeResult<()> {
        if self.num_args == expected {
            Ok(())
        } else {
            Err(NativeError::ArgumentCountMismatch {
                expected,
                actual: self.num_args,
            })
        }
    }

    /// Returns argument `n` as raw bytes (1-based; see [`Call::arg`]).
    pub fn arg_string(&'frame self, n: usize) -> Option<&'frame [u8]> {
        self.arg_value(n)
            .ok()?
            .bytes()
            .ok()
    }
}

#[derive(Clone, Copy)]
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

    pub fn kind(&self) -> u32 {
        unsafe { ffi::ripht_zval_type(self.value.as_ptr()) }
    }

    pub fn kind_name(&self) -> &'static str {
        kind_name(self.kind())
    }

    pub fn is_null(&self) -> bool {
        self.kind() == ffi::IS_NULL
    }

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

    pub fn int(&self) -> NativeResult<i64> {
        if self.kind() != ffi::IS_LONG {
            return Err(NativeError::ValueTypeMismatch {
                expected: "int",
                actual: self.kind_name(),
            });
        }

        Ok(unsafe { ffi::ripht_zval_long(self.value.as_ptr()) })
    }

    pub fn float(&self) -> NativeResult<f64> {
        match self.kind() {
            ffi::IS_DOUBLE => {
                Ok(unsafe { ffi::ripht_zval_double(self.value.as_ptr()) })
            }
            ffi::IS_LONG => {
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

        let ptr = unsafe { ffi::ripht_zval_string_ptr(self.value.as_ptr()) };
        let len = unsafe { ffi::ripht_zval_string_len(self.value.as_ptr()) };

        if ptr.is_null() && len != 0 {
            return Err(NativeError::ValueTypeMismatch {
                expected: "string",
                actual: "null string pointer",
            });
        }

        Ok(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
    }

    pub fn string(&self) -> NativeResult<&'frame str> {
        std::str::from_utf8(self.bytes()?).map_err(|_| NativeError::InvalidUtf8)
    }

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
            ffi::IS_LONG => Ok(PhpValue::Int(unsafe {
                ffi::ripht_zval_long(self.value.as_ptr())
            })),
            ffi::IS_DOUBLE => Ok(PhpValue::Float(unsafe {
                ffi::ripht_zval_double(self.value.as_ptr())
            })),
            ffi::IS_STRING => Ok(PhpValue::String(self.bytes()?.to_vec())),
            ffi::IS_ARRAY => self.owned_array_at(depth + 1),
            actual => Err(NativeError::UnsupportedType {
                actual: kind_name(actual),
            }),
        }
    }

    fn owned_array_at(&self, depth: usize) -> NativeResult<PhpValue> {
        let mut ctx = ArrayReadContext {
            depth,
            result: Ok(Vec::with_capacity(unsafe {
                ffi::ripht_array_len(self.value.as_ptr()) as usize
            })),
        };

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
}

struct ArrayReadContext {
    depth: usize,
    result: NativeResult<Vec<(PhpKey, PhpValue)>>,
}

unsafe extern "C" fn visit_array_value(
    key_kind: u8,
    key: *const c_char,
    key_len: usize,
    index: u64,
    value: *const ReturnValue,
    ctx: *mut c_void,
) -> i32 {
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

    i32::from(result.unwrap_or(false))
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
        ffi::IS_REFERENCE => "reference",
        _ => "unknown",
    }
}

/// # Safety
///
/// `return_value` must be the valid pointer PHP passed to the active native function.
pub unsafe fn set_null(return_value: *mut ReturnValue) {
    if !return_value.is_null() {
        unsafe { ffi::ripht_zval_set_null(return_value) };
    }
}

/// # Safety
///
/// `return_value` must be the valid pointer PHP passed to the active native function.
pub unsafe fn set_string(return_value: *mut ReturnValue, value: &[u8]) {
    if !return_value.is_null() {
        unsafe {
            ffi::ripht_zval_set_stringl(
                return_value,
                value
                    .as_ptr()
                    .cast::<c_char>(),
                value.len(),
            )
        };
    }
}

/// # Safety
///
/// `return_value` must be the valid pointer PHP passed to the active native function.
pub unsafe fn set_value(
    return_value: *mut ReturnValue,
    value: &PhpValue,
) -> NativeResult<()> {
    if return_value.is_null() {
        return Err(NativeError::MissingReturnValue);
    }

    validate_value_depth(value, 0)?;

    unsafe { write_value(return_value, value) }
}

/// # Safety
///
/// `return_value` must be the valid pointer PHP passed to the active native function.
pub unsafe fn set_bool(return_value: *mut ReturnValue, value: bool) {
    if !return_value.is_null() {
        unsafe { ffi::ripht_zval_set_bool(return_value, u8::from(value)) };
    }
}

/// # Safety
///
/// `return_value` must be the valid pointer PHP passed to the active native function.
pub unsafe fn set_int(return_value: *mut ReturnValue, value: i64) {
    if !return_value.is_null() {
        unsafe { ffi::ripht_zval_set_long(return_value, value) };
    }
}

/// # Safety
///
/// `return_value` must be the valid pointer PHP passed to the active native function.
pub unsafe fn respond_with_value<F>(
    return_value: *mut ReturnValue,
    fallback: PhpValue,
    respond: F,
) where
    F: FnOnce() -> NativeResult<PhpValue>,
{
    let value = catch_unwind(AssertUnwindSafe(respond))
        .unwrap_or(Err(NativeError::Panic))
        .unwrap_or_else(|_| fallback.clone());

    let primary = catch_unwind(AssertUnwindSafe(|| unsafe {
        set_value(return_value, &value)
    }))
    .unwrap_or(Err(NativeError::Panic));

    if primary.is_ok() {
        return;
    }

    let fallback_write = catch_unwind(AssertUnwindSafe(|| unsafe {
        set_value(return_value, &fallback)
    }))
    .unwrap_or(Err(NativeError::Panic));

    if fallback_write.is_err() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
            set_null(return_value);
        }));
    }
}

/// # Safety
///
/// `return_value` must be the valid pointer PHP passed to the active native function.
pub unsafe fn respond_with_string<F>(
    return_value: *mut ReturnValue,
    fallback: &'static [u8],
    respond: F,
) where
    F: FnOnce() -> NativeResult<Vec<u8>>,
{
    let value = catch_unwind(AssertUnwindSafe(respond))
        .unwrap_or(Err(NativeError::Panic))
        .unwrap_or_else(|_| fallback.to_vec());

    unsafe { set_string(return_value, &value) };
}

unsafe fn write_value(
    target: *mut ReturnValue,
    value: &PhpValue,
) -> NativeResult<()> {
    match value {
        PhpValue::Null => unsafe { ffi::ripht_zval_set_null(target) },
        PhpValue::Bool(value) => unsafe {
            ffi::ripht_zval_set_bool(target, u8::from(*value))
        },
        PhpValue::Int(value) => unsafe {
            ffi::ripht_zval_set_long(target, *value)
        },
        PhpValue::Float(value) => unsafe {
            ffi::ripht_zval_set_double(target, *value)
        },
        PhpValue::String(value) => unsafe {
            ffi::ripht_zval_set_stringl(
                target,
                value
                    .as_ptr()
                    .cast::<c_char>(),
                value.len(),
            )
        },
        PhpValue::List(values) => {
            unsafe { ffi::ripht_array_init(target, values.len() as u32) };
            for value in values {
                let mut child = uninit_zval();
                unsafe { write_value(&mut child, value)? };
                if unsafe { ffi::ripht_array_add_next_zval(target, &mut child) }
                    == 0
                {
                    return Err(NativeError::ArrayWriteFailed);
                }
            }
        }
        PhpValue::Array(entries) => {
            unsafe { ffi::ripht_array_init(target, entries.len() as u32) };
            for (key, value) in entries {
                let mut child = uninit_zval();
                unsafe { write_value(&mut child, value)? };
                match key {
                    PhpKey::Index(index) => {
                        if unsafe {
                            ffi::ripht_array_add_index_zval(
                                target, *index, &mut child,
                            )
                        } == 0
                        {
                            return Err(NativeError::ArrayWriteFailed);
                        }
                    }
                    PhpKey::String(key) => {
                        if unsafe {
                            ffi::ripht_array_add_assoc_zval(
                                target,
                                key.as_ptr().cast::<c_char>(),
                                key.len(),
                                &mut child,
                            )
                        } == 0
                        {
                            return Err(NativeError::ArrayWriteFailed);
                        }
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

/// # Safety
///
/// Must be called while the PHP engine allocator is initialized.
pub unsafe fn zend_string(value: &[u8]) -> *mut zend_string {
    // SAFETY: guaranteed by the caller.
    unsafe { ffi::zend_string_init_rust(value) }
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
        assert_eq!(function.required_num_args(), 2);
    }

    #[test]
    fn call_bounds_arguments_against_php_frame_count() {
        let mut frame = (0..7)
            .map(|_| ffi::zval {
                value: ffi::zend_value { lval: 0 },
                type_info: 0,
                _u2: 0,
            })
            .collect::<Vec<_>>();

        frame[2]._u2 = 2;

        // SAFETY: the zvals are locally owned and used only for this synthetic frame test.
        unsafe {
            frame[5].set_long(10);
            frame[6].set_long(20);
        }

        // SAFETY: `frame` is laid out to satisfy the limited call-frame offsets
        // used by `Call` for num_args and argument lookup.
        let call = unsafe {
            Call::from_execute_data(
                frame
                    .as_mut_ptr()
                    .cast::<c_void>(),
            )
        };

        assert_eq!(call.num_args(), 2);
        assert!(call.arg(0).is_none());
        assert_eq!(call.arg(1).unwrap().as_ptr(), &mut frame[5] as *mut _);
        assert_eq!(call.arg(2).unwrap().as_ptr(), &mut frame[6] as *mut _);
        assert!(call.arg(3).is_none());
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
}
