#![cfg(feature = "native-functions")]

use std::ffi::{CStr, c_void};

use ripht::advanced::execution::native::{ArgInfo, Function, NativeType, ReturnValue};
use ripht::advanced::extension::native_functions;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};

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
static UNNAMED: [Function; 1] = [
    // SAFETY: a null name breaks `new_unchecked`'s precondition on purpose.
    // The registry checks `Function::name()` for null and refuses the entry
    // before anything dereferences the pointer, and PHP never sees it.
    unsafe { Function::new_unchecked(std::ptr::null(), never_called, ARGINFO.as_ptr().cast(), 0) },
];

struct Natives {
    descriptor: ExtensionDescriptor,
    functions: &'static [Function],
    ignore_refusal: bool,
}

impl Natives {
    fn new(descriptor: ExtensionDescriptor, functions: &'static [Function]) -> Self {
        Self {
            descriptor,
            functions,
            ignore_refusal: false,
        }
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
        let outcome = registry.php()?.functions(self.functions);

        match (outcome, self.ignore_refusal) {
            (Err(_), true) => Ok(()),
            (outcome, _) => outcome,
        }
    }
}

fn name(text: &str) -> ExtensionName {
    ExtensionName::new(text).expect("test names are valid")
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

#[test]
fn registered_extensions_can_be_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<RegisteredExtensions>();
}

#[test]
fn an_empty_set_offers_no_functions() {
    let registered = ExtensionSet::default().build().unwrap();

    assert!(native_functions(&registered).is_empty());
}

#[test]
fn functions_follow_registration_order() {
    let app = declaring("app").requires(name("base"), ExtensionVersion::new(1, 0, 0));
    let registered = ExtensionSet::default()
        .extension(Natives::new(app, &APP))
        .extension(Natives::new(declaring("base"), &BASE))
        .build()
        .unwrap();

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
        .unwrap();

    assert!(std::ptr::eq(
        native_functions(&registered),
        native_functions(&registered)
    ));
}

#[test]
fn refuses_a_name_another_extension_owns_ignoring_case() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &BASE))
        .extension(Natives::new(declaring("other"), &MIXED_CASE))
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.registration_conflict");
    assert_eq!(
        error.to_string(),
        "extension other cannot register \"EXT_Base\" in php_native: base already did"
    );
}

#[test]
fn refuses_a_name_this_extension_registered_in_an_earlier_call() {
    struct Twice;

    impl EngineExtension for Twice {
        fn descriptor(&self) -> ExtensionDescriptor {
            declaring("twice")
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            registry.php()?.functions(&BASE)?;

            registry.php()?.functions(&MIXED_CASE)
        }
    }

    let error = ExtensionSet::default()
        .extension(Twice)
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.registration_conflict");
}

#[test]
fn refuses_a_name_reserved_by_ripht() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &RESERVED))
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.invalid_registration");
}

#[test]
fn refuses_a_reserved_name_ignoring_case() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &MIXED_CASE_RESERVED))
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.invalid_registration");
    assert_eq!(
        error.to_string(),
        "extension base made an invalid php_native registration: a function name is reserved by Ripht"
    );
}

#[test]
fn refuses_an_empty_name() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &EMPTY))
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.invalid_registration");
}

#[test]
fn names_that_differ_only_in_a_non_utf8_byte_do_not_conflict() {
    let registered = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &NOT_UTF8))
        .build()
        .unwrap();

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
fn refuses_a_name_repeated_within_one_registration() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &REPEATED))
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.invalid_registration");
}

#[test]
fn refuses_a_function_without_a_name() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &UNNAMED))
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.invalid_registration");
}

#[test]
fn a_refused_call_adds_none_of_its_functions() {
    let registered = ExtensionSet::default()
        .extension(Natives::new(declaring("bad"), &REPEATED).ignoring_refusal())
        .extension(Natives::new(declaring("good"), &BASE))
        .build()
        .unwrap();

    assert_eq!(function_names(&registered), ["ext_base"]);
}

#[test]
fn refuses_natives_from_an_extension_that_did_not_declare_them() {
    let undeclared = ExtensionDescriptor::new(name("quiet"), ExtensionVersion::new(1, 0, 0));
    let error = ExtensionSet::default()
        .extension(Natives::new(undeclared, &BASE))
        .build()
        .unwrap_err();

    assert_eq!(error.code(), "extension.undeclared_capability");
}
