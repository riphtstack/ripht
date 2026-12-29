use std::collections::BTreeSet;
use std::ffi::CString;
use std::fmt;
use std::sync::{Arc, Mutex};

use ripht_php_sapi::native::{
    self, ArgInfo, Call, NativeError, NativeResult, NativeType, OwnedFunction, PhpException,
    PhpResult, PhpValue, ZvalRef,
};
use ripht_php_sapi::{SapiConfig, SapiError};
#[cfg(feature = "serve")]
use sha2::{Digest, Sha256};

use crate::App;
use crate::php_class::NativeClass;

pub(crate) type Callback =
    dyn for<'frame> Fn(&'frame Call<'frame>) -> PhpResult<PhpValue> + Send + Sync;

/// A typed PHP function backed by a Rust closure.
///
/// Build a function with [`PhpFunction::new`] (or [`PhpNamespace::function`]
/// for a shared namespace prefix), optionally mark trailing nullable parameters
/// optional with [`PhpFunction::default_null`], and register it on an [`App`]
/// via [`App::function`] or [`App::functions`].
///
/// PHP checks arguments against the generated signature under the calling PHP
/// file's `strict_types` setting before your closure runs. Closures accept up
/// to 4 parameters:
///
/// | Rust parameter type | PHP parameter type |
/// |---|---|
/// | `bool`, `i64`, `f64` | `bool`, `int`, `float` |
/// | `&str`, `String` | `string` (UTF-8, borrowed for the call or owned) |
/// | `Option<T>` | `?T` (nullable) |
/// | [`PhpValue`] | `mixed` |
///
/// PHP code that converts an argument, such as an object's `__toString()`,
/// cannot switch fibers: `Fiber::start()`, `suspend()`, `resume()` and `throw()`
/// there throw `FiberError`.
///
/// Closures may return `bool`, `i64`, `f64`, `String`, `&'static str`,
/// [`PhpValue`], `()`, or `Result<T, PhpException>` for any of those return
/// types. Returning `Err(PhpException)` throws the corresponding PHP exception.
/// If a closure panics, Ripht catches it before it reaches C and throws a PHP
/// `Error` (`native function panicked`), leaving the engine ready for the next
/// request.
///
/// ```rust
/// use ripht::{PhpException, PhpFunction};
///
/// let slugify = PhpFunction::new("Acme\\Text\\slugify", ["text", "separator"], |text: &str, separator: Option<&str>| {
///     if text.trim().is_empty() {
///         return Err(PhpException::argument_value(1, "must not be empty"));
///     }
///     let sep = separator.unwrap_or("-");
///     Ok(text.split_whitespace().collect::<Vec<_>>().join(sep).to_lowercase())
/// })?
/// .default_null(["separator"])?;
///
/// assert_eq!(slugify.namespace(), Some("Acme\\Text"));
/// assert_eq!(
///     slugify.php_declaration(),
///     "function slugify(string $text, ?string $separator = null): string {}"
/// );
/// # Ok::<(), ripht::PhpNativeError>(())
/// ```
#[derive(Clone)]
pub struct PhpFunction {
    name: String,
    parameters: Vec<Parameter>,
    /// `None` for a constructor, which declares no return type.
    returns: Option<NativeType>,
    callback: Arc<Callback>,
}

#[derive(Clone, Debug)]
struct Parameter {
    name: String,
    ty: ArgumentType,
    default_null: bool,
}

/// PHP type and nullability metadata for one native parameter.
#[derive(Clone, Copy, Debug)]
pub struct ArgumentType {
    native: NativeType,
    nullable: bool,
}

impl fmt::Debug for PhpFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhpFunction")
            .field("name", &self.name)
            .field("parameters", &self.parameters)
            .field("returns", &self.returns)
            .finish_non_exhaustive()
    }
}

