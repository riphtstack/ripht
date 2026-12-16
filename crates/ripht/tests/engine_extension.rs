#![cfg(feature = "extension")]

mod support;

use std::collections::hash_map::DefaultHasher;
use std::error::Error;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht::advanced::extension::worker_fingerprint;
use ripht::extension::{
    Capability, CapabilitySet, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, REGISTRY_API, RegisteredExtensions,
};
use support::{inner_code, inspect, name, refusal_of, set_of};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

/// Every capability, in declaration order.
const IN_ORDER: [Capability; 7] = [
    Capability::Host,
    Capability::PhpNative,
    Capability::Commands,
    Capability::Build,
    Capability::Duplex,
    Capability::Offload,
    Capability::HostCall,
];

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

/// Registers an inner set that rejects, and returns the inner failure.
struct Nesting;

impl EngineExtension for Nesting {
    fn descriptor(&self) -> ExtensionDescriptor {
        descriptor("outer", 1)
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        ExtensionSet::default()
            .extension(Probe::new(descriptor("inner", 1)).rejecting())
            .build()
            .map(drop)
    }
}

fn descriptor(text: &str, major: u32) -> ExtensionDescriptor {
    ExtensionDescriptor::new(name(text), ExtensionVersion::new(major, 0, 0))
}

fn requiring(text: &str, required: &str) -> ExtensionDescriptor {
    descriptor(text, 1).requires(name(required), ONE)
}

fn probes(descriptors: impl IntoIterator<Item = ExtensionDescriptor>) -> ExtensionSet {
    set_of(descriptors.into_iter().map(Probe::new))
}

fn build(
    descriptors: impl IntoIterator<Item = ExtensionDescriptor>,
) -> Result<RegisteredExtensions, ExtensionError> {
    probes(descriptors).build()
}

fn refusal(descriptors: impl IntoIterator<Item = ExtensionDescriptor>) -> ExtensionError {
    refusal_of(probes(descriptors))
}

/// The failure of a set whose only extension, `alpha`, refuses to register.
fn rejected_by_alpha() -> ExtensionError {
    refusal_of(ExtensionSet::default().extension(Probe::new(descriptor("alpha", 1)).rejecting()))
}

/// Builds `descriptors` beside a valid extension that sorts first, and returns
/// the outcome with the number of `register` calls made.
fn build_beside_a_valid_extension(
    descriptors: impl IntoIterator<Item = ExtensionDescriptor>,
) -> (Result<RegisteredExtensions, ExtensionError>, usize) {
    let registered = Arc::new(AtomicUsize::new(0));
    let valid = Probe::new(descriptor("aaa", 1)).counting(&registered);
    let outcome = descriptors
        .into_iter()
        .fold(
            ExtensionSet::default().extension(valid),
            |set, descriptor| set.extension(Probe::new(descriptor).counting(&registered)),
        )
        .build();

    (outcome, registered.load(Ordering::SeqCst))
}

fn names(registered: &RegisteredExtensions) -> Vec<&str> {
    registered
        .descriptors()
        .iter()
        .map(|descriptor| descriptor.name().as_str())
        .collect()
}

fn hashed<T: Hash>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();

    value.hash(&mut hasher);

    hasher.finish()
}

#[test]
fn empty_set_registers_nothing() {
    let registered = ExtensionSet::default()
        .build()
        .expect("an empty set builds");

    assert!(registered.is_empty());
}

#[test]
fn a_default_registered_set_is_empty() {
    assert!(RegisteredExtensions::default().is_empty());
}

#[test]
fn a_registered_set_lists_its_descriptors() {
    let registered = build([descriptor("alpha", 1)]).expect("the set builds");

    assert!(!registered.is_empty());
    assert_eq!(registered.descriptors().len(), 1);
}

#[test]
fn registers_dependencies_first_then_by_name() {
    let alpha = requiring("alpha", "gamma");
    let beta = descriptor("beta", 1);
    let gamma = descriptor("gamma", 1);

    let forward = build([alpha.clone(), beta.clone(), gamma.clone()]).expect("the set builds");
    let reverse = build([gamma, beta, alpha]).expect("the set builds");

    assert_eq!(names(&forward), ["beta", "gamma", "alpha"]);
    assert_eq!(names(&reverse), names(&forward));
}

