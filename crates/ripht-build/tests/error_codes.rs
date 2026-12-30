use std::io;
use std::path::PathBuf;

use ripht_build::{
    BuildId, BuildKeepReason, BuildPublicationDisposition, BuildPublicationStoreError, BuildState,
    BuildStoreError, CleanLeftoverOutcome,
};

type StoreError = BuildStoreError<io::Error>;

fn io_error() -> io::Error {
    io::Error::other("refused")
}

#[test]
fn a_formatted_error_chain_names_the_reason_once() {
    let error = BuildPublicationStoreError::Io {
        operation: "read",
        path: path(),
        source: io::Error::other("access refused\ntry another folder"),
    };
    assert!(std::error::Error::source(&error).is_none());
    let diagnostic = ripht_build::build_diagnostic(&error);
    assert!(diagnostic.contains("read store"), "{diagnostic}");
    assert_eq!(
        diagnostic
            .matches("access refused try another folder")
            .count(),
        1
    );
    assert_eq!(diagnostic.matches("refused").count(), 1);
}

fn path() -> PathBuf {
    PathBuf::from("store")
}

fn generation() -> BuildId {
    BuildId::parse("a".repeat(64)).unwrap()
}

fn publication_errors() -> [(BuildPublicationStoreError, &'static str); 6] {
    [
        (
            BuildPublicationStoreError::PublisherBusy { root: path() },
            "store_busy",
        ),
        (
            BuildPublicationStoreError::CurrentBuildExists {
                root: path(),
                current: generation(),
            },
            "store_failed",
        ),
        (
            BuildPublicationStoreError::UnsafePath {
                path: path(),
                reason: "symlink".to_owned(),
            },
            "store_failed",
        ),
        (
            BuildPublicationStoreError::TransactionRetained {
                path: path(),
                reason: "ambiguous".to_owned(),
            },
            "store_failed",
        ),
        (
            BuildPublicationStoreError::UnsupportedPlatform,
            "store_unsupported",
        ),
        (
            BuildPublicationStoreError::Io {
                operation: "open",
                path: path(),
                source: io_error(),
            },
            "store_failed",
        ),
    ]
}

fn store_errors() -> Vec<(StoreError, &'static str)> {
    #[cfg_attr(
        not(unix),
        expect(unused_mut, reason = "Unix adds platform-only errors")
    )]
    let mut errors = vec![
        (
            BuildStoreError::Storage(BuildPublicationStoreError::PublisherBusy { root: path() }),
            "store_busy",
        ),
        (
            BuildStoreError::Storage(BuildPublicationStoreError::UnsupportedPlatform),
            "store_unsupported",
        ),
        (
            BuildStoreError::Validation {
                path: path(),
                source: io_error(),
            },
            "build_invalid",
        ),
        (
            BuildStoreError::Digest(BuildId::parse("x").unwrap_err()),
            "build_tree_invalid",
        ),
        (
            BuildStoreError::NotFound {
                selector: "aaaaaaaaaaaa".to_owned(),
            },
            "build_not_found",
        ),
        (
            BuildStoreError::Ambiguous {
                selector: "aaaaaaaaaaaa".to_owned(),
                candidates: vec![generation()],
            },
            "selector_ambiguous",
        ),
        (
            BuildStoreError::BuildMissing {
                build_id: generation(),
            },
            "build_not_found",
        ),
        (
            BuildStoreError::BuildNotReady {
                build_id: generation(),
                state: BuildState::Publishing,
            },
            "build_not_ready",
        ),
        (
            BuildStoreError::IdentityMismatch {
                build_id: generation(),
                actual: generation(),
            },
            "build_identity_mismatch",
        ),
        (BuildStoreError::NoCurrentBuild, "current_unusable"),
        (
            BuildStoreError::CurrentUnusable {
                reason: "dangling".to_owned(),
            },
            "current_unusable",
        ),
        (BuildStoreError::LeaseContended, "store_busy"),
        (
            BuildStoreError::NetworkFilesystem {
                path: path(),
                filesystem: "nfs".to_owned(),
            },
            "store_unsupported",
        ),
    ];

    #[cfg(unix)]
    errors.push((
        BuildStoreError::Identity {
            path: path(),
            source: ripht_build::TreeIdentityError::UnsafeRoot { path: path() },
        },
        "build_tree_invalid",
    ));

    errors
}

#[test]
fn publication_store_errors_have_stable_codes() {
    for (error, code) in publication_errors() {
        assert_eq!(error.code(), code, "{error:?}");
        assert!(BuildPublicationStoreError::ALL_CODES.contains(&code));
    }
}