impl PhpFunction {
    /// Creates a PHP function named `name` with positional PHP parameter names
    /// `names` and a Rust closure `function`.
    ///
    /// `name` may include a PHP namespace such as `Acme\Text\slugify`; a single
    /// leading `\` is stripped. `names` must match the closure's parameter
    /// count (up to 4 parameters), and every parameter name must be a valid,
    /// distinct PHP identifier (not `"this"`).
    ///
    /// Borrowed `&str` arguments point into PHP's call frame and cannot escape
    /// the closure:
    ///
    /// ```compile_fail
    /// use std::sync::Mutex;
    /// use ripht::PhpFunction;
    /// static SAVED: Mutex<Option<&'static str>> = Mutex::new(None);
    /// let function = PhpFunction::new("borrowed", ["name"], |name: &str| {
    ///     *SAVED.lock().unwrap() = Some(name);
    /// });
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError`] if `name` is not a valid PHP function name,
    /// `names.len()` differs from the closure's parameter count, or any
    /// parameter name is invalid or repeated.
    pub fn new<S, const N: usize>(
        name: impl Into<String>,
        names: [&str; N],
        function: impl Callable<S>,
    ) -> Result<Self, PhpNativeError> {
        let mut name = name.into();
        if name.starts_with('\\') {
            name.remove(0);
        }
        if native::php_name_problem(name.as_bytes()).is_some() {
            return Err(PhpNativeError::InvalidFunction(name));
        }
        let arguments = function.arguments();
        let returns = Some(function.returns());
        Self::build(
            name,
            names,
            arguments,
            returns,
            Arc::new(move |call| function.invoke(call)),
        )
    }

    /// Builds a function or method whose name is already validated.
    pub(crate) fn build<const N: usize>(
        name: String,
        names: [&str; N],
        arguments: Vec<ArgumentType>,
        returns: Option<NativeType>,
        callback: Arc<Callback>,
    ) -> Result<Self, PhpNativeError> {
        if names.len() != arguments.len() {
            return Err(PhpNativeError::ParameterCountMismatch {
                names: names.len(),
                arguments: arguments.len(),
            });
        }
        let mut seen = BTreeSet::new();
        let mut parameters = Vec::with_capacity(N);
        for (name, ty) in names.into_iter().zip(arguments) {
            if !native::is_php_identifier(name.as_bytes()) || name == "this" || !seen.insert(name) {
                return Err(PhpNativeError::InvalidParameter(name.to_owned()));
            }
            parameters.push(Parameter {
                name: name.to_owned(),
                ty,
                default_null: false,
            });
        }
        Ok(Self {
            name,
            parameters,
            returns,
            callback,
        })
    }

    /// Makes the named trailing nullable parameters optional in PHP with a
    /// `= null` default value.
    ///
    /// Every parameter in `names` must have a nullable Rust type (`Option<T>`
    /// or [`PhpValue`]), and no required parameter may appear after an optional
    /// one.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError::DefaultNull`] if a name does not match a
    /// nullable parameter, or [`PhpNativeError::DefaultOrder`] if a required
    /// parameter follows an optional one.
    pub fn default_null<const N: usize>(
        mut self,
        names: [&str; N],
    ) -> Result<Self, PhpNativeError> {
        for name in names {
            let parameter = self
                .parameters
                .iter_mut()
                .find(|parameter| parameter.name == name && parameter.ty.nullable)
                .ok_or_else(|| PhpNativeError::DefaultNull(name.to_owned()))?;
            parameter.default_null = true;
        }
        if self.parameters[self.required()..]
            .iter()
            .any(|parameter| !parameter.default_null)
        {
            return Err(PhpNativeError::DefaultOrder);
        }
        Ok(self)
    }

    /// Returns the fully qualified PHP function name without a leading `\`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the namespace prefix of [`name`](Self::name), or `None` for a
    /// global PHP function.
    pub fn namespace(&self) -> Option<&str> {
        self.name.rsplit_once('\\').map(|(namespace, _)| namespace)
    }

    /// Renders a PHP stub declaration using the function's short name, such as
    /// `function slugify(string $text): string {}`.
    pub fn php_declaration(&self) -> String {
        format!("function {} {{}}", self.signature())
    }

    /// The name, parameters and return type, as in `slugify(string $text): string`.
    pub(crate) fn signature(&self) -> String {
        let short = self
            .name
            .rsplit_once('\\')
            .map_or(self.name.as_str(), |(_, short)| short);
        let parameters = self
            .parameters
            .iter()
            .map(|parameter| {
                let ty = parameter.ty;
                // PHP refuses `?mixed`; `mixed` already takes null.
                let nullable = if ty.nullable && ty.native != NativeType::Mixed {
                    "?"
                } else {
                    ""
                };
                let default = if parameter.default_null {
                    " = null"
                } else {
                    ""
                };
                format!(
                    "{nullable}{} ${}{default}",
                    php_type(ty.native),
                    parameter.name
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        match self.returns {
            Some(returns) => format!("{short}({parameters}): {}", php_type(returns)),
            None => format!("{short}({parameters})"),
        }
    }

    /// Whether `other` is this function: the same name, required parameters
    /// and closure.
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.callback, &other.callback)
            && self.name == other.name
            && self.required() == other.required()
    }

    fn required(&self) -> usize {
        self.parameters
            .iter()
            .take_while(|parameter| !parameter.default_null)
            .count()
    }

    pub(crate) fn register(&self) -> Result<OwnedFunction, SapiError> {
        let name = process_name(&self.name);
        let required = self.required() as u32;
        let count = self.parameters.len() as u32;
        let mut info = Vec::with_capacity(count as usize + 1);
        info.push(match self.returns {
            Some(returns) => ArgInfo::return_type(returns, required),
            None => ArgInfo::constructor(required),
        });
        for parameter in &self.parameters {
            let name = process_name(&parameter.name).as_ptr();
            let row = if parameter.default_null {
                ArgInfo::default_null(name, parameter.ty.native)
            } else {
                ArgInfo::nullable(name, parameter.ty.native, parameter.ty.nullable)
            };
            info.push(row);
        }
        let info = Box::leak(info.into_boxed_slice());
        let callback = Arc::clone(&self.callback);

        // SAFETY: the validated C strings and the full arginfo table live for
        // the process, with one return row and exactly count argument rows.
        unsafe { OwnedFunction::throwing_parsed(name, info, count, move |call| callback(call)) }
    }
}