#[test]
fn a_chain_registers_its_deepest_dependency_first() {
    let descriptors = [
        requiring("alpha", "beta"),
        requiring("beta", "gamma"),
        requiring("gamma", "delta"),
        descriptor("delta", 1),
    ];

    let registered = build(descriptors).expect("the set builds");

    assert_eq!(names(&registered), ["delta", "gamma", "beta", "alpha"]);
}

#[test]
fn a_diamond_registers_its_shared_dependency_once_and_first() {
    let descriptors = [
        descriptor("alpha", 1)
            .requires(name("beta"), ONE)
            .requires(name("gamma"), ONE),
        requiring("beta", "delta"),
        requiring("gamma", "delta"),
        descriptor("delta", 1),
        descriptor("zeta", 1),
    ];

    let forward = build(descriptors.clone()).expect("the set builds");
    let reverse = build(descriptors.into_iter().rev()).expect("the set builds");

    assert_eq!(names(&forward), ["delta", "beta", "gamma", "alpha", "zeta"]);
    assert_eq!(names(&reverse), names(&forward));
}

#[test]
fn a_repeated_requirement_from_one_extension_is_accepted() {
    let alpha = descriptor("alpha", 1)
        .requires(name("beta"), ONE)
        .requires(name("beta"), ONE);

    let registered = build([alpha, descriptor("beta", 1)]).expect("the set builds");

    assert_eq!(names(&registered), ["beta", "alpha"]);
}

#[test]
fn a_repeated_requirement_is_checked_at_each_minimum() {
    let alpha = descriptor("alpha", 1)
        .requires(name("beta"), ExtensionVersion::new(1, 0, 0))
        .requires(name("beta"), ExtensionVersion::new(1, 5, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, 1, 0));

    let error = refusal([alpha, beta]);

    assert!(matches!(
        &error,
        ExtensionError::IncompatibleDependency { minimum, .. }
            if *minimum == ExtensionVersion::new(1, 5, 0)
    ));
}

#[test]
fn the_reported_failure_does_not_depend_on_the_order_extensions_were_added() {
    let alpha = requiring("alpha", "first-missing");
    let beta = requiring("beta", "second-missing");

    let forward = refusal([alpha.clone(), beta.clone()]);
    let reverse = refusal([beta, alpha]);

    assert_eq!(reverse.to_string(), forward.to_string());
    assert_eq!(
        forward.to_string(),
        "extension alpha requires first-missing, which is not registered"
    );
}

#[test]
fn refuses_duplicate_names() {
    let error = refusal([descriptor("alpha", 1), descriptor("alpha", 2)]);

    assert_eq!(error.code(), "extension.duplicate_name");
    assert!(matches!(
        &error,
        ExtensionError::DuplicateName { extension, .. } if *extension == name("alpha")
    ));
}

#[test]
fn refuses_an_incompatible_registry_api() {
    let error = refusal([descriptor("alpha", 1).targeting_registry_api(REGISTRY_API + 1)]);

    assert_eq!(error.code(), "extension.incompatible_registry_api");
    assert!(matches!(
        &error,
        ExtensionError::IncompatibleRegistryApi { extension, declared, supported, .. }
            if *extension == name("alpha")
                && *declared == REGISTRY_API + 1
                && *supported == REGISTRY_API
    ));
}

#[test]
fn refuses_an_older_registry_api_too() {
    let error = refusal([descriptor("alpha", 1).targeting_registry_api(REGISTRY_API - 1)]);

    assert!(matches!(
        &error,
        ExtensionError::IncompatibleRegistryApi { declared, .. } if *declared == REGISTRY_API - 1
    ));
}

#[test]
fn accepts_the_current_registry_api() {
    let alpha = descriptor("alpha", 1).targeting_registry_api(REGISTRY_API);

    assert!(build([alpha]).is_ok());
}

