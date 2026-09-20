#![cfg(feature = "serve")]

use ripht::advanced::extension::{MountPrefix, Router};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion,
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

fn inner_code(error: &ExtensionError) -> &'static str {
    match error {
        ExtensionError::Registration { error, .. } => error.code(),
        other => other.code(),
    }
}

fn build(extensions: impl IntoIterator<Item = Mounts>) -> Result<(), ExtensionError> {
    extensions
        .into_iter()
        .fold(ExtensionSet::default(), |set, extension| {
            set.extension(extension)
        })
        .build()
        .map(drop)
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

    assert_eq!(inner_code(&error), "extension.invalid_mount_prefix");
}

#[test]
fn refuses_the_same_prefix_from_two_extensions() {
    let error = build([
        Mounts::new("alpha", &["/shared"]),
        Mounts::new("beta", &["/shared"]),
    ])
    .unwrap_err();

    assert_eq!(inner_code(&error), "extension.registration_conflict");
}

#[test]
fn refuses_a_prefix_that_contains_another_whole_segment() {
    let error = build([
        Mounts::new("alpha", &["/api"]),
        Mounts::new("beta", &["/api/v1"]),
    ])
    .unwrap_err();

    assert_eq!(inner_code(&error), "extension.registration_conflict");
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

    assert_eq!(inner_code(&error), "extension.undeclared_capability");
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
