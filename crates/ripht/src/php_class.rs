use std::cell::RefCell;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use ripht_php_sapi::SapiError;
use ripht_php_sapi::native::{
    self, Call, NativeType, OwnedClass, PhpException, PhpResult, PhpValue,
};

use crate::App;
use crate::php_function::{
    Argument, ArgumentType, Callable, PhpFunction, PhpNamespace, PhpNativeError, Return,
    process_name,
};

/// A `final` PHP class whose objects each own one Rust value `T`.
///
/// Build a class with [`PhpNamespace::class`], attach a constructor and
/// instance or static methods, and register it on an [`App`] with
/// [`App::class`] or [`App::classes`].
///
/// ```rust
/// use ripht::PhpNamespace;
///
/// struct Wallet {
///     owner: String,
///     cents: i64,
/// }
///
/// let php = PhpNamespace::new("Acme\\Billing\\Native")?;
/// let wallet = php
///     .class::<Wallet>("Wallet")?
///     .constructor(["owner"], |owner: &str| Wallet {
///         owner: owner.to_owned(),
///         cents: 0,
///     })?
///     .method("addCents", ["amount"], |wallet: &mut Wallet, amount: i64| {
///         wallet.cents += amount;
///     })?
///     .method("totalCents", [], |wallet: &Wallet| wallet.cents)?
///     .method("ownerName", [], |wallet: &Wallet| wallet.owner.clone())?
///     .static_method("defaultCurrency", [], || "USD")?;
///
/// assert_eq!(wallet.name(), "Acme\\Billing\\Native\\Wallet");
/// assert!(wallet.php_declaration().contains("public function addCents(int $amount): void {}"));
/// # Ok::<(), ripht::PhpNativeError>(())
/// ```
///
/// # Lifecycle and rules
///
/// - **Ownership and drop**: The constructor creates `T`. Instance methods
///   borrow it as `&T` (read-only) or `&mut T` (mutable). Rust drops `T` when
///   PHP frees the object, at the end of the request at the latest.
/// - **Final, closed objects**: PHP refuses to extend the class, clone or
///   serialize its instances, or assign dynamic properties.
/// - **Comparison**: An object equals only itself: `==` is false for two objects,
///   even when their Rust values are equal.
/// - **Static-only classes**: A class with only static methods needs no
///   constructor, and PHP refuses `new` for it. A class with instance methods
///   must declare a constructor before registration.
/// - **Re-entrant borrows**: Calling a second method on the same object while
///   a `&mut T` borrow is active throws a PHP `Error`.
/// - **Arity**: Constructors, instance methods, and static methods accept up
///   to 4 PHP parameters.
/// - **Types, exceptions, and panics**: Parameter and return types, `strict_types`
///   enforcement, [`PhpException`] returns, and panic-to-`Error` conversion
///   work the same way as [`PhpFunction`].
pub struct PhpClass<T> {
    class: NativeClass,
    _state: PhantomData<fn() -> T>,
}

impl<T> Clone for PhpClass<T> {
    fn clone(&self) -> Self {
        Self {
            class: self.class.clone(),
            _state: PhantomData,
        }
    }
}

impl<T> fmt::Debug for PhpClass<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.class.fmt(f)
    }
}

/// A [`PhpClass`] without its state type, as the app keeps it.
#[derive(Clone, Debug)]
pub(crate) struct NativeClass {
    name: String,
    methods: Vec<(MethodKind, PhpFunction)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MethodKind {
    Constructor,
    Instance,
    Static,
}

impl PhpNamespace {
    /// Starts a new `final` PHP class named `name` inside this namespace,
    /// where each PHP object holds one Rust value of type `T`.
    ///
    /// `name` must be a valid short PHP class identifier without backslashes.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError::InvalidClass`] if `name` contains `\` or is not a
    /// valid PHP class name.
    pub fn class<T: 'static>(&self, name: &str) -> Result<PhpClass<T>, PhpNativeError> {
        let qualified = self.qualify(name);
        if name.contains('\\') || native::class_name_problem(qualified.as_bytes()).is_some() {
            return Err(PhpNativeError::InvalidClass(name.to_owned()));
        }
        Ok(PhpClass {
            class: NativeClass {
                name: qualified,
                methods: Vec::new(),
            },
            _state: PhantomData,
        })
    }
}

