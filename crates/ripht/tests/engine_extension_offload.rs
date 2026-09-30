#![cfg(all(
    feature = "native-functions",
    any(target_os = "linux", target_os = "macos")
))]

mod support;

use std::os::fd::OwnedFd;

use ripht::advanced::extension::{OffloadJob, worker_fingerprint};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionVersion,
};
use support::{name, refusal_of, set_of};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

fn echo(input: &[u8]) -> Result<Vec<u8>, String> {
    Ok(input.to_vec())
}

const ECHO: OffloadJob = echo;

fn close(_endpoint: OwnedFd) {}

/// Declares its capabilities, then registers each listed offload job and duplex
/// endpoint in order.
struct Claiming {
    descriptor: ExtensionDescriptor,
    jobs: Vec<String>,
    endpoints: Vec<String>,
}

impl EngineExtension for Claiming {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        if !self.jobs.is_empty() {
            let mut offload = registry.offload()?;

            for job in &self.jobs {
                offload.job(job, ECHO)?;
            }
        }

        if !self.endpoints.is_empty() {
            let mut duplex = registry.duplex()?;

            for endpoint in &self.endpoints {
                duplex.endpoint(endpoint, close)?;
            }
        }

        Ok(())
    }
}

fn claiming(text: &str, capability: Capability, jobs: &[&str]) -> Claiming {
    Claiming {
        descriptor: ExtensionDescriptor::new(name(text), ONE).declares(capability),
        jobs: jobs.iter().map(ToString::to_string).collect(),
        endpoints: Vec::new(),
    }
}

fn job_refusal(job: &str) -> ExtensionError {
    refusal_of(set_of([claiming("alpha", Capability::Offload, &[job])]))
}

/// An offload job runs on the worker's pool threads, so an extension that only
/// declares `Offload` changes what the worker runs and must appear in its
/// fingerprint.
#[test]
fn an_offload_only_extension_enters_the_worker_fingerprint() {
    let registered = set_of([claiming("jobs", Capability::Offload, &[])])
        .build()
        .expect("the extension registers");

    assert_eq!(worker_fingerprint(&registered), "jobs@1.0.0");
}

#[test]
fn a_php_native_only_extension_calling_offload_is_refused() {
    let error = refusal_of(set_of([claiming(
        "natives",
        Capability::PhpNative,
        &["probe"],
    )]));

    assert_eq!(error.code(), "extension.undeclared_capability");
    assert!(matches!(
        &error,
        ExtensionError::UndeclaredCapability { extension, capability, .. }
            if *extension == name("natives") && *capability == Capability::Offload
    ));
    assert_eq!(
        error.to_string(),
        "extension natives used the offload capability without declaring it"
    );
}

/// `alpha` registers before `beta` in either insertion order, so the report is
/// the same: `beta` is refused and `alpha` owns the job.
#[test]
fn a_repeated_job_is_a_conflict_in_either_order() {
    let alpha_then_beta = refusal_of(set_of([
        claiming("alpha", Capability::Offload, &["probe"]),
        claiming("beta", Capability::Offload, &["probe"]),
    ]));
    let beta_then_alpha = refusal_of(set_of([
        claiming("beta", Capability::Offload, &["probe"]),
        claiming("alpha", Capability::Offload, &["probe"]),
    ]));

    for error in [&alpha_then_beta, &beta_then_alpha] {
        assert_eq!(error.code(), "extension.registration_conflict");
        assert!(matches!(
            error,
            ExtensionError::RegistrationConflict { extension, owner, capability, key, .. }
                if *extension == name("beta")
                    && *owner == name("alpha")
                    && *capability == Capability::Offload
                    && key == "probe"
        ));
    }

    assert_eq!(
        alpha_then_beta.to_string(),
        r#"extension beta cannot register "probe" in offload: alpha already did"#
    );
    assert_eq!(alpha_then_beta.to_string(), beta_then_alpha.to_string());
}

#[test]
fn a_job_repeated_by_its_own_extension_is_a_conflict() {
    let error = refusal_of(set_of([claiming(
        "alpha",
        Capability::Offload,
        &["probe", "probe"],
    )]));

    assert!(matches!(
        &error,
        ExtensionError::RegistrationConflict { extension, owner, capability, key, .. }
            if *extension == name("alpha")
                && *owner == name("alpha")
                && *capability == Capability::Offload
                && key == "probe"
    ));
}

#[test]
fn an_invalid_job_name_is_refused_with_the_extension_name_rule() {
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

    for (job, rule) in table {
        let error = job_refusal(job);
        let as_extension_name =
            ExtensionName::new(job).expect_err("the extension-name rule refuses it too");

        assert_eq!(error.code(), "extension.invalid_registration", "{job:?}");
        assert!(
            matches!(
                &error,
                ExtensionError::InvalidRegistration { extension, capability, reason, .. }
                    if *extension == name("alpha")
                        && *capability == Capability::Offload
                        && *reason == rule
            ),
            "{job:?}: {error:?}"
        );
        assert!(
            matches!(
                &as_extension_name,
                ExtensionError::InvalidName { reason, .. } if reason == rule
            ),
            "{job:?}: {as_extension_name:?}"
        );
    }

    assert_eq!(
        job_refusal("1x").to_string(),
        "extension alpha made an invalid offload registration: must start with a lowercase ASCII letter"
    );
}

#[test]
fn a_sixty_four_byte_job_name_is_accepted() {
    let longest = "a".repeat(64);
    let registered = set_of([claiming("alpha", Capability::Offload, &[&longest])]).build();

    assert!(registered.is_ok(), "{registered:?}");
}

/// Jobs and duplex endpoints are separate namespaces: one name may be both.
#[test]
fn an_offload_job_and_a_duplex_endpoint_may_share_a_name() {
    let both = Claiming {
        descriptor: ExtensionDescriptor::new(name("alpha"), ONE)
            .declares(Capability::Offload)
            .declares(Capability::Duplex),
        jobs: vec!["probe".to_string()],
        endpoints: vec!["probe".to_string()],
    };
    let registered = set_of([both]).build();

    assert!(registered.is_ok(), "{registered:?}");
}
