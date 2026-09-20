#![cfg(feature = "extension")]

use std::collections::hash_map::DefaultHasher;
use std::error::Error;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht::extension::{
    Capability, CapabilitySet, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, REGISTRY_API, RegisteredExtensions,
};

#[derive(Clone, Copy)]
enum Outcome {
    Accept,
    Reject,
    Misname,
}

struct Probe {
    descriptor: ExtensionDescriptor,
    registered: Arc<AtomicUsize>,
    outcome: Outcome,
}

impl Probe {
    fn new(descriptor: ExtensionDescriptor) -> Self {
        Self {
            descriptor,
            registered: Arc::new(AtomicUsize::new(0)),
            outcome: Outcome::Accept,
        }
    }

    fn counting(mut self, counter: &Arc<AtomicUsize>) -> Self {
        self.registered = Arc::clone(counter);

        self
    }

    fn rejecting(mut self) -> Self {
        self.outcome = Outcome::Reject;

        self
    }

    fn misnaming(mut self) -> Self {
        self.outcome = Outcome::Misname;

        self
    }
}

impl EngineExtension for Probe {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        self.registered.fetch_add(1, Ordering::SeqCst);

        match self.outcome {
            Outcome::Accept => Ok(()),
            Outcome::Reject => Err(ExtensionError::rejected("not today")),
            Outcome::Misname => ExtensionName::new("Bad Name").map(drop),
        }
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
        matches!(error, ExtensionError::DuplicateName { extension, .. } if extension == name("alpha"))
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
fn a_dependency_failure_names_the_compatible_series() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(0, 1, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(0, 2, 0));
    let gamma = descriptor("gamma", 1).requires(name("delta"), ExtensionVersion::new(1, 2, 0));
    let delta = ExtensionDescriptor::new(name("delta"), ExtensionVersion::new(1, 1, 0));

    let zero = build([alpha, beta]).unwrap_err();
    let one = build([gamma, delta]).unwrap_err();

    assert_eq!(
        zero.to_string(),
        "extension alpha requires beta 0.1.0 or a newer 0.1.x, found 0.2.0"
    );
    assert_eq!(
        one.to_string(),
        "extension gamma requires delta 1.2.0 or a newer 1.x, found 1.1.0"
    );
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
fn a_requirement_exposes_its_name_and_minimum() {
    let minimum = ExtensionVersion::new(1, 2, 0);
    let alpha = descriptor("alpha", 1).requires(name("beta"), minimum);

    let requirements = alpha.requirements();

    assert_eq!(requirements.len(), 1);
    assert_eq!(requirements[0].name, name("beta"));
    assert_eq!(requirements[0].minimum, minimum);
}

#[test]
fn descriptors_and_their_parts_hash_by_value() {
    fn hashed<T: Hash>(value: &T) -> u64 {
        let mut hasher = DefaultHasher::new();

        value.hash(&mut hasher);

        hasher.finish()
    }

    let left = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 0, 0));
    let right = left.clone();

    assert_eq!(hashed(&left), hashed(&right));
    assert_eq!(
        hashed(left.capabilities()),
        hashed(&CapabilitySet::default())
    );
    assert_eq!(
        hashed(&left.requirements()[0]),
        hashed(&right.requirements()[0])
    );
}

#[test]
fn capabilities_iterate_in_declaration_order() {
    let declared = descriptor("alpha", 1)
        .declares(Capability::Build)
        .declares(Capability::Host)
        .declares(Capability::Host)
        .declares(Capability::Commands);

    let order: Vec<Capability> = declared.capabilities().iter().collect();

    assert_eq!(
        order,
        [Capability::Host, Capability::Commands, Capability::Build]
    );
}

#[test]
fn a_boxed_extension_registers_through_its_box() {
    let registered = Arc::new(AtomicUsize::new(0));
    let boxed: Box<dyn EngineExtension> =
        Box::new(Probe::new(descriptor("alpha", 1)).counting(&registered));

    let built = ExtensionSet::default().extension(boxed).build().unwrap();

    assert_eq!(names(&built), ["alpha"]);
    assert_eq!(registered.load(Ordering::SeqCst), 1);
}

#[test]
fn a_name_the_extension_did_not_validate_is_wrapped_with_the_extension() {
    let set = ExtensionSet::default().extension(Probe::new(descriptor("alpha", 1)).misnaming());

    let error = set.build().unwrap_err();

    assert_eq!(error.code(), "extension.registration_failed");
    assert_eq!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<ExtensionError>())
            .map(ExtensionError::code),
        Some("extension.invalid_name")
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

    let too_long = ExtensionName::new("a".repeat(65)).unwrap_err();

    assert_eq!(
        too_long.to_string(),
        format!(
            "extension name {:?} must be at most 64 bytes",
            "a".repeat(65)
        )
    );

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

#[test]
fn a_zero_major_version_also_shares_its_minor() {
    let cases = [
        ((0, 1, 0), (0, 1, 0), true),
        ((0, 1, 5), (0, 1, 0), true),
        ((0, 1, 0), (0, 1, 5), false),
        ((0, 9, 0), (0, 1, 0), false),
        ((0, 2, 0), (0, 1, 9), false),
        ((1, 9, 0), (1, 2, 0), true),
        ((2, 0, 0), (1, 2, 0), false),
    ];

    for ((major, minor, patch), (min_major, min_minor, min_patch), expected) in cases {
        let version = ExtensionVersion::new(major, minor, patch);
        let minimum = ExtensionVersion::new(min_major, min_minor, min_patch);

        assert_eq!(
            version.satisfies(minimum),
            expected,
            "{version} against {minimum}"
        );
    }
}
