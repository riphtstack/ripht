//! Registering final PHP classes implemented in Rust at engine startup.
//!
//! PHP code uses these classes just like built-in extension classes (for
//! example `new App\Quote('Acme')` or `Host\Registry::slot(...)`) without any
//! PHP class definition file. Every registered native class is `final` and
//! refuses dynamic properties, cloning, and serialization:
//!
//! - [`Class`] (registered with [`configure_classes`]): `final abstract` class
//!   holding static C-ABI [`Function`] methods only (`new` is refused by PHP).
//! - [`OwnedClass`] (registered with [`configure_owned_classes`](super::configure_owned_classes)):
//!   methods are Rust closures ([`OwnedFunction`]). Adding a `__construct`
//!   method makes the class instantiable — each PHP object holds one Rust
//!   value stored by [`Call::construct_this`], borrowed by instance methods
//!   via [`Call::this_state`], and dropped automatically when PHP frees the
//!   object (by the end of the request at the latest). Without `__construct`,
//!   the class holds static methods only and PHP refuses `new`.
//!
//! Classes are registered during PHP module startup (MINIT), so configure them
//! before the first [`Engine::start`](crate::Engine::start) or execution. Any
//! collision with an existing PHP or extension class fails startup with
//! [`SapiError::NativeClassCollision`] instead of overwriting the existing
//! class.

use std::any::Any;
use std::ffi::CStr;
use std::fmt;
use std::os::raw::{c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

use super::{
    Call, Function, Handler, OwnedFunction, PhpException, PhpResult, ffi,
    is_php_identifier, php_name_problem, zend_function_entry,
};
use crate::SapiError;
use crate::sapi::forget_panic_or_else;

/// `zend_function_entry::flags`, widened to `uint64_t` in PHP 8.6.
#[cfg(not(php_8_6))]
pub(super) type EntryFlags = u32;
#[cfg(php_8_6)]
pub(super) type EntryFlags = u64;

/// `ZEND_ACC_PUBLIC` (`Zend/zend_compile.h`).
const PUBLIC: EntryFlags = 1 << 0;
/// `ZEND_ACC_PUBLIC | ZEND_ACC_STATIC` (`Zend/zend_compile.h`).
const PUBLIC_STATIC: EntryFlags = PUBLIC | (1 << 4);

/// A `final` PHP class whose public static methods are C-ABI [`Function`]
/// handlers (no instances can be constructed with `new`).
///
/// Build `methods` in a `static` slice using
/// [`Function::static_method_unchecked`], ending with [`Function::end`], and
/// register with [`configure_classes`].
#[derive(Clone, Copy, Debug)]
pub struct Class {
    /// Fully-qualified PHP class name without a leading `\` (for example
    /// `c"Host\\Registry"`).
    pub name: &'static CStr,
    /// Public static methods terminated by [`Function::end`].
    pub methods: &'static [Function],
}

impl Function {
    /// Creates a public static method entry for a [`Class`] registered with
    /// [`configure_classes`].
    ///
    /// # Safety
    ///
    /// Same requirements as [`Function::new_unchecked`]: `name` and `arg_info`
    /// must remain valid for the life of the process.
    pub const unsafe fn static_method_unchecked(
        name: *const c_char,
        handler: super::Handler,
        arg_info: *const c_void,
        num_args: u32,
    ) -> Self {
        // SAFETY: forwarded to the caller.
        let mut function =
            unsafe { Self::new_unchecked(name, handler, arg_info, num_args) };
        function.entry.flags = PUBLIC_STATIC;
        function
    }

    /// Terminator entry required at the end of a [`Class::methods`] table.
    pub const fn end() -> Self {
        Self {
            entry: zend_function_entry::end(),
        }
    }
}

/// A `final` PHP class whose methods are Rust closures ([`OwnedFunction`]).
///
/// Add a `__construct` method with [`method`](Self::method) to make the class
/// instantiable: the constructor stores one Rust value per PHP object via
/// [`Call::construct_this`], instance methods borrow it via
/// [`Call::this_state`], and PHP drops it when the object is freed (at request
/// end at the latest). Without `__construct`, the class has only static
/// methods and PHP refuses `new`. Every `OwnedClass` is `final` and refuses
/// cloning, serialization, and dynamic properties.
///
/// Register with [`configure_owned_classes`](super::configure_owned_classes)
/// before PHP starts. Clones share the underlying closures.
#[derive(Clone)]
pub struct OwnedClass {
    name: &'static CStr,
    methods: Vec<OwnedFunction>,
}

impl fmt::Debug for OwnedClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OwnedClass")
            .field("name", &self.name)
            .field("methods", &self.methods)
            .finish()
    }
}

