#![cfg(feature = "native")]

mod support;

use std::ffi::{CStr, c_void};

use ripht::PhpValue;
use ripht::advanced::execution::native::{ArgInfo, Function, NativeType, ReturnValue};
#[cfg(feature = "serve")]
use ripht::advanced::extension::HostControlExtension;
use ripht::advanced::extension::{native_functions, owned_native_functions, worker_fingerprint};
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionRegistry, ExtensionSet,
    ExtensionVersion, RegisteredExtensions,
};
use support::{name, refusal_of, set_of};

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
static MIXED_CASE_RESERVED: [Function; 1] = [function(c"FastCGI_Finish_Request")];
static EMPTY: [Function; 1] = [function(c"")];
static OPEN_NAMESPACE: [Function; 1] = [function(c"Foo\\")];
static NAMESPACED: [Function; 1] = [function(c"Cedar\\Cable\\measure")];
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

impl Extension for Natives {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        for functions in &self.calls {
            let outcome = registry.php()?.register_functions(functions);

            match (outcome, self.ignore_refusal) {
                (Err(_), true) => {}
                (outcome, _) => outcome?,
            }
        }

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

#[test]
fn functions_follow_registration_order() {
    let app = declaring("app").requires(name("base"), ExtensionVersion::new(1, 0, 0));
    let registered = ExtensionSet::default()
        .add(Natives::new(app, &APP))
        .add(Natives::new(declaring("base"), &BASE))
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
        .add(Natives::new(declaring("base"), &BASE))
        .build()
        .expect("the natives register");

    assert!(std::ptr::eq(
        native_functions(&registered),
        native_functions(&registered)
    ));
}

#[test]
fn a_function_name_php_cannot_have_is_refused() {
    let base = || Natives::new(declaring("base"), &BASE);
    let undeclared = ExtensionDescriptor::new(name("quiet"), ExtensionVersion::new(1, 0, 0));

    for (extensions, code, text) in [
        (
            vec![base(), Natives::new(declaring("other"), &MIXED_CASE)],
            "extension_registration_conflict",
            r#"extension other cannot register "EXT_Base" in php_native: base already did"#,
        ),
        (
            vec![base().then(&MIXED_CASE)],
            "extension_registration_conflict",
            r#"extension base cannot register "EXT_Base" in php_native: base already did"#,
        ),
        (
            vec![Natives::new(declaring("base"), &REPEATED)],
            "extension_invalid_registration",
            r#"extension base cannot register "EXT_TWICE" in php_native: a function name repeats within one registration"#,
        ),
        (
            vec![Natives::new(declaring("base"), &MIXED_CASE_RESERVED)],
            "extension_invalid_registration",
            r#"extension base cannot register "FastCGI_Finish_Request" in php_native: a function name is reserved by Ripht"#,
        ),
        (
            vec![Natives::new(declaring("base"), &EMPTY)],
            "extension_invalid_registration",
            r#"extension base cannot register "" in php_native: the name is empty"#,
        ),
        (
            vec![Natives::new(declaring("base"), &OPEN_NAMESPACE)],
            "extension_invalid_registration",
            r#"extension base cannot register "Foo\\" in php_native: a namespace segment is empty (a leading, trailing, or doubled \)"#,
        ),
        (
            vec![Natives::new(undeclared, &BASE)],
            "extension_undeclared_capability",
            "extension quiet used the php_native capability without declaring it",
        ),
    ] {
        let error = refusal_of(set_of(extensions));

        assert_eq!((error.code(), error.to_string().as_str()), (code, text));
    }
}

#[test]
fn registers_a_namespaced_name() {
    let registered = ExtensionSet::default()
        .add(Natives::new(declaring("base"), &NAMESPACED))
        .build()
        .expect("the natives register");

    assert_eq!(function_names(&registered), ["Cedar\\Cable\\measure"]);
}

#[test]
fn names_that_differ_only_in_a_non_utf8_byte_do_not_conflict() {
    let registered = ExtensionSet::default()
        .add(Natives::new(declaring("base"), &NOT_UTF8))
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
        .add(Natives::new(declaring("first"), &NOT_UTF8_SINGLE))
        .add(Natives::new(declaring("second"), &NOT_UTF8_SINGLE))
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
fn a_refused_call_adds_none_of_its_functions() {
    for refused in [&REPEATED, &NEW_THEN_TAKEN] {
        let registered = ExtensionSet::default()
            .add(Natives::new(declaring("base"), &BASE))
            .add(Natives::new(declaring("other"), refused).ignoring_refusal())
            .build()
            .expect("the natives register");

        assert_eq!(function_names(&registered), ["ext_base"]);
    }
}

/// Registers one closure native named `name` with arginfo `rows` and
/// `num_args` parameters.
struct Owned {
    descriptor: ExtensionDescriptor,
    name: &'static CStr,
    rows: &'static [ArgInfo],
    num_args: u32,
}

impl Owned {
    fn new(descriptor: ExtensionDescriptor, name: &'static CStr) -> Self {
        Self {
            descriptor,
            name,
            rows: &ARGINFO,
            num_args: 0,
        }
    }
}

impl Extension for Owned {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let captured = self.name.to_bytes().to_vec();

        // SAFETY: every table these tests pass is a static whose rows come
        // from `ArgInfo::return_type`.
        unsafe {
            registry
                .php()?
                .register_function(self.name, self.rows, self.num_args, move |_| {
                    Ok(PhpValue::String(captured.clone()))
                })
        }
    }
}

fn owned_names(registered: &RegisteredExtensions) -> Vec<String> {
    owned_native_functions(registered)
        .iter()
        .map(|function| function.name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn closure_natives_are_kept_apart_from_static_tables() {
    let registered = ExtensionSet::default()
        .add(Natives::new(declaring("base"), &BASE))
        .add(Owned::new(declaring("owned"), c"ext_owned"))
        .build()
        .expect("the natives register");

    assert_eq!(function_names(&registered), ["ext_base"]);
    assert_eq!(owned_names(&registered), ["ext_owned"]);
}

#[test]
fn a_closure_native_conflicts_with_a_static_name_ignoring_case() {
    let error = refusal_of(
        ExtensionSet::default()
            .add(Natives::new(declaring("base"), &BASE))
            .add(Owned::new(declaring("owned"), c"EXT_BASE")),
    );

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, key, .. }
            if *extension == name("owned") && *owner == name("base") && key == "EXT_BASE"
    ));
}