pub(crate) fn process_name(name: &str) -> &'static std::ffi::CStr {
    Box::leak(
        CString::new(name)
            .expect("validated native identifier")
            .into_boxed_c_str(),
    )
}

fn php_type(native: NativeType) -> &'static str {
    match native {
        NativeType::Mixed => "mixed",
        NativeType::Null => "null",
        NativeType::Bool => "bool",
        NativeType::Int => "int",
        NativeType::Float => "float",
        NativeType::String => "string",
        NativeType::Array => "array",
        NativeType::Object => "object",
        NativeType::Void => "void",
        NativeType::Never => "never",
    }
}

/// A validated PHP namespace prefix used to build [`PhpFunction`] and
/// [`PhpClass`](crate::PhpClass) definitions under one namespace.
///
/// ```rust
/// use ripht::PhpNamespace;
///
/// let ns = PhpNamespace::new("Acme\\Math\\Native")?;
/// let add = ns.function("add", ["a", "b"], |a: i64, b: i64| a + b)?;
/// assert_eq!(add.name(), "Acme\\Math\\Native\\add");
/// # Ok::<(), ripht::PhpNativeError>(())
/// ```
#[derive(Clone, Debug)]
pub struct PhpNamespace {
    name: String,
}

impl PhpNamespace {
    /// Validates a PHP namespace such as `Acme\Text\Native`.
    ///
    /// A single leading `\` is stripped.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError::InvalidNamespace`] if `name` is empty or contains
    /// invalid PHP namespace segments.
    pub fn new(name: impl Into<String>) -> Result<Self, PhpNativeError> {
        let mut name = name.into();
        if name.starts_with('\\') {
            name.remove(0);
        }
        // `_` stands in for a short name, so a keyword may end the namespace.
        if native::php_name_problem(format!("{name}\\_").as_bytes()).is_some() {
            return Err(PhpNativeError::InvalidNamespace(name));
        }
        Ok(Self { name })
    }

