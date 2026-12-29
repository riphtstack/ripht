#![cfg(feature = "native")]

mod support;

use ripht::advanced::extension::{DuplexSocket, worker_fingerprint};
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionRegistry, ExtensionVersion,
};
use support::{name, refusal_of, set_of};

fn echo(input: &[u8]) -> Result<Vec<u8>, String> {
    Ok(input.to_vec())
}

fn close(_endpoint: DuplexSocket) {}

/// Registers each listed duplex endpoint, then each listed offload job.
struct Claiming {
    descriptor: ExtensionDescriptor,
    endpoints: Vec<String>,
    jobs: Vec<String>,
}

impl Claiming {
    fn new(text: &str, capabilities: &[Capability]) -> Self {
        let descriptor = ExtensionDescriptor::new(name(text), ExtensionVersion::new(1, 0, 0));

        Self {
            descriptor: capabilities
                .iter()
                .fold(descriptor, |descriptor, capability| {
                    descriptor.declares(*capability)
                }),
            endpoints: Vec::new(),
            jobs: Vec::new(),
        }
    }

    fn endpoints(mut self, endpoints: &[&str]) -> Self {
        self.endpoints = endpoints.iter().map(ToString::to_string).collect();

        self
    }

    fn jobs(mut self, jobs: &[&str]) -> Self {
        self.jobs = jobs.iter().map(ToString::to_string).collect();

        self
    }
}

impl Extension for Claiming {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        for endpoint in &self.endpoints {
            registry.duplex()?.register(endpoint, close)?;
        }
        for job in &self.jobs {
            registry.offload()?.register(job, echo)?;
        }

        Ok(())
    }
}

fn streams(text: &str) -> Claiming {
    Claiming::new(text, &[Capability::Duplex])
}

fn jobs(text: &str) -> Claiming {
    Claiming::new(text, &[Capability::Offload])
}

/// Duplex handlers and offload jobs run inside the worker, so either
/// declaration changes what the worker runs.
#[test]
fn duplex_and_offload_extensions_enter_the_worker_fingerprint() {
    let registered = set_of([
        streams("streams"),
        jobs("jobs"),
        Claiming::new("natives", &[Capability::PhpNative]),
    ])
    .build()
    .expect("the extensions register");

    assert_eq!(
        worker_fingerprint(&registered),
        "jobs@1.0.0;natives@1.0.0;streams@1.0.0"
    );
}

#[test]
fn an_endpoint_or_a_job_that_cannot_register_is_refused() {
    let natives = || Claiming::new("natives", &[Capability::PhpNative]);

    for (extensions, code, text) in [
        (
            vec![natives().endpoints(&["probe"])],
            "extension_undeclared_capability",
            "extension natives used the duplex capability without declaring it",
        ),
        (
            vec![natives().jobs(&["probe"])],
            "extension_undeclared_capability",
            "extension natives used the offload capability without declaring it",
        ),
        (
            vec![
                streams("beta").endpoints(&["probe"]),
                streams("alpha").endpoints(&["probe"]),
            ],
            "extension_registration_conflict",
            r#"extension beta cannot register "probe" in duplex: alpha already did"#,
        ),
        (
            vec![
                jobs("beta").jobs(&["probe"]),
                jobs("alpha").jobs(&["probe"]),
            ],
            "extension_registration_conflict",
            r#"extension beta cannot register "probe" in offload: alpha already did"#,
        ),
        (
            vec![streams("alpha").endpoints(&["probe", "probe"])],
            "extension_registration_conflict",
            r#"extension alpha cannot register "probe" in duplex: alpha already did"#,
        ),
        (
            vec![jobs("alpha").jobs(&["probe", "probe"])],
            "extension_registration_conflict",
            r#"extension alpha cannot register "probe" in offload: alpha already did"#,
        ),
        (
            vec![streams("alpha").endpoints(&["1x"])],
            "extension_invalid_registration",
            r#"extension alpha cannot register "1x" in duplex: must start with a lowercase ASCII letter"#,
        ),
        (
            vec![jobs("alpha").jobs(&["1x"])],
            "extension_invalid_registration",
            r#"extension alpha cannot register "1x" in offload: must start with a lowercase ASCII letter"#,
        ),
    ] {
        let error = refusal_of(set_of(extensions));

        assert_eq!((error.code(), error.to_string().as_str()), (code, text));
    }
}

/// Jobs and duplex endpoints are separate namespaces: one name may be both.
#[test]
fn an_offload_job_and_a_duplex_endpoint_may_share_a_name() {
    let both = Claiming::new("alpha", &[Capability::Duplex, Capability::Offload])
        .endpoints(&["probe", "probe-2"])
        .jobs(&["probe", "probe-2"]);
    let registered = set_of([both]).build();

    assert!(registered.is_ok(), "{registered:?}");
}
