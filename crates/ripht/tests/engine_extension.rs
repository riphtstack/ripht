#![cfg(feature = "extension")]

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, REGISTRY_API, RegisteredExtensions,
};

struct Probe {
    descriptor: ExtensionDescriptor,
    registered: Arc<AtomicUsize>,
    reject: bool,
}

impl Probe {
    fn new(descriptor: ExtensionDescriptor) -> Self {
        Self {
            descriptor,
            registered: Arc::new(AtomicUsize::new(0)),
            reject: false,
        }
    }

    fn counting(mut self, counter: &Arc<AtomicUsize>) -> Self {
        self.registered = Arc::clone(counter);

        self
    }

    fn rejecting(mut self) -> Self {
        self.reject = true;

        self
    }
}

impl EngineExtension for Probe {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        self.registered.fetch_add(1, Ordering::SeqCst);

        if self.reject {
            return Err(ExtensionError::rejected("not today"));
        }

        Ok(())
    }
}

fn name(text: &str) -> ExtensionName {
    ExtensionName::new(text).expect("test names are valid")
}

fn descriptor(text: &str, major: u32) -> ExtensionDescriptor {
    ExtensionDescriptor::new(name(text), ExtensionVersion::new(major, 0, 0))
}

fn build(
    descriptors: impl IntoIterator<Item = ExtensionDescriptor>,
) -> Result<RegisteredExtensions, ExtensionError> {
    descriptors
        .into_iter()
        .fold(ExtensionSet::default(), |set, descriptor| {
            set.extension(Probe::new(descriptor))
        })
        .build()
}

fn names(registered: &RegisteredExtensions) -> Vec<&str> {
    registered
        .descriptors()
        .iter()
        .map(|descriptor| descriptor.name().as_str())
        .collect()
}

#[test]
fn empty_set_registers_nothing() {
    let registered = ExtensionSet::default().build().unwrap();

    assert!(registered.is_empty());
}

#[test]
fn registers_dependencies_first_then_by_name() {
    let alpha = descriptor("alpha", 1).requires(name("gamma"), ExtensionVersion::new(1, 0, 0));
    let beta = descriptor("beta", 1);
    let gamma = descriptor("gamma", 1);

    let forward = build([alpha.clone(), beta.clone(), gamma.clone()]).unwrap();
    let reverse = build([gamma, beta, alpha]).unwrap();

    assert_eq!(names(&forward), ["beta", "gamma", "alpha"]);
    assert_eq!(names(&reverse), names(&forward));
}

#[test]
fn refuses_duplicate_names() {
    let error = build([descriptor("alpha", 1), descriptor("alpha", 2)]).unwrap_err();

    assert_eq!(error.code(), "extension.duplicate_name");
    assert!(
        matches!(error, ExtensionError::DuplicateName { extension } if extension == name("alpha"))
    );
}

#[test]
fn refuses_an_incompatible_registry_api() {
    let error =
        build([descriptor("alpha", 1).targeting_registry_api(REGISTRY_API + 1)]).unwrap_err();

    assert_eq!(error.code(), "extension.incompatible_registry_api");
    assert!(matches!(
        error,
        ExtensionError::IncompatibleRegistryApi { declared, supported, .. }
            if declared == REGISTRY_API + 1 && supported == REGISTRY_API
    ));
}

#[test]
fn refuses_a_missing_dependency() {
    let alpha = descriptor("alpha", 1).requires(name("missing"), ExtensionVersion::new(1, 0, 0));

    let error = build([alpha]).unwrap_err();

    assert_eq!(error.code(), "extension.missing_dependency");
    assert!(
        matches!(error, ExtensionError::MissingDependency { requires, .. } if requires == name("missing"))
    );
}

#[test]
fn refuses_a_dependency_below_its_minimum() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 2, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, 1, 0));

    let error = build([alpha, beta]).unwrap_err();

    assert_eq!(error.code(), "extension.incompatible_dependency");
}

#[test]
fn refuses_a_dependency_with_another_major_version() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 0, 0));
    let beta = descriptor("beta", 2);

    let error = build([alpha, beta]).unwrap_err();

    assert_eq!(error.code(), "extension.incompatible_dependency");
}

