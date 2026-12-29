//! PHP exceptions thrown from native Rust handlers.
//!
//! Handlers wrapped with [`invoke`](super::invoke) and the closures of an
//! [`OwnedFunction`](super::OwnedFunction) return
//! [`PhpResult<PhpValue>`](PhpResult). Returning `Err(PhpException::...)`
//! throws the matching PHP exception so PHP callers see standard error
//! messages:
//!
//! ```text
//! Host\Registry::slot(): Argument #2 ($limit) must be of type int, string given
//! ```
//!
//! [`NativeError`] converts automatically via `?` — type mismatches become
//! `TypeError`, count mismatches or missing arguments become
//! `ArgumentCountError`, invalid UTF-8 becomes `ValueError`, and other errors
//! become `Error`.
//!
//! If an exception is already pending when the handler returns, PHP chains it
//! as `$e->getPrevious()`. Nothing replaces an in-flight `exit()` unwind; when
//! that happens, [`PhpException::is_raised`] returns `false`.

use std::borrow::Cow;
use std::fmt;
use std::os::raw::{c_char, c_int};

use super::{Call, NativeError, ffi};

/// Result alias for native Rust handlers that throw PHP exceptions, from an
/// [`OwnedFunction`](super::OwnedFunction) or via [`invoke`](super::invoke).
pub type PhpResult<T> = Result<T, PhpException>;

/// A PHP exception to throw from a native Rust function or method.
///
/// Construct one with the factory matching the PHP exception class you want
/// (`argument_value`, `argument_type`, `type_error`, `value_error`, `error`,
/// or `of_class`), or convert a [`NativeError`] with `?`. Call
/// [`with_code`](Self::with_code) to set `$e->getCode()`.
///
/// # Examples
///
/// ```
/// use ripht_php_sapi::native::PhpException;
///
/// let err = PhpException::argument_value(1, "must not be empty").with_code(422);
/// assert_eq!(err.message(), "must not be empty");
/// assert_eq!(err.code(), 422);
///
/// let custom = PhpException::of_class("RuntimeException", "upstream timed out");
/// assert_eq!(custom.to_string(), "RuntimeException: upstream timed out");
/// ```
#[derive(Debug)]
pub struct PhpException {
    kind: Kind,
    message: String,
    code: i64,
    source: Option<NativeError>,
    outcome: Outcome,
}

#[derive(Debug)]
enum Kind {
    ArgumentType {
        index: usize,
        expected: Cow<'static, str>,
    },
    ArgumentValue {
        index: usize,
    },
    ArgumentCount {
        expected: u32,
    },
    MissingArgument {
        index: usize,
    },
    Type,
    Value,
    Error,
    Class(String),
}

/// What reached PHP when the exception was thrown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    /// Not thrown, or thrown and refused before reaching PHP.
    NotRaised,
    /// Thrown as built.
    Raised,
    /// The named class is not an instantiable `Throwable`; `Error` was thrown.
    NotThrowable,
    /// The named class's constructor is not public; `Error` was thrown.
    ConstructorNotPublic,
    /// The named class's constructor cannot take `(string, int)`; `Error` was
    /// thrown.
    ConstructorIncompatible,
    /// The named class's constructor threw; its exception was thrown instead.
    ConstructorThrew,
}

impl Outcome {
    fn from_status(status: c_int) -> Self {
        match status {
            ffi::RIPHT_THROW_RAISED => Self::Raised,
            ffi::RIPHT_THROW_NOT_THROWABLE => Self::NotThrowable,
            ffi::RIPHT_THROW_CONSTRUCTOR_INCOMPATIBLE => {
                Self::ConstructorIncompatible
            }
            ffi::RIPHT_THROW_CONSTRUCTOR_THREW => Self::ConstructorThrew,
            ffi::RIPHT_THROW_CONSTRUCTOR_NOT_PUBLIC => {
                Self::ConstructorNotPublic
            }
            _ => Self::NotRaised,
        }
    }
}

impl PhpException {
    fn new(kind: Kind, message: String) -> Self {
        Self {
            kind,
            message,
            code: 0,
            source: None,
            outcome: Outcome::NotRaised,
        }
    }

    /// Throws a PHP `TypeError` for 1-based argument `index`:
    /// `func(): Argument #n ($name) must be of type <expected>, <given> given`.
    ///
    /// PHP fills in the function name, parameter name from arginfo, and the
    /// actual type passed; pass only the expected PHP type name (such as
    /// `"int"`, `"string"`, or `"?array"`). If the argument was not passed at
    /// all, PHP throws an `ArgumentCountError` instead.
    pub fn argument_type(
        index: usize,
        expected: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self::new(
            Kind::ArgumentType {
                index,
                expected: expected.into(),
            },
            String::new(),
        )
    }