impl OwnedClass {
    /// Starts building a native PHP class named `name` (fully qualified, no
    /// leading `\`, such as `c"App\\Quote"`).
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::InvalidNativeClass`] if `name` is not a valid PHP
    /// class name (see [`class_name_problem`]).
    pub fn new(name: &'static CStr) -> Result<Self, SapiError> {
        if let Some(reason) = class_name_problem(name.to_bytes()) {
            return Err(invalid_class(name, reason));
        }

        Ok(Self {
            name,
            methods: Vec::new(),
        })
    }

    /// Adds `method` as a public instance method.
    ///
    /// Name the method `c"__construct"` (with row 0 built by
    /// [`ArgInfo::constructor`](super::ArgInfo::constructor)) to make the
    /// class instantiable with `new`.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::InvalidNativeClass`] if the method name duplicates
    /// an earlier method (ASCII case-insensitively), starts with `__` other
    /// than `__construct`, is not a valid PHP identifier, or declares a return
    /// type on `__construct`.
    pub fn method(self, method: OwnedFunction) -> Result<Self, SapiError> {
        self.add(method, PUBLIC)
    }

    /// Adds `method` as a public static method.
    ///
    /// # Errors
    ///
    /// Same as [`method`](Self::method), plus rejects a static `__construct`.
    pub fn static_method(
        self,
        method: OwnedFunction,
    ) -> Result<Self, SapiError> {
        self.add(method, PUBLIC_STATIC)
    }

    /// Returns the fully-qualified PHP class name.
    pub fn name(&self) -> &'static CStr {
        self.name
    }

    pub(super) fn methods(&self) -> &[OwnedFunction] {
        &self.methods
    }

    fn add(
        mut self,
        method: OwnedFunction,
        flags: EntryFlags,
    ) -> Result<Self, SapiError> {
        let name = method.name().to_bytes();
        let problem = if is_constructor(name) {
            if flags == PUBLIC_STATIC {
                Some("a constructor cannot be static")
            } else if method.declares_return_type() {
                Some("a constructor cannot declare a return type")
            } else {
                None
            }
        } else if !is_php_identifier(name) {
            Some("a method name is not a PHP identifier")
        } else if name.starts_with(b"__") {
            Some(
                "a method name starting with __ is reserved for PHP's magic methods",
            )
        } else {
            None
        };
        let repeated = self
            .methods
            .iter()
            .any(|earlier| {
                earlier
                    .name()
                    .to_bytes()
                    .eq_ignore_ascii_case(name)
            });

        if let Some(reason) =
            problem.or(repeated.then_some("two methods share a name"))
        {
            return Err(invalid_class(self.name, reason));
        }

        self.methods
            .push(method.with_flags(flags));
        Ok(self)
    }

    /// This class as MINIT reads it. Leaks the method table, which PHP keeps
    /// for the life of the process; called once per class.
    fn raw(&self) -> RawClass {
        let methods = self
            .methods
            .iter()
            .map(|method| method.function().entry())
            .chain([zend_function_entry::end()])
            .collect::<Box<[_]>>();
        let instantiable = self
            .methods
            .iter()
            .any(|method| is_constructor(method.name().to_bytes()));

        RawClass {
            name: self.name.as_ptr(),
            name_len: self.name.to_bytes().len(),
            methods: Box::leak(methods).as_ptr(),
            instantiable: c_int::from(instantiable),
        }
    }
}

