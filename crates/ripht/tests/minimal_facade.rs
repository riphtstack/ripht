//! Paths of the `ripht` crate that no example, other test or command names. An
//! import compiles only while its path is public.

#![allow(unused_imports, reason = "importing a path is the check")]

#[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
mod source {
    use ripht::advanced::ast::JsonSourceAdapter as _;
    use ripht::ast::{ProjectIndex as _, TypeQuery as _};
}

#[cfg(feature = "app")]
mod app {
    use ripht::advanced::env_vars::{DotenvFile as _, EnvVarsBuilder as _, Redactor as _};
    use ripht::app::PlanError as _;
    use ripht::env_vars::{EnvVar as _, EnvVarInputError as _};
}

#[cfg(feature = "run")]
mod run {
    use ripht::execution::InvalidMethod as _;
}

#[cfg(feature = "runtime")]
mod runtime {
    use ripht::runtime::RuntimeProfileError as _;
}

#[cfg(feature = "terminal")]
mod terminal {
    use ripht::terminal::{
        PublishError as _, TerminalEvent as _, TerminalFacts as _, TerminalInputConfig as _,
        TerminalInputError as _, TerminalInputState as _, TerminalKeyEvent as _,
        TerminalMouseEvent as _,
    };
    #[cfg(any(unix, windows))]
    use ripht::terminal::{TerminalInput as _, TerminalInputWait as _, TerminalInputWaker as _};
}

#[cfg(feature = "serve")]
mod serve {
    use ripht::advanced::serve::php_worker::{
        WorkerEngine as _, WorkerError as _, WorkerInputError as _, WorkerResponseError as _,
        is_trace_observer_requested as _,
    };
    use ripht::advanced::serve::{
        ConfiguredPhpBuildServer as _, ConnectionMetadata as _, PoolConfigError as _,
        WorkerControlAction as _, WorkerProtocolError as _,
    };
    use ripht::host::{
        HostSnapshot as _, HostSnapshotChange as _, HostSnapshotCursor as _,
        HostSnapshotUnavailable as _, PhpTraceNode as _, WorkerIdentity as _,
    };
    use ripht::process::{ProcessIdentity as _, ProcessSample as _, ProcessTopology as _};
}

#[cfg(all(feature = "serve", unix))]
mod services {
    use ripht::advanced::process::ProcessLaunch as _;
    use ripht::advanced::process::failure::FailureNotice as _;
    use ripht::advanced::serve::child_output::ThreadWait as _;
    use ripht::advanced::serve::managed_service::{
        CleanupCompletion as _, CleanupError as _, Completion as _, Exit as _, Health as _,
        LaunchError as _, Outcome as _, Phase as _, Readiness as _, Refusal as _, Status as _,
        Wait as _, WaitError as _,
    };
    use ripht::advanced::serve::service_endpoint::{
        EndpointError as _, EndpointReservation as _, Outcome as _, Snapshot as _,
    };
}

#[cfg(feature = "php-build")]
mod php_build {
    use ripht::advanced::build::{LinkPlanGenerateError as _, LinkPlanOutput as _};
    use ripht::advanced::runtime::{
        WorkerCommand as _, WorkerRuntimeIdentity as _, WorkerRuntimeIdentityError as _,
    };
}

#[cfg(feature = "build")]
mod build {
    use ripht::advanced::build::ExtractedApplication as _;
    use ripht::build::{
        ApplicationBundle as _, ApplicationBundleId as _, ApplicationBundleIdError as _,
        ApplicationManifest as _, BuildSelectDisposition as _, BuildSelectOutcome as _,
        BuildSelectorError as _, BuildState as _, CleanLeftover as _, CleanLeftoverOutcome as _,
        KeptBuild as _,
    };
}