#[test]
fn refuses_a_missing_dependency() {
    let error = refusal([requiring("alpha", "missing")]);

    assert_eq!(error.code(), "extension.missing_dependency");
    assert!(matches!(
        &error,
        ExtensionError::MissingDependency { extension, requires, .. }
            if *extension == name("alpha") && *requires == name("missing")
    ));
}

#[test]
fn refuses_a_dependency_below_its_minimum() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 2, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, 1, 0));

    let error = refusal([alpha, beta]);

    assert_eq!(error.code(), "extension.incompatible_dependency");
    assert!(matches!(
        &error,
        ExtensionError::IncompatibleDependency { extension, requires, minimum, found, .. }
            if *extension == name("alpha")
                && *requires == name("beta")
                && *minimum == ExtensionVersion::new(1, 2, 0)
                && *found == ExtensionVersion::new(1, 1, 0)
    ));
}

#[test]
fn a_zero_series_failure_names_its_series() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(0, 1, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(0, 2, 0));

    let error = refusal([alpha, beta]);

    assert_eq!(
        error.to_string(),
        "extension alpha requires beta 0.1.0 or a newer 0.1.x, found 0.2.0"
    );
}

#[test]
fn a_major_series_failure_names_its_series() {
    let gamma = descriptor("gamma", 1).requires(name("delta"), ExtensionVersion::new(1, 2, 0));
    let delta = ExtensionDescriptor::new(name("delta"), ExtensionVersion::new(1, 1, 0));

    let error = refusal([gamma, delta]);

    assert_eq!(
        error.to_string(),
        "extension gamma requires delta 1.2.0 or a newer 1.x, found 1.1.0"
    );
}

#[test]
fn refuses_a_dependency_with_another_major_version() {
    let error = refusal([requiring("alpha", "beta"), descriptor("beta", 2)]);

    assert_eq!(error.code(), "extension.incompatible_dependency");
}

#[test]
fn accepts_a_newer_compatible_dependency() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 2, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, 3, 0));

    let registered = build([alpha, beta]).expect("the set builds");

    assert_eq!(names(&registered), ["beta", "alpha"]);
}

/// Each cycle is named by the extensions on it alone. An extension that only
/// leads into the cycle, and one unrelated to it, stay out of the path.
#[test]
fn a_dependency_cycle_names_only_the_extensions_on_the_cycle() {
    let table = [
        (
            vec![
                requiring("alpha", "beta"),
                requiring("beta", "alpha"),
                descriptor("gamma", 1),
            ],
            vec!["alpha", "beta", "alpha"],
            "extension dependency cycle: alpha -> beta -> alpha",
        ),
        (
            vec![requiring("alpha", "alpha")],
            vec!["alpha", "alpha"],
            "extension dependency cycle: alpha -> alpha",
        ),
        (
            vec![
                requiring("alpha", "beta"),
                requiring("beta", "gamma"),
                requiring("gamma", "beta"),
            ],
            vec!["beta", "gamma", "beta"],
            "extension dependency cycle: beta -> gamma -> beta",
        ),
        (
            vec![
                requiring("alpha", "beta"),
                requiring("beta", "gamma"),
                requiring("gamma", "delta"),
                requiring("delta", "gamma"),
            ],
            vec!["gamma", "delta", "gamma"],
            "extension dependency cycle: gamma -> delta -> gamma",
        ),
    ];

    for (descriptors, path, text) in table {
        let error = refusal(descriptors);
        let expected: Vec<ExtensionName> = path.iter().map(|segment| name(segment)).collect();

        assert_eq!(error.to_string(), text);
        assert!(
            matches!(
                &error,
                ExtensionError::DependencyCycle { path, .. } if *path == expected
            ),
            "{error:?}"
        );
    }
}

#[test]
fn refuses_reserved_capabilities() {
    for capability in [Capability::Commands, Capability::Build] {
        let error = refusal([descriptor("alpha", 1).declares(capability)]);

        assert_eq!(error.code(), "extension.unsupported_capability");
        assert!(
            matches!(
                &error,
                ExtensionError::UnsupportedCapability { extension, capability: refused, .. }
                    if *extension == name("alpha") && *refused == capability
            ),
            "{capability}"
        );
    }
}