fn is_constructor(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"__construct")
}

fn invalid_class(name: &CStr, reason: &'static str) -> SapiError {
    SapiError::InvalidNativeClass {
        name: name
            .to_string_lossy()
            .into_owned(),
        reason,
    }
}

impl Call<'_> {
    /// Initializes the Rust state stored inside `$this` during an
    /// instantiable [`OwnedClass`]'s `__construct` method.
    ///
    /// If `build` returns `Err`, the exception is thrown into PHP and no
    /// object state is stored. Calling `__construct` a second time on an
    /// already-initialized object throws `Error` (`Cannot call constructor
    /// twice`) without running `build`.
    ///
    /// # Errors
    ///
    /// Returns a [`PhpException`] (`Error`) if called outside an instantiable
    /// [`OwnedClass`] method, if `$this` was already initialized, or if
    /// `build` returns an error.
    pub fn construct_this<S: Any>(
        &self,
        build: impl FnOnce() -> PhpResult<S>,
    ) -> PhpResult<()> {
        let slot = self.this_slot()?;
        let twice = || PhpException::error("Cannot call constructor twice");

        // SAFETY: the slot belongs to `$this`, which the call frame holds for
        // the whole call, and only the engine thread this `Call` is bound to
        // reads or writes it.
        if !unsafe { *slot }.is_null() {
            return Err(twice());
        }
        let state: Box<Box<dyn Any>> = Box::new(Box::new(build()?));

        // SAFETY: as above. The second check covers PHP that `build` ran
        // through the call, which could have constructed the object already.
        unsafe {
            if !(*slot).is_null() {
                return Err(twice());
            }
            *slot = Box::into_raw(state).cast();
        }

        Ok(())
    }

    /// Borrows the Rust value stored in `$this` by [`Call::construct_this`].
    ///
    /// The borrow is valid for the duration of this method call. To mutate
    /// per-object state across PHP method calls, wrap the stored value in
    /// interior mutability (such as `RefCell<T>`).
    ///
    /// # Errors
    ///
    /// Returns a [`PhpException`] (`Error`) if called outside an instantiable
    /// [`OwnedClass`] method, if the constructor never stored a value, or if
    /// the stored value has a different Rust type than `S`.
    pub fn this_state<S: Any>(&self) -> PhpResult<&S> {
        let slot = self.this_slot()?;

        // SAFETY: as in `construct_this`. A stored value is never replaced, and is
        // dropped only by `free_obj`, which cannot run while the frame holds
        // `$this`, so the borrow is valid for `&self`.
        let state = unsafe {
            (*slot)
                .cast::<Box<dyn Any>>()
                .as_ref()
        };
        let class = self.scope_name();

        state
            .ok_or_else(|| {
                PhpException::error(format!(
                    "The {class} object has not been correctly initialized by its constructor"
                ))
            })?
            .downcast_ref::<S>()
            .ok_or_else(|| {
                PhpException::error(format!(
                    "The {class} object holds a different Rust type"
                ))
            })
    }

    fn this_slot(&self) -> PhpResult<*mut *mut c_void> {
        // SAFETY: `execute_data` is the active call frame this `Call` borrows.
        let slot = unsafe { ffi::ripht_native_this_state(self.execute_data) };
        if slot.is_null() {
            return Err(PhpException::error(format!(
                "A method of {} was called without an object of that class",
                self.scope_name()
            )));
        }

        Ok(slot)
    }

    fn scope_name(&self) -> String {
        let mut len = 0;

        // SAFETY: `execute_data` is the active call frame, and `len` is valid
        // for one write.
        let name =
            unsafe { ffi::ripht_call_scope_name(self.execute_data, &mut len) };
        if name.is_null() {
            return "this function".to_owned();
        }

        // SAFETY: the C side returns the scope's name bytes and their length;
        // the class entry outlives the call.
        let name =
            unsafe { std::slice::from_raw_parts(name.cast::<u8>(), len) };
        String::from_utf8_lossy(name).into_owned()
    }
}

