//! An error's text holds what caused it, and `source` returns only a cause the
//! text leaves out: a program that prints the whole chain prints nothing twice.

use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use ripht_host::process::{ProcessIdentityError, ProcessTopologyError};
use ripht_host::{
    AdmissionError, PoolBuildError, PoolError, RequestProjectionError, ResolverBuildError,
    ResolverConfig, RollError, RuntimeError, ServeResolver, ShutdownError, StaticFileError,
    WorkerProtocolError,
};
use strict_path::StrictPathError;

fn full() -> io::Error {
    io::Error::other("the disk is full")
}

fn unresolved() -> StrictPathError {
    StrictPathError::PathResolutionError {
        path: "public".into(),
        source: full(),
    }
}

#[track_caller]
fn assert_only_the_text_holds(error: impl Error, cause: &str) {
    assert!(error.to_string().contains(cause), "{error}");
    assert!(error.source().is_none(), "{error}");
}

#[test]
fn a_runtime_error_prints_its_cause_once() {
    for error in [
        RuntimeError::Io(full()),
        RuntimeError::WorkerNotStarted {
            program: "/build/worker".into(),
            missing_dir: None,
            source: full(),
        },
        RuntimeError::WorkerApplicationStdout(full()),
        RuntimeError::Protocol(WorkerProtocolError::Io(full())),
        RuntimeError::StopFailures(vec![(4, full().to_string())]),
        RuntimeError::SpawnCleanup(vec![format!("wait failed: {}", full())]),
    ] {
        assert_only_the_text_holds(error, "the disk is full");
    }

    let invalid = RequestProjectionError::InvalidMethod;
    let cause = invalid.to_string();
    assert_only_the_text_holds(RuntimeError::RequestFrame(invalid), &cause);
    let fixed = PoolBuildError::FixedCountRequired;
    assert_only_the_text_holds(RuntimeError::PoolBuild(fixed), &fixed.to_string());
    let unknown = PoolError::UnknownSlot;
    assert_only_the_text_holds(RuntimeError::Pool(unknown), &unknown.to_string());
    let queue = AdmissionError::QueueFull;
    assert_only_the_text_holds(RuntimeError::Admission(queue), &queue.to_string());
    let exhausted = ShutdownError::RevisionExhausted;
    assert_only_the_text_holds(RuntimeError::Shutdown(exhausted), &exhausted.to_string());
}

#[test]
fn a_failed_cleanup_prints_both_failures_once() {
    let error = RuntimeError::Cleanup {
        operation: Box::new(RuntimeError::Io(full())),
        cleanup: Box::new(RuntimeError::UnexpectedEof),
    };

    assert_eq!(
        error.to_string(),
        "worker operation failed (worker I/O failed: the disk is full) and cleanup failed \
         (worker stream ended before completion)"
    );
    assert!(error.source().is_none());
}

#[test]
fn workers_left_running_are_named_with_the_reason() {
    let stop = RuntimeError::StopFailures(vec![
        (0, "wait failed: no such process".to_owned()),
        (3, "kill failed: not permitted".to_owned()),
    ]);
    let spawn = RuntimeError::SpawnCleanup(vec![
        "kill failed: not permitted".to_owned(),
        "wait failed: no such process".to_owned(),
    ]);

    assert_eq!(
        stop.to_string(),
        "could not stop every worker: slot 0: wait failed: no such process; \
         slot 3: kill failed: not permitted"
    );
    assert_eq!(
        spawn.to_string(),
        "could not clean up a worker that did not start: kill failed: not permitted; \
         wait failed: no such process"
    );
}

#[test]
fn a_resolver_error_prints_its_cause_once() {
    let path = || PathBuf::from("public");
    let front_controller = || PathBuf::from("public/index.php");

    for error in [
        ResolverBuildError::PublicRootInvalid {
            path: path(),
            source: unresolved(),
        },
        ResolverBuildError::PublicRootUnresolvable {
            path: path(),
            source: full(),
        },
        ResolverBuildError::PublicRootOpen {
            path: path(),
            source: full(),
        },
        ResolverBuildError::FrontControllerInvalid {
            front_controller: front_controller(),
            source: full(),
        },
        ResolverBuildError::FrontControllerEscapesPublicRoot {
            front_controller: front_controller(),
            source: unresolved(),
        },
    ] {
        assert_only_the_text_holds(error, "the disk is full");
    }
}

