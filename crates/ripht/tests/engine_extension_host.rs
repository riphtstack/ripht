#![cfg(feature = "serve")]

use std::error::Error;

use ripht::advanced::extension::{MountPrefix, MountPrefixError, Router, route_mounts, routing};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};

struct Mounts {
    name: &'static str,
    declared: bool,
    prefixes: &'static [&'static str],
}

impl Mounts {
    fn new(name: &'static str, prefixes: &'static [&'static str]) -> Self {
        Self {
            name,
            declared: true,
            prefixes,
        }
    }

    fn undeclared(mut self) -> Self {
        self.declared = false;

        self
    }
}

impl EngineExtension for Mounts {
    fn descriptor(&self) -> ExtensionDescriptor {
        let descriptor = ExtensionDescriptor::new(
            ExtensionName::new(self.name).expect("test names are valid"),
            ExtensionVersion::new(1, 0, 0),
        );

        if self.declared {
            return descriptor.declares(Capability::Host);
        }

        descriptor
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        for prefix in self.prefixes {
            registry
                .host()?
                .mount(MountPrefix::new(prefix)?, Router::new())?;
        }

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

#[test]
fn accepts_distinct_prefixes() {
    let outcome = build([
        Mounts::new("alpha", &["/alpha", "/shared-a"]),
        Mounts::new("beta", &["/beta", "/shared-b/deep"]),
    ]);

    assert!(outcome.is_ok());
}

#[test]
fn a_malformed_prefix_cannot_be_built() {
    for prefix in [
        "", "/", "alpha", "/alpha/", "/a//b", "/a b", "/{id}", "/a/*", "/:tenant", "/a/:id",
        "/a?b", "/a#b", "/a%2Fb", "/ünï",
    ] {
        assert!(MountPrefix::new(prefix).is_err(), "{prefix:?}");
    }
}

#[test]
fn a_malformed_prefix_propagates_through_registration() {
    let prefixes: &'static [&'static str] = &["/alpha", "/a/{id}"];
    let error = build([Mounts::new("alpha", prefixes)]).unwrap_err();

    assert_eq!(error.code(), "extension.registration_failed");
    assert!(matches!(
        error.source().and_then(|source| source.downcast_ref::<ExtensionError>()),
        Some(ExtensionError::InvalidMountPrefix(refused)) if refused.prefix() == "/a/{id}"
    ));
    assert!(
        error
            .to_string()
            .starts_with("extension alpha failed to register: ")
    );
}

#[test]
fn a_prefix_error_converts_into_an_extension_error() {
    let refused: MountPrefixError = MountPrefix::new("/a?b").unwrap_err();

    let error = ExtensionError::from(refused);

    assert_eq!(error.code(), "extension.invalid_mount_prefix");
}

#[test]
fn refuses_the_same_prefix_from_two_extensions() {
    let error = build([
        Mounts::new("alpha", &["/shared"]),
        Mounts::new("beta", &["/shared"]),
    ])
    .unwrap_err();

    assert_eq!(error.code(), "extension.registration_conflict");
}

#[test]
fn refuses_a_prefix_that_contains_another_whole_segment() {
    let error = build([
        Mounts::new("alpha", &["/api"]),
        Mounts::new("beta", &["/api/v1"]),
    ])
    .unwrap_err();

    assert_eq!(error.code(), "extension.registration_conflict");
}

#[test]
fn refuses_overlapping_prefixes_within_one_extension() {
    let error = build([Mounts::new("alpha", &["/api/v1", "/api"])]).unwrap_err();

    assert_eq!(error.code(), "extension.registration_conflict");
    assert_eq!(
        error.to_string(),
        "extension alpha cannot register \"/api\" in host: alpha already did"
    );
}

#[test]
fn route_mounts_returns_every_mount_in_registration_order() {
    let registered = build_set([
        Mounts::new("alpha", &["/alpha", "/shared-a"]),
        Mounts::new("beta", &["/beta"]),
    ])
    .unwrap();

    let prefixes: Vec<String> = route_mounts(&registered)
        .iter()
        .map(|mount| mount.prefix().to_string())
        .collect();

    assert_eq!(prefixes, ["/alpha", "/shared-a", "/beta"]);
}

#[test]
fn routes_are_built_from_the_advanced_extension_module_alone() {
    let router: Router = Router::new().route("/ping", routing::get(|| async { "pong" }));

    let mount =
        ripht::advanced::extension::RouteMount::new(MountPrefix::new("/built").unwrap(), router);

    assert_eq!(mount.prefix().as_str(), "/built");
}

#[test]
fn allows_prefixes_that_only_share_leading_characters() {
    let outcome = build([
        Mounts::new("alpha", &["/api"]),
        Mounts::new("beta", &["/api-v2"]),
    ]);

    assert!(outcome.is_ok());
}

#[test]
fn refuses_routes_from_an_extension_that_did_not_declare_the_host_capability() {
    let error = build([Mounts::new("alpha", &["/alpha"]).undeclared()]).unwrap_err();

    assert_eq!(error.code(), "extension.undeclared_capability");
}

#[test]
fn every_accepted_prefix_can_be_nested_into_a_router() {
    for prefix in ["/alpha", "/a-b_c", "/a/b/c", "/v1.2", "/a~b"] {
        let prefixes: &'static [&'static str] = Box::leak(vec![prefix].into_boxed_slice());

        assert!(
            build([Mounts::new("alpha", prefixes)]).is_ok(),
            "{prefix:?}"
        );

        let nested = std::panic::catch_unwind(|| Router::<()>::new().nest(prefix, Router::new()));

        assert!(
            nested.is_ok(),
            "{prefix:?} was accepted but axum refuses it"
        );
    }
}
