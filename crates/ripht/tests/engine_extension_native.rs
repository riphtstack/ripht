#![cfg(feature = "native-functions")]

mod support;

use std::ffi::{CStr, c_void};

use ripht::PhpValue;
use ripht::advanced::execution::native::{ArgInfo, Function, NativeType, ReturnValue};
#[cfg(feature = "serve")]
use ripht::advanced::extension::HostControlExtension;
use ripht::advanced::extension::{native_functions, owned_native_functions, worker_fingerprint};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use support::{inspect, name, refusal_of, set_of};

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
    refusal_of(set_of([extension]))
}

fn base_then(other: Natives) -> ExtensionError {
    refusal_of(set_of([Natives::new(declaring("base"), &BASE), other]))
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
            if *capability == Capability::PhpNative && *reason == "the name is empty"
    ));
}

#[test]
fn refuses_a_name_php_could_not_declare() {
    let error = refusal(Natives::new(declaring("base"), &OPEN_NAMESPACE));

    assert!(matches!(
        &error,
        ExtensionError::InvalidRegistration { reason, .. }
            if *reason == "a namespace segment is empty (a leading, trailing, or doubled \\)"
    ));
}

#[test]
fn registers_a_namespaced_name() {
    let registered = ExtensionSet::default()
        .extension(Natives::new(declaring("base"), &NAMESPACED))
        .build()
        .expect("the natives register");

    assert_eq!(function_names(&registered), ["Cedar\\Cable\\measure"]);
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
fn a_php_registry_debug_names_its_extension() {
    let observed = inspect(declaring("alpha"));

    let debug = observed
        .php_debug
        .expect("the extension declared the native capability");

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
            "extension base made an invalid php_native registration: the name is empty",
        ),
    ];

    for (error, code, text) in table {
        assert_eq!(error.code(), code, "{error:?}");
        assert_eq!(error.to_string(), text, "{error:?}");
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

impl EngineExtension for Owned {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let captured = self.name.to_bytes().to_vec();

        // SAFETY: every table these tests pass is a static whose rows come
        // from `ArgInfo::return_type`.
        unsafe {
            registry.php()?.function(
                self.name,
                self.rows,
                self.num_args,
                PhpValue::Null,
                move |_| Ok(PhpValue::String(captured.clone())),
            )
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
        .extension(Natives::new(declaring("base"), &BASE))
        .extension(Owned::new(declaring("owned"), c"ext_owned"))
        .build()
        .expect("the natives register");

    assert_eq!(function_names(&registered), ["ext_base"]);
    assert_eq!(owned_names(&registered), ["ext_owned"]);
}

#[test]
fn a_closure_native_conflicts_with_a_static_name_ignoring_case() {
    let error = refusal_of(
        ExtensionSet::default()
            .extension(Natives::new(declaring("base"), &BASE))
            .extension(Owned::new(declaring("owned"), c"EXT_BASE")),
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

impl EngineExtension for Declared {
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

#[test]
fn an_empty_set_has_an_empty_fingerprint() {
    assert_eq!(fingerprint_of([]), "");
    assert_eq!(worker_fingerprint(&RegisteredExtensions::default()), "");
}

#[test]
fn the_fingerprint_lists_native_extensions_sorted_by_name_and_joined_with_semicolons() {
    let fingerprint = fingerprint_of([native("zeta", 2, 0, 1), native("alpha", 1, 2, 3)]);

    assert_eq!(fingerprint, "alpha@1.2.3;zeta@2.0.1");
}

#[test]
fn a_single_extension_has_no_separator() {
    assert_eq!(fingerprint_of([native("solo", 0, 3, 0)]), "solo@0.3.0");
}

#[test]
fn an_extension_that_declares_no_native_capability_is_not_listed() {
    let quiet = Declared(ExtensionDescriptor::new(
        name("quiet"),
        ExtensionVersion::new(1, 0, 0),
    ));

    assert_eq!(
        fingerprint_of([quiet, native("loud", 1, 0, 0)]),
        "loud@1.0.0"
    );
}

#[cfg(feature = "serve")]
#[test]
fn a_host_only_extension_never_changes_the_fingerprint() {
    let host_only = Declared(
        ExtensionDescriptor::new(name("routes"), ExtensionVersion::new(9, 9, 9))
            .declares(Capability::Host),
    );
    let both = Declared(
        ExtensionDescriptor::new(name("both"), ExtensionVersion::new(1, 0, 0))
            .declares(Capability::Host)
            .declares(Capability::PhpNative),
    );

    assert_eq!(fingerprint_of([host_only, both]), "both@1.0.0");
}

#[test]
fn entries_sort_by_name_not_by_their_rendered_text() {
    // `-` sorts before `@`, so comparing rendered entries would put `a-b`
    // first; by name `a` comes before `a-b`.
    let fingerprint = fingerprint_of([native("a-b", 1, 0, 0), native("a", 1, 0, 0)]);

    assert_eq!(fingerprint, "a@1.0.0;a-b@1.0.0");
}

#[test]
fn the_fingerprint_follows_name_order_not_dependency_order() {
    let app = Declared(
        ExtensionDescriptor::new(name("app"), ExtensionVersion::new(1, 0, 0))
            .declares(Capability::PhpNative)
            .requires(name("base"), ExtensionVersion::new(1, 0, 0)),
    );
    let registered = set_of([native("base", 1, 0, 0), app])
        .build()
        .expect("the extensions register");
    let registration_order: Vec<&str> = registered
        .descriptors()
        .iter()
        .map(|descriptor| descriptor.name().as_str())
        .collect();

    assert_eq!(registration_order, ["base", "app"]);
    assert_eq!(worker_fingerprint(&registered), "app@1.0.0;base@1.0.0");
}

#[test]
fn the_fingerprint_is_stable_across_insertion_order() {
    let forward = fingerprint_of([
        native("alpha", 1, 0, 0),
        native("beta", 1, 0, 0),
        native("gamma", 1, 0, 0),
    ]);
    let reverse = fingerprint_of([
        native("gamma", 1, 0, 0),
        native("beta", 1, 0, 0),
        native("alpha", 1, 0, 0),
    ]);

    assert_eq!(forward, "alpha@1.0.0;beta@1.0.0;gamma@1.0.0");
    assert_eq!(forward, reverse);
}

#[test]
fn a_version_change_changes_the_fingerprint() {
    let base = fingerprint_of([native("alpha", 1, 2, 3)]);

    for changed in [
        native("alpha", 2, 2, 3),
        native("alpha", 1, 3, 3),
        native("alpha", 1, 2, 4),
    ] {
        assert_ne!(fingerprint_of([changed]), base);
    }
}

#[cfg(feature = "serve")]
mod host_control {
    use super::*;

    const NAMES: [&str; 3] = [
        "ripht_host_status",
        "ripht_host_drain",
        "ripht_host_recycle_worker",
    ];

    static STATUS_LOOKALIKE: [Function; 1] = [function(c"RIPHT_HOST_status")];

    /// One function per host control name, spelled exactly as the host control
    /// spells it, in the same order as `NAMES`.
    static SAME_NAMES: [[Function; 1]; 3] = [
        [function(c"ripht_host_status")],
        [function(c"ripht_host_drain")],
        [function(c"ripht_host_recycle_worker")],
    ];

    fn host_control() -> RegisteredExtensions {
        ExtensionSet::default()
            .extension(HostControlExtension)
            .build()
            .expect("the host control extension registers")
    }

    #[test]
    fn registers_exactly_the_three_host_functions_in_order() {
        assert_eq!(function_names(&host_control()), NAMES);
    }

    #[test]
    fn every_function_takes_no_arguments() {
        let registered = host_control();

        for function in native_functions(&registered) {
            assert_eq!(function.required_num_args(), 0, "{:?}", function.name());
        }
    }

    #[test]
    fn its_fingerprint_names_it_and_its_version() {
        assert_eq!(
            worker_fingerprint(&host_control()),
            "ripht-host-control@1.0.0"
        );
    }

    #[test]
    fn declares_only_the_native_capability() {
        let registered = host_control();
        let [descriptor] = registered.descriptors() else {
            panic!("one extension registered");
        };

        assert_eq!(descriptor.name().as_str(), "ripht-host-control");
        assert_eq!(descriptor.version(), ExtensionVersion::new(1, 0, 0));
        assert_eq!(
            descriptor.capabilities().iter().collect::<Vec<_>>(),
            [Capability::PhpNative]
        );
    }

    #[test]
    fn is_not_registered_unless_the_consumer_adds_it() {
        let registered = ExtensionSet::default()
            .build()
            .expect("an empty set builds");

        assert!(native_functions(&registered).is_empty());
        assert_eq!(worker_fingerprint(&registered), "");
    }

    #[test]
    fn conflicts_with_an_extension_that_registers_one_of_its_names() {
        let error = ExtensionSet::default()
            .extension(HostControlExtension)
            .extension(Natives::new(declaring("zeta"), &STATUS_LOOKALIKE))
            .build()
            .expect_err("the colliding name is refused");

        assert_eq!(error.code(), "extension.registration_conflict");
        assert!(matches!(
            &error,
            ExtensionError::RegistrationConflict { extension, owner, capability, key, .. }
                if *extension == name("zeta")
                    && *owner == name("ripht-host-control")
                    && *capability == Capability::PhpNative
                    && key == "RIPHT_HOST_status"
        ));
    }

    #[test]
    fn an_extension_named_first_makes_the_host_control_the_one_refused() {
        let error = ExtensionSet::default()
            .extension(HostControlExtension)
            .extension(Natives::new(declaring("alpha"), &STATUS_LOOKALIKE))
            .build()
            .expect_err("the colliding name is refused");

        assert!(matches!(
            &error,
            ExtensionError::RegistrationConflict { extension, owner, .. }
                if *extension == name("ripht-host-control") && *owner == name("alpha")
        ));
    }

    #[test]
    fn each_host_function_name_is_refused_to_a_later_extension() {
        for (name_taken, functions) in NAMES.iter().zip(&SAME_NAMES) {
            let error = ExtensionSet::default()
                .extension(HostControlExtension)
                .extension(Natives::new(declaring("zeta"), functions))
                .build()
                .expect_err("the colliding name is refused");

            assert!(
                matches!(
                    &error,
                    ExtensionError::RegistrationConflict { extension, owner, capability, key, .. }
                        if *extension == name("zeta")
                            && *owner == name("ripht-host-control")
                            && *capability == Capability::PhpNative
                            && key == name_taken
                ),
                "{name_taken}: {error:?}"
            );
        }
    }

    #[test]
    fn each_host_function_name_is_refused_to_the_host_control_when_taken_first() {
        for (name_taken, functions) in NAMES.iter().zip(&SAME_NAMES) {
            let error = ExtensionSet::default()
                .extension(HostControlExtension)
                .extension(Natives::new(declaring("alpha"), functions))
                .build()
                .expect_err("the colliding name is refused");

            assert!(
                matches!(
                    &error,
                    ExtensionError::RegistrationConflict { extension, owner, capability, .. }
                        if *extension == name("ripht-host-control")
                            && *owner == name("alpha")
                            && *capability == Capability::PhpNative
                ),
                "{name_taken}: {error:?}"
            );
        }
    }

    #[test]
    fn the_fingerprint_lists_the_host_control_beside_another_native_and_skips_a_host_only_extension()
     {
        let routes = Declared(
            ExtensionDescriptor::new(name("routes"), ExtensionVersion::new(9, 9, 9))
                .declares(Capability::Host),
        );
        let registered = ExtensionSet::default()
            .extension(routes)
            .extension(HostControlExtension)
            .extension(native("zeta", 2, 0, 1))
            .build()
            .expect("the extensions register");

        assert_eq!(
            worker_fingerprint(&registered),
            "ripht-host-control@1.0.0;zeta@2.0.1"
        );
    }

    #[test]
    fn a_second_host_control_is_a_duplicate_name() {
        let error = ExtensionSet::default()
            .extension(HostControlExtension)
            .extension(HostControlExtension)
            .build()
            .expect_err("the duplicate is refused");

        assert_eq!(error.code(), "extension.duplicate_name");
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
        .function(ripht::NativeFunction::new("greeter_status", [], || {
            "ready".to_owned()
        })?)?;
    assert!(matches!(
        typed.get("/").send(),
        Err(ripht::Error::Native(ripht::NativeFunctionError::Engine(_)))
    ));
    assert_eq!(app.get("/").send()?.body(), b"ready");
    Ok(())
}