#[test]
fn a_public_root_error_says_what_is_wrong_with_the_path() {
    let root = tempfile::tempdir().expect("temporary directory");
    let public = root.path().join("public");
    let refused = || {
        ServeResolver::new(root.path(), &ResolverConfig::default())
            .err()
            .expect("a refused public root")
            .to_string()
    };

    assert_eq!(
        refused(),
        format!(
            "public root `{}` is invalid: it does not exist",
            public.display()
        )
    );

    std::fs::write(&public, "a file").expect("public");
    assert_eq!(
        refused(),
        format!(
            "public root `{}` is invalid: it is not a directory",
            public.display()
        )
    );
}

#[test]
fn a_roll_error_prints_its_cause_once() {
    let unopened = ResolverBuildError::PublicRootOpen {
        path: "public".into(),
        source: full(),
    };
    let failed = |slot| RollError::ReplacementFailed {
        slot,
        source: RuntimeError::Io(full()),
    };

    for error in [
        RollError::PublicRoot(Arc::new(unopened)),
        failed(Some(1)),
        failed(None),
        RollError::Runtime(RuntimeError::Io(full())),
    ] {
        assert_only_the_text_holds(error, "the disk is full");
    }
}

#[tokio::test]
async fn a_static_file_error_prints_its_cause_once() {
    for error in [
        StaticFileError::Open(full()),
        StaticFileError::Metadata(full()),
        StaticFileError::Seek(full()),
    ] {
        assert_only_the_text_holds(error, "the disk is full");
    }

    let task = tokio::spawn(std::future::pending::<()>());
    task.abort();
    let canceled = task.await.expect_err("the task was aborted");
    let cause = canceled.to_string();
    assert_only_the_text_holds(StaticFileError::OpenTask(canceled), &cause);
}

#[test]
fn a_topology_error_prints_its_cause_once() {
    let identity = ProcessIdentityError::InvalidPid(0);
    let cause = identity.to_string();

    assert_only_the_text_holds(ProcessTopologyError::Identity(identity), &cause);
}

#[cfg(unix)]
#[test]
fn a_registry_error_prints_its_cause_once() {
    use ripht_host::process::{ProcessIdentity, ProcessRegistryError};

    let program = || "worker".into();

    for error in [
        ProcessRegistryError::Spawn {
            program: program(),
            source: full(),
        },
        ProcessRegistryError::Capture {
            program: program(),
            source: full(),
        },
        ProcessRegistryError::Wait {
            program: program(),
            pid: 7,
            source: full(),
        },
        ProcessRegistryError::GroupSignal {
            program: program(),
            identity: ProcessIdentity::current().expect("this process"),
            source: full(),
        },
        ProcessRegistryError::Cleanup {
            program: program(),
            pid: 7,
            source: full(),
        },
    ] {
        assert_only_the_text_holds(error, "the disk is full");
    }

    let identity = ProcessIdentityError::InvalidPid(0);
    let cause = identity.to_string();
    assert_only_the_text_holds(ProcessRegistryError::Identity(identity), &cause);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_process_event_error_prints_its_cause_once() {
    use ripht_host::process::events::{ProcessEventError, ProcessEventOperation};

    let refused = ProcessEventError::Kernel {
        operation: ProcessEventOperation::CreateWaitSet,
        source: full(),
    };
    assert_only_the_text_holds(refused, "the disk is full");

    let identity = ProcessIdentityError::InvalidPid(0);
    let cause = identity.to_string();
    assert_only_the_text_holds(ProcessEventError::Identity(identity), &cause);
}

#[cfg(unix)]
#[test]
fn a_managed_service_error_prints_its_cause_once() {
    use ripht_host::managed_service::{CleanupError, LaunchError};
    use ripht_host::process::ProcessRegistryError;
    use ripht_host::service_endpoint::{ClientError, EndpointError};

    let unread = || ProcessRegistryError::Wait {
        program: "service".into(),
        pid: 7,
        source: full(),
    };
    assert_only_the_text_holds(LaunchError::ChildEvents(full()), "the disk is full");
    assert_only_the_text_holds(LaunchError::Process(unread()), "the disk is full");
    assert_only_the_text_holds(
        CleanupError::Operation(Arc::new(unread())),
        "the disk is full",
    );
    assert_only_the_text_holds(EndpointError::Bind(full()), "the disk is full");
    assert_only_the_text_holds(EndpointError::Address(full()), "the disk is full");
    assert_only_the_text_holds(ClientError::Transport(full()), "the disk is full");

    let json = || serde_json::from_str::<u32>("{").expect_err("incomplete JSON");
    assert_only_the_text_holds(ClientError::Encode(json()), &json().to_string());
    let identity = || ProcessIdentityError::InvalidPid(0);
    assert_only_the_text_holds(ClientError::Identity(identity()), &identity().to_string());
}

#[cfg(all(
    feature = "php-build",
    any(target_os = "macos", target_os = "linux", windows)
))]
mod php_build {
    use ripht_build::{
        BuildPublicationInputsError, BuildPublicationStoreError, BuildStoreError, RuntimeBuildLock,
        RuntimeBuildLockProfileError, RuntimeRecipe,
    };
    use ripht_host::{PhpBuildError, RuntimeProfile};
    use ripht_runtime_manifest::{LicenseNoticesError, RuntimeLicenseManifest};