/// Drops the value [`Call::construct_this`] stored, from the object's
/// `free_obj` (`csrc/ripht_module.c`), which clears the slot first.
#[unsafe(no_mangle)]
extern "C" fn ripht_native_state_drop(state: *mut c_void) {
    forget_panic_or_else(
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `state` came from `Box::into_raw` in `construct_this`,
            // and `free_obj` passes it once.
            drop(unsafe { Box::from_raw(state.cast::<Box<dyn Any>>()) });
        })),
        || (),
    );
}

/// One class as MINIT reads it. The layout matches `ripht_class_def` in
/// `csrc/ripht_module.c`.
#[derive(Clone, Copy)]
#[repr(C)]
struct RawClass {
    name: *const c_char,
    name_len: usize,
    methods: *const zend_function_entry,
    instantiable: c_int,
}

struct RawClasses(Vec<RawClass>);

// SAFETY: every pointer refers to `'static` data: the host's `Class::name`,
// the copy of `Class::methods` `configure_classes` leaked, an owned class's
// `'static` name, or the method table `OwnedClass::raw` leaked;
// nothing writes through them, and the vector is never mutated once stored.
unsafe impl Send for RawClasses {}
// SAFETY: as above: the pointers are `'static` and nothing writes through them.
unsafe impl Sync for RawClasses {}

/// The classes [`configure_classes`] took, with the raw methods startup binds
/// behind the trampoline. It mirrors PHP's one module startup
/// per process: [`configure_classes`] takes no handle to hold them, and MINIT's
/// C entry `ripht_pending_classes(size_t *)` (`csrc/ripht_module.c`) takes no
/// context.
static PENDING_CLASSES: OnceLock<(RawClasses, Vec<RawMethod>)> =
    OnceLock::new();

/// The classes MINIT registers: [`PENDING_CLASSES`], then the owned classes of
/// the resolved configuration. Built on MINIT's first read; it mirrors PHP's
/// one module startup per process.
static MINIT_CLASSES: OnceLock<RawClasses> = OnceLock::new();

fn minit_classes() -> &'static [RawClass] {
    let classes = MINIT_CLASSES.get_or_init(|| {
        let configured = PENDING_CLASSES
            .get()
            .map_or(&[][..], |(raw, _)| raw.0.as_slice());
        let owned = crate::sapi::RESOLVED_CONFIG
            .get()
            .map_or(&[][..], |resolved| resolved.owned_classes);

        RawClasses(
            configured
                .iter()
                .copied()
                .chain(
                    owned
                        .iter()
                        .map(OwnedClass::raw),
                )
                .collect(),
        )
    });

    classes.0.as_slice()
}

/// Registers static-method [`Class`] tables to be declared during PHP module
/// startup.
///
/// Call at most once before the first [`Engine::start`](crate::Engine::start),
/// [`Engine::executor`](crate::Engine::executor), or script execution. The
/// classes remain declared for every request in the process.
///
/// # Errors
///
/// - [`SapiError::InvalidNativeClass`] if any class name is invalid (see
///   [`class_name_problem`]) or repeated (ASCII case-insensitively), if a
///   method table lacks [`Function::end`] or contains a non-static method, or
///   if two methods on the same class share a name.
/// - [`SapiError::AlreadyInitialized`] once engine startup has begun
///   (including from inside a [`configure_startup`](super::configure_startup)
///   hook).
/// - [`SapiError::AlreadyConfigured`] on a second call.
///
/// Collisions with classes PHP or statically linked extensions already declare
/// are caught at engine startup and return [`SapiError::NativeClassCollision`].
pub fn configure_classes(classes: &'static [Class]) -> Result<(), SapiError> {
    validate(classes)?;

    if crate::sapi::engine_init_attempted() {
        return Err(SapiError::AlreadyInitialized);
    }

    // SAFETY: returns the address of a C function; no state is read.
    let trampoline = unsafe { ffi::ripht_raw_trampoline_handler() };
    let mut methods = Vec::new();
    let raw = classes
        .iter()
        .map(|class| {
            // Each method registers behind the raw trampoline, which re-raises a
            // fatal error once the Rust handler has returned.
            let table: Vec<zend_function_entry> = class
                .methods
                .iter()
                .map(|method| {
                    let mut entry = method.entry;
                    if let Some(handler) = entry.handler {
                        // SAFETY: `validate` checked that every method before
                        // the terminator has a name, which
                        // `static_method_unchecked` requires to be a
                        // process-lifetime nul-terminated string.
                        let name = unsafe { CStr::from_ptr(entry.fname) };
                        methods.push(RawMethod {
                            class: class.name,
                            name,
                            handler,
                        });
                        entry.handler = trampoline;
                    }
                    entry
                })
                .collect();
            RawClass {
                name: class.name.as_ptr(),
                name_len: class.name.to_bytes().len(),
                methods: Box::leak(table.into_boxed_slice()).as_ptr(),
                instantiable: 0,
            }
        })
        .collect();

    PENDING_CLASSES
        .set((RawClasses(raw), methods))
        .map_err(|_| SapiError::AlreadyConfigured)
}