#[test]
fn a_closure_native_refuses_reserved_and_empty_names() {
    for (function, reason) in [
        (
            c"FastCGI_Finish_Request",
            "a function name is reserved by Ripht",
        ),
        (c"", "the name is empty"),
    ] {
        let error = refusal_of(set_of([Owned::new(declaring("owned"), function)]));

        assert!(
            matches!(
                &error,
                ExtensionError::InvalidRegistration { reason: given, .. } if *given == reason
            ),
            "{error:?}"
        );
    }
}

#[test]
fn a_closure_native_refuses_arginfo_shorter_than_its_arguments() {
    static NO_ROWS: [ArgInfo; 0] = [];

    for (rows, num_args, reason) in [
        (&NO_ROWS[..], 0, "arg_info has no return-type row"),
        (
            &ARGINFO[..],
            1,
            "num_args exceeds the parameter rows arg_info holds",
        ),
    ] {
        let extension = Owned {
            rows,
            num_args,
            ..Owned::new(declaring("owned"), c"ext_owned")
        };
        let error = refusal_of(set_of([extension]));

        assert!(
            matches!(
                &error,
                ExtensionError::InvalidRegistration { reason: given, .. } if *given == reason
            ),
            "{error:?}"
        );
    }
}

/// Declares capabilities and registers nothing.
struct Declared(ExtensionDescriptor);

impl Extension for Declared {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.0.clone()
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        Ok(())
    }
}