    use super::*;

    #[test]
    fn a_php_build_error_prints_its_cause_once() {
        let path = || PathBuf::from("build");

        for error in [
            PhpBuildError::Io {
                path: path(),
                source: full(),
            },
            PhpBuildError::LicenseNotices(LicenseNoticesError::ReadNotice {
                path: path(),
                source: full(),
            }),
            PhpBuildError::Lease(BuildStoreError::Storage(BuildPublicationStoreError::Io {
                operation: "open",
                path: path(),
                source: full(),
            })),
            PhpBuildError::Runtime(RuntimeError::Io(full())),
        ] {
            assert_only_the_text_holds(error, "the disk is full");
        }

        let error = String::from_utf8(vec![0xff]).expect_err("not UTF-8");
        let cause = error.to_string();
        let invalid = PhpBuildError::InvalidUtf8 {
            path: path(),
            error,
        };
        assert_only_the_text_holds(invalid, &cause);

        let metadata = || RuntimeProfile::from_json("{").expect_err("incomplete JSON");
        let cause = metadata().to_string();
        assert_only_the_text_holds(PhpBuildError::Metadata(metadata()), &cause);
        let recipe = || RuntimeRecipe::from_json("{").expect_err("incomplete JSON");
        let cause = recipe().to_string();
        assert_only_the_text_holds(PhpBuildError::Recipe(recipe()), &cause);
        let lock = || RuntimeBuildLock::from_json("{").expect_err("incomplete JSON");
        let cause = lock().to_string();
        assert_only_the_text_holds(PhpBuildError::BuildLock(lock()), &cause);
        let unhashed = PhpBuildError::BuildIdentity(RuntimeBuildLockProfileError::Lock(lock()));
        assert_only_the_text_holds(unhashed, &cause);
        let licenses = || RuntimeLicenseManifest::from_json("{").expect_err("incomplete JSON");
        let cause = licenses().to_string();
        assert_only_the_text_holds(PhpBuildError::Licenses(licenses()), &cause);
        let other = || BuildPublicationInputsError::ProviderMismatch;
        let cause = other().to_string();
        assert_only_the_text_holds(PhpBuildError::PublicationIdentity(other()), &cause);
    }

    /// `LicenseNoticesError` does not say why the directory could not be opened.
    #[test]
    fn an_unopened_license_directory_returns_the_reason_its_text_leaves_out() {
        let error = PhpBuildError::LicenseNotices(LicenseNoticesError::UnsafeRoot {
            path: "licenses".into(),
            source: Some(full()),
        });

        let cause = error.source().expect("the disk");
        assert_eq!(cause.to_string(), "the disk is full");
        assert!(!error.to_string().contains("the disk is full"), "{error}");
    }
}