    /// Returns the validated namespace name without a leading `\`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The fully qualified name of `name` in this namespace.
    pub(crate) fn qualify(&self, name: &str) -> String {
        format!("{}\\{name}", self.name)
    }

    /// Builds a [`PhpFunction`] named `name` inside this namespace.
    ///
    /// `name` must be a short PHP function name without backslashes.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError`] if `name` contains `\` or fails any
    /// [`PhpFunction::new`] validation check.
    pub fn function<S, const N: usize>(
        &self,
        name: &str,
        names: [&str; N],
        function: impl Callable<S>,
    ) -> Result<PhpFunction, PhpNativeError> {
        if name.contains('\\') {
            return Err(PhpNativeError::InvalidFunction(name.to_owned()));
        }
        PhpFunction::new(self.qualify(name), names, function)
    }
}

impl App {
    /// Registers a Rust-backed [`PhpFunction`] with this application's PHP engine.
    ///
    /// Register all functions before PHP first starts in the process (before
    /// the first `send()`, `output()`, or `run()`). PHP retains the first
    /// process-wide registration; clones of this `App` share the registered
    /// closures. When serving with linked workers, `AppServer::run` (or
    /// `ripht::worker::dispatch_with(&app)` in a Tokio binary) registers the
    /// same functions in every worker.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError::DuplicateFunction`] if this `App` already registers
    /// a function with the same case-insensitive PHP name.
    pub fn function(self, function: PhpFunction) -> Result<Self, PhpNativeError> {
        let mut app = self;
        if app
            .functions
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&function.name))
        {
            return Err(PhpNativeError::DuplicateFunction(function.name));
        }
        app.functions.push(function);
        Ok(app)
    }

    /// Registers an iterator of [`PhpFunction`] definitions, stopping at the
    /// first error.
    ///
    /// # Errors
    ///
    /// Returns the first [`PhpNativeError`] produced by [`App::function`].
    pub fn functions(
        self,
        functions: impl IntoIterator<Item = PhpFunction>,
    ) -> Result<Self, PhpNativeError> {
        functions.into_iter().try_fold(self, Self::function)
    }
}

/// Error returned when building or registering a [`PhpFunction`],
/// [`PhpClass`](crate::PhpClass), or [`PhpNamespace`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PhpNativeError {
    /// The PHP function name is empty or not a valid PHP identifier/qualified name.
    #[error("invalid PHP function name {0:?}")]
    InvalidFunction(String),
    /// The PHP namespace is empty or contains invalid segments.
    #[error("invalid PHP namespace {0:?}")]
    InvalidNamespace(String),
    /// A parameter name is not a valid PHP identifier, is `"this"`, or appears twice.
    #[error("invalid or repeated PHP parameter {0:?}")]
    InvalidParameter(String),
    /// The parameter-name array length does not match the closure's argument count.
    #[error("received {names} argument names for a closure with {arguments} parameters")]
    ParameterCountMismatch {
        /// Number of parameter names supplied.
        names: usize,
        /// Number of PHP arguments accepted by the closure.
        arguments: usize,
    },
    /// A name passed to `default_null` does not match any nullable parameter.
    #[error("PHP parameter {0:?} must exist and accept null to have a null default")]
    DefaultNull(String),
    /// A required parameter appears after a parameter given a `null` default.
    #[error("keep the PHP parameters with defaults after the required parameters")]
    DefaultOrder,
    /// This `App` already has a function with the same case-insensitive PHP name.
    #[error("PHP function `{0}` is registered twice")]
    DuplicateFunction(String),
    /// A statically linked extension already registers a PHP function with the
    /// same case-insensitive name.
    #[error("PHP function `{function}` is also registered by extension `{extension}`")]
    ExtensionDuplicate {
        /// The application function's PHP name.
        function: String,
        /// The extension that already registers the same name.
        extension: String,
    },
    /// The PHP class name is invalid, or holds a `\` where only a short name fits
    /// (`PhpNamespace::class`).
    #[error("invalid PHP class name {0:?}")]
    InvalidClass(String),
    /// The PHP method name is invalid, starts with `__` (reserved for PHP magic
    /// methods), or was passed to `default_null` when the class has no such method.
    #[error("invalid PHP method name {0:?}")]
    InvalidMethod(String),
    /// The class already declares a method or constructor with the same
    /// case-insensitive name.
    #[error("PHP method `{class}::{method}` is declared twice")]
    DuplicateMethod {
        /// The fully qualified PHP class name.
        class: String,
        /// The repeated method name.
        method: String,
    },
    /// The class declares instance methods without a constructor to create `T`.
    #[error("PHP class `{0}` has instance methods but no constructor")]
    MissingConstructor(String),
    /// This `App` already has a class with the same case-insensitive PHP name.
    #[error("PHP class `{0}` is registered twice")]
    DuplicateClass(String),
    /// PHP was already initialized in this process with a different set of
    /// application functions or classes.
    #[error("PHP already has a different application function registration in this process")]
    DifferentRegistration,
    /// The chosen serving mode or application plan cannot run Rust-backed
    /// functions and classes; serve with linked workers instead.
    #[error("serve this app with a linked worker to run its Rust PHP functions and classes")]
    LinkedWorkerRequired,
    /// The embedded PHP engine rejected the native registration.
    #[error("PHP could not register the application functions: {0}")]
    Engine(SapiError),
}

