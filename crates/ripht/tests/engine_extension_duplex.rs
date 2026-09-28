#![cfg(all(
    feature = "native-functions",
    any(target_os = "linux", target_os = "macos")
))]

mod support;

use std::os::fd::OwnedFd;

use ripht::advanced::extension::{DuplexHandler, worker_fingerprint};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionVersion,
};
use support::{inspect, name, refusal_of, set_of};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

fn close(_endpoint: OwnedFd) {}

const CLOSE: DuplexHandler = close;

/// Declares one capability and claims each listed endpoint in order.
struct Claiming {
    descriptor: ExtensionDescriptor,
    endpoints: Vec<String>,
}

impl EngineExtension for Claiming {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        if self.endpoints.is_empty() {
            return Ok(());
        }

        let mut duplex = registry.duplex()?;

        for endpoint in &self.endpoints {
            duplex.endpoint(endpoint, CLOSE)?;
        }

        Ok(())
    }
}

fn claiming(text: &str, capability: Capability, endpoints: &[&str]) -> Claiming {
    Claiming {
        descriptor: ExtensionDescriptor::new(name(text), ONE).declares(capability),
        endpoints: endpoints.iter().map(ToString::to_string).collect(),
    }
}

fn declaring(text: &str, capability: Capability) -> Claiming {
    claiming(text, capability, &[])
}

/// Declares `Duplex` and asks for the native-function registry instead.
struct AsksForPhp;

impl EngineExtension for AsksForPhp {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(name("streams"), ONE).declares(Capability::Duplex)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.php().map(drop)
    }
}

fn endpoint_refusal(endpoint: &str) -> ExtensionError {
    refusal_of(set_of([claiming("alpha", Capability::Duplex, &[endpoint])]))
}

/// A duplex handler runs inside the worker, so an extension that only declares
/// `Duplex` still changes what the worker runs and must appear in its fingerprint.
#[test]
fn a_duplex_declaring_extension_enters_the_worker_fingerprint() {
    let registered = set_of([declaring("streams", Capability::Duplex)])
        .build()
        .expect("the extension registers");

    assert_eq!(worker_fingerprint(&registered), "streams@1.0.0");
}

#[test]
fn duplex_and_native_extensions_share_one_name_ordered_fingerprint() {
    let registered = set_of([
        declaring("streams", Capability::Duplex),
        declaring("natives", Capability::PhpNative),
    ])
    .build()
    .expect("both extensions register");

    assert_eq!(
        worker_fingerprint(&registered),
        "natives@1.0.0;streams@1.0.0"
    );
}

#[test]
fn a_duplex_only_extension_calling_php_is_refused() {
    let error = refusal_of(set_of([AsksForPhp]));

    assert_eq!(error.code(), "extension.undeclared_capability");
    assert!(matches!(
        &error,
        ExtensionError::UndeclaredCapability { extension, capability, .. }
            if *extension == name("streams") && *capability == Capability::PhpNative
    ));
}

#[test]
fn a_php_native_only_extension_calling_duplex_is_refused() {
    let error = refusal_of(set_of([claiming(
        "natives",
        Capability::PhpNative,
        &["probe"],
    )]));

    assert_eq!(error.code(), "extension.undeclared_capability");
    assert!(matches!(
        &error,
        ExtensionError::UndeclaredCapability { extension, capability, .. }
            if *extension == name("natives") && *capability == Capability::Duplex
    ));
    assert_eq!(
        error.to_string(),
        "extension natives used the duplex capability without declaring it"
    );
}

/// `alpha` registers before `beta` in either insertion order, because the set
/// registers by name among extensions with no dependencies, so the report is
/// the same: `beta` is refused and `alpha` owns the endpoint.
#[test]
fn a_repeated_endpoint_is_a_conflict_in_either_order() {
    let alpha_then_beta = refusal_of(set_of([
        claiming("alpha", Capability::Duplex, &["probe"]),
        claiming("beta", Capability::Duplex, &["probe"]),
    ]));
    let beta_then_alpha = refusal_of(set_of([
        claiming("beta", Capability::Duplex, &["probe"]),
        claiming("alpha", Capability::Duplex, &["probe"]),
    ]));

    for error in [&alpha_then_beta, &beta_then_alpha] {
        assert_eq!(error.code(), "extension.registration_conflict");
        assert!(matches!(
            error,
            ExtensionError::RegistrationConflict { extension, owner, capability, key, .. }
                if *extension == name("beta")
                    && *owner == name("alpha")
                    && *capability == Capability::Duplex
                    && key == "probe"
        ));
    }

    assert_eq!(
        alpha_then_beta.to_string(),
        r#"extension beta cannot register "probe" in duplex: alpha already did"#
    );
    assert_eq!(alpha_then_beta.to_string(), beta_then_alpha.to_string());
}

#[test]
fn an_endpoint_repeated_by_its_own_extension_is_a_conflict() {
    let error = refusal_of(set_of([claiming(
        "alpha",
        Capability::Duplex,
        &["probe", "probe"],
    )]));

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, key, .. }
            if *extension == name("alpha") && *owner == name("alpha") && key == "probe"
    ));
}

#[test]
fn distinct_endpoints_register() {
    let registered = set_of([
        claiming("alpha", Capability::Duplex, &["probe", "probe-2"]),
        claiming("beta", Capability::Duplex, &["probe_3"]),
    ])
    .build()
    .expect("every endpoint registers");

    assert_eq!(registered.descriptors().len(), 2);
}

#[test]
fn an_invalid_endpoint_name_is_refused_with_the_extension_name_rule() {
    let too_long = "a".repeat(65);
    let table = [
        ("", "must not be empty"),
        ("1x", "must start with a lowercase ASCII letter"),
        ("Probe", "must start with a lowercase ASCII letter"),
        (
            "a b",
            "may contain only lowercase ASCII letters, digits, '-', and '_'",
        ),
        (too_long.as_str(), "must be at most 64 bytes"),
    ];

    for (endpoint, rule) in table {
        let error = endpoint_refusal(endpoint);
        let as_extension_name =
            ExtensionName::new(endpoint).expect_err("the extension-name rule refuses it too");

        assert_eq!(
            error.code(),
            "extension.invalid_registration",
            "{endpoint:?}"
        );
        assert!(
            matches!(
                &error,
                ExtensionError::InvalidRegistration { extension, capability, reason, .. }
                    if *extension == name("alpha")
                        && *capability == Capability::Duplex
                        && *reason == rule
            ),
            "{endpoint:?}: {error:?}"
        );
        assert!(
            matches!(
                &as_extension_name,
                ExtensionError::InvalidName { reason, .. } if reason == rule
            ),
            "{endpoint:?}: {as_extension_name:?}"
        );
    }

    assert_eq!(
        endpoint_refusal("1x").to_string(),
        "extension alpha made an invalid duplex registration: must start with a lowercase ASCII letter"
    );
}

#[test]
fn a_sixty_four_byte_endpoint_name_is_accepted() {
    let longest = "a".repeat(64);
    let registered = set_of([claiming("alpha", Capability::Duplex, &[&longest])]).build();

    assert!(registered.is_ok(), "{registered:?}");
}

#[test]
fn a_registry_lists_a_declared_duplex_capability() {
    let observed =
        inspect(ExtensionDescriptor::new(name("alpha"), ONE).declares(Capability::Duplex));

    assert_eq!(observed.declared, [Capability::Duplex]);

    let debug = observed.duplex_debug.expect("the duplex handle was taken");

    assert!(debug.starts_with("DuplexRegistry"), "{debug}");
    assert!(debug.contains("alpha"), "{debug}");
}
