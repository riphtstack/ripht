//! Internal classes the host registers at engine startup.
//!
//! PHP sees a class (`Host\Registry::slot(...)`) that no PHP file declares: the
//! binary defines it, and each static method is a native handler. It is
//! registered final and abstract, so `new Host\Registry()` fails while static calls
//! work, and it refuses dynamic properties and serialization. Internal classes can be registered only while modules start, so
//! the host hands its table over before the first start and Ripht's module
//! MINIT (`csrc/ripht_module.c`) registers it.
//!
//! A class whose name PHP or an extension already declared is refused, and so
//! is a name repeated in the table. `zend_register_internal_class_ex` would
//! otherwise replace the existing entry in the class table without a word,
//! swapping a core class such as `Exception` for the host's.

use std::ffi::CStr;
use std::os::raw::{c_char, c_void};
use std::sync::OnceLock;

use super::{Function, ffi, zend_function_entry};
use crate::SapiError;

/// `zend_function_entry::flags`, widened to `uint64_t` in PHP 8.6.
#[cfg(not(php_8_6))]
type EntryFlags = u32;
#[cfg(php_8_6)]
type EntryFlags = u64;

/// `ZEND_ACC_PUBLIC | ZEND_ACC_STATIC` (`Zend/zend_compile.h`).
const PUBLIC_STATIC: EntryFlags = (1 << 0) | (1 << 4);

/// A final internal class whose static methods are native handlers.
///
/// Build `methods` with [`Function::static_method_unchecked`] in a `static`
/// table that ends with [`Function::end`]; PHP keeps pointers into it for the
/// life of the process.
#[derive(Clone, Copy, Debug)]
pub struct Class {
    /// The fully-qualified class name without a leading `\`, e.g. `Host\Registry`.
    pub name: &'static CStr,
    /// Its public static methods, ending with [`Function::end`].
    pub methods: &'static [Function],
}

impl Function {
    /// A public static method entry for a class registered with
    /// [`configure_classes`].
    ///
    /// # Safety
    ///
    /// The same contract as [`Function::new_unchecked`].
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

    /// The terminator a class's method table ends with.
    pub const fn end() -> Self {
        Self {
            entry: zend_function_entry::end(),
        }
    }
}

/// One class as MINIT reads it. The layout matches `ripht_class_def` in
/// `csrc/ripht_module.c`.
#[repr(C)]
struct RawClass {
    name: *const c_char,
    name_len: usize,
    methods: *const zend_function_entry,
}

struct RawClasses(Vec<RawClass>);

// SAFETY: every pointer refers to `'static` data the host handed over
// (`Class::name` and `Class::methods`), and nothing writes through them; the
// vector itself is never mutated after it is stored.
unsafe impl Send for RawClasses {}
// SAFETY: as above: the pointers are `'static` and nothing writes through them.
unsafe impl Sync for RawClasses {}

/// The classes MINIT registers. It mirrors PHP's one module startup per process:
/// [`configure_classes`] takes no handle to hold them, and MINIT's C entry
/// `ripht_pending_classes(size_t *)` (`csrc/ripht_module.c`) takes no context.
static PENDING_CLASSES: OnceLock<RawClasses> = OnceLock::new();

/// Registers internal classes when the engine starts.
///
/// Call once, before the first start, execution, or executor. The classes
/// exist in every request for the life of the process.
///
/// # Errors
///
/// - [`SapiError::InvalidNativeClass`] for a name that is not a valid PHP
///   class name (a segment that is empty or not an identifier, or a reserved
///   short name such as `int` or `self`), a name repeated in `classes` (ASCII
///   case-insensitively, as PHP keys classes), a method table without its
///   [`Function::end`] terminator, a method not built with
///   [`Function::static_method_unchecked`], or two methods sharing a name.
/// - [`SapiError::AlreadyInitialized`] once engine startup has begun,
///   including from inside a [`configure_startup`](super::configure_startup)
///   hook.
/// - [`SapiError::AlreadyConfigured`] on a second call.
///
/// A name PHP or an extension already declared is caught when the engine
/// starts, which then fails with [`SapiError::NativeClassCollision`]. The check
/// sees the classes registered before Ripht's module MINIT runs: the core and
/// every extension statically built into the binary, which is all of them in a
/// static build. A Zend extension or `dl()` that declares a class later is
/// not covered.
pub fn configure_classes(classes: &'static [Class]) -> Result<(), SapiError> {
    validate(classes)?;

    if crate::sapi::engine_init_attempted() {
        return Err(SapiError::AlreadyInitialized);
    }

    let raw = classes
        .iter()
        .map(|class| RawClass {
            name: class.name.as_ptr(),
            name_len: class.name.to_bytes().len(),
            methods: class
                .methods
                .as_ptr()
                .cast::<zend_function_entry>(),
        })
        .collect();

    PENDING_CLASSES
        .set(RawClasses(raw))
        .map_err(|_| SapiError::AlreadyConfigured)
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
        let problem = name_problem(name)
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

/// Names PHP reserves for types and scopes; none may name a class.
const RESERVED_CLASS_NAMES: [&str; 17] = [
    "array", "bool", "callable", "false", "float", "int", "iterable", "mixed",
    "never", "null", "object", "parent", "self", "static", "string", "true",
    "void",
];

/// Why `name` cannot name a PHP class: each `\`-separated segment must be an
/// identifier (`[A-Za-z_\x80-\xff][A-Za-z0-9_\x80-\xff]*`), which also rules
/// out a leading, trailing, or doubled separator, and the short name must not
/// be a reserved type or scope name.
fn name_problem(name: &[u8]) -> Option<&'static str> {
    if name.is_empty() {
        return Some("the name is empty");
    }

    let identifier_start = |byte: &u8| {
        byte.is_ascii_alphabetic() || *byte == b'_' || *byte >= 0x80
    };
    let identifier_rest =
        |byte: &u8| identifier_start(byte) || byte.is_ascii_digit();

    for segment in name.split(|byte| *byte == b'\\') {
        let Some((first, rest)) = segment.split_first() else {
            return Some(
                "a namespace segment is empty (a leading, trailing, or doubled \\)",
            );
        };
        if !identifier_start(first)
            || !rest
                .iter()
                .all(identifier_rest)
        {
            return Some("a namespace segment is not a PHP identifier");
        }
    }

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
    let classes = PENDING_CLASSES.get()?;
    let class = classes
        .0
        .get(position.checked_sub(1)?)?;

    // SAFETY: `name` and `name_len` came from a `'static` `CStr`.
    let name = unsafe {
        std::slice::from_raw_parts(class.name.cast::<u8>(), class.name_len)
    };

    Some(String::from_utf8_lossy(name).into_owned())
}

/// Read by `csrc/ripht_module.c` during MINIT.
#[unsafe(no_mangle)]
extern "C" fn ripht_pending_classes(count: *mut usize) -> *const c_void {
    let classes = PENDING_CLASSES
        .get()
        .map_or(&[][..], |raw| raw.0.as_slice());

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
    use crate::native::ReturnValue;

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
        for name in [c"Host\\Int", c"self", c"Host\\never"] {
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