/// A temporary directory removed on drop, even after it held a frozen generation.
///
/// A published generation is read-only, so `TempDir` cannot delete it and hides
/// that failure. Drop restores owner access to every directory, removes the tree,
/// and panics with the path when that fails, or reports it on stderr when the
/// thread is already panicking.
#[cfg(all(feature = "build", unix))]
struct TempDirectory(std::path::PathBuf);

#[cfg(all(feature = "build", unix))]
impl TempDirectory {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(all(feature = "build", unix))]
impl Drop for TempDirectory {
    fn drop(&mut self) {
        fn thaw(path: &std::path::Path) -> std::io::Result<()> {
            use std::os::unix::fs::PermissionsExt;

            let metadata = std::fs::symlink_metadata(path)?;

            if !metadata.is_dir() {
                return Ok(());
            }

            let mut permissions = metadata.permissions();

            permissions.set_mode(permissions.mode() | 0o700);
            std::fs::set_permissions(path, permissions)?;

            for entry in std::fs::read_dir(path)? {
                thaw(&entry?.path())?;
            }

            Ok(())
        }

        let Err(error) = thaw(&self.0).and_then(|()| std::fs::remove_dir_all(&self.0)) else {
            return;
        };
        let leak = format!(
            "temporary directory {} was not removed: {error}",
            self.0.display()
        );

        if std::thread::panicking() {
            eprintln!("{leak}");
        } else {
            panic!("{leak}");
        }
    }
}

#[cfg(all(feature = "build", unix))]
#[test]
fn a_build_store_installs_selects_and_lists_through_facade_paths() {
    use ripht::advanced::build::{BuildStore, BuildVerificationMode};
    use ripht::build::{BuildSelector, CurrentBuild};

    let scratch = TempDirectory(tempfile::tempdir().expect("scratch").keep());
    let source = scratch.path().join("runtime");

    std::fs::create_dir_all(source.join("prefix")).expect("source tree");
    std::fs::write(source.join("prefix/libphp.a"), b"archive").expect("archive");

    let validator: fn(&std::path::Path) -> Result<(), std::io::Error> =
        |path| std::fs::metadata(path.join("prefix/libphp.a")).map(|_| ());
    let store = BuildStore::open(scratch.path().join("store"), validator).expect("store");
    let installed = store.install(&source).expect("install");
    let selector = BuildSelector::parse(&installed.build_id.as_str()[..12]).expect("selector");

    store.select(&selector).expect("select");

    let listing = store.list(BuildVerificationMode::Full).expect("list");

    assert_eq!(listing.current, CurrentBuild::Selected(installed.build_id));
    assert_eq!(listing.builds.len(), 1);
}

#[cfg(all(feature = "build", unix))]
#[test]
fn an_application_bundle_round_trips_through_facade_paths() {
    use std::io::Cursor;
    use std::path::Path;

    use ripht::advanced::build::{ApplicationCache, ExtractionDisposition};
    use ripht::build::{ApplicationBundleBuilder, ApplicationBundleLimits};
    use ripht::runtime::PhpExtensionName;

    let limits = ApplicationBundleLimits {
        max_entries: 1_000,
        max_depth: 16,
        max_file_bytes: 1 << 20,
        max_total_bytes: 8 << 20,
    };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
    let cache_root = tempfile::tempdir().expect("cache root");
    let mut archive = Vec::new();
    let bundle = ApplicationBundleBuilder::new(&fixture, "public/index.php", limits)
        .php_extensions([PhpExtensionName::new("mbstring").expect("extension name")])
        .write_to(&mut archive)
        .expect("bundle");
    let cache = ApplicationCache::open(cache_root.path().join("cache"), limits).expect("cache");
    let extracted = cache.extract(Cursor::new(&archive)).expect("extraction");

    assert_eq!(extracted.id(), bundle.id());
    assert_eq!(extracted.disposition(), ExtractionDisposition::Published);
    assert!(extracted.root().join("public/index.php").is_file());
    cache
        .ensure_valid(extracted.id(), bundle.manifest())
        .expect("published tree matches its manifest");
}