#[cfg(not(feature = "serve"))]
#[test]
fn refuses_the_host_capability_when_serve_is_not_compiled() {
    let error = refusal([descriptor("alpha", 1).declares(Capability::Host)]);

    assert_eq!(error.code(), "extension.capability_not_compiled");
    assert!(matches!(
        &error,
        ExtensionError::CapabilityNotCompiled { extension, capability, .. }
            if *extension == name("alpha") && *capability == Capability::Host
    ));
}

#[cfg(not(feature = "native-functions"))]
#[test]
fn refuses_php_natives_when_native_functions_are_not_compiled() {
    let error = refusal([descriptor("alpha", 1).declares(Capability::PhpNative)]);

    assert_eq!(error.code(), "extension.capability_not_compiled");
    assert!(matches!(
        &error,
        ExtensionError::CapabilityNotCompiled { extension, capability, .. }
            if *extension == name("alpha") && *capability == Capability::PhpNative
    ));
}

/// `Duplex` needs `native-functions`.
#[cfg(not(feature = "native-functions"))]
#[test]
fn refuses_duplex_when_it_is_not_compiled() {
    let error = refusal([descriptor("alpha", 1).declares(Capability::Duplex)]);

    assert_eq!(error.code(), "extension.capability_not_compiled");
    assert!(matches!(
        &error,
        ExtensionError::CapabilityNotCompiled { extension, capability, .. }
            if *extension == name("alpha") && *capability == Capability::Duplex
    ));
    assert_eq!(
        error.to_string(),
        "extension alpha declares the duplex capability, which this build does not compile"
    );
}

#[cfg(not(feature = "native-functions"))]
#[test]
fn an_uncompiled_duplex_capability_registers_nothing() {
    let (outcome, registrations) =
        build_beside_a_valid_extension([descriptor("alpha", 1).declares(Capability::Duplex)]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.capability_not_compiled"
    );
    assert_eq!(registrations, 0);
}

/// `Offload` needs `native-functions`.
#[cfg(not(feature = "native-functions"))]
#[test]
fn refuses_offload_when_it_is_not_compiled() {
    let error = refusal([descriptor("alpha", 1).declares(Capability::Offload)]);

    assert_eq!(error.code(), "extension.capability_not_compiled");
    assert!(matches!(
        &error,
        ExtensionError::CapabilityNotCompiled { extension, capability, .. }
            if *extension == name("alpha") && *capability == Capability::Offload
    ));
}

/// `HostCall` needs `serve`, where the host runs its handlers.
#[cfg(not(feature = "serve"))]
#[test]
fn refuses_host_calls_when_serve_is_not_compiled() {
    let error = refusal([descriptor("alpha", 1).declares(Capability::HostCall)]);

    assert!(matches!(
        &error,
        ExtensionError::CapabilityNotCompiled { extension, capability, .. }
            if *extension == name("alpha") && *capability == Capability::HostCall
    ));
}

#[test]
fn a_valid_extension_registers_when_the_set_is_valid() {
    let (outcome, registrations) = build_beside_a_valid_extension([descriptor("alpha", 1)]);

    assert!(outcome.is_ok());
    assert_eq!(registrations, 2);
}

#[test]
fn a_duplicate_name_registers_nothing() {
    let (outcome, registrations) =
        build_beside_a_valid_extension([descriptor("alpha", 1), descriptor("alpha", 2)]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.duplicate_name"
    );
    assert_eq!(registrations, 0);
}

#[test]
fn an_incompatible_registry_api_registers_nothing() {
    let (outcome, registrations) = build_beside_a_valid_extension([
        descriptor("alpha", 1).targeting_registry_api(REGISTRY_API + 1)
    ]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.incompatible_registry_api"
    );
    assert_eq!(registrations, 0);
}

#[test]
fn a_reserved_capability_registers_nothing() {
    for capability in [Capability::Commands, Capability::Build] {
        let (outcome, registrations) =
            build_beside_a_valid_extension([descriptor("alpha", 1).declares(capability)]);

        assert_eq!(
            outcome.expect_err("the set is refused").code(),
            "extension.unsupported_capability"
        );
        assert_eq!(registrations, 0, "{capability}");
    }
}