/// One static method of a [`Class`] and the Rust handler its trampoline calls.
pub(crate) struct RawMethod {
    pub class: &'static CStr,
    pub name: &'static CStr,
    pub handler: Handler,
}

/// The raw class methods whose handlers startup binds.
pub(crate) fn raw_methods() -> &'static [RawMethod] {
    PENDING_CLASSES
        .get()
        .map_or(&[], |(_, methods)| methods.as_slice())
}

fn validate(classes: &[Class]) -> Result<(), SapiError> {
    for (position, class) in classes.iter().enumerate() {
        let name = class.name.to_bytes();
        let repeated = classes[..position]
            .iter()
            .any(|earlier| {
                earlier
                    .name
                    .to_bytes()
                    .eq_ignore_ascii_case(name)
            });
        let problem = class_name_problem(name)
            .or(repeated.then_some("the name appears twice in the table"))
            .or_else(|| methods_problem(class.methods));

        if let Some(reason) = problem {
            return Err(SapiError::InvalidNativeClass {
                name: class
                    .name
                    .to_string_lossy()
                    .into_owned(),
                reason,
            });
        }
    }

    Ok(())
}

/// Short names a class cannot take: PHP's type and scope names, and `readonly`,
/// which the class-name grammar refuses although a function may use it.
const RESERVED_CLASS_NAMES: [&str; 18] = [
    "array", "bool", "callable", "false", "float", "int", "iterable", "mixed",
    "never", "null", "object", "parent", "readonly", "self", "static",
    "string", "true", "void",
];

/// Checks whether `name` (fully qualified without a leading `\`) is a valid
/// PHP class name, returning the reason it is invalid or `None` if valid.
///
/// Applies [`php_name_problem`] and also rejects reserved PHP type/scope short
/// names such as `int`, `string`, `self`, `static`, `parent`, and `readonly`.
///
/// ```
/// use ripht_php_sapi::native::class_name_problem;
///
/// assert_eq!(class_name_problem(b"App\\Billing\\Invoice"), None);
/// assert!(class_name_problem(b"App\\Int").is_some());
/// ```
pub fn class_name_problem(name: &[u8]) -> Option<&'static str> {
    php_name_problem(name).or_else(|| reserved_class_problem(name))
}

/// Why `name`, which passes the shared name rule, still cannot name a PHP
/// class: its short name is one of [`RESERVED_CLASS_NAMES`].
fn reserved_class_problem(name: &[u8]) -> Option<&'static str> {
    let short = name
        .rsplit(|byte| *byte == b'\\')
        .next()
        .unwrap_or(name);
    RESERVED_CLASS_NAMES
        .iter()
        .any(|reserved| {
            reserved
                .as_bytes()
                .eq_ignore_ascii_case(short)
        })
        .then_some("the class name is reserved by PHP")
}

