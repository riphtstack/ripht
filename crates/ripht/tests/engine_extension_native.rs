#![cfg(feature = "native-functions")]

use std::ffi::{CStr, c_void};

use ripht::advanced::execution::native::{ArgInfo, Function, NativeType, ReturnValue};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};

unsafe extern "C" fn never_called(_execute_data: *mut c_void, _return_value: *mut ReturnValue) {}

static ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Null, 0)];

const fn function(name: &'static CStr) -> Function {
    // SAFETY: the name and arginfo are immutable static data, and the handler
    // is never reached by these tests.
    unsafe { Function::new_unchecked(name.as_ptr(), never_called, ARGINFO.as_ptr().cast(), 0) }
}

static BASE: [Function; 1] = [function(c"ext_base")];
static APP: [Function; 2] = [function(c"ext_app_one"), function(c"ext_app_two")];
static MIXED_CASE: [Function; 1] = [function(c"EXT_Base")];
static RESERVED: [Function; 1] = [function(c"fastcgi_finish_request")];
static REPEATED: [Function; 2] = [function(c"ext_twice"), function(c"EXT_TWICE")];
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
    registered
        .native_functions()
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

fn inner_code(error: &ExtensionError) -> &'static str {
    match error {
        ExtensionError::Registration { error, .. } => error.code(),
        other => other.code(),
    }
}

#[test]
fn registered_extensions_can_be_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<RegisteredExtensions>();
}

#[test]
fn an_empty_set_offers_no_functions() {
    let registered = ExtensionSet::default().build().unwrap();

    assert!(registered.native_functions().is_empty());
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
        registered.native_functions(),
        registered.native_functions()
    ));
}

#[test]
fn refuses_a_name_another_extension_owns_ignoring_case() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &BASE))
        .extension(Natives::new(declaring("other"), &MIXED_CASE))
        .build()
        .unwrap_err();

    assert_eq!(inner_code(&error), "extension.registration_conflict");
}

#[test]
fn refuses_a_name_reserved_by_ripht() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &RESERVED))
        .build()
        .unwrap_err();

    assert_eq!(inner_code(&error), "extension.invalid_registration");
}

#[test]
fn refuses_a_name_repeated_within_one_registration() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &REPEATED))
        .build()
        .unwrap_err();

    assert_eq!(inner_code(&error), "extension.invalid_registration");
}

#[test]
fn refuses_a_function_without_a_name() {
    let error = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &UNNAMED))
        .build()
        .unwrap_err();

    assert_eq!(inner_code(&error), "extension.invalid_registration");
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

    assert_eq!(inner_code(&error), "extension.undeclared_capability");
}