#[cfg(not(feature = "serve"))]
#[test]
fn an_uncompiled_host_capability_registers_nothing() {
    let (outcome, registrations) =
        build_beside_a_valid_extension([descriptor("alpha", 1).declares(Capability::Host)]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.capability_not_compiled"
    );
    assert_eq!(registrations, 0);
}

#[cfg(not(feature = "native-functions"))]
#[test]
fn an_uncompiled_native_capability_registers_nothing() {
    let (outcome, registrations) =
        build_beside_a_valid_extension([descriptor("alpha", 1).declares(Capability::PhpNative)]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.capability_not_compiled"
    );
    assert_eq!(registrations, 0);
}

#[test]
fn a_missing_dependency_registers_nothing() {
    let (outcome, registrations) = build_beside_a_valid_extension([requiring("alpha", "missing")]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.missing_dependency"
    );
    assert_eq!(registrations, 0);
}

#[test]
fn an_incompatible_dependency_registers_nothing() {
    let alpha = descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 2, 0));
    let beta = ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, 1, 0));

    let (outcome, registrations) = build_beside_a_valid_extension([alpha, beta]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.incompatible_dependency"
    );
    assert_eq!(registrations, 0);
}

#[test]
fn a_dependency_cycle_registers_nothing() {
    let (outcome, registrations) =
        build_beside_a_valid_extension([requiring("alpha", "beta"), requiring("beta", "alpha")]);

    assert_eq!(
        outcome.expect_err("the set is refused").code(),
        "extension.dependency_cycle"
    );
    assert_eq!(registrations, 0);
}

#[test]
fn a_rejection_carries_its_reason() {
    let error = ExtensionError::rejected("not today");

    assert!(matches!(
        &error,
        ExtensionError::Rejected { reason, .. } if reason == "not today"
    ));
}

#[test]
fn a_rejected_registration_names_the_extension() {
    let error = rejected_by_alpha();

    assert_eq!(error.code(), "extension.registration_failed");
    assert!(matches!(
        &error,
        ExtensionError::RegistrationFailed { extension, .. } if *extension == name("alpha")
    ));
}

#[test]
fn a_rejected_registration_keeps_its_reason_as_the_source() {
    let error = rejected_by_alpha();

    assert_eq!(inner_code(&error), Some("extension.rejected"));
    assert_eq!(
        error.source().map(ToString::to_string).as_deref(),
        Some("extension refused to register: not today")
    );
}

#[test]
fn a_name_the_extension_did_not_validate_is_wrapped_with_the_extension() {
    let error = refusal_of(
        ExtensionSet::default().extension(Probe::new(descriptor("alpha", 1)).misnaming()),
    );

    assert_eq!(error.code(), "extension.registration_failed");
    assert_eq!(inner_code(&error), Some("extension.invalid_name"));
}

#[test]
fn a_failure_that_names_its_extension_is_not_wrapped_again() {
    let error = refusal_of(ExtensionSet::default().extension(Nesting));

    assert_eq!(
        error.to_string(),
        "extension inner failed to register: extension refused to register: not today"
    );
}

#[test]
fn a_graph_failure_has_no_source() {
    let error = refusal([requiring("alpha", "missing")]);

    assert!(error.source().is_none());
}

#[test]
fn a_registry_names_the_extension_that_is_registering() {
    assert_eq!(inspect(descriptor("alpha", 1)).extension, name("alpha"));
}

#[test]
fn a_registry_of_an_extension_that_declares_nothing_lists_no_capabilities() {
    assert!(inspect(descriptor("alpha", 1)).declared.is_empty());
}

/// Every declaration this build compiles: `Commands` and `Build` are reserved
/// and refused, so `Host` needs `serve` and `PhpNative` needs `native-functions`.
#[cfg(any(feature = "serve", feature = "native-functions"))]
fn assert_lists_declared(declared: &[Capability]) {
    let extension = declared
        .iter()
        .fold(descriptor("alpha", 1), |extension, capability| {
            extension.declares(*capability)
        });

    assert_eq!(inspect(extension).declared, declared);
}

