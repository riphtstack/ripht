#![cfg(feature = "serve")]

mod support;

use std::panic::catch_unwind;

use ripht::advanced::extension::{Router, route_mounts, routing};
use ripht::advanced::serve::MountPrefix;
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionRegistry,
    ExtensionVersion, RegisteredExtensions,
};
use support::{name, refusal_of, set_of};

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

impl Extension for Mounts {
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

fn prefixes(registered: &RegisteredExtensions) -> Vec<String> {
    route_mounts(registered)
        .iter()
        .map(|mount| mount.prefix().to_string())
        .collect()
}

/// `/api`, `/api-v2` and `/apix` share characters and no path segment.
#[test]
fn mounts_register_dependencies_first_then_in_the_order_given() {
    let registered = set_of([
        Mounts::new("alpha", &["/api-v2", "/apix"]).requiring("beta"),
        Mounts::new("beta", &["/beta/deep", "/api"]),
    ])
    .build()
    .expect("the mounts register");

    assert_eq!(
        prefixes(&registered),
        ["/beta/deep", "/api", "/api-v2", "/apix"]
    );
}

#[test]
fn a_mount_that_cannot_register_is_refused() {
    for (extensions, code, text) in [
        (
            vec![Mounts::new("alpha", &["/alpha"]).undeclared()],
            "extension_undeclared_capability",
            "extension alpha used the host capability without declaring it",
        ),
        (
            vec![
                Mounts::new("alpha", &["/shared"]),
                Mounts::new("beta", &["/shared"]),
            ],
            "extension_registration_conflict",
            r#"extension beta cannot register "/shared" in host: alpha already did"#,
        ),
        (
            vec![
                Mounts::new("alpha", &["/api/v1"]),
                Mounts::new("beta", &["/api"]),
            ],
            "extension_registration_conflict",
            r#"extension beta cannot register "/api" in host: alpha already did"#,
        ),
        (
            vec![Mounts::new("alpha", &["/api", "/api/v1"])],
            "extension_registration_conflict",
            r#"extension alpha cannot register "/api/v1" in host: alpha already did"#,
        ),
        (
            vec![Mounts::new("alpha", &["/alpha", "/a/{id}"])],
            "extension_registration_failed",
            r#"extension alpha failed to register: mount prefix "/a/{id}" is invalid: a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/' (found '{')"#,
        ),
    ] {
        let error = refusal_of(set_of(extensions));

        assert_eq!((error.code(), error.to_string().as_str()), (code, text));
    }
}

#[test]
fn a_refused_mount_leaves_the_earlier_mounts_registered() {
    let registered = set_of([
        Mounts::new("alpha", &["/api"]),
        Mounts::new("beta", &["/api/v1", "/beta"]).tolerant(),
    ])
    .build()
    .expect("the tolerant extension carries on");

    assert_eq!(prefixes(&registered), ["/api", "/beta"]);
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

/// The alphabet holds a router's own syntax, URL delimiters and a character
/// outside ASCII.
#[test]
fn every_accepted_prefix_nests_into_a_router_and_has_no_dot_segment() {
    let alphabet = [
        'a', '/', '-', '.', '_', '~', '{', '}', '*', ':', '?', '#', '%', ' ', '\u{e9}',
    ];
    let accepted: Vec<String> = strings_over(&alphabet, 4)
        .into_iter()
        .filter(|text| MountPrefix::new(text).is_ok())
        .collect();

    for deep_or_dotted in ["/a/a", "/a.-"] {
        assert!(accepted.iter().any(|prefix| prefix == deep_or_dotted));
    }
    for prefix in accepted {
        assert!(
            !prefix
                .split('/')
                .any(|segment| matches!(segment, "." | "..")),
            "{prefix} has a dot segment"
        );
        assert!(
            catch_unwind(|| Router::<()>::new().nest(&prefix, owning_a_route())).is_ok(),
            "axum refuses {prefix}"
        );
    }
}
