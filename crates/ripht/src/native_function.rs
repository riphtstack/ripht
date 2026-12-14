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

type Callback = dyn for<'frame> Fn(&'frame Call<'frame>) -> PhpResult<PhpValue> + Send + Sync;

/// A PHP function backed by an owned Rust closure.
#[derive(Clone)]
pub struct NativeFunction {
    name: String,
    parameters: Vec<Parameter>,
    returns: NativeType,
    callback: Arc<Callback>,
}

#[derive(Clone, Debug)]
struct Parameter {
    name: String,
    ty: ArgumentType,
    default_null: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ArgumentType {
    native: NativeType,
    nullable: bool,
}

impl fmt::Debug for NativeFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeFunction")
            .field("name", &self.name)
            .field("parameters", &self.parameters)
            .field("returns", &self.returns)
            .finish_non_exhaustive()
    }
}

impl NativeFunction {
    /// Creates a PHP function with positional argument names and a Rust closure.
    ///
    /// `name` may be namespaced, as in `Acme\Text\slugify`; one leading `\` is
    /// dropped.
    ///
    /// String arguments may borrow PHP bytes as UTF-8 for the duration of the
    /// call. The closure returns an owned value, `()`, or a `Result` with
    /// [`PhpException`] as its error.
    ///
    /// ```compile_fail
    /// use std::sync::Mutex;
    /// use ripht::NativeFunction;
    /// static SAVED: Mutex<Option<&'static str>> = Mutex::new(None);
    /// let function = NativeFunction::new("borrowed", ["name"], |name: &str| {
    ///     *SAVED.lock().unwrap() = Some(name);
    /// });
    /// ```
    pub fn new<S, const N: usize>(
        name: impl Into<String>,
        names: [&str; N],
        function: impl Handler<S>,
    ) -> Result<Self, NativeFunctionError> {
        let mut name = name.into();
        if name.starts_with('\\') {
            name.remove(0);
        }
        if native::php_name_problem(name.as_bytes()).is_some() {
            return Err(NativeFunctionError::Name(name));
        }
        let arguments = function.arguments();
        if names.len() != arguments.len() {
            return Err(NativeFunctionError::Arity {
                names: names.len(),
                arguments: arguments.len(),
            });
        }
        let mut seen = BTreeSet::new();
        let mut parameters = Vec::with_capacity(N);
        for (name, ty) in names.into_iter().zip(arguments) {
            if !native::is_php_identifier(name.as_bytes()) || name == "this" || !seen.insert(name) {
                return Err(NativeFunctionError::Parameter(name.to_owned()));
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
            returns: function.returns(),
            callback: Arc::new(move |call| function.invoke(call)),
        })
    }

    /// Makes the named trailing nullable parameters optional with a null default.
    pub fn default_null<const N: usize>(
        mut self,
        names: [&str; N],
    ) -> Result<Self, NativeFunctionError> {
        for name in names {
            let parameter = self
                .parameters
                .iter_mut()
                .find(|parameter| parameter.name == name && parameter.ty.nullable)
                .ok_or_else(|| NativeFunctionError::DefaultNull(name.to_owned()))?;
            parameter.default_null = true;
        }
        if self.parameters[self.required()..]
            .iter()
            .any(|parameter| !parameter.default_null)
        {
            return Err(NativeFunctionError::DefaultOrder);
        }
        Ok(self)
    }

    /// The fully qualified PHP name, without a leading `\`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The namespace part of [`name`](Self::name), or `None` for a global
    /// function.
    pub fn namespace(&self) -> Option<&str> {
        self.name.rsplit_once('\\').map(|(namespace, _)| namespace)
    }

    /// The PHP stub declaration, such as
    /// `function slugify(string $text): string {}`, with the short name.
    pub fn php_declaration(&self) -> String {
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
        format!(
            "function {short}({parameters}): {} {{}}",
            php_type(self.returns)
        )
    }

    fn required(&self) -> usize {
        self.parameters
            .iter()
            .take_while(|parameter| !parameter.default_null)
            .count()
    }

