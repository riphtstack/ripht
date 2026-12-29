#![cfg(feature = "extension")]

mod support;

use std::sync::Arc;
#[cfg(all(feature = "serve", feature = "native"))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use support::{name, refusal_of, set_of};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

/// Every capability, in declaration order.
const IN_ORDER: [Capability; 5] = [
    Capability::Host,
    Capability::PhpNative,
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

impl Extension for Probe {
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

impl Extension for Nesting {
    fn descriptor(&self) -> ExtensionDescriptor {
        descriptor("outer", 1)
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        ExtensionSet::default()
            .add(Probe::new(descriptor("inner", 1)).rejecting())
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

/// Builds `descriptors` beside a valid extension that sorts first, and returns
/// the outcome with the number of `register` calls made.
fn build_beside_a_valid_extension(
    descriptors: impl IntoIterator<Item = ExtensionDescriptor>,
) -> (Result<RegisteredExtensions, ExtensionError>, usize) {
    let registered = Arc::new(AtomicUsize::new(0));
    let valid = Probe::new(descriptor("aaa", 1)).counting(&registered);
    let outcome = descriptors
        .into_iter()
        .fold(ExtensionSet::new().add(valid), |set, descriptor| {
            set.add(Probe::new(descriptor).counting(&registered))
        })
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
fn a_repeated_requirement_is_checked_at_each_minimum() {
    let alpha = descriptor("alpha", 1)
        .requires(name("beta"), ExtensionVersion::new(1, 0, 0))
        .requires(name("beta"), ExtensionVersion::new(1, 5, 0));
    let beta = |minor| ExtensionDescriptor::new(name("beta"), ExtensionVersion::new(1, minor, 0));

    let error = refusal([alpha.clone(), beta(1)]);
    let registered = build([alpha, beta(5)]).expect("the set builds");

    assert!(matches!(
        &error,
        ExtensionError::IncompatibleDependency { minimum, .. }
            if *minimum == ExtensionVersion::new(1, 5, 0)
    ));
    assert_eq!(names(&registered), ["beta", "alpha"]);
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
fn a_set_that_cannot_register_is_refused_before_any_extension_does() {
    let version = ExtensionVersion::new;
    let beta = |version| ExtensionDescriptor::new(name("beta"), version);
    let needs_beta = |minimum| descriptor("alpha", 1).requires(name("beta"), minimum);
    let mut table = vec![
        (
            vec![descriptor("alpha", 1), descriptor("alpha", 2)],
            "extension_duplicate_name",
            "extension alpha is registered more than once",
        ),
        (
            vec![requiring("alpha", "missing")],
            "extension_missing_dependency",
            "extension alpha requires missing, which is not registered",
        ),
        (
            vec![needs_beta(version(1, 2, 0)), beta(version(1, 1, 0))],
            "extension_incompatible_dependency",
            "extension alpha requires beta 1.2.0 or a newer 1.x, found 1.1.0",
        ),
        (
            vec![needs_beta(version(0, 1, 0)), beta(version(0, 2, 0))],
            "extension_incompatible_dependency",
            "extension alpha requires beta 0.1.0 or a newer 0.1.x, found 0.2.0",
        ),
        (
            vec![requiring("alpha", "beta"), requiring("beta", "alpha")],
            "extension_dependency_cycle",
            "extension dependency cycle: alpha -> beta -> alpha",
        ),
    ];
    let declaring = |capability| vec![descriptor("alpha", 1).declares(capability)];

    if cfg!(not(feature = "serve")) {
        table.push((
            declaring(Capability::Host),
            "extension_capability_not_compiled",
            "extension alpha declares the host capability, which needs the ripht Cargo feature serve",
        ));
    }
    if cfg!(not(feature = "native")) {
        table.push((
            declaring(Capability::PhpNative),
            "extension_capability_not_compiled",
            "extension alpha declares the php_native capability, which needs the ripht Cargo feature native",
        ));
        table.push((
            declaring(Capability::Duplex),
            "extension_capability_not_compiled",
            "extension alpha declares the duplex capability, which needs the ripht Cargo feature native",
        ));
        table.push((
            declaring(Capability::Offload),
            "extension_capability_not_compiled",
            "extension alpha declares the offload capability, which needs the ripht Cargo feature native",
        ));
    }
    let host_call = match (cfg!(feature = "serve"), cfg!(feature = "native")) {
        (true, true) => None,
        (true, false) => Some(
            "extension alpha declares the host_call capability, which needs the ripht Cargo feature native",
        ),
        (false, true) => Some(
            "extension alpha declares the host_call capability, which needs the ripht Cargo feature serve",
        ),
        (false, false) => Some(
            "extension alpha declares the host_call capability, which needs the ripht Cargo features serve and native",
        ),
    };
    if let Some(text) = host_call {
        table.push((
            declaring(Capability::HostCall),
            "extension_capability_not_compiled",
            text,
        ));
    }

    for (descriptors, code, text) in table {
        let (outcome, registrations) = build_beside_a_valid_extension(descriptors);
        let error = outcome.expect_err(text);

        assert_eq!((error.code(), error.to_string().as_str()), (code, text));
        assert_eq!(registrations, 0, "{text}");
    }

    let (outcome, registrations) = build_beside_a_valid_extension([descriptor("alpha", 1)]);

    assert!(outcome.is_ok());
    assert_eq!(registrations, 2);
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
            "extension dependency cycle: alpha -> beta -> alpha",
        ),
        (
            vec![requiring("alpha", "alpha")],
            "extension dependency cycle: alpha -> alpha",
        ),
        (
            vec![
                requiring("alpha", "beta"),
                requiring("beta", "gamma"),
                requiring("gamma", "beta"),
            ],
            "extension dependency cycle: beta -> gamma -> beta",
        ),
        (
            vec![
                requiring("alpha", "beta"),
                requiring("beta", "gamma"),
                requiring("gamma", "delta"),
                requiring("delta", "gamma"),
            ],
            "extension dependency cycle: gamma -> delta -> gamma",
        ),
    ];

    for (descriptors, text) in table {
        assert_eq!(refusal(descriptors).to_string(), text);
    }
}

#[test]
fn a_rejected_registration_names_the_extension_and_its_reason() {
    let error = refusal_of(ExtensionSet::new().add(Probe::new(descriptor("alpha", 1)).rejecting()));

    assert_eq!(error.code(), "extension_registration_failed");
    assert_eq!(
        error.to_string(),
        "extension alpha failed to register: extension refused to register: not today"
    );
}

#[test]
fn a_name_the_extension_did_not_validate_is_wrapped_with_the_extension() {
    let error = refusal_of(ExtensionSet::new().add(Probe::new(descriptor("alpha", 1)).misnaming()));

    assert_eq!(error.code(), "extension_registration_failed");
    assert_eq!(
        error.to_string(),
        r#"extension alpha failed to register: extension name "Bad Name" must start with a lowercase ASCII letter"#
    );
}

#[test]
fn a_failure_that_names_its_extension_is_not_wrapped_again() {
    let error = refusal_of(ExtensionSet::new().add(Nesting));

    assert_eq!(
        error.to_string(),
        "extension inner failed to register: extension refused to register: not today"
    );
}

/// Declares `Host` twice and `PhpNative`, and keeps what its registry says.
#[cfg(all(feature = "serve", feature = "native"))]
#[derive(Clone, Default)]
struct Curious(Arc<Mutex<String>>);

#[cfg(all(feature = "serve", feature = "native"))]
impl Extension for Curious {
    fn descriptor(&self) -> ExtensionDescriptor {
        descriptor("curious", 1)
            .declares(Capability::Host)
            .declares(Capability::PhpNative)
            .declares(Capability::Host)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let declared: Vec<Capability> = registry.capabilities().iter().collect();
        *self.0.lock().expect("lock") = format!("{}: {declared:?}", registry.extension());

        Ok(())
    }
}

#[cfg(all(feature = "serve", feature = "native"))]
#[test]
fn a_registry_tells_an_extension_its_name_and_declared_capabilities() {
    let curious = Curious::default();
    set_of([curious.clone()]).build().expect("the set builds");

    assert_eq!(
        *curious.0.lock().expect("lock"),
        "curious: [Host, PhpNative]"
    );
}

#[test]
fn a_boxed_extension_registers_through_its_box() {
    let registered = Arc::new(AtomicUsize::new(0));
    let boxed: Box<dyn Extension> =
        Box::new(Probe::new(descriptor("alpha", 1)).counting(&registered));

    let built = ExtensionSet::default()
        .add(boxed)
        .build()
        .expect("the set builds");

    assert_eq!(names(&built), ["alpha"]);
    assert_eq!(registered.load(Ordering::SeqCst), 1);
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

/// A 0.x version shares its minor with the minimum, any other its major alone.
#[test]
fn a_version_satisfies_a_minimum_of_the_same_series() {
    for (version, minimum, expected) in [
        ((1, 2, 3), (1, 2, 3), true),
        ((1, 9, 0), (1, 2, 3), true),
        ((1, 2, 2), (1, 2, 3), false),
        ((2, 0, 0), (1, 2, 3), false),
        ((0, 9, 9), (1, 2, 3), false),
        ((0, 1, 5), (0, 1, 0), true),
        ((0, 1, 0), (0, 1, 5), false),
        ((0, 9, 0), (0, 1, 0), false),
        ((0, 2, 0), (0, 1, 9), false),
        ((0, 0, 5), (0, 0, 1), true),
        ((0, 0, 1), (0, 0, 5), false),
        ((0, 1, 0), (0, 0, 1), false),
    ] {
        let [version, minimum] = [version, minimum]
            .map(|(major, minor, patch)| ExtensionVersion::new(major, minor, patch));

        assert_eq!(
            version.satisfies(minimum),
            expected,
            "{version} against {minimum}"
        );
    }
}