/// Why a method table cannot be registered: missing terminator, a method not
/// built as public static, or two methods whose names differ at most in ASCII
/// case. PHP registers a class's methods all or none, so one duplicate would
/// leave the class registered with no methods at all.
fn methods_problem(table: &[Function]) -> Option<&'static str> {
    let Some((last, methods)) = table.split_last() else {
        return Some("the method table is empty");
    };
    if !last.entry.fname.is_null() {
        return Some("the method table does not end with Function::end()");
    }
    if methods.iter().any(|method| {
        method.entry.fname.is_null()
            || method.entry.flags & PUBLIC_STATIC != PUBLIC_STATIC
    }) {
        return Some(
            "a method is not built with Function::static_method_unchecked()",
        );
    }

    let duplicate = methods
        .iter()
        .enumerate()
        .any(|(position, method)| {
            methods[..position]
                .iter()
                .any(|earlier| method_names_equal(earlier, method))
        });

    duplicate.then_some("two methods share a name")
}

fn method_names_equal(a: &Function, b: &Function) -> bool {
    match (a.name(), b.name()) {
        (Some(a), Some(b)) => a
            .to_bytes()
            .eq_ignore_ascii_case(b.to_bytes()),
        _ => false,
    }
}

/// The class MINIT refused because its name was already declared.
///
/// Must run after `php_module_startup` returned success.
pub(in crate::sapi) fn refused_class() -> Option<String> {
    // SAFETY: reads a C static MINIT wrote; module startup has finished.
    let position = unsafe { ffi::ripht_native_class_refused() };
    let class = minit_classes().get(position.checked_sub(1)?)?;

    // SAFETY: `name` and `name_len` came from a `'static` `CStr`.
    let name = unsafe {
        std::slice::from_raw_parts(class.name.cast::<u8>(), class.name_len)
    };

    Some(String::from_utf8_lossy(name).into_owned())
}