    /// Throws a PHP `ValueError` for 1-based argument `index`:
    /// `func(): Argument #n ($name) <message>` (for example `"must not be empty"`).
    pub fn argument_value(index: usize, message: impl Into<String>) -> Self {
        Self::new(Kind::ArgumentValue { index }, message.into())
    }

    /// Throws a PHP `ArgumentCountError`:
    /// `func() expects exactly <expected> arguments, <n> given`.
    pub fn argument_count(expected: u32) -> Self {
        Self::new(Kind::ArgumentCount { expected }, String::new())
    }

    /// Throws a PHP `ArgumentCountError` when 1-based argument `index` was not
    /// supplied.
    pub fn missing_argument(index: usize) -> Self {
        Self::new(Kind::MissingArgument { index }, String::new())
    }

    /// Throws a PHP `TypeError` with `message` verbatim.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new(Kind::Type, message.into())
    }

    /// Throws a PHP `ValueError` with `message` verbatim.
    pub fn value_error(message: impl Into<String>) -> Self {
        Self::new(Kind::Value, message.into())
    }

    /// Throws a PHP `Error` with `message` verbatim.
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(Kind::Error, message.into())
    }

    /// Throws an instance of any already-declared PHP `Throwable` class (such
    /// as `"RuntimeException"` or `"App\\QuotaExceeded"`), instantiated as
    /// `new $class($message, $code)`. A leading `\` is accepted.
    ///
    /// Lookup does not trigger PHP autoloading, so custom PHP exception
    /// classes must already be loaded (all built-in SPL/core exceptions are
    /// always loaded). If the class is missing, not an instantiable
    /// `Throwable`, or lacks a public `(string, int)` constructor, PHP
    /// receives an `Error` instead and [`is_fallback`](Self::is_fallback) returns
    /// `true`. If the constructor itself throws, that exception is thrown and
    /// [`is_fallback`](Self::is_fallback) also returns `true`.
    pub fn of_class(
        class: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(Kind::Class(class.into()), message.into())
    }

    /// Sets the integer exception code returned by PHP's `$e->getCode()`
    /// (default: `0`).
    #[must_use]
    pub fn with_code(mut self, code: i64) -> Self {
        self.code = code;
        self
    }

    /// Returns the message passed when constructing this exception (empty for
    /// variants whose message PHP formats from arginfo).
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the integer exception code (`0` by default).
    pub fn code(&self) -> i64 {
        self.code
    }

    /// Returns the [`NativeError`] this exception was converted from, if any.
    /// [`source`](std::error::Error::source) returns it only when the text
    /// leaves out the type or the number of arguments PHP passed.
    pub fn native_error(&self) -> Option<&NativeError> {
        self.source.as_ref()
    }

    /// Returns `true` if an exception was actually raised into PHP.
    ///
    /// Returns `false` before raising, if the engine refused the callback or
    /// lacked a call frame/return slot, or if `exit()` was already unwinding
    /// the request.
    pub fn is_raised(&self) -> bool {
        self.outcome != Outcome::NotRaised
    }

    /// Returns `true` if PHP received a fallback `Error` (or a constructor
    /// exception) instead of the class requested via [`of_class`](Self::of_class).
    pub fn is_fallback(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::NotThrowable
                | Outcome::ConstructorNotPublic
                | Outcome::ConstructorIncompatible
                | Outcome::ConstructorThrew
        )
    }

    /// Throws this exception into the active native call and records what
    /// reached PHP.
    ///
    /// `Call` exists only while [`invoke`](super::invoke) holds the callback's
    /// engine entry, so the native's own frame is `EG(current_execute_data)`,
    /// which is what the `ripht_throw_*` shims require.
    pub(super) fn raise(&mut self, call: &Call<'_>) {
        let (message, len, code) = (
            self.message
                .as_ptr()
                .cast::<c_char>(),
            self.message.len(),
            self.code,
        );

        // SAFETY: `call` proves the engine entry is held and the native frame
        // is current; every pointer and length below comes from a live Rust
        // string or the frame's own argument slot, and none is retained.
        let status = unsafe {
            match &self.kind {
                Kind::ArgumentType { index, expected } => {
                    match call.arg_ptr(*index) {
                        Some(arg) => ffi::ripht_throw_argument_type_error(
                            arg_number(*index),
                            expected
                                .as_ptr()
                                .cast::<c_char>(),
                            expected.len(),
                            arg.as_ptr(),
                            code,
                        ),
                        None => ffi::ripht_throw_missing_argument(
                            arg_number(*index),
                            code,
                        ),
                    }
                }
                Kind::ArgumentValue { index } => {
                    ffi::ripht_throw_argument_value_error(
                        arg_number(*index),
                        message,
                        len,
                        code,
                    )
                }
                Kind::ArgumentCount { expected } => {
                    ffi::ripht_throw_argument_count_error(*expected, code)
                }
                Kind::MissingArgument { index } => {
                    ffi::ripht_throw_missing_argument(arg_number(*index), code)
                }
                Kind::Type => ffi::ripht_throw_message(
                    ffi::RIPHT_THROW_KIND_TYPE_ERROR,
                    message,
                    len,
                    code,
                ),
                Kind::Value => ffi::ripht_throw_message(
                    ffi::RIPHT_THROW_KIND_VALUE_ERROR,
                    message,
                    len,
                    code,
                ),
                Kind::Error => ffi::ripht_throw_message(
                    ffi::RIPHT_THROW_KIND_ERROR,
                    message,
                    len,
                    code,
                ),
                Kind::Class(class) => {
                    let class = class
                        .strip_prefix('\\')
                        .unwrap_or(class);
                    ffi::ripht_throw_named(
                        class
                            .as_ptr()
                            .cast::<c_char>(),
                        class.len(),
                        message,
                        len,
                        code,
                    )
                }
            }
        };

        self.outcome = Outcome::from_status(status);
    }
}

