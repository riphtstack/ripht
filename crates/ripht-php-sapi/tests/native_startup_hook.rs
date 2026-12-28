//! A host startup hook runs once inside module MINIT and can install an
//! engine hook from Rust: here a `zend_compile_file` wrapper that counts every
//! compile.
//!
//! Its own test binary: the hook is configured before the first `start()`,
//! and PHP boots once per process.

mod support;

use std::os::raw::{c_int, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use ripht_php_sapi::native::{
    self, ArgInfo, Class, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, Engine, SapiError};
use support::php_script_path;

/// `zend_op_array *(*)(zend_file_handle *, int)`; both pointers stay opaque.
type CompileFile =
    unsafe extern "C" fn(file_handle: *mut c_void, kind: c_int) -> *mut c_void;

unsafe extern "C" {
    /// `Zend/zend_compile.h`: the engine's file compiler, replaceable by a
    /// module or extension during startup.
    static mut zend_compile_file: Option<CompileFile>;
    /// `ext/phar/phar.c`: the compiler phar's own wrapper calls.
    static phar_orig_compile_file: Option<CompileFile>;
    fn compile_file(file_handle: *mut c_void, kind: c_int) -> *mut c_void;
}

static HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);
/// What the hook saw from inside module startup.
static SEEN_FROM_HOOK: Mutex<Vec<String>> = Mutex::new(Vec::new());
static COMPILES: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_COMPILE: OnceLock<CompileFile> = OnceLock::new();

unsafe extern "C" fn counting_compile(
    file_handle: *mut c_void,
    kind: c_int,
) -> *mut c_void {
    COMPILES.fetch_add(1, Ordering::Relaxed);
    match ORIGINAL_COMPILE.get() {
        // SAFETY: forwards PHP's own arguments to the compiler it installed.
        Some(original) => unsafe { original(file_handle, kind) },
        None => std::ptr::null_mut(),
    }
}

extern "C" fn install_counting_compile() {
    HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
    record_startup_view();

    // SAFETY: MINIT runs on the starting thread before any PHP executes, so
    // nothing else reads or writes the engine's compiler pointer meanwhile.
    unsafe {
        let slot = &raw mut zend_compile_file;
        if let Some(original) = slot.read()
            && ORIGINAL_COMPILE
                .set(original)
                .is_ok()
        {
            slot.write(Some(counting_compile));
        }
    }
}

unsafe extern "C" fn zim_noop(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            Ok(PhpValue::Bool(
                call.is_class_declared("Ripht\\Hooked")
                    && call.is_class_declared("\\DeclaredByScript")
                    && !call.is_class_declared("No\\Such"),
            ))
        })
    };
}

static NOOP_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Mixed, 0)];

static METHODS: [Function; 2] = [
    // SAFETY: the name and arginfo are immutable statics with process
    // lifetime, and the handler uses PHP's calling convention.
    unsafe {
        Function::static_method_unchecked(
            c"noop".as_ptr(),
            zim_noop,
            NOOP_ARGS.as_ptr() as *const c_void,
            0,
        )
    },
    Function::end(),
];

static CLASSES: [Class; 1] = [Class {
    name: c"Ripht\\Hooked",
    methods: &METHODS,
}];

/// Records which classes exist and whether the startup-only seams are closed,
/// as seen from inside the hook.
fn record_startup_view() {
    let mut seen = SEEN_FROM_HOOK
        .lock()
        .expect("seen lock");

    for name in ["Ripht\\Hooked", "\\ArrayObject", "No\\Such"] {
        // SAFETY: called from the startup hook, inside module MINIT.
        let declared = unsafe { native::is_class_declared(name) };
        seen.push(format!("{name}={declared}"));
    }

    let configured = Engine::configure(ripht_php_sapi::SapiConfig::new());
    seen.push(format!(
        "engine_configure={}",
        matches!(configured, Err(SapiError::AlreadyInitialized))
    ));
    let classes = native::Registrations::new()
        .classes(&CLASSES)
        .configure(ripht_php_sapi::SapiConfig::new());
    seen.push(format!(
        "registrations_configure={}",
        matches!(classes, Err(SapiError::AlreadyInitialized))
    ));
    let startup = native::configure_startup(install_counting_compile);
    seen.push(format!(
        "configure_startup={}",
        matches!(startup, Err(SapiError::AlreadyInitialized))
    ));
}

#[test]
fn the_startup_hook_installs_an_engine_hook_from_rust() {
    native::Registrations::new()
        .classes(&CLASSES)
        .configure(ripht_php_sapi::SapiConfig::new())
        .expect("classes before start");
    native::configure_startup(install_counting_compile)
        .expect("startup hook before start");
    assert!(matches!(
        native::configure_startup(install_counting_compile),
        Err(SapiError::AlreadyConfigured)
    ));
    assert_eq!(HOOK_CALLS.load(Ordering::Relaxed), 0, "nothing ran yet");

    Engine::start().expect("engine starts");
    assert_eq!(
        HOOK_CALLS.load(Ordering::Relaxed),
        1,
        "the hook ran once, during startup"
    );
    // SAFETY: phar set the pointer during startup, and nothing writes it again.
    let compiler = unsafe { phar_orig_compile_file };
    assert_eq!(
        compiler.map(|compiler| compiler as usize),
        Some(compile_file as *const () as usize),
        "without a compile transform, PHP's own compiler reads the files"
    );
    assert_eq!(COMPILES.load(Ordering::Relaxed), 0, "nothing compiled yet");
    assert_eq!(
        *SEEN_FROM_HOOK
            .lock()
            .expect("seen lock"),
        [
            "Ripht\\Hooked=true",
            "\\ArrayObject=true",
            "No\\Such=false",
            "engine_configure=true",
            "registrations_configure=true",
            "configure_startup=true",
        ],
        "the hook sees its own classes and finds the startup seams closed"
    );

    let script = php_script_path("native_startup_hook.php");
    let result = Engine::execute(
        CliRequest::new()
            .build(&script)
            .expect("request"),
    )
    .expect("script ran");
    let body = result.text();

    assert_eq!(
        body.trim(),
        r#"{"included":"included","class":true,"declared":true}"#,
        "{body}"
    );
    assert_eq!(
        COMPILES.load(Ordering::Relaxed),
        2,
        "the script and its include each went through the wrapper"
    );
    assert_eq!(HOOK_CALLS.load(Ordering::Relaxed), 1, "never again");
    assert!(matches!(
        native::configure_startup(install_counting_compile),
        Err(SapiError::AlreadyInitialized)
    ));
}