#[test]
fn store_errors_have_stable_codes() {
    for (error, code) in store_errors() {
        assert_eq!(error.code(), code, "{error:?}");
        assert!(StoreError::ALL_CODES.contains(&code));
    }
}

#[test]
fn generation_states_have_stable_codes() {
    let damaged = BuildState::Damaged {
        reason: "symlink".to_owned(),
    };

    assert_eq!(BuildState::Ready.code(), "ready");
    assert_eq!(BuildState::Publishing.code(), "publishing");
    assert_eq!(damaged.code(), "damaged");
    assert_eq!(BuildState::Ready.reason(), None);
    assert_eq!(BuildState::Publishing.reason(), None);
    assert_eq!(damaged.reason(), Some("symlink"));
}

#[test]
fn gc_keep_reasons_have_stable_codes() {
    let unsafe_entry = BuildKeepReason::Unsafe {
        reason: "symlink".to_owned(),
    };

    assert_eq!(BuildKeepReason::Current.code(), "current");
    assert_eq!(BuildKeepReason::Leased.code(), "leased");
    assert_eq!(unsafe_entry.code(), "unsafe");
    assert_eq!(BuildKeepReason::Current.reason(), None);
    assert_eq!(BuildKeepReason::Leased.reason(), None);
    assert_eq!(unsafe_entry.reason(), Some("symlink"));
}

#[test]
fn gc_leftover_outcomes_have_stable_codes() {
    let refused = CleanLeftoverOutcome::NotRemoved {
        reason: "Permission denied".to_owned(),
    };

    assert_eq!(CleanLeftoverOutcome::Removed.code(), "removed");
    assert_eq!(CleanLeftoverOutcome::WouldRemove.code(), "would_remove");
    assert_eq!(CleanLeftoverOutcome::Leased.code(), "leased");
    assert_eq!(refused.code(), "not_removed");
    assert_eq!(CleanLeftoverOutcome::Leased.reason(), None);
    assert_eq!(refused.reason(), Some("Permission denied"));
}

#[test]
fn publication_dispositions_have_stable_codes() {
    assert_eq!(BuildPublicationDisposition::Published.code(), "published");
    assert_eq!(BuildPublicationDisposition::Reused.code(), "reused");
}

/// Runtime assembly is Unix-only.
#[cfg(unix)]
mod assembly {
    use ripht_build::{
        BuildTreeError, RuntimeBuildLockJsonError, RuntimeBuildLockProfileError,
        RuntimeRecipeError, RuntimeRecipeJsonError, static_php_cli,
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

    fn assembly_errors() -> Vec<(BuildTreeError, &'static str)> {
        let worker = PathBuf::from("worker");

        vec![
            (
                BuildTreeError::RecipeJson(RuntimeRecipeJsonError::Json(json_error())),
                "recipe_invalid",
            ),
            (
                BuildTreeError::BuildLockJson(RuntimeBuildLockJsonError::Json(json_error())),
                "build_failed",
            ),
            (
                BuildTreeError::Prefix(static_php_cli::PrefixError::Recipe(recipe_error())),
                "prefix_invalid",
            ),
            (
                BuildTreeError::WorkerMissing {
                    path: worker.clone(),
                },
                "worker_invalid",
            ),
            (
                BuildTreeError::WorkerNotRegular {
                    path: worker.clone(),
                },
                "worker_invalid",
            ),
            (
                BuildTreeError::WorkerNotExecutable {
                    path: worker.clone(),
                },
                "worker_invalid",
            ),
            (
                BuildTreeError::WorkerEmpty { path: worker },
                "worker_invalid",
            ),
            (
                BuildTreeError::ArtifactReference(ArtifactReferenceError::Empty),
                "build_failed",
            ),
            (BuildTreeError::Profile(profile_error()), "build_failed"),
            (
                BuildTreeError::ProfileJson(RuntimeProfileJsonError::Json(json_error())),
                "build_failed",
            ),
            (
                BuildTreeError::BuildLockProfile(RuntimeBuildLockProfileError::Lock(
                    RuntimeBuildLockJsonError::Json(json_error()),
                )),
                "build_failed",
            ),
            (
                BuildTreeError::Licenses(static_php_cli::LicenseError::RuntimeProfile(
                    profile_error(),
                )),
                "license_invalid",
            ),
            (
                BuildTreeError::LicenseJson(LicenseManifestJsonError::Json(json_error())),
                "license_invalid",
            ),
            (
                BuildTreeError::Io {
                    operation: "read",
                    path: path(),
                    source: io_error(),
                },
                "build_failed",
            ),
        ]
    }

    #[test]
    fn assembly_errors_have_stable_codes() {
        for (error, code) in assembly_errors() {
            assert_eq!(error.code(), code, "{error:?}");
        }
    }
}