fn arg_number(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

impl From<NativeError> for PhpException {
    fn from(error: NativeError) -> Self {
        let mut exception = match &error {
            NativeError::TypeMismatch {
                index, expected, ..
            } => Self::argument_type(*index, *expected),
            NativeError::ArgumentCountMismatch { expected, .. } => {
                Self::argument_count(*expected)
            }
            NativeError::MissingArgument { index } => {
                Self::missing_argument(*index)
            }
            NativeError::ValueTypeMismatch { .. }
            | NativeError::UnsupportedType { .. } => {
                Self::type_error(error.to_string())
            }
            NativeError::InvalidUtf8 => Self::value_error(error.to_string()),
            _ => Self::error(error.to_string()),
        };
        exception.source = Some(error);
        exception
    }
}

impl fmt::Display for PhpException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = &self.message;

        match (&self.kind, self.outcome) {
            (Kind::Class(class), Outcome::NotThrowable) => write!(
                f,
                "Error: {class} is not an instantiable Throwable class: {message}"
            ),
            (Kind::Class(class), Outcome::ConstructorNotPublic) => write!(
                f,
                "Error: {class}::__construct() is not public: {message}"
            ),
            (Kind::Class(class), Outcome::ConstructorIncompatible) => write!(
                f,
                "Error: {class}::__construct() cannot take (string $message, int $code): {message}"
            ),
            (Kind::Class(class), Outcome::ConstructorThrew) => {
                write!(f, "{class}::__construct() threw its own exception")
            }
            (Kind::Class(class), _) => write!(f, "{class}: {message}"),
            (Kind::ArgumentType { index, expected }, _) => write!(
                f,
                "TypeError: argument #{index} must be of type {expected}"
            ),
            (Kind::ArgumentValue { index }, _) => {
                write!(f, "ValueError: argument #{index} {message}")
            }
            (Kind::ArgumentCount { expected }, _) => write!(
                f,
                "ArgumentCountError: expects exactly {expected} argument(s)"
            ),
            (Kind::MissingArgument { index }, _) => {
                write!(f, "ArgumentCountError: argument #{index} not passed")
            }
            (Kind::Type, _) => write!(f, "TypeError: {message}"),
            (Kind::Value, _) => write!(f, "ValueError: {message}"),
            (Kind::Error, _) => write!(f, "Error: {message}"),
        }
    }
}

impl std::error::Error for PhpException {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.source {
            // PHP's message for these leaves out what the caller passed.
            Some(
                error @ (NativeError::TypeMismatch { .. }
                | NativeError::ArgumentCountMismatch { .. }),
            ) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn a_native_error_is_in_the_text_or_the_source() {
        for error in [
            NativeError::MissingArgument { index: 2 },
            NativeError::ValueTypeMismatch {
                expected: "int",
                actual: "string",
            },
            NativeError::InvalidUtf8,
            NativeError::UnsupportedType { actual: "resource" },
            NativeError::RecursionLimit,
        ] {
            let exception = PhpException::from(error);

            assert!(exception.source().is_none(), "{exception}");
        }

        for error in [
            NativeError::ArgumentCountMismatch {
                expected: 2,
                actual: 1,
            },
            NativeError::TypeMismatch {
                index: 1,
                expected: "int",
                actual: "string",
            },
        ] {
            let passed = error.to_string();
            let exception = PhpException::from(error);

            let source = exception
                .source()
                .expect("what PHP passed");
            assert_eq!(source.to_string(), passed);
            assert!(
                exception
                    .native_error()
                    .is_some()
            );
        }
    }
}