impl From<SapiError> for PhpNativeError {
    fn from(error: SapiError) -> Self {
        Self::Engine(error)
    }
}

enum Registration {
    Installed(Vec<PhpFunction>, Vec<NativeClass>),
    Failed(SapiError),
}

// This mirrors the process-wide PHP engine's immutable app function registration.
static APP_REGISTRATION: Mutex<Option<Registration>> = Mutex::new(None);

pub(crate) fn configure(
    functions: &[PhpFunction],
    classes: &[NativeClass],
    worker_config: Option<SapiConfig>,
) -> Result<(), PhpNativeError> {
    let no_natives = functions.is_empty() && classes.is_empty();
    let mut installed = APP_REGISTRATION
        .lock()
        .map_err(|_| PhpNativeError::DifferentRegistration)?;
    if let Some(registration) = installed.as_ref() {
        let (previous, previous_classes) = match registration {
            Registration::Installed(functions, classes) => (functions, classes),
            Registration::Failed(_) if no_natives && worker_config.is_none() => return Ok(()),
            Registration::Failed(error) => return Err(error.clone().into()),
        };
        if same_set(previous, functions, PhpFunction::same)
            && same_set(previous_classes, classes, NativeClass::same)
        {
            return match worker_config {
                // PHP takes it only if the empty set was kept without configuring PHP.
                Some(config) => Ok(ripht_php_sapi::Engine::configure(config)?),
                None => Ok(()),
            };
        }
        return Err(PhpNativeError::DifferentRegistration);
    }

    if no_natives && worker_config.is_none() {
        *installed = Some(Registration::Installed(Vec::new(), Vec::new()));
        return Ok(());
    }

    let configured = configure_first(functions, classes, worker_config.unwrap_or_default());
    // Registration allocates metadata PHP keeps, so a failed one is not tried
    // again; with nothing to register, each attempt gets PHP's own error.
    *installed = match &configured {
        Ok(()) => Some(Registration::Installed(
            functions.to_vec(),
            classes.to_vec(),
        )),
        Err(error) => (!no_natives).then(|| Registration::Failed(error.clone())),
    };
    Ok(configured?)
}

fn configure_first(
    functions: &[PhpFunction],
    classes: &[NativeClass],
    config: SapiConfig,
) -> Result<(), SapiError> {
    let functions = functions.iter().map(PhpFunction::register);
    let classes = classes.iter().map(NativeClass::register);
    native::Registrations::new()
        .owned_functions(functions.collect::<Result<_, _>>()?)
        .owned_classes(classes.collect::<Result<_, _>>()?)
        .configure(config)
}