/// Read by `csrc/ripht_module.c` during MINIT.
#[unsafe(no_mangle)]
extern "C" fn ripht_pending_classes(count: *mut usize) -> *const c_void {
    let classes = minit_classes();

    if !count.is_null() {
        // SAFETY: the C caller passes a writable `size_t`.
        unsafe { *count = classes.len() };
    }

    classes
        .as_ptr()
        .cast::<c_void>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{ArgInfo, NativeType, PhpValue, ReturnValue};

    static UNTYPED: [ArgInfo; 1] = [ArgInfo::constructor(0)];
    static TYPED: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Void, 0)];

    fn owned(
        name: &'static CStr,
        arg_info: &'static [ArgInfo],
    ) -> OwnedFunction {
        // SAFETY: both tables are statics built by `ArgInfo` constructors.
        unsafe {
            OwnedFunction::throwing(name, arg_info, 0, |_| Ok(PhpValue::Null))
        }
        .expect("a valid owned function")
    }

    fn owned_reason(class: Result<OwnedClass, SapiError>) -> &'static str {
        match class {
            Err(SapiError::InvalidNativeClass { reason, .. }) => reason,
            other => panic!("expected InvalidNativeClass, got {other:?}"),
        }
    }

    #[test]
    fn owned_classes_refuse_what_php_would_reject_at_startup() {
        let ledger =
            || OwnedClass::new(c"Host\\Ledger").expect("a valid class");

        assert_eq!(
            owned_reason(OwnedClass::new(c"Host\\Int")),
            "the class name is reserved by PHP"
        );
        assert_eq!(
            owned_reason(
                ledger().static_method(owned(c"__construct", &UNTYPED))
            ),
            "a constructor cannot be static"
        );
        assert_eq!(
            owned_reason(ledger().method(owned(c"__construct", &TYPED))),
            "a constructor cannot declare a return type"
        );
        assert_eq!(
            owned_reason(ledger().method(owned(c"__toString", &TYPED))),
            "a method name starting with __ is reserved for PHP's magic methods"
        );
        assert_eq!(
            owned_reason(
                ledger()
                    .method(owned(c"total", &TYPED))
                    .and_then(
                        |class| class.static_method(owned(c"TOTAL", &TYPED))
                    )
            ),
            "two methods share a name"
        );
    }

    unsafe extern "C" fn noop(
        _execute_data: *mut c_void,
        _return_value: *mut ReturnValue,
    ) {
    }

    static STATIC_METHODS: [Function; 2] = [
        // SAFETY: static name, null arginfo, never invoked.
        unsafe {
            Function::static_method_unchecked(
                c"run".as_ptr(),
                noop,
                std::ptr::null(),
                0,
            )
        },
        Function::end(),
    ];

    static UNTERMINATED: [Function; 1] = [
        // SAFETY: as above.
        unsafe {
            Function::static_method_unchecked(
                c"run".as_ptr(),
                noop,
                std::ptr::null(),
                0,
            )
        },
    ];

    static INSTANCE_METHOD: [Function; 2] = [
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(c"run".as_ptr(), noop, std::ptr::null(), 0)
        },
        Function::end(),
    ];

    static DUPLICATE_METHODS: [Function; 3] = [
        // SAFETY: as above.
        unsafe {
            Function::static_method_unchecked(
                c"run".as_ptr(),
                noop,
                std::ptr::null(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::static_method_unchecked(
                c"RUN".as_ptr(),
                noop,
                std::ptr::null(),
                0,
            )
        },
        Function::end(),
    ];

    fn reason(classes: &[Class]) -> &'static str {
        match validate(classes) {
            Err(SapiError::InvalidNativeClass { reason, .. }) => reason,
            other => panic!("expected InvalidNativeClass, got {other:?}"),
        }
    }

    #[test]
    fn a_well_formed_table_validates() {
        let classes = [
            Class {
                name: c"Host\\Registry",
                methods: &STATIC_METHODS,
            },
            Class {
                name: c"Host\\Other",
                methods: &STATIC_METHODS,
            },
            Class {
                name: c"_Ünïcode\\Int2",
                methods: &STATIC_METHODS,
            },
        ];

        assert!(validate(&classes).is_ok());
    }

    #[test]
    fn malformed_tables_are_refused_before_startup() {
        let class = |name, methods| Class { name, methods };

        assert_eq!(reason(&[class(c"", &STATIC_METHODS)]), "the name is empty");
        for name in [c"\\Host\\Registry", c"Host\\Registry\\", c"Host\\\\Host"]
        {
            assert_eq!(
                reason(&[class(name, &STATIC_METHODS)]),
                "a namespace segment is empty (a leading, trailing, or doubled \\)",
                "{name:?}"
            );
        }
        for name in [c"Host\\9Host", c"9Host\\Registry", c"Host\\Ho-st"] {
            assert_eq!(
                reason(&[class(name, &STATIC_METHODS)]),
                "a namespace segment is not a PHP identifier",
                "{name:?}"
            );
        }
        for name in [c"Host\\List", c"namespace\\Registry"] {
            assert_eq!(
                reason(&[class(name, &STATIC_METHODS)]),
                php_name_problem(name.to_bytes()).unwrap(),
                "{name:?}"
            );
        }
        for name in [c"Host\\Int", c"self", c"Host\\never", c"Host\\Readonly"] {
            assert_eq!(
                reason(&[class(name, &STATIC_METHODS)]),
                "the class name is reserved by PHP",
                "{name:?}"
            );
        }
        assert_eq!(
            reason(&[class(c"Host\\Registry", &DUPLICATE_METHODS)]),
            "two methods share a name"
        );
        assert_eq!(
            reason(&[
                class(c"Host\\Registry", &STATIC_METHODS),
                class(c"host\\REGISTRY", &STATIC_METHODS),
            ]),
            "the name appears twice in the table"
        );
        assert_eq!(
            reason(&[class(c"Host\\Registry", &[])]),
            "the method table is empty"
        );
        assert_eq!(
            reason(&[class(c"Host\\Registry", &UNTERMINATED)]),
            "the method table does not end with Function::end()"
        );
        assert_eq!(
            reason(&[class(c"Host\\Registry", &INSTANCE_METHOD)]),
            "a method is not built with Function::static_method_unchecked()"
        );
    }
}
