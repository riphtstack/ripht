use std::io;
use std::path::PathBuf;

use ripht_build::{
    RuntimeGcKeepReason, RuntimeGcLeftoverOutcome, RuntimeGenerationId,
    RuntimeGenerationSelectorError, RuntimeGenerationState, RuntimePublicationDisposition,
    RuntimePublicationStoreError, RuntimeStoreError,
};

type StoreError = RuntimeStoreError<io::Error>;

fn io_error() -> io::Error {
    io::Error::other("refused")
}

fn path() -> PathBuf {
    PathBuf::from("store")
}

fn generation() -> RuntimeGenerationId {
    RuntimeGenerationId::parse("a".repeat(64)).unwrap()
}

fn publication_errors() -> [(RuntimePublicationStoreError, &'static str); 6] {
    [
        (
            RuntimePublicationStoreError::PublisherBusy { root: path() },
            "store_busy",
        ),
        (
            RuntimePublicationStoreError::CurrentGenerationExists {
                root: path(),
                current: generation(),
            },
            "store_failed",
        ),
        (
            RuntimePublicationStoreError::UnsafePath {
                path: path(),
                reason: "symlink".to_owned(),
            },
            "store_failed",
        ),
        (
            RuntimePublicationStoreError::TransactionRetained {
                path: path(),
                reason: "ambiguous".to_owned(),
            },
            "store_failed",
        ),
        (
            RuntimePublicationStoreError::UnsupportedPlatform,
            "store_failed",
        ),
        (
            RuntimePublicationStoreError::Io {
                operation: "open",
                path: path(),
                source: io_error(),
            },
            "store_failed",
        ),
    ]
}

fn store_errors() -> Vec<(StoreError, &'static str)> {
    let mut errors = vec![
        (
            RuntimeStoreError::Storage(RuntimePublicationStoreError::PublisherBusy {
                root: path(),
            }),
            "store_busy",
        ),
        (
            RuntimeStoreError::Storage(RuntimePublicationStoreError::UnsupportedPlatform),
            "store_failed",
        ),
        (
            RuntimeStoreError::Validation {
                path: path(),
                source: io_error(),
            },
            "runtime_invalid",
        ),
        (
            RuntimeStoreError::Digest(RuntimeGenerationId::parse("x").unwrap_err()),
            "runtime_tree_invalid",
        ),
        (
            RuntimeStoreError::Selector(RuntimeGenerationSelectorError::Length { length: 1 }),
            "selector_invalid",
        ),
        (
            RuntimeStoreError::NotFound {
                selector: "aaaaaaaaaaaa".to_owned(),
            },
            "runtime_not_found",
        ),
        (
            RuntimeStoreError::Ambiguous {
                selector: "aaaaaaaaaaaa".to_owned(),
                candidates: vec![generation()],
            },
            "selector_ambiguous",
        ),
        (
            RuntimeStoreError::GenerationMissing {
                generation: generation(),
            },
            "runtime_not_found",
        ),
        (
            RuntimeStoreError::GenerationNotReady {
                generation: generation(),
                state: RuntimeGenerationState::Publishing,
            },
            "runtime_not_ready",
        ),
        (
            RuntimeStoreError::IdentityMismatch {
                generation: generation(),
                actual: generation(),
            },
            "runtime_identity_mismatch",
        ),
        (RuntimeStoreError::NoCurrentGeneration, "current_unusable"),
        (
            RuntimeStoreError::CurrentUnusable {
                reason: "dangling".to_owned(),
            },
            "current_unusable",
        ),
        (RuntimeStoreError::LeaseContended, "store_busy"),
        (
            RuntimeStoreError::NetworkFilesystem {
                path: path(),
                filesystem: "nfs".to_owned(),
            },
            "store_unsupported",
        ),
    ];

    #[cfg(unix)]
    errors.push((
        RuntimeStoreError::Identity {
            path: path(),
            source: ripht_build::TreeIdentityError::UnsafeRoot { path: path() },
        },
        "runtime_tree_invalid",
    ));

    errors
}

#[test]
fn publication_store_errors_have_stable_codes() {
    for (error, code) in publication_errors() {
        assert_eq!(error.code(), code, "{error:?}");
    }
}

#[test]
fn store_errors_have_stable_codes() {
    for (error, code) in store_errors() {
        assert_eq!(error.code(), code, "{error:?}");
    }
}

#[test]
fn generation_states_have_stable_codes() {
    let damaged = RuntimeGenerationState::Damaged {
        reason: "symlink".to_owned(),
    };

    assert_eq!(RuntimeGenerationState::Ready.code(), "ready");
    assert_eq!(RuntimeGenerationState::Publishing.code(), "publishing");
    assert_eq!(damaged.code(), "damaged");
    assert!(RuntimeGenerationState::Ready.is_ready());
    assert!(!RuntimeGenerationState::Publishing.is_ready());
    assert!(!damaged.is_ready());
    assert_eq!(RuntimeGenerationState::Ready.reason(), None);
    assert_eq!(RuntimeGenerationState::Publishing.reason(), None);
    assert_eq!(damaged.reason(), Some("symlink"));
}

#[test]
fn gc_keep_reasons_have_stable_codes() {
    let unsafe_entry = RuntimeGcKeepReason::Unsafe {
        reason: "symlink".to_owned(),
    };

    assert_eq!(RuntimeGcKeepReason::Current.code(), "current");
    assert_eq!(RuntimeGcKeepReason::Leased.code(), "leased");
    assert_eq!(unsafe_entry.code(), "unsafe");
    assert_eq!(RuntimeGcKeepReason::Current.reason(), None);
    assert_eq!(RuntimeGcKeepReason::Leased.reason(), None);
    assert_eq!(unsafe_entry.reason(), Some("symlink"));
}

#[test]
fn gc_leftover_outcomes_have_stable_codes() {
    assert_eq!(RuntimeGcLeftoverOutcome::Removed.code(), "removed");
    assert_eq!(RuntimeGcLeftoverOutcome::WouldRemove.code(), "would_remove");
    assert_eq!(RuntimeGcLeftoverOutcome::Leased.code(), "leased");
}

#[test]
fn publication_dispositions_have_stable_codes() {
    assert_eq!(RuntimePublicationDisposition::Published.code(), "published");
    assert_eq!(RuntimePublicationDisposition::Reused.code(), "reused");
}

/// Runtime assembly is Unix-only.
#[cfg(unix)]
mod assembly {
    use ripht_build::{
        ProviderOutputError, RuntimeAssemblyError, RuntimeBuildError, RuntimeBuildLockJsonError,
        RuntimeBuildLockProfileError, RuntimeRecipeError, RuntimeRecipeJsonError,
        StaticPhpCliLicenseError, StaticPhpCliOutputReadError, StaticPhpCliPrefixError,
    };
    use ripht_runtime_manifest::{
        ArtifactReferenceError, LicenseManifestJsonError, RuntimeProfileError,
        RuntimeProfileJsonError,
    };

    use super::*;

    fn json_error() -> serde_json::Error {
        serde_json::from_str::<()>("x").unwrap_err()
    }

    fn recipe_error() -> RuntimeRecipeError {
        RuntimeRecipeError::MissingField { field: "target" }
    }

    fn profile_error() -> RuntimeProfileError {
        RuntimeProfileError::MissingField { field: "target" }
    }

    fn assembly_errors() -> Vec<(RuntimeAssemblyError, &'static str)> {
        let worker = PathBuf::from("worker");

        vec![
            (
                RuntimeAssemblyError::Recipe(recipe_error()),
                "recipe_invalid",
            ),
            (
                RuntimeAssemblyError::RecipeJson(RuntimeRecipeJsonError::Json(json_error())),
                "recipe_invalid",
            ),
            (
                RuntimeAssemblyError::ProviderOutput(StaticPhpCliOutputReadError::Recipe(
                    RuntimeRecipeJsonError::Invalid(recipe_error()),
                )),
                "provider_output_invalid",
            ),
            (
                RuntimeAssemblyError::BuildLock(ProviderOutputError::RecipeIdentity(
                    RuntimeRecipeJsonError::Invalid(recipe_error()),
                )),
                "provider_output_invalid",
            ),
            (
                RuntimeAssemblyError::BuildLockJson(RuntimeBuildLockJsonError::Json(json_error())),
                "runtime_build_failed",
            ),
            (
                RuntimeAssemblyError::Prefix(StaticPhpCliPrefixError::Recipe(recipe_error())),
                "prefix_invalid",
            ),
            (
                RuntimeAssemblyError::WorkerMissing {
                    path: worker.clone(),
                },
                "worker_invalid",
            ),
            (
                RuntimeAssemblyError::WorkerNotRegular {
                    path: worker.clone(),
                },
                "worker_invalid",
            ),
            (
                RuntimeAssemblyError::WorkerNotExecutable {
                    path: worker.clone(),
                },
                "worker_invalid",
            ),
            (
                RuntimeAssemblyError::WorkerEmpty { path: worker },
                "worker_invalid",
            ),
            (
                RuntimeAssemblyError::ArtifactReference(ArtifactReferenceError::Empty),
                "runtime_build_failed",
            ),
            (
                RuntimeAssemblyError::Profile(profile_error()),
                "runtime_build_failed",
            ),
            (
                RuntimeAssemblyError::ProfileJson(RuntimeProfileJsonError::Json(json_error())),
                "runtime_build_failed",
            ),
            (
                RuntimeAssemblyError::BuildLockProfile(RuntimeBuildLockProfileError::Lock(
                    RuntimeBuildLockJsonError::Json(json_error()),
                )),
                "runtime_build_failed",
            ),
            (
                RuntimeAssemblyError::Licenses(StaticPhpCliLicenseError::RuntimeProfile(
                    profile_error(),
                )),
                "license_invalid",
            ),
            (
                RuntimeAssemblyError::LicenseJson(LicenseManifestJsonError::Json(json_error())),
                "license_invalid",
            ),
            (
                RuntimeAssemblyError::Io {
                    operation: "read",
                    path: path(),
                    source: io_error(),
                },
                "runtime_build_failed",
            ),
        ]
    }

    #[test]
    fn assembly_errors_have_stable_codes() {
        for (error, code) in assembly_errors() {
            assert_eq!(error.code(), code, "{error:?}");
        }
    }

    #[test]
    fn build_errors_take_the_code_of_the_failure_they_wrap() {
        for (error, code) in assembly_errors() {
            let error = RuntimeBuildError::<io::Error>::Assembly(error);

            assert_eq!(error.code(), code, "{error:?}");
        }

        for (error, code) in store_errors() {
            let error = RuntimeBuildError::Store(error);

            assert_eq!(error.code(), code, "{error:?}");
        }
    }
}
