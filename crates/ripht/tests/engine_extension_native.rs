#![cfg(feature = "native-functions")]

mod support;

use std::ffi::{CStr, c_void};
use std::sync::{Arc, OnceLock};

use ripht::advanced::execution::native::{ArgInfo, Function, NativeType, ReturnValue};
use ripht::advanced::extension::native_functions;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use support::name;

unsafe extern "C" fn never_called(_execute_data: *mut c_void, _return_value: *mut ReturnValue) {}

static ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Null, 0)];

/// Two names that differ only in a byte that is not UTF-8, so a lossy
/// conversion would map both to the same string.
const NOT_UTF8_ONE: &CStr = non_utf8_name(b"ext_\xC0\0");
const NOT_UTF8_TWO: &CStr = non_utf8_name(b"ext_\xC1\0");

const fn non_utf8_name(bytes: &'static [u8]) -> &'static CStr {
    match CStr::from_bytes_with_nul(bytes) {
        Ok(name) => name,
        Err(_) => panic!("the test name is nul-terminated with no interior nul"),
    }
}

const fn function(name: &'static CStr) -> Function {
    // SAFETY: the name and arginfo are immutable static data, and the handler
    // is never reached by these tests.
    unsafe { Function::new_unchecked(name.as_ptr(), never_called, ARGINFO.as_ptr().cast(), 0) }
}

static BASE: [Function; 1] = [function(c"ext_base")];
static APP: [Function; 2] = [function(c"ext_app_one"), function(c"ext_app_two")];
static MIXED_CASE: [Function; 1] = [function(c"EXT_Base")];
static RESERVED: [Function; 1] = [function(c"fastcgi_finish_request")];
static MIXED_CASE_RESERVED: [Function; 1] = [function(c"FastCGI_Finish_Request")];
static EMPTY: [Function; 1] = [function(c"")];
static REPEATED: [Function; 2] = [function(c"ext_twice"), function(c"EXT_TWICE")];
static NOT_UTF8: [Function; 2] = [function(NOT_UTF8_ONE), function(NOT_UTF8_TWO)];
static NOT_UTF8_SINGLE: [Function; 1] = [function(NOT_UTF8_ONE)];
static NEW_THEN_TAKEN: [Function; 2] = [function(c"ext_fresh"), function(c"ext_base")];

struct Natives {
    descriptor: ExtensionDescriptor,
    calls: Vec<&'static [Function]>,
    ignore_refusal: bool,
}

impl Natives {
    fn new(descriptor: ExtensionDescriptor, functions: &'static [Function]) -> Self {
        Self {
            descriptor,
            calls: vec![functions],
            ignore_refusal: false,
        }
    }

    /// Registers `functions` in a second call to the same handle.
    fn then(mut self, functions: &'static [Function]) -> Self {
        self.calls.push(functions);

        self
    }

    fn ignoring_refusal(mut self) -> Self {
        self.ignore_refusal = true;

        self
    }
}

impl EngineExtension for Natives {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        for functions in &self.calls {
            let outcome = registry.php()?.functions(functions);

            match (outcome, self.ignore_refusal) {
                (Err(_), true) => {}
                (outcome, _) => outcome?,
            }
        }

        Ok(())
    }
}

/// What one extension saw of its registry and native handle while it registered.
#[derive(Debug)]
struct Inspection {
    declared: Vec<Capability>,
    php_debug: String,
}

struct Inspector(Arc<OnceLock<Inspection>>);

impl EngineExtension for Inspector {
    fn descriptor(&self) -> ExtensionDescriptor {
        declaring("alpha")
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let declared = registry.declared().iter().collect();
        let php_debug = format!("{:?}", registry.php()?);

        self.0
            .set(Inspection {
                declared,
                php_debug,
            })
            .expect("the extension registers once");

        Ok(())
    }
}

fn declaring(text: &str) -> ExtensionDescriptor {
    ExtensionDescriptor::new(name(text), ExtensionVersion::new(1, 0, 0))
        .declares(Capability::PhpNative)
}

fn function_names(registered: &RegisteredExtensions) -> Vec<&'static str> {
    native_functions(registered)
        .iter()
        .map(|function| {
            function
                .name()
                .expect("registered functions are named")
                .to_str()
                .expect("test names are UTF-8")
        })
        .collect()
}

