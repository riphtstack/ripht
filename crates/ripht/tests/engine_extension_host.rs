#![cfg(feature = "serve")]

mod support;

use std::error::Error;
use std::panic::catch_unwind;
use std::sync::{Arc, OnceLock};

use ripht::advanced::extension::{MountPrefix, MountPrefixError, Router, route_mounts, routing};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use support::{inner_code, name};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

/// A router that owns one route, so that nesting it can conflict.
fn owning_a_route() -> Router {
    Router::new().route("/ping", routing::get(|| async { "pong" }))
}

struct Mounts {
    name: &'static str,
    declared: bool,
    tolerant: bool,
    requires: Option<&'static str>,
    prefixes: Vec<String>,
}

impl Mounts {
    fn new(name: &'static str, prefixes: &[&str]) -> Self {
        Self {
            name,
            declared: true,
            tolerant: false,
            requires: None,
            prefixes: prefixes.iter().map(ToString::to_string).collect(),
        }
    }

    fn undeclared(mut self) -> Self {
        self.declared = false;

        self
    }

    /// Carries on after the host refuses one of its mounts.
    fn tolerant(mut self) -> Self {
        self.tolerant = true;

        self
    }

    fn requiring(mut self, required: &'static str) -> Self {
        self.requires = Some(required);

        self
    }
}

impl EngineExtension for Mounts {
    fn descriptor(&self) -> ExtensionDescriptor {
        let mut descriptor = ExtensionDescriptor::new(name(self.name), ONE);

        if self.declared {
            descriptor = descriptor.declares(Capability::Host);
        }

        match self.requires {
            Some(required) => descriptor.requires(name(required), ONE),
            None => descriptor,
        }
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        for prefix in &self.prefixes {
            let outcome = registry
                .host()?
                .mount(MountPrefix::new(prefix)?, owning_a_route());

            match outcome {
                Err(ExtensionError::RegistrationConflict { .. }) if self.tolerant => {}
                outcome => outcome?,
            }
        }

        Ok(())
    }
}

/// What one extension saw of its registry and host handle while it registered.
#[derive(Debug)]
struct Inspection {
    declared: Vec<Capability>,
    host_debug: String,
}

struct Inspector(Arc<OnceLock<Inspection>>);

impl EngineExtension for Inspector {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(name("alpha"), ONE).declares(Capability::Host)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let declared = registry.declared().iter().collect();
        let host_debug = format!("{:?}", registry.host()?);

        self.0
            .set(Inspection {
                declared,
                host_debug,
            })
            .expect("the extension registers once");

        Ok(())
    }
}

fn build_set(
    extensions: impl IntoIterator<Item = Mounts>,
) -> Result<RegisteredExtensions, ExtensionError> {
    extensions
        .into_iter()
        .fold(ExtensionSet::default(), |set, extension| {
            set.extension(extension)
        })
        .build()
}

fn build(extensions: impl IntoIterator<Item = Mounts>) -> Result<(), ExtensionError> {
    build_set(extensions).map(drop)
}

fn refusal(extensions: impl IntoIterator<Item = Mounts>) -> ExtensionError {
    build(extensions).expect_err("the mounts are refused")
}

fn prefixes(registered: &RegisteredExtensions) -> Vec<String> {
    route_mounts(registered)
        .iter()
        .map(|mount| mount.prefix().to_string())
        .collect()
}

#[test]
fn accepts_distinct_prefixes() {
    let outcome = build([
        Mounts::new("alpha", &["/alpha", "/shared-a"]),
        Mounts::new("beta", &["/beta", "/shared-b/deep"]),
    ]);

    outcome.expect("distinct prefixes register");
}

#[test]
fn allows_prefixes_that_only_share_leading_characters() {
    let outcome = build([
        Mounts::new("alpha", &["/api"]),
        Mounts::new("beta", &["/api-v2", "/apix"]),
    ]);

    outcome.expect("prefixes that share only characters register");
}

#[test]
fn a_malformed_prefix_cannot_be_built() {
    for prefix in [
        "",
        "/",
        "alpha",
        "/alpha/",
        "/a//b",
        "/.",
        "/..",
        "/a/./b",
        "/a/../b",
        "/a b",
        "/{id}",
        "/a/*",
        "/:tenant",
        "/a/:id",
        "/a?b",
        "/a#b",
        "/a%2Fb",
        "/\u{fc}n\u{ef}",
    ] {
        assert!(MountPrefix::new(prefix).is_err(), "{prefix:?}");
    }
}

#[test]
fn a_malformed_prefix_is_wrapped_with_the_extension_that_used_it() {
    let error = refusal([Mounts::new("alpha", &["/alpha", "/a/{id}"])]);

    assert_eq!(error.code(), "extension.registration_failed");
    assert!(matches!(
        &error,
        ExtensionError::RegistrationFailed { extension, .. } if *extension == name("alpha")
    ));
}