#[cfg(feature = "serve")]
#[test]
fn a_registry_lists_a_declared_host_capability() {
    assert_lists_declared(&[Capability::Host]);
}

#[cfg(feature = "native-functions")]
#[test]
fn a_registry_lists_a_declared_native_capability() {
    assert_lists_declared(&[Capability::PhpNative]);
}

#[cfg(all(feature = "serve", feature = "native-functions"))]
#[test]
fn a_registry_lists_both_declared_capabilities() {
    assert_lists_declared(&[Capability::Host, Capability::PhpNative]);
}

#[test]
fn a_registry_debug_names_its_extension() {
    let debug = inspect(descriptor("alpha", 1)).registry_debug;

    assert!(debug.starts_with("ExtensionRegistry"), "{debug}");
    assert!(debug.contains("alpha"), "{debug}");
}

#[test]
fn an_extension_set_debug_counts_its_extensions() {
    let set = ExtensionSet::default()
        .extension(Probe::new(descriptor("alpha", 1)))
        .extension(Probe::new(descriptor("beta", 1)));

    assert_eq!(format!("{set:?}"), "ExtensionSet { extensions: 2 }");
}

#[test]
fn a_registered_set_debug_names_its_extensions() {
    let registered = build([descriptor("alpha", 1)]).expect("the set builds");

    let debug = format!("{registered:?}");

    assert!(debug.starts_with("RegisteredExtensions"), "{debug}");
    assert!(debug.contains("alpha"), "{debug}");
}

#[test]
fn a_boxed_extension_registers_through_its_box() {
    let registered = Arc::new(AtomicUsize::new(0));
    let boxed: Box<dyn EngineExtension> =
        Box::new(Probe::new(descriptor("alpha", 1)).counting(&registered));

    let built = ExtensionSet::default()
        .extension(boxed)
        .build()
        .expect("the set builds");

    assert_eq!(names(&built), ["alpha"]);
    assert_eq!(registered.load(Ordering::SeqCst), 1);
}

#[test]
fn a_new_descriptor_targets_the_current_registry_api() {
    assert_eq!(descriptor("alpha", 1).registry_api(), REGISTRY_API);
}

#[test]
fn a_new_descriptor_declares_and_requires_nothing() {
    let alpha = descriptor("alpha", 1);

    assert_eq!(*alpha.capabilities(), CapabilitySet::default());
    assert!(alpha.requirements().is_empty());
}