fn refusal(extension: Natives) -> ExtensionError {
    ExtensionSet::default()
        .extension(extension)
        .build()
        .expect_err("the natives are refused")
}

fn base_then(other: Natives) -> ExtensionError {
    ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &BASE))
        .extension(other)
        .build()
        .expect_err("the natives are refused")
}

#[test]
fn registered_extensions_can_be_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<RegisteredExtensions>();
}

#[test]
fn an_empty_set_offers_no_functions() {
    let registered = ExtensionSet::default()
        .build()
        .expect("an empty set builds");

    assert!(native_functions(&registered).is_empty());
}

#[test]
fn a_default_registered_set_offers_no_functions() {
    assert!(native_functions(&RegisteredExtensions::default()).is_empty());
}

#[test]
fn functions_follow_registration_order() {
    let app = declaring("app").requires(name("base"), ExtensionVersion::new(1, 0, 0));
    let registered = ExtensionSet::default()
        .extension(Natives::new(app, &APP))
        .extension(Natives::new(declaring("base"), &BASE))
        .build()
        .expect("the natives register");

    assert_eq!(
        function_names(&registered),
        ["ext_base", "ext_app_one", "ext_app_two"]
    );
}

#[test]
fn the_process_lifetime_slice_is_created_once() {
    let registered = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &BASE))
        .build()
        .expect("the natives register");

    assert!(std::ptr::eq(
        native_functions(&registered),
        native_functions(&registered)
    ));
}

#[test]
fn refuses_a_name_another_extension_owns_ignoring_case() {
    let error = base_then(Natives::new(declaring("other"), &MIXED_CASE));

    assert_eq!(error.code(), "extension.registration_conflict");
    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, capability, key, .. }
            if *extension == name("other")
                && *owner == name("base")
                && *capability == Capability::PhpNative
                && key == "EXT_Base"
    ));
}

#[test]
fn a_native_conflict_names_the_php_native_capability() {
    let error = base_then(Natives::new(declaring("other"), &MIXED_CASE));

    assert_eq!(
        error.to_string(),
        "extension other cannot register \"EXT_Base\" in php_native: base already did"
    );
}

#[test]
fn refuses_a_name_this_extension_registered_in_an_earlier_call() {
    let error = refusal(Natives::new(declaring("twice"), &BASE).then(&MIXED_CASE));

    assert_eq!(error.code(), "extension.registration_conflict");
    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, key, .. }
            if *extension == name("twice") && *owner == name("twice") && key == "EXT_Base"
    ));
}

#[test]
fn refuses_the_same_name_registered_twice_by_one_extension() {
    let error = refusal(Natives::new(declaring("twice"), &BASE).then(&BASE));

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, key, .. }
            if *extension == name("twice") && *owner == name("twice") && key == "ext_base"
    ));
}

#[test]
fn refuses_a_name_reserved_by_ripht() {
    let error = refusal(Natives::new(declaring("base"), &RESERVED));

    assert_eq!(error.code(), "extension.invalid_registration");
    assert!(matches!(
        &error,
        ExtensionError::InvalidRegistration { extension, capability, reason, .. }
            if *extension == name("base")
                && *capability == Capability::PhpNative
                && *reason == "a function name is reserved by Ripht"
    ));
}

#[test]
fn refuses_a_reserved_name_ignoring_case() {
    let error = refusal(Natives::new(declaring("base"), &MIXED_CASE_RESERVED));

    assert_eq!(
        error.to_string(),
        "extension base made an invalid php_native registration: a function name is reserved by Ripht"
    );
}

#[test]
fn refuses_an_empty_name() {
    let error = refusal(Natives::new(declaring("base"), &EMPTY));

    assert_eq!(error.code(), "extension.invalid_registration");
    assert!(matches!(
        &error,
        ExtensionError::InvalidRegistration { capability, reason, .. }
            if *capability == Capability::PhpNative && *reason == "a function name is empty"
    ));
}

#[test]
fn names_that_differ_only_in_a_non_utf8_byte_do_not_conflict() {
    let registered = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &NOT_UTF8))
        .build()
        .expect("the natives register");

    let names: Vec<&[u8]> = native_functions(&registered)
        .iter()
        .map(|function| {
            function
                .name()
                .expect("registered functions are named")
                .to_bytes()
        })
        .collect();

    assert_eq!(names, [b"ext_\xC0".as_slice(), b"ext_\xC1".as_slice()]);
}