    fn register(&self) -> Result<OwnedFunction, SapiError> {
        let name = process_name(&self.name);
        let required = self.required() as u32;
        let count = self.parameters.len() as u32;
        let mut info = Vec::with_capacity(count as usize + 1);
        info.push(ArgInfo::return_type(self.returns, required));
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

fn process_name(name: &str) -> &'static std::ffi::CStr {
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

/// A PHP namespace whose functions are built with one validated prefix.
#[derive(Clone, Debug)]
pub struct NativeNamespace {
    name: String,
}

impl NativeNamespace {
    /// Validates a namespace such as `Acme\Text\Native`; one leading `\` is
    /// dropped.
    pub fn new(name: impl Into<String>) -> Result<Self, NativeFunctionError> {
        let mut name = name.into();
        if name.starts_with('\\') {
            name.remove(0);
        }
        // `_` stands in for a short name, so a keyword may end the namespace.
        if native::php_name_problem(format!("{name}\\_").as_bytes()).is_some() {
            return Err(NativeFunctionError::Namespace(name));
        }
        Ok(Self { name })
    }

    /// Creates the function `name` in this namespace, as
    /// [`NativeFunction::new`] does; `name` may not contain `\`.
    pub fn function<S, const N: usize>(
        &self,
        name: &str,
        names: [&str; N],
        function: impl Handler<S>,
    ) -> Result<NativeFunction, NativeFunctionError> {
        if name.contains('\\') {
            return Err(NativeFunctionError::Name(name.to_owned()));
        }
        NativeFunction::new(format!("{}\\{name}", self.name), names, function)
    }
}

impl App {
    /// Registers a PHP function for this application's engine.
    ///
    /// PHP retains the first function registration for the process. Clones of
    /// the application share the original closures.
    pub fn function(self, function: NativeFunction) -> Result<Self, NativeFunctionError> {
        let mut app = self;
        if app
            .functions
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&function.name))
        {
            return Err(NativeFunctionError::Duplicate(function.name));
        }
        app.functions.push(function);
        Ok(app)
    }

    /// Registers each function as [`function`](Self::function) does, stopping
    /// at the first refusal.
    pub fn functions(
        self,
        functions: impl IntoIterator<Item = NativeFunction>,
    ) -> Result<Self, NativeFunctionError> {
        functions.into_iter().try_fold(self, Self::function)
    }
}

/// A typed PHP function could not be built or registered.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NativeFunctionError {
    /// The PHP function name is invalid.
    #[error("invalid PHP function name {0:?}")]
    Name(String),
    /// The PHP namespace is invalid.
    #[error("invalid PHP namespace {0:?}")]
    Namespace(String),
    /// A parameter name is invalid or repeated.
    #[error("invalid or repeated PHP parameter {0:?}")]
    Parameter(String),
    /// The provided names and the closure have different argument counts.
    #[error("received {names} argument names for a closure with {arguments} parameters")]
    Arity {
        /// Number of names supplied.
        names: usize,
        /// Number of arguments accepted by the closure.
        arguments: usize,
    },
    /// The parameter is unknown or cannot receive PHP null.
    #[error("PHP parameter {0:?} must exist and accept null to have a null default")]
    DefaultNull(String),
    /// A required parameter occurs after an optional one.
    #[error("keep the PHP parameters with defaults after the required parameters")]
    DefaultOrder,
    /// The app already has a function with this case-insensitive PHP name.
    #[error("PHP function `{0}` is registered twice")]
    Duplicate(String),
    /// An extension of the app registers a native function with this
    /// case-insensitive PHP name.
    #[error("PHP function `{function}` is also registered by extension `{extension}`")]
    ExtensionDuplicate {
        /// The app function's PHP name.
        function: String,
        /// The extension that registers the same name.
        extension: String,
    },
    /// The process already configured a different set of application functions.
    #[error("PHP already has a different application function registration in this process")]
    DifferentRegistration,
    /// The selected host cannot run this application's Rust functions.
    #[error("serve this app with a linked worker to run its Rust PHP functions")]
    LinkedWorkerRequired,
    /// Creating the process-wide PHP registration failed.
    #[error("PHP could not register the application functions: {0}")]
    Engine(#[from] SapiError),
}