#[test]
fn a_descriptor_reports_its_name_and_version() {
    let alpha = ExtensionDescriptor::new(name("alpha"), ExtensionVersion::new(1, 2, 3));

    assert_eq!(*alpha.name(), name("alpha"));
    assert_eq!(alpha.version(), ExtensionVersion::new(1, 2, 3));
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
fn requirements_keep_the_order_they_were_declared_in() {
    let alpha = descriptor("alpha", 1)
        .requires(name("zeta"), ONE)
        .requires(name("beta"), ONE);

    let required: Vec<&str> = alpha
        .requirements()
        .iter()
        .map(|requirement| requirement.name.as_str())
        .collect();

    assert_eq!(required, ["zeta", "beta"]);
}

#[test]
fn equal_descriptors_hash_alike() {
    let left = requiring("alpha", "beta");
    let right = left.clone();

    assert_eq!(hashed(&left), hashed(&right));
}

#[test]
fn equal_capability_sets_hash_alike() {
    let declared = descriptor("alpha", 1).declares(Capability::Commands);
    let same = descriptor("beta", 1).declares(Capability::Commands);

    assert_eq!(hashed(declared.capabilities()), hashed(same.capabilities()));
}

#[test]
fn equal_requirements_hash_alike() {
    let left = requiring("alpha", "beta");
    let right = requiring("gamma", "beta");

    assert_eq!(
        hashed(&left.requirements()[0]),
        hashed(&right.requirements()[0])
    );
}

#[test]
fn a_capability_declared_twice_is_listed_once() {
    let declared = descriptor("alpha", 1)
        .declares(Capability::Host)
        .declares(Capability::Host);

    assert_eq!(declared.capabilities().iter().count(), 1);
}

#[test]
fn a_capability_set_contains_only_what_was_declared() {
    let declared = descriptor("alpha", 1).declares(Capability::Commands);

    assert!(declared.capabilities().contains(Capability::Commands));
    assert!(!declared.capabilities().contains(Capability::Build));
}

/// The documented order holds for `Capability`'s `Ord` and for the order
/// `CapabilitySet::iter` yields, whichever order the capabilities were declared in.
#[test]
fn capabilities_order_and_iterate_by_declaration() {
    let mut reversed = IN_ORDER;

    reversed.reverse();

    let declared = reversed
        .iter()
        .fold(descriptor("alpha", 1), |extension, capability| {
            extension.declares(*capability)
        });
    let iterated: Vec<Capability> = declared.capabilities().iter().collect();

    reversed.sort();

    assert_eq!(reversed, IN_ORDER);
    assert_eq!(iterated, IN_ORDER);
}

#[test]
fn capabilities_have_stable_lowercase_names() {
    let table = [
        (Capability::Host, "host"),
        (Capability::PhpNative, "php_native"),
        (Capability::Commands, "commands"),
        (Capability::Build, "build"),
        (Capability::Duplex, "duplex"),
        (Capability::Offload, "offload"),
        (Capability::HostCall, "host_call"),
    ];

    for (capability, expected) in table {
        assert_eq!(capability.name(), expected);
        assert_eq!(capability.to_string(), expected);
    }
}

#[test]
fn a_name_and_a_version_display_as_text() {
    assert_eq!(name("alpha").to_string(), "alpha");
    assert_eq!(ExtensionVersion::new(1, 2, 3).to_string(), "1.2.3");
}

#[test]
fn a_name_exposes_its_text() {
    assert_eq!(name("my-ext_2").as_str(), "my-ext_2");
}

#[test]
fn valid_names_are_accepted() {
    for text in ["tracing", "my-ext_2", &"a".repeat(64)] {
        assert!(ExtensionName::new(text).is_ok(), "{text:?}");
    }
}

#[test]
fn an_invalid_name_states_the_rule_it_breaks() {
    let start = "must start with a lowercase ASCII letter";
    let characters = "may contain only lowercase ASCII letters, digits, '-', and '_'";
    let long = "must be at most 64 bytes";
    let too_long = "a".repeat(65);
    let multibyte = format!("a{}", "\u{e9}".repeat(32));
    let table = [
        ("", "must not be empty"),
        ("Upper", start),
        ("1lead", start),
        ("-lead", start),
        ("has space", characters),
        ("dot.ted", characters),
        ("caf\u{e9}", characters),
        (too_long.as_str(), long),
        (multibyte.as_str(), long),
    ];

    for (text, reason) in table {
        let error = ExtensionName::new(text).expect_err("the name is invalid");

        assert_eq!(
            error.to_string(),
            format!("extension name {text:?} {reason}")
        );
    }
}

#[test]
fn an_invalid_name_carries_the_rejected_text_and_reason() {
    let error = ExtensionName::new("Upper").expect_err("the name is invalid");

    assert!(matches!(
        &error,
        ExtensionError::InvalidName { name: text, reason, .. }
            if text == "Upper" && reason == "must start with a lowercase ASCII letter"
    ));
}

#[test]
fn a_version_satisfies_a_minimum_within_one_major() {
    let minimum = ExtensionVersion::new(1, 2, 3);
    let table = [
        ((1, 2, 3), true),
        ((1, 9, 0), true),
        ((1, 2, 2), false),
        ((2, 0, 0), false),
        ((0, 9, 9), false),
    ];

    for ((major, minor, patch), expected) in table {
        let version = ExtensionVersion::new(major, minor, patch);

        assert_eq!(
            version.satisfies(minimum),
            expected,
            "{version} against {minimum}"
        );
    }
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

#[test]
fn a_zero_zero_version_does_not_pin_its_patch() {
    let cases = [
        ((0, 0, 5), (0, 0, 1), true),
        ((0, 0, 1), (0, 0, 1), true),
        ((0, 0, 1), (0, 0, 5), false),
        ((0, 1, 0), (0, 0, 1), false),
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

type ErrorRow = (ExtensionError, &'static str, String);

#[cfg(not(feature = "serve"))]
fn uncompiled_host_error() -> Option<ErrorRow> {
    Some((
        refusal([descriptor("alpha", 1).declares(Capability::Host)]),
        "extension.capability_not_compiled",
        "extension alpha declares the host capability, which this build does not compile"
            .to_string(),
    ))
}

#[cfg(feature = "serve")]
fn uncompiled_host_error() -> Option<ErrorRow> {
    None
}

/// One error for every variant that a build with only the `extension` feature can
/// produce, with its code and its exact text. The host and native variants are
/// tabled in `engine_extension_host.rs` and `engine_extension_native.rs`.
fn every_graph_error() -> Vec<ErrorRow> {
    let mut errors = vec![
        (
            ExtensionName::new("Bad").expect_err("the name is invalid"),
            "extension.invalid_name",
            r#"extension name "Bad" must start with a lowercase ASCII letter"#.to_string(),
        ),
        (
            refusal([descriptor("alpha", 1), descriptor("alpha", 2)]),
            "extension.duplicate_name",
            "extension alpha is registered more than once".to_string(),
        ),
        (
            refusal([descriptor("alpha", 1).targeting_registry_api(REGISTRY_API + 1)]),
            "extension.incompatible_registry_api",
            format!(
                "extension alpha targets registry API {}; this build offers {REGISTRY_API}",
                REGISTRY_API + 1
            ),
        ),
        (
            refusal([descriptor("alpha", 1).declares(Capability::Commands)]),
            "extension.unsupported_capability",
            "extension alpha declares the commands capability, which has no registry yet"
                .to_string(),
        ),
        (
            refusal([requiring("alpha", "missing")]),
            "extension.missing_dependency",
            "extension alpha requires missing, which is not registered".to_string(),
        ),
        (
            refusal([
                descriptor("alpha", 1).requires(name("beta"), ExtensionVersion::new(1, 2, 0)),
                ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, 1, 0)),
            ]),
            "extension.incompatible_dependency",
            "extension alpha requires beta 1.2.0 or a newer 1.x, found 1.1.0".to_string(),
        ),
        (
            refusal([requiring("alpha", "beta"), requiring("beta", "alpha")]),
            "extension.dependency_cycle",
            "extension dependency cycle: alpha -> beta -> alpha".to_string(),
        ),
        (
            ExtensionError::rejected("not today"),
            "extension.rejected",
            "extension refused to register: not today".to_string(),
        ),
        (
            rejected_by_alpha(),
            "extension.registration_failed",
            "extension alpha failed to register: extension refused to register: not today"
                .to_string(),
        ),
    ];

    errors.extend(uncompiled_host_error());

    errors
}

#[test]
fn every_graph_error_displays_its_text() {
    for (error, _, text) in every_graph_error() {
        assert_eq!(error.to_string(), text, "{error:?}");
    }
}

#[test]
fn every_graph_error_has_its_code() {
    for (error, code, _) in every_graph_error() {
        assert_eq!(error.code(), code, "{error:?}");
    }
}

#[test]
fn every_graph_error_has_a_distinct_code() {
    let mut codes: Vec<&str> = every_graph_error()
        .iter()
        .map(|(error, _, _)| error.code())
        .collect();
    let listed = codes.len();

    codes.sort_unstable();
    codes.dedup();

    assert_eq!(codes.len(), listed);
}

#[test]
fn a_set_with_no_native_capability_has_an_empty_worker_fingerprint() {
    let quiet = Probe::new(ExtensionDescriptor::new(name("quiet"), ONE));
    let registered = set_of([quiet]).build().expect("the extension registers");

    assert_eq!(registered.descriptors().len(), 1);
    assert_eq!(worker_fingerprint(&registered), "");
    assert_eq!(worker_fingerprint(&RegisteredExtensions::default()), "");
}