#[test]
fn a_non_utf8_name_conflicts_with_itself_across_extensions() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("first"), &NOT_UTF8_SINGLE))
        .extension(Natives::new(declaring("second"), &NOT_UTF8_SINGLE))
        .build()
        .expect_err("the natives are refused");

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, key, .. }
            if *extension == name("second")
                && *owner == name("first")
                && key == "ext_\u{fffd}"
    ));
}

#[test]
fn refuses_a_name_repeated_within_one_registration() {
    let error = refusal(Natives::new(declaring("base"), &REPEATED));

    assert_eq!(error.code(), "extension.invalid_registration");
    assert!(matches!(
        &error,
        ExtensionError::InvalidRegistration { capability, reason, .. }
            if *capability == Capability::PhpNative
                && *reason == "a function name repeats within one registration"
    ));
}

#[test]
fn a_repeated_name_is_invalid_and_not_a_conflict() {
    let error = refusal(Natives::new(declaring("base"), &REPEATED));

    assert!(!matches!(
        error,
        ExtensionError::RegistrationConflict { .. }
    ));
}

#[test]
fn a_refused_call_adds_none_of_its_functions() {
    let registered = ExtensionSet::default()
        .extension(Natives::new(declaring("bad"), &REPEATED).ignoring_refusal())
        .extension(Natives::new(declaring("good"), &BASE))
        .build()
        .expect("the natives register");

    assert_eq!(function_names(&registered), ["ext_base"]);
}

#[test]
fn a_call_refused_for_a_conflict_adds_none_of_its_functions() {
    let registered = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &BASE))
        .extension(Natives::new(declaring("other"), &NEW_THEN_TAKEN).ignoring_refusal())
        .build()
        .expect("the natives register");

    assert_eq!(function_names(&registered), ["ext_base"]);
}

#[test]
fn a_registry_lists_the_capabilities_the_extension_declared() {
    let seen = Arc::new(OnceLock::new());

    ExtensionSet::default()
        .extension(Inspector(Arc::clone(&seen)))
        .build()
        .expect("the set builds");

    assert_eq!(
        seen.get().expect("the extension registered").declared,
        [Capability::PhpNative]
    );
}

#[test]
fn a_php_registry_debug_names_its_extension() {
    let seen = Arc::new(OnceLock::new());

    ExtensionSet::default()
        .extension(Inspector(Arc::clone(&seen)))
        .build()
        .expect("the set builds");

    let debug = &seen.get().expect("the extension registered").php_debug;

    assert!(debug.starts_with("PhpRegistry"), "{debug}");
    assert!(debug.contains("alpha"), "{debug}");
}

#[test]
fn refuses_natives_from_an_extension_that_did_not_declare_them() {
    let undeclared = ExtensionDescriptor::new(name("quiet"), ExtensionVersion::new(1, 0, 0));

    let error = refusal(Natives::new(undeclared, &BASE));

    assert_eq!(error.code(), "extension.undeclared_capability");
    assert!(matches!(
        &error,
        ExtensionError::UndeclaredCapability { extension, capability, .. }
            if *extension == name("quiet") && *capability == Capability::PhpNative
    ));
}

#[test]
fn every_native_error_displays_its_text() {
    let undeclared = ExtensionDescriptor::new(name("quiet"), ExtensionVersion::new(1, 0, 0));
    let table = [
        (
            refusal(Natives::new(undeclared, &BASE)),
            "extension.undeclared_capability",
            "extension quiet used the php_native capability without declaring it",
        ),
        (
            base_then(Natives::new(declaring("other"), &MIXED_CASE)),
            "extension.registration_conflict",
            r#"extension other cannot register "EXT_Base" in php_native: base already did"#,
        ),
        (
            refusal(Natives::new(declaring("base"), &EMPTY)),
            "extension.invalid_registration",
            "extension base made an invalid php_native registration: a function name is empty",
        ),
    ];

    for (error, code, text) in table {
        assert_eq!(error.code(), code, "{error:?}");
        assert_eq!(error.to_string(), text, "{error:?}");
    }
}
