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
    Argument, ArgumentType, Handler, PhpFunction, PhpFunctionError, PhpNamespace, Return,
    process_name,
};

/// A final PHP class whose objects each hold one Rust `T`.
///
/// The constructor creates the `T`; instance methods borrow it as `&T` or
/// `&mut T`; Rust drops it when PHP frees the object, by the end of the
/// request at the latest. PHP refuses to clone, serialize or extend the class,
/// and its objects take no properties. Build one with [`PhpNamespace::class`].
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
    /// Starts the final class `name` in this namespace, whose objects each
    /// hold one `T`; `name` may not contain `\`.
    pub fn class<T: 'static>(&self, name: &str) -> Result<PhpClass<T>, PhpFunctionError> {
        let qualified = self.qualify(name);
        if name.contains('\\') || native::class_name_problem(qualified.as_bytes()).is_some() {
            return Err(PhpFunctionError::Class(name.to_owned()));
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
    /// Adds the constructor: a closure that takes the PHP arguments named
    /// `names` and returns the object's `T`, or a `Result` with
    /// [`PhpException`] as its error, which throws and leaves no object.
    ///
    /// Argument types and `default_null` work as for [`PhpFunction::new`]. A
    /// second constructor call on one object throws `Error` (`Cannot call
    /// constructor twice`).
    pub fn constructor<S, const N: usize>(
        self,
        names: [&str; N],
        constructor: impl Constructor<T, S>,
    ) -> Result<Self, PhpFunctionError> {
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

    /// Adds a public instance method: a closure whose first parameter is the
    /// object's value, `&T` to read it or `&mut T` to change it, followed by
    /// the PHP arguments named `names`.
    ///
    /// Arguments and returns work as for [`PhpFunction::new`]; `name` may not
    /// start with `__`.
    pub fn method<S, const N: usize>(
        self,
        name: &str,
        names: [&str; N],
        method: impl Method<T, S>,
    ) -> Result<Self, PhpFunctionError> {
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

    /// Adds a public static method, a closure that takes no object, as
    /// [`PhpFunction::new`] takes one.
    pub fn static_method<S, const N: usize>(
        self,
        name: &str,
        names: [&str; N],
        function: impl Handler<S>,
    ) -> Result<Self, PhpFunctionError> {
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

    /// Makes the named trailing nullable parameters of `method` optional with a
    /// null default, as [`PhpFunction::default_null`] does; the constructor is
    /// `__construct`.
    pub fn default_null<const N: usize>(
        mut self,
        method: &str,
        names: [&str; N],
    ) -> Result<Self, PhpFunctionError> {
        let position = self
            .class
            .methods
            .iter()
            .position(|(_, function)| function.name().eq_ignore_ascii_case(method))
            .ok_or_else(|| PhpFunctionError::Method(method.to_owned()))?;
        let (kind, function) = self.class.methods.remove(position);
        let function = function.default_null(names)?;
        self.class.methods.insert(position, (kind, function));
        Ok(self)
    }

    /// The fully qualified PHP name, without a leading `\`.
    pub fn name(&self) -> &str {
        &self.class.name
    }

    /// The PHP stub declaration, with the short name:
    ///
    /// ```php
    /// final class Quote
    /// {
    ///     public function __construct(string $customer) {}
    ///     public function total(): string {}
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

    fn add(mut self, kind: MethodKind, function: PhpFunction) -> Result<Self, PhpFunctionError> {
        if self
            .class
            .methods
            .iter()
            .any(|(_, existing)| existing.name().eq_ignore_ascii_case(function.name()))
        {
            return Err(PhpFunctionError::DuplicateMethod {
                class: self.class.name,
                method: function.name().to_owned(),
            });
        }
        self.class.methods.push((kind, function));
        Ok(self)
    }
}

fn method_name(name: &str) -> Result<String, PhpFunctionError> {
    if name.contains('\\')
        || name.starts_with("__")
        || native::php_name_problem(name.as_bytes()).is_some()
    {
        return Err(PhpFunctionError::Method(name.to_owned()));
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
    /// Registers a PHP class for this application's engine, as
    /// [`function`](Self::function) registers a function.
    pub fn class<T>(self, class: PhpClass<T>) -> Result<Self, PhpFunctionError> {
        let mut app = self;
        let class = class.class;
        if app
            .classes
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&class.name))
        {
            return Err(PhpFunctionError::DuplicateClass(class.name));
        }
        let kinds = || class.methods.iter().map(|(kind, _)| *kind);
        if kinds().any(|kind| kind == MethodKind::Instance)
            && !kinds().any(|kind| kind == MethodKind::Constructor)
        {
            return Err(PhpFunctionError::MissingConstructor(class.name));
        }
        app.classes.push(class);
        Ok(app)
    }

    /// Registers each class as [`class`](Self::class) does, stopping at the
    /// first refusal.
    pub fn classes<T>(
        self,
        classes: impl IntoIterator<Item = PhpClass<T>>,
    ) -> Result<Self, PhpFunctionError> {
        classes.into_iter().try_fold(self, Self::class)
    }
}

// As for `Handler`: the signature marker makes Rust infer the arguments, and
// the higher-ranked bound proves borrowed arguments valid for every call.
pub trait Constructor<T, Signature>: Send + Sync + 'static {
    fn arguments(&self) -> Vec<ArgumentType>;
    fn construct<'frame>(&self, call: &'frame Call<'frame>) -> PhpResult<T>;
}

// The receiver in the signature marker tells `&T` and `&mut T` methods apart.
pub trait Method<T, Signature>: Send + Sync + 'static {
    fn arguments(&self) -> Vec<ArgumentType>;
    fn returns(&self) -> NativeType;
    fn invoke<'frame>(&self, state: &RefCell<T>, call: &'frame Call<'frame>)
    -> PhpResult<PhpValue>;
}

pub trait Constructed<T> {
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
