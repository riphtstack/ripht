//! Exceptions a native handler throws into PHP.
//!
//! A handler written for [`invoke_throwing`](super::invoke_throwing) returns
//! [`PhpResult`]. Its `Err` becomes a thrown PHP exception rather than a
//! fallback value, so a wrong argument reads in PHP exactly as it would from a
//! built-in function:
//!
//! ```text
//! Host\Registry::slot(): Argument #2 ($limit) must be of type int, string given
//! ```
//!
//! [`NativeError`] converts with `?`. The argument-shaped variants keep their
//! PHP meaning — a type mismatch becomes `TypeError`, a count mismatch or a
//! missing argument `ArgumentCountError` — and anything else becomes `Error`
//! carrying the native error's message.
//!
//! An exception already pending when the handler returns becomes the new
//! exception's `previous`. The one exception nothing replaces is the exit
//! `exit()` throws while it unwinds the request: then nothing is thrown, and
//! [`PhpException::raised`] says so.

use std::borrow::Cow;
use std::fmt;
use std::os::raw::{c_char, c_int};

use super::{Call, NativeError, ffi};

/// Result alias for handlers that throw through [`invoke_throwing`](super::invoke_throwing).
pub type PhpResult<T> = Result<T, PhpException>;

/// A PHP exception a native handler throws.
///
/// Build one with the constructor matching the PHP class it should become, or
/// convert a [`NativeError`] with `?`. Every variant carries the code
/// [`with_code`](Self::with_code) sets. Messages are UTF-8 text; PHP's
/// formatter stops at an embedded nul byte.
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

    /// `TypeError` for argument `index` (1-based):
    /// `Class::method(): Argument #n ($name) must be of type <expected>, <given> given`.
    ///
    /// PHP fills in the function name, the parameter name from arginfo, and
    /// the given value's type, so `expected` is the PHP type alone (`int`,
    /// `string`, `?array`). An argument that was not passed throws the
    /// missing-argument error instead.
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

    /// `ValueError` for argument `index` (1-based):
    /// `Class::method(): Argument #n ($name) <message>`, for example
    /// `must be at least 1`.
    pub fn argument_value(index: usize, message: impl Into<String>) -> Self {
        Self::new(Kind::ArgumentValue { index }, message.into())
    }

    /// `ArgumentCountError`: `Class::method() expects exactly <expected>
    /// arguments, <n> given`.
    pub fn argument_count(expected: u32) -> Self {
        Self::new(Kind::ArgumentCount { expected }, String::new())
    }

    /// `ArgumentCountError` for argument `index` (1-based), read but not
    /// passed. With fewer arguments than the function requires it reads
    /// `Class::method() expects at least <n> arguments, <m> given`; a missing
    /// optional argument reads `Class::method(): Argument #n ($name) not
    /// passed`. Both bounds come from the function's arginfo.
    pub fn missing_argument(index: usize) -> Self {
        Self::new(Kind::MissingArgument { index }, String::new())
    }

    /// `TypeError` carrying `message` as written.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new(Kind::Type, message.into())
    }

    /// `ValueError` carrying `message` as written.
    pub fn value_error(message: impl Into<String>) -> Self {
        Self::new(Kind::Value, message.into())
    }

    /// `Error` carrying `message` as written.
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(Kind::Error, message.into())
    }

    /// An instance of the named class, such as `RuntimeException` or
    /// `App\QuotaExceeded`, constructed as `new $class($message, $code)`. A
    /// leading `\` is accepted.
    ///
    /// The class is looked up without autoloading when the exception is
    /// thrown, so it must already be declared; every built-in class is. Its
    /// constructor runs, so promoted and readonly properties are initialized.
    /// PHP receives `Error` instead, and [`fell_back`](Self::fell_back) reports
    /// it, when the name resolves to no instantiable `Throwable` class, or the
    /// constructor is not public or cannot take `(string $message, int $code)`.
    /// A constructor that throws has its own exception thrown, also reported as
    /// a fallback. The constructor runs with fiber switches blocked, so one
    /// that suspends throws `FiberError`; one that calls `exit()` leaves the
    /// exit in place and nothing is raised.
    pub fn of_class(
        class: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(Kind::Class(class.into()), message.into())
    }

    /// Sets the exception's `getCode()` value, for every variant. Defaults to 0.
    #[must_use]
    pub fn with_code(mut self, code: i64) -> Self {
        self.code = code;
        self
    }

    /// The message as written. Empty for the argument type, count, and
    /// missing-argument variants, whose text PHP builds.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The exception's `getCode()` value.
    pub fn code(&self) -> i64 {
        self.code
    }

    /// The native error this exception was converted from, if any.
    pub fn native_error(&self) -> Option<&NativeError> {
        self.source.as_ref()
    }

    /// Whether an exception reached PHP.
    ///
    /// `false` when nothing was thrown: the engine refused the callback, PHP
    /// supplied no call frame or return slot ([`native_error`](Self::native_error)
    /// says which), or `exit()` was unwinding the request, which no exception
    /// may replace.
    pub fn raised(&self) -> bool {
        self.outcome != Outcome::NotRaised
    }

    /// Whether PHP received something other than this exception: an
    /// [`of_class`](Self::of_class) whose class could not be constructed, so
    /// `Error` was thrown, or whose constructor threw its own exception.
    /// [`Display`](fmt::Display) names what was actually thrown.
    pub fn fell_back(&self) -> bool {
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
    /// `Call` exists only while [`invoke_throwing`](super::invoke_throwing)
    /// holds the callback's engine entry, so the native's own frame is
    /// `EG(current_execute_data)`, which is what the `ripht_throw_*` shims
    /// require.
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
                Kind::Type => ffi::ripht_throw_message(0, message, len, code),
                Kind::Value => ffi::ripht_throw_message(1, message, len, code),
                Kind::Error => ffi::ripht_throw_message(2, message, len, code),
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
        self.source
            .as_ref()
            .map(|error| error as &(dyn std::error::Error + 'static))
    }
}