enum Registration {
    Installed(Vec<NativeFunction>),
    Unavailable,
}

// This mirrors the process-wide PHP engine's immutable app function registration.
static APP_REGISTRATION: Mutex<Option<Registration>> = Mutex::new(None);

pub(crate) fn configure(
    functions: &[NativeFunction],
    worker_config: Option<SapiConfig>,
) -> Result<(), NativeFunctionError> {
    let mut installed = APP_REGISTRATION
        .lock()
        .map_err(|_| NativeFunctionError::DifferentRegistration)?;
    if let Some(registration) = installed.as_ref() {
        let Registration::Installed(previous) = registration else {
            if functions.is_empty() && worker_config.is_none() {
                return Ok(());
            }
            return Err(NativeFunctionError::DifferentRegistration);
        };
        if previous.len() == functions.len()
            && functions.iter().all(|function| {
                previous.iter().any(|item| {
                    Arc::ptr_eq(&item.callback, &function.callback)
                        && item.name == function.name
                        && item.required() == function.required()
                })
            })
        {
            return Ok(());
        }
        return Err(NativeFunctionError::DifferentRegistration);
    }

    if functions.is_empty() && worker_config.is_none() {
        *installed = Some(Registration::Installed(Vec::new()));
        return Ok(());
    }

    // The engine may already be configured through its advanced API. Reserve
    // the single registration attempt before allocating its retained metadata.
    *installed = Some(Registration::Unavailable);
    let owned = functions
        .iter()
        .map(NativeFunction::register)
        .collect::<Result<Vec<_>, _>>()?;
    native::configure_owned(worker_config.unwrap_or_default(), &[], owned)?;
    *installed = Some(Registration::Installed(functions.to_vec()));
    Ok(())
}

/// Converts typed functions into owned registrations for one configuration
/// call beside other native functions.
#[cfg(feature = "serve")]
pub(crate) fn register_all(
    functions: &[NativeFunction],
) -> Result<Vec<native::OwnedFunction>, NativeFunctionError> {
    functions
        .iter()
        .map(NativeFunction::register)
        .collect::<Result<Vec<_>, _>>()
        .map_err(NativeFunctionError::from)
}

#[cfg(feature = "serve")]
pub(crate) fn fingerprint(functions: &[NativeFunction]) -> String {
    if functions.is_empty() {
        return String::new();
    }
    let mut functions = functions.iter().collect::<Vec<_>>();
    functions.sort_by_key(|function| function.name.to_ascii_lowercase());
    let mut hash = Sha256::new();
    for function in functions {
        hash.update(function.name.to_ascii_lowercase().as_bytes());
        hash.update([0, function.returns as u8, function.parameters.len() as u8]);
        for parameter in &function.parameters {
            hash.update(parameter.name.as_bytes());
            hash.update([
                0,
                parameter.ty.native as u8,
                u8::from(parameter.ty.nullable),
                u8::from(parameter.default_null),
            ]);
        }
    }
    format!("typed:{:x}", hash.finalize())
}

// The signature marker makes Rust infer A from Fn(A); the higher-ranked call
// also proves that each borrowed argument is valid for every PHP call frame.
pub trait Handler<Signature>: Send + Sync + 'static {
    fn arguments(&self) -> Vec<ArgumentType>;
    fn returns(&self) -> NativeType;
    fn invoke<'frame>(&self, call: &'frame Call<'frame>) -> PhpResult<PhpValue>;
}

macro_rules! handler {
    ($( $arg:ident $index:literal ),*) => {
        impl<F, R, $($arg,)*> Handler<fn($($arg),*) -> R> for F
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

trait Argument {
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

trait Return {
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
returned!(PhpValue, Mixed, core::convert::identity);
returned!((), Void, |()| PhpValue::Null);

impl<T: Return> Return for Result<T, PhpException> {
    const TYPE: NativeType = T::TYPE;

    fn into_result(self) -> PhpResult<PhpValue> {
        self.and_then(Return::into_result)
    }
}