fn same_set<T>(previous: &[T], current: &[T], same: impl Fn(&T, &T) -> bool) -> bool {
    previous.len() == current.len()
        && current
            .iter()
            .all(|item| previous.iter().any(|earlier| same(earlier, item)))
}

/// Converts typed functions into owned registrations for one configuration
/// call beside other native functions.
#[cfg(feature = "serve")]
pub(crate) fn register_all(
    functions: &[PhpFunction],
) -> Result<Vec<native::OwnedFunction>, PhpNativeError> {
    functions
        .iter()
        .map(PhpFunction::register)
        .collect::<Result<Vec<_>, _>>()
        .map_err(PhpNativeError::from)
}

/// Converts typed classes into owned registrations, as [`register_all`] does
/// for functions.
#[cfg(feature = "serve")]
pub(crate) fn register_classes(
    classes: &[NativeClass],
) -> Result<Vec<native::OwnedClass>, PhpNativeError> {
    classes
        .iter()
        .map(NativeClass::register)
        .collect::<Result<Vec<_>, _>>()
        .map_err(PhpNativeError::from)
}

#[cfg(feature = "serve")]
pub(crate) fn fingerprint(functions: &[PhpFunction], classes: &[NativeClass]) -> String {
    if functions.is_empty() && classes.is_empty() {
        return String::new();
    }
    let mut functions = functions.iter().collect::<Vec<_>>();
    functions.sort_by_key(|function| function.name.to_ascii_lowercase());
    let mut classes = classes.iter().collect::<Vec<_>>();
    classes.sort_by_key(|class| class.name().to_ascii_lowercase());
    let mut hash = Sha256::new();
    for function in functions {
        function.hash(&mut hash);
    }
    for class in classes {
        hash.update([1]);
        hash.update(class.name().to_ascii_lowercase().as_bytes());
        for (kind, method) in class.methods() {
            hash.update([0, kind as u8]);
            method.hash(&mut hash);
        }
    }
    format!("typed:{:x}", hash.finalize())
}

#[cfg(feature = "serve")]
impl PhpFunction {
    fn hash(&self, hash: &mut Sha256) {
        hash.update(self.name.to_ascii_lowercase().as_bytes());
        hash.update([
            0,
            self.returns.map_or(0, |returns| returns as u8),
            self.parameters.len() as u8,
        ]);
        for parameter in &self.parameters {
            hash.update(parameter.name.as_bytes());
            hash.update([
                0,
                parameter.ty.native as u8,
                u8::from(parameter.ty.nullable),
                u8::from(parameter.default_null),
            ]);
        }
    }
}

/// Implemented automatically for Rust closures taking 0 to 4 typed PHP
/// arguments and returning a supported PHP return value or `Result<T, PhpException>`.
// The signature marker makes Rust infer A from Fn(A); the higher-ranked call
// also proves that each borrowed argument is valid for every PHP call frame.
pub trait Callable<Signature>: Send + Sync + 'static {
    /// Returns the PHP parameter types accepted by this handler.
    fn arguments(&self) -> Vec<ArgumentType>;
    /// Returns the PHP return type produced by this handler.
    fn returns(&self) -> NativeType;
    /// Reads arguments from `call` and invokes the Rust closure.
    fn invoke<'frame>(&self, call: &'frame Call<'frame>) -> PhpResult<PhpValue>;
}

macro_rules! handler {
    ($( $arg:ident $index:literal ),*) => {
        impl<F, R, $($arg,)*> Callable<fn($($arg),*) -> R> for F
        where
            $($arg: Argument,)*
            R: Return,
            F: Fn($($arg),*) -> R
                + for<'frame> Fn($(<$arg as Argument>::Value<'frame>),*) -> R
                + Send + Sync + 'static,
        {
            fn arguments(&self) -> Vec<ArgumentType> {
                vec![$($arg::TYPE),*]
            }

            fn returns(&self) -> NativeType {
                R::TYPE
            }

            fn invoke<'frame>(&self, _call: &'frame Call<'frame>) -> PhpResult<PhpValue> {
                self($($arg::read(_call, $index)?),*).into_result()
            }
        }
    };
}