impl<T: 'static> PhpClass<T> {
    /// Starts a new `final` PHP class named `name` (global or qualified, such
    /// as `"Wallet"` or `"Acme\\Billing\\Native\\Wallet"`), where each PHP
    /// object holds one Rust value of type `T`.
    ///
    /// A single leading `\` is stripped.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError::InvalidClass`] if `name` is not a valid PHP
    /// class name.
    pub fn new(name: impl Into<String>) -> Result<Self, PhpNativeError> {
        let mut name = name.into();
        if name.starts_with('\\') {
            name.remove(0);
        }
        if native::class_name_problem(name.as_bytes()).is_some() {
            return Err(PhpNativeError::InvalidClass(name));
        }
        Ok(Self {
            class: NativeClass {
                name,
                methods: Vec::new(),
            },
            _state: PhantomData,
        })
    }

    /// Returns the namespace prefix of this class without leading or trailing
    /// backslashes, or `None` for a global class.
    pub fn namespace(&self) -> Option<&str> {
        self.class
            .name
            .rsplit_once('\\')
            .map(|(namespace, _)| namespace)
    }

    /// Adds the PHP `__construct` method for this class.
    ///
    /// The closure accepts up to 4 typed PHP parameters (named by `names`) and
    /// returns either `T` or `Result<T, PhpException>`. Returning `Err` throws
    /// the exception in PHP and creates no object. Calling `__construct` a
    /// second time on an existing instance throws a PHP `Error`.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError`] if `names` does not match the closure
    /// parameter count, a parameter name is invalid or repeated, or a
    /// constructor was already added.
    pub fn constructor<S, const N: usize>(
        self,
        names: [&str; N],
        constructor: impl Constructor<T, S>,
    ) -> Result<Self, PhpNativeError> {
        let arguments = constructor.arguments();
        let function = PhpFunction::build(
            "__construct".to_owned(),
            names,
            arguments,
            None,
            Arc::new(move |call| {
                call.construct_this(|| constructor.construct(call).map(RefCell::new))?;
                Ok(PhpValue::Null)
            }),
        )?;
        self.add(MethodKind::Constructor, function)
    }

    /// Adds a public PHP instance method to this class.
    ///
    /// The closure's first parameter borrows the object's Rust state as `&T`
    /// (read-only) or `&mut T` (mutable), followed by up to 4 PHP parameters
    /// named by `names`. Parameter and return types work the same way as
    /// [`PhpFunction::new`]. `name` must be a valid PHP method name, which may be
    /// a keyword such as `list`, and may not start with `__` (reserved for PHP
    /// magic methods).
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError`] if `name` is invalid or already declared
    /// (case-insensitively), or if parameter names are invalid or do not match
    /// the closure's parameter count.
    pub fn method<S, const N: usize>(
        self,
        name: &str,
        names: [&str; N],
        method: impl Method<T, S>,
    ) -> Result<Self, PhpNativeError> {
        let arguments = method.arguments();
        let returns = Some(method.returns());
        let function = PhpFunction::build(
            method_name(name)?,
            names,
            arguments,
            returns,
            Arc::new(move |call| method.invoke(call.this_state::<RefCell<T>>()?, call)),
        )?;
        self.add(MethodKind::Instance, function)
    }

    /// Adds a public PHP `static` method to this class.
    ///
    /// The closure receives no object instance and accepts up to 4 PHP
    /// parameters, just like [`PhpFunction::new`]. A class with only static
    /// methods needs no [`constructor`](Self::constructor).
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError`] if `name` is invalid or already declared
    /// (case-insensitively), or if parameter names are invalid or do not match
    /// the closure's parameter count.
    pub fn static_method<S, const N: usize>(
        self,
        name: &str,
        names: [&str; N],
        function: impl Callable<S>,
    ) -> Result<Self, PhpNativeError> {
        let arguments = function.arguments();
        let returns = Some(function.returns());
        let function = PhpFunction::build(
            method_name(name)?,
            names,
            arguments,
            returns,
            Arc::new(move |call| function.invoke(call)),
        )?;
        self.add(MethodKind::Static, function)
    }

    /// Gives trailing nullable parameters of `method` a `= null` default in PHP.
    ///
    /// Pass `"__construct"` as `method` to set defaults on the constructor.
    /// Every named parameter must accept `null` (such as `Option<T>` or
    /// [`PhpValue`]) and all optional parameters must trail the required ones.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError::InvalidMethod`] if no method named `method` exists,
    /// [`PhpNativeError::DefaultNull`] if a parameter is unknown or not
    /// nullable, or [`PhpNativeError::DefaultOrder`] if a required parameter
    /// follows an optional one.
    pub fn default_null<const N: usize>(
        mut self,
        method: &str,
        names: [&str; N],
    ) -> Result<Self, PhpNativeError> {
        let position = self
            .class
            .methods
            .iter()
            .position(|(_, function)| function.name().eq_ignore_ascii_case(method))
            .ok_or_else(|| PhpNativeError::InvalidMethod(method.to_owned()))?;
        let (kind, function) = self.class.methods.remove(position);
        let function = function.default_null(names)?;
        self.class.methods.insert(position, (kind, function));
        Ok(self)
    }

    /// Returns the fully qualified PHP class name without a leading `\`.
    pub fn name(&self) -> &str {
        &self.class.name
    }

    /// Renders a PHP stub declaration for IDE completion or static analysis,
    /// using the class's short name:
    ///
    /// ```php
    /// final class Wallet
    /// {
    ///     public function __construct(string $owner) {}
    ///     public function addCents(int $amount): void {}
    ///     public function totalCents(): int {}
    ///     public static function defaultCurrency(): string {}
    /// }
    /// ```
    pub fn php_declaration(&self) -> String {
        let short = self
            .class
            .name
            .rsplit_once('\\')
            .map_or(self.class.name.as_str(), |(_, short)| short);
        let methods = self
            .class
            .methods
            .iter()
            .map(|(kind, function)| {
                let modifier = match kind {
                    MethodKind::Static => "public static",
                    MethodKind::Constructor | MethodKind::Instance => "public",
                };
                format!("    {modifier} function {} {{}}\n", function.signature())
            })
            .collect::<String>();
        format!("final class {short}\n{{\n{methods}}}")
    }

    fn add(mut self, kind: MethodKind, function: PhpFunction) -> Result<Self, PhpNativeError> {
        if self
            .class
            .methods
            .iter()
            .any(|(_, existing)| existing.name().eq_ignore_ascii_case(function.name()))
        {
            return Err(PhpNativeError::DuplicateMethod {
                class: self.class.name,
                method: function.name().to_owned(),
            });
        }
        self.class.methods.push((kind, function));
        Ok(self)
    }
}