fn native(text: &str, major: u32, minor: u32, patch: u32) -> Declared {
    Declared(
        ExtensionDescriptor::new(name(text), ExtensionVersion::new(major, minor, patch))
            .declares(Capability::PhpNative),
    )
}

fn fingerprint_of(extensions: impl IntoIterator<Item = Declared>) -> String {
    let registered = set_of(extensions).build().expect("the extensions register");

    worker_fingerprint(&registered)
}

/// `-` sorts before `@`, so sorting the entries as text would put `a-b` first.
#[test]
fn the_fingerprint_lists_the_native_extensions_by_name() {
    let version = ExtensionVersion::new(9, 9, 9);
    let quiet = || Declared(ExtensionDescriptor::new(name("quiet"), version));
    let needs_b = Declared(
        ExtensionDescriptor::new(name("a"), ExtensionVersion::new(1, 2, 3))
            .declares(Capability::PhpNative)
            .requires(name("a-b"), ExtensionVersion::new(2, 0, 1)),
    );

    assert_eq!(fingerprint_of([quiet()]), "");
    assert_eq!(
        fingerprint_of([native("a-b", 2, 0, 1), quiet(), needs_b]),
        "a@1.2.3;a-b@2.0.1"
    );
}

#[cfg(feature = "serve")]
mod host_control {
    use super::*;

    const NAMES: [&str; 3] = [
        "ripht_host_status",
        "ripht_host_drain",
        "ripht_host_recycle_worker",
    ];

    static SAME_NAMES: [[Function; 1]; 3] = [
        [function(c"RIPHT_HOST_status")],
        [function(c"ripht_host_drain")],
        [function(c"ripht_host_recycle_worker")],
    ];

    #[test]
    fn registers_three_functions_and_joins_the_fingerprint() {
        let routes = ExtensionDescriptor::new(name("routes"), ExtensionVersion::new(9, 9, 9))
            .declares(Capability::Host);
        let registered = ExtensionSet::default()
            .add(Declared(routes))
            .add(HostControlExtension)
            .add(native("zeta", 2, 0, 1))
            .build()
            .expect("the extensions register");

        assert_eq!(owned_names(&registered), NAMES);
        assert_eq!(
            worker_fingerprint(&registered),
            "ripht-host-control@1.0.0;zeta@2.0.1"
        );
    }

    /// Extensions register in the order of their names, and the second one to
    /// take a name is refused.
    #[test]
    fn its_function_names_are_taken_whichever_extension_registers_first() {
        for (other, refused, owner) in [
            ("alpha", "ripht-host-control", "alpha"),
            ("zeta", "zeta", "ripht-host-control"),
        ] {
            for functions in &SAME_NAMES {
                let error = refusal_of(
                    ExtensionSet::default()
                        .add(HostControlExtension)
                        .add(Natives::new(declaring(other), functions)),
                );

                assert!(
                    matches!(
                        &error,
                        ExtensionError::RegistrationConflict { extension, owner: first, .. }
                            if *extension == name(refused) && *first == name(owner)
                    ),
                    "{error:?}"
                );
            }
        }
    }
}

#[cfg(feature = "app")]
#[test]
fn a_failed_typed_registration_leaves_plain_apps_usable() -> Result<(), Box<dyn std::error::Error>>
{
    let project = tempfile::tempdir()?;
    std::fs::write(project.path().join("composer.json"), "{}")?;
    std::fs::create_dir(project.path().join("public"))?;
    std::fs::write(
        project.path().join("public/index.php"),
        "<?php echo 'ready';",
    )?;
    let app = ripht::App::discover(project.path())?;
    ripht::Engine::start()?;

    let typed = app
        .clone()
        .function(ripht::PhpFunction::new("greeter_status", [], || {
            "ready".to_owned()
        })?)?;
    assert!(matches!(
        typed.get("/").send(),
        Err(ripht::Error::Native(ripht::PhpNativeError::Engine(_)))
    ));
    assert_eq!(app.get("/").send()?.body(), b"ready");
    Ok(())
}