handler!();
handler!(A 1);
handler!(A 1, B 2);
handler!(A 1, B 2, C 3);
handler!(A 1, B 2, C 3, D 4);

pub(crate) trait Argument {
    type Value<'frame>;
    const TYPE: ArgumentType;

    fn value<'frame>(value: &ZvalRef<'frame>) -> NativeResult<Self::Value<'frame>>;

    fn read<'frame>(call: &'frame Call<'frame>, index: usize) -> PhpResult<Self::Value<'frame>> {
        call.typed_arg(index, Self::value)
            .map_err(|error| match error {
                NativeError::InvalidUtf8 => {
                    PhpException::argument_value(index, "must be valid UTF-8")
                }
                other => other.into(),
            })
    }
}

macro_rules! argument {
    ($ty:ty, $borrowed:ty, $php:ident, $read:expr) => {
        impl Argument for $ty {
            type Value<'frame> = $borrowed;
            const TYPE: ArgumentType = ArgumentType {
                native: NativeType::$php,
                nullable: matches!(NativeType::$php, NativeType::Mixed),
            };

            fn value<'frame>(value: &ZvalRef<'frame>) -> NativeResult<Self::Value<'frame>> {
                $read(value)
            }
        }
    };
}

argument!(bool, bool, Bool, ZvalRef::bool);
argument!(i64, i64, Int, ZvalRef::int);
argument!(f64, f64, Float, ZvalRef::float);
argument!(&'static str, &'frame str, String, ZvalRef::string);
argument!(String, String, String, |value: &ZvalRef<'_>| value
    .string()
    .map(str::to_owned));
impl Argument for PhpValue {
    type Value<'frame> = Self;
    const TYPE: ArgumentType = ArgumentType {
        native: NativeType::Mixed,
        nullable: true,
    };

    fn value<'frame>(value: &ZvalRef<'frame>) -> NativeResult<Self> {
        value.owned_value()
    }

    fn read<'frame>(call: &'frame Call<'frame>, index: usize) -> PhpResult<Self> {
        if index > call.num_args() as usize {
            return Ok(Self::Null);
        }
        Ok(call.typed_arg(index, Self::value)?)
    }
}

impl<A: Argument> Argument for Option<A> {
    type Value<'frame> = Option<A::Value<'frame>>;
    const TYPE: ArgumentType = ArgumentType {
        native: A::TYPE.native,
        nullable: true,
    };

    fn value<'frame>(value: &ZvalRef<'frame>) -> NativeResult<Self::Value<'frame>> {
        if value.is_null() {
            return Ok(None);
        }
        A::value(value).map(Some)
    }

    fn read<'frame>(call: &'frame Call<'frame>, index: usize) -> PhpResult<Self::Value<'frame>> {
        if index > call.num_args() as usize || call.arg_value(index)?.is_null() {
            return Ok(None);
        }
        A::read(call, index).map(Some)
    }
}

pub(crate) trait Return {
    const TYPE: NativeType;
    fn into_result(self) -> PhpResult<PhpValue>;
}

macro_rules! returned {
    ($ty:ty, $php:ident, $value:expr) => {
        impl Return for $ty {
            const TYPE: NativeType = NativeType::$php;

            fn into_result(self) -> PhpResult<PhpValue> {
                Ok($value(self))
            }
        }
    };
}

returned!(bool, Bool, PhpValue::Bool);
returned!(i64, Int, PhpValue::Int);
returned!(f64, Float, PhpValue::Float);
returned!(String, String, PhpValue::string);
returned!(&'static str, String, PhpValue::from);
returned!(PhpValue, Mixed, core::convert::identity);
returned!((), Void, |()| PhpValue::Null);

impl<T: Return> Return for Result<T, PhpException> {
    const TYPE: NativeType = T::TYPE;

    fn into_result(self) -> PhpResult<PhpValue> {
        self.and_then(Return::into_result)
    }
}