fn method_name(name: &str) -> Result<String, PhpNativeError> {
    if name.starts_with("__") || !native::is_php_identifier(name.as_bytes()) {
        return Err(PhpNativeError::InvalidMethod(name.to_owned()));
    }
    Ok(name.to_owned())
}

impl NativeClass {
    #[cfg(feature = "serve")]
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    #[cfg(feature = "serve")]
    pub(crate) fn methods(&self) -> impl Iterator<Item = (MethodKind, &PhpFunction)> {
        self.methods
            .iter()
            .map(|(kind, function)| (*kind, function))
    }

    /// Whether `other` is this class: the same name and the same methods.
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.name == other.name
            && self.methods.len() == other.methods.len()
            && self.methods.iter().zip(&other.methods).all(
                |((kind, function), (other_kind, other_function))| {
                    kind == other_kind && function.same(other_function)
                },
            )
    }

    pub(crate) fn register(&self) -> Result<OwnedClass, SapiError> {
        self.methods.iter().try_fold(
            OwnedClass::new(process_name(&self.name))?,
            |class, (kind, function)| {
                let method = function.register()?;
                match kind {
                    MethodKind::Static => class.static_method(method),
                    MethodKind::Constructor | MethodKind::Instance => class.method(method),
                }
            },
        )
    }
}

impl App {
    /// Registers a Rust-backed [`PhpClass`] with this application's PHP engine.
    ///
    /// Register every class before PHP first starts in the process (before the
    /// first `send()`, `output()`, or `run()`). When serving with linked
    /// workers, `AppServer::run` (or `ripht::worker::dispatch_with(&app)` in a
    /// Tokio program) registers the same classes in every worker process.
    ///
    /// # Errors
    ///
    /// Returns [`PhpNativeError::DuplicateClass`] if a class with the same
    /// case-insensitive PHP name is already registered on this `App`, or
    /// [`PhpNativeError::MissingConstructor`] if the class declares instance
    /// methods without a constructor.
    pub fn class<T>(self, class: PhpClass<T>) -> Result<Self, PhpNativeError> {
        let mut app = self;
        let class = class.class;
        if app
            .classes
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&class.name))
        {
            return Err(PhpNativeError::DuplicateClass(class.name));
        }
        let kinds = || class.methods.iter().map(|(kind, _)| *kind);
        if kinds().any(|kind| kind == MethodKind::Instance)
            && !kinds().any(|kind| kind == MethodKind::Constructor)
        {
            return Err(PhpNativeError::MissingConstructor(class.name));
        }
        app.classes.push(class);
        Ok(app)
    }

    /// Registers an iterator of [`PhpClass`] definitions (sharing the same
    /// Rust state type `T`), stopping at the first error.
    ///
    /// To register classes with different Rust state types, chain
    /// [`App::class`] calls.
    ///
    /// # Errors
    ///
    /// Returns the first [`PhpNativeError`] produced by [`App::class`].
    pub fn classes<T>(
        self,
        classes: impl IntoIterator<Item = PhpClass<T>>,
    ) -> Result<Self, PhpNativeError> {
        classes.into_iter().try_fold(self, Self::class)
    }
}