#[test]
fn a_malformed_prefix_keeps_its_own_error_as_the_source() {
    let error = refusal([Mounts::new("alpha", &["/alpha", "/a/{id}"])]);

    assert!(matches!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<ExtensionError>()),
        Some(ExtensionError::InvalidMountPrefix(refused)) if refused.prefix() == "/a/{id}"
    ));
}

#[test]
fn a_malformed_prefix_states_who_failed_before_why() {
    let error = refusal([Mounts::new("alpha", &["/a/{id}"])]);

    assert!(
        error
            .to_string()
            .starts_with("extension alpha failed to register: ")
    );
}

#[test]
fn a_prefix_error_converts_into_an_extension_error() {
    let refused: MountPrefixError = MountPrefix::new("/a?b").expect_err("the prefix is invalid");

    let error = ExtensionError::from(refused);

    assert_eq!(error.code(), "extension.invalid_mount_prefix");
    assert!(matches!(
        &error,
        ExtensionError::InvalidMountPrefix(refused) if refused.prefix() == "/a?b"
    ));
}

#[test]
fn a_converted_prefix_error_is_its_own_source() {
    let refused = MountPrefix::new("/a?b").expect_err("the prefix is invalid");

    let error = ExtensionError::from(refused);

    assert_eq!(
        error.source().map(ToString::to_string),
        Some(
            r#"mount prefix "/a?b" is invalid: a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/' (found '?')"#
                .to_string()
        )
    );
}

#[test]
fn refuses_the_same_prefix_from_two_extensions() {
    let error = refusal([
        Mounts::new("alpha", &["/shared"]),
        Mounts::new("beta", &["/shared"]),
    ]);

    assert_eq!(error.code(), "extension.registration_conflict");
    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, capability, key, .. }
            if *extension == name("beta")
                && *owner == name("alpha")
                && *capability == Capability::Host
                && key == "/shared"
    ));
}

#[test]
fn refuses_a_prefix_that_contains_an_earlier_mount() {
    let error = refusal([
        Mounts::new("alpha", &["/api/v1"]),
        Mounts::new("beta", &["/api"]),
    ]);

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, key, .. }
            if *extension == name("beta") && *owner == name("alpha") && key == "/api"
    ));
}

#[test]
fn refuses_a_prefix_that_an_earlier_mount_contains() {
    let error = refusal([
        Mounts::new("alpha", &["/api"]),
        Mounts::new("beta", &["/api/v1"]),
    ]);

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, key, .. }
            if *extension == name("beta") && *owner == name("alpha") && key == "/api/v1"
    ));
}

#[test]
fn refuses_overlapping_prefixes_within_one_extension() {
    let error = refusal([Mounts::new("alpha", &["/api/v1", "/api"])]);

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, .. }
            if *extension == name("alpha") && *owner == name("alpha")
    ));
}

#[test]
fn a_conflict_between_mounts_of_one_extension_names_it_as_the_owner() {
    let error = refusal([Mounts::new("alpha", &["/api/v1", "/api"])]);

    assert_eq!(
        error.to_string(),
        "extension alpha cannot register \"/api\" in host: alpha already did"
    );
}

#[test]
fn a_refused_mount_leaves_the_earlier_mounts_registered() {
    let registered = build_set([
        Mounts::new("alpha", &["/api"]),
        Mounts::new("beta", &["/api/v1", "/beta"]).tolerant(),
    ])
    .expect("the tolerant extension carries on");

    assert_eq!(prefixes(&registered), ["/api", "/beta"]);
}

#[test]
fn route_mounts_returns_every_mount_in_registration_order() {
    let registered = build_set([
        Mounts::new("alpha", &["/alpha", "/shared-a"]),
        Mounts::new("beta", &["/beta"]),
    ])
    .expect("the mounts register");

    assert_eq!(prefixes(&registered), ["/alpha", "/shared-a", "/beta"]);
}

#[test]
fn route_mounts_follow_dependency_order() {
    let registered = build_set([
        Mounts::new("alpha", &["/alpha"]).requiring("beta"),
        Mounts::new("beta", &["/beta"]),
    ])
    .expect("the mounts register");

    assert_eq!(prefixes(&registered), ["/beta", "/alpha"]);
}

#[test]
fn an_empty_registration_offers_no_mounts() {
    assert!(route_mounts(&RegisteredExtensions::default()).is_empty());
}

#[test]
fn routes_are_built_from_the_advanced_extension_module_alone() {
    let mount = ripht::advanced::extension::RouteMount::new(
        MountPrefix::new("/built").expect("the prefix is valid"),
        owning_a_route(),
    );

    assert_eq!(mount.prefix().as_str(), "/built");
}