#[test]
fn accepts_a_newer_compatible_dependency() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 2, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, 3, 0));

    let registered = build([alpha, beta]).unwrap();

    assert_eq!(names(&registered), ["beta", "alpha"]);
}

#[test]
fn refuses_a_dependency_cycle_and_names_it() {
    let one = ExtensionVersion::new(1, 0, 0);
    let alpha = descriptor("alpha", 1).requires(name("beta"), one);
    let beta = descriptor("beta", 1).requires(name("alpha"), one);
    let gamma = descriptor("gamma", 1);

    let error = build([alpha, beta, gamma]).unwrap_err();

    assert_eq!(error.code(), "extension.dependency_cycle");
    assert_eq!(
        error.to_string(),
        "extension dependency cycle: alpha -> beta -> alpha"
    );
}

#[test]
fn refuses_an_extension_that_requires_itself() {
    let alpha = descriptor("alpha", 1).requires(name("alpha"), ExtensionVersion::new(1, 0, 0));

    let error = build([alpha]).unwrap_err();

    assert_eq!(
        error.to_string(),
        "extension dependency cycle: alpha -> alpha"
    );
}

#[test]
fn refuses_reserved_capabilities() {
    for capability in [Capability::Commands, Capability::Build] {
        let error = build([descriptor("alpha", 1).declares(capability)]).unwrap_err();

        assert_eq!(error.code(), "extension.unsupported_capability");
    }
}

#[cfg(not(feature = "serve"))]
#[test]
fn refuses_the_host_capability_when_serve_is_not_compiled() {
    let error = build([descriptor("alpha", 1).declares(Capability::Host)]).unwrap_err();

    assert_eq!(error.code(), "extension.capability_not_compiled");
}

#[cfg(not(feature = "native-functions"))]
#[test]
fn refuses_php_natives_when_native_functions_are_not_compiled() {
    let error = build([descriptor("alpha", 1).declares(Capability::PhpNative)]).unwrap_err();

    assert_eq!(error.code(), "extension.capability_not_compiled");
}

#[test]
fn a_failed_validation_registers_nothing() {
    let registered = Arc::new(AtomicUsize::new(0));
    let duplicate = ExtensionSet::default()
        .extension(Probe::new(descriptor("alpha", 1)).counting(&registered))
        .extension(Probe::new(descriptor("alpha", 1)).counting(&registered))
        .extension(Probe::new(descriptor("beta", 1)).counting(&registered));

    assert!(duplicate.build().is_err());
    assert_eq!(registered.load(Ordering::SeqCst), 0);
}

#[test]
fn a_rejected_registration_names_the_extension_and_keeps_its_reason() {
    let set = ExtensionSet::default().extension(Probe::new(descriptor("alpha", 1)).rejecting());

    let error = set.build().unwrap_err();

    assert_eq!(error.code(), "extension.registration_failed");
    assert_eq!(
        error.to_string(),
        "extension alpha failed to register: extension refused to register: not today"
    );
    assert_eq!(
        error.source().map(ToString::to_string).as_deref(),
        Some("extension refused to register: not today")
    );
}

#[test]
fn names_follow_one_rule() {
    let invalid = [
        "",
        "Upper",
        "1lead",
        "has space",
        "dot.ted",
        &"a".repeat(65),
    ];

    for text in invalid {
        let error = ExtensionName::new(text).unwrap_err();

        assert_eq!(error.code(), "extension.invalid_name", "{text:?}");
    }

    for text in ["tracing", "my-ext_2", &"a".repeat(64)] {
        assert!(ExtensionName::new(text).is_ok(), "{text:?}");
    }
}

#[test]
fn a_version_satisfies_a_minimum_within_one_major() {
    let minimum = ExtensionVersion::new(1, 2, 3);

    assert!(ExtensionVersion::new(1, 2, 3).satisfies(minimum));
    assert!(ExtensionVersion::new(1, 9, 0).satisfies(minimum));
    assert!(!ExtensionVersion::new(1, 2, 2).satisfies(minimum));
    assert!(!ExtensionVersion::new(2, 0, 0).satisfies(minimum));
    assert!(!ExtensionVersion::new(0, 9, 9).satisfies(minimum));
}