/// Implemented automatically for Rust closures that construct a [`PhpClass`] state `T`
/// from up to 4 PHP arguments.
// As for `Callable`: the signature marker makes Rust infer the arguments, and
// the higher-ranked bound proves borrowed arguments valid for every call.
pub trait Constructor<T, Signature>: Send + Sync + 'static {
    /// Returns the PHP parameter types expected by this constructor.
    fn arguments(&self) -> Vec<ArgumentType>;
    /// Reads arguments from `call` and constructs the object's Rust state.
    fn construct<'frame>(&self, call: &'frame Call<'frame>) -> PhpResult<T>;
}

/// Implemented automatically for Rust closures that borrow a [`PhpClass`] state
/// as `&T` or `&mut T` and accept up to 4 PHP arguments.
// The receiver in the signature marker tells `&T` and `&mut T` methods apart.
pub trait Method<T, Signature>: Send + Sync + 'static {
    /// Returns the PHP parameter types expected by this method.
    fn arguments(&self) -> Vec<ArgumentType>;
    /// Returns the PHP return type produced by this method.
    fn returns(&self) -> NativeType;
    /// Borrows `state`, reads arguments from `call`, and invokes the method.
    fn invoke<'frame>(&self, state: &RefCell<T>, call: &'frame Call<'frame>)
    -> PhpResult<PhpValue>;
}

/// Implemented for constructor return types (`T` and `Result<T, PhpException>`).
pub trait Constructed<T> {
    /// Converts the constructor return value into the stored state or a PHP exception.
    fn into_state(self) -> PhpResult<T>;
}

impl<T> Constructed<T> for T {
    fn into_state(self) -> PhpResult<T> {
        Ok(self)
    }
}

impl<T> Constructed<T> for Result<T, PhpException> {
    fn into_state(self) -> PhpResult<T> {
        self
    }
}

fn in_use() -> PhpException {
    PhpException::error("the native object is already in use")
}

macro_rules! class_handlers {
    ($( $arg:ident $index:literal ),*) => {
        impl<F, T, Made, $($arg,)*> Constructor<T, fn($($arg),*) -> Made> for F
        where
            $($arg: Argument,)*
            Made: Constructed<T>,
            F: Fn($($arg),*) -> Made
                + for<'frame> Fn($(<$arg as Argument>::Value<'frame>),*) -> Made
                + Send + Sync + 'static,
        {
            fn arguments(&self) -> Vec<ArgumentType> {
                vec![$($arg::TYPE),*]
            }

            fn construct<'frame>(&self, _call: &'frame Call<'frame>) -> PhpResult<T> {
                self($($arg::read(_call, $index)?),*).into_state()
            }
        }

        impl<F, T, R, $($arg,)*> Method<T, fn(&T, $($arg),*) -> R> for F
        where
            T: 'static,
            $($arg: Argument,)*
            R: Return,
            F: for<'state> Fn(&'state T, $($arg),*) -> R
                + for<'state, 'frame> Fn(&'state T, $(<$arg as Argument>::Value<'frame>),*) -> R
                + Send + Sync + 'static,
        {
            fn arguments(&self) -> Vec<ArgumentType> {
                vec![$($arg::TYPE),*]
            }

            fn returns(&self) -> NativeType {
                R::TYPE
            }

            fn invoke<'frame>(
                &self,
                state: &RefCell<T>,
                _call: &'frame Call<'frame>,
            ) -> PhpResult<PhpValue> {
                let state = state.try_borrow().map_err(|_| in_use())?;
                self(&*state, $($arg::read(_call, $index)?),*).into_result()
            }
        }

        impl<F, T, R, $($arg,)*> Method<T, fn(&mut T, $($arg),*) -> R> for F
        where
            T: 'static,
            $($arg: Argument,)*
            R: Return,
            F: for<'state> Fn(&'state mut T, $($arg),*) -> R
                + for<'state, 'frame> Fn(&'state mut T, $(<$arg as Argument>::Value<'frame>),*) -> R
                + Send + Sync + 'static,
        {
            fn arguments(&self) -> Vec<ArgumentType> {
                vec![$($arg::TYPE),*]
            }

            fn returns(&self) -> NativeType {
                R::TYPE
            }

            fn invoke<'frame>(
                &self,
                state: &RefCell<T>,
                _call: &'frame Call<'frame>,
            ) -> PhpResult<PhpValue> {
                let mut state = state.try_borrow_mut().map_err(|_| in_use())?;
                self(&mut *state, $($arg::read(_call, $index)?),*).into_result()
            }
        }
    };
}

class_handlers!();
class_handlers!(A 1);
class_handlers!(A 1, B 2);
class_handlers!(A 1, B 2, C 3);
class_handlers!(A 1, B 2, C 3, D 4);