#[test]
fn refuses_routes_from_an_extension_that_did_not_declare_the_host_capability() {
    let error = refusal([Mounts::new("alpha", &["/alpha"]).undeclared()]);

    assert_eq!(error.code(), "extension.undeclared_capability");
    assert!(matches!(
        &error,
        ExtensionError::UndeclaredCapability { extension, capability, .. }
            if *extension == name("alpha") && *capability == Capability::Host
    ));
}

#[test]
fn an_undeclared_capability_is_not_wrapped() {
    let error = refusal([Mounts::new("alpha", &["/alpha"]).undeclared()]);

    assert!(error.source().is_none());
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
        [Capability::Host]
    );
}

#[test]
fn a_host_registry_debug_names_its_extension() {
    let seen = Arc::new(OnceLock::new());

    ExtensionSet::default()
        .extension(Inspector(Arc::clone(&seen)))
        .build()
        .expect("the set builds");

    let debug = &seen.get().expect("the extension registered").host_debug;

    assert!(debug.starts_with("HostRegistry"), "{debug}");
    assert!(debug.contains("alpha"), "{debug}");
}

#[test]
fn every_host_error_displays_its_text() {
    let table = [
        (
            refusal([Mounts::new("alpha", &["/alpha"]).undeclared()]),
            "extension.undeclared_capability",
            "extension alpha used the host capability without declaring it",
        ),
        (
            refusal([
                Mounts::new("alpha", &["/shared"]),
                Mounts::new("beta", &["/shared"]),
            ]),
            "extension.registration_conflict",
            r#"extension beta cannot register "/shared" in host: alpha already did"#,
        ),
        (
            ExtensionError::from(MountPrefix::new("/a?b").expect_err("the prefix is invalid")),
            "extension.invalid_mount_prefix",
            r#"mount prefix "/a?b" is invalid: a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/' (found '?')"#,
        ),
        (
            refusal([Mounts::new("alpha", &["/a/{id}"])]),
            "extension.registration_failed",
            r#"extension alpha failed to register: mount prefix "/a/{id}" is invalid: a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/' (found '{')"#,
        ),
    ];

    for (error, code, text) in table {
        assert_eq!(error.code(), code, "{error:?}");
        assert_eq!(error.to_string(), text, "{error:?}");
    }
}

#[test]
fn a_wrapped_prefix_error_reports_its_code_through_the_source() {
    let error = refusal([Mounts::new("alpha", &["/a/{id}"])]);

    assert_eq!(inner_code(&error), Some("extension.invalid_mount_prefix"));
}

/// Every string of at most `length` characters over `alphabet`.
fn strings_over(alphabet: &[char], length: usize) -> Vec<String> {
    let mut all = Vec::new();
    let mut layer = vec![String::new()];

    for _ in 0..length {
        layer = layer
            .iter()
            .flat_map(|prefix| {
                alphabet.iter().map(move |character| {
                    let mut longer = prefix.clone();

                    longer.push(*character);

                    longer
                })
            })
            .collect();

        all.extend(layer.iter().cloned());
    }

    all
}

/// Every prefix `MountPrefix` accepts from a small alphabet of the characters
/// that matter to a router: its own syntax, URL delimiters, and characters
/// outside ASCII.
fn accepted_prefixes() -> Vec<String> {
    let alphabet = [
        'a', '/', '-', '.', '_', '~', '{', '}', '*', ':', '?', '#', '%', ' ', '\u{e9}',
    ];

    strings_over(&alphabet, 4)
        .into_iter()
        .filter(|text| MountPrefix::new(text).is_ok())
        .collect()
}

#[test]
fn the_accepted_prefixes_include_deep_paths_and_dotted_segments() {
    let accepted = accepted_prefixes();

    assert!(accepted.iter().any(|prefix| prefix == "/a/a"));
    assert!(accepted.iter().any(|prefix| prefix == "/a.-"));
}

#[test]
fn no_accepted_prefix_has_a_dot_segment() {
    let offenders: Vec<String> = accepted_prefixes()
        .into_iter()
        .filter(|prefix| {
            prefix
                .split('/')
                .any(|segment| segment == "." || segment == "..")
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "accepted prefixes with a dot segment: {offenders:?}"
    );
}

#[test]
fn every_accepted_prefix_can_be_nested_into_a_router() {
    let refused: Vec<String> = accepted_prefixes()
        .into_iter()
        .filter(|prefix| {
            catch_unwind(|| Router::<()>::new().nest(prefix, owning_a_route())).is_err()
        })
        .collect();

    assert!(
        refused.is_empty(),
        "axum refuses accepted prefixes: {refused:?}"
    );
}

#[test]
fn every_accepted_prefix_can_be_registered() {
    let refused: Vec<String> = accepted_prefixes()
        .into_iter()
        .filter(|prefix| build([Mounts::new("alpha", &[prefix.as_str()])]).is_err())
        .collect();

    assert!(refused.is_empty(), "registration refuses {refused:?}");
}
