use std::ffi::{OsStr, OsString};
use std::fs;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
use ripht_build::BuildState;
use ripht_build::{
    BuildId, BuildName, BuildStore, BuildStoreError, RuntimeActivationMode, RuntimeGcKeepReason,
    RuntimeGcOptions,
};
use ripht_host::{
    HostRuntime, PhpBuild, PhpBuildError, PoolConfig, ProcessModel, ResolverConfig,
    RuntimeProfileMetadata, ServeResolver, ShutdownRequest, WorkerCount,
};
use ripht_runtime_manifest::RuntimeLicenseManifest;
use sha2::{Digest, Sha256};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

mod support;

use support::{
    WORKER, install_generation, static_library, tempdir, write_bundle, write_bundle_with_worker,
    write_variant_bundle,
};

fn replace_runtime_metadata(root: &Path, metadata: serde_json::Value) {
    let metadata = serde_json::to_string_pretty(&metadata).unwrap();
    let runtime = RuntimeProfileMetadata::from_json(&metadata).unwrap();
    let licenses_path = root.join("ripht-licenses.json");
    let licenses =
        RuntimeLicenseManifest::from_json(&fs::read_to_string(&licenses_path).unwrap()).unwrap();
    let licenses = RuntimeLicenseManifest::new(
        &runtime,
        licenses.provider().clone(),
        licenses.artifacts().to_vec(),
    )
    .unwrap();

    fs::write(root.join("ripht-runtime.json"), metadata).unwrap();
    fs::write(licenses_path, licenses.to_json().unwrap()).unwrap();
}

fn replace_link_plan(root: &Path, link_plan: serde_json::Value) {
    let link_plan_path = root.join("prefix/lib/ripht-link-plan.json");
    fs::write(&link_plan_path, serde_json::to_vec(&link_plan).unwrap()).unwrap();
    let link_plan_digest = format!("{:x}", Sha256::digest(fs::read(link_plan_path).unwrap()));
    let metadata_path = root.join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::json!(link_plan_digest);
    replace_runtime_metadata(root, metadata);
}

#[test]
fn loads_and_validates_a_generation() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());

    let bundle = PhpBuild::open(temp.path()).unwrap();

    assert_eq!(bundle.metadata().php_version(), "8.5.14");
    assert_eq!(bundle.metadata().provenance().provider(), "test-provider");
    #[cfg(unix)]
    assert!(bundle.php_command().is_ok());
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_gnu_host_accepts_a_musl_runtime_generation() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());

    let bundle = PhpBuild::open(temp.path()).unwrap();
    let link_plan: serde_json::Value = serde_json::from_slice(
        &fs::read(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap(),
    )
    .unwrap();
    let build_lock = ripht_build::RuntimeBuildLock::from_json(
        &fs::read_to_string(temp.path().join("ripht-build-lock.json")).unwrap(),
    )
    .unwrap();

    assert_eq!(
        bundle.metadata().target().triple(),
        support::compatible_runtime_target_triple()
    );
    assert_eq!(link_plan["target"]["env"], "musl");
    assert_eq!(
        build_lock.provider().execution_target().triple(),
        support::provider_execution_target_triple()
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_gnu_host_accepts_a_glibc_runtime_generation() {
    let temp = tempdir().unwrap();
    let target = support::provider_execution_target_triple();
    support::write_bundle_for_target(temp.path(), target);

    let bundle = PhpBuild::open(temp.path()).unwrap();

    assert_eq!(bundle.metadata().target().triple(), target);
}

#[test]
fn rejects_a_build_lock_from_another_recipe() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let path = temp.path().join("ripht-recipe.json");
    let mut recipe: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    recipe["php_version"] = serde_json::json!("8.5.15");
    fs::write(path, serde_json::to_vec_pretty(&recipe).unwrap()).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::BuildIdentity(_))
    ));
}

#[test]
fn rejects_a_tampered_license_notice() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::write(temp.path().join("notices/php_LICENSE.txt"), b"substitute").unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::LicenseBundle(_))
    ));
}

#[test]
fn rejects_a_link_plan_from_another_build_lock() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let path = temp.path().join("prefix/lib/ripht-link-plan.json");
    let mut link_plan: serde_json::Value =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    link_plan["source_inputs"]["build_lock_sha256"] = serde_json::json!("9".repeat(64));
    replace_link_plan(temp.path(), link_plan);

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::LinkPlanSourceMismatch {
            field: "build_lock_sha256",
            ..
        })
    ));
}

#[test]
fn rejects_a_link_plan_without_source_identity() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let path = temp.path().join("prefix/lib/ripht-link-plan.json");
    let mut link_plan: serde_json::Value =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    link_plan.as_object_mut().unwrap().remove("source_inputs");
    replace_link_plan(temp.path(), link_plan);

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::LinkPlanSourceMismatch {
            field: "php_version",
            actual: None,
            ..
        })
    ));
}

#[test]
fn rejects_a_link_plan_from_another_provider_executable() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let path = temp.path().join("prefix/lib/ripht-link-plan.json");
    let mut link_plan: serde_json::Value =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    link_plan["source_inputs"]["staticphp_builder_sha256"] = serde_json::json!("8".repeat(64));
    replace_link_plan(temp.path(), link_plan);

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::LinkPlanSourceMismatch {
            field: "staticphp_builder_sha256",
            ..
        })
    ));
}

#[test]
fn refuses_a_generation_staged_under_an_older_link_plan_schema() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let path = temp.path().join("prefix/lib/ripht-link-plan.json");
    let mut link_plan: serde_json::Value =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    link_plan["schema_version"] = 5.into();
    link_plan["source_inputs"]["swoole_coroutine_context"] = "boost asm".into();
    replace_link_plan(temp.path(), link_plan);

    let error = PhpBuild::open(temp.path()).unwrap_err();

    assert!(
        matches!(
            error,
            PhpBuildError::UnsupportedLinkPlanSchema { found: 5, .. }
        ),
        "{error:?}"
    );
    assert_eq!(error.code(), "runtime_built_by_older_ripht");
}

fn stage_under_schema_5(root: &Path) {
    let path = root.join("prefix/lib/ripht-link-plan.json");
    let mut link_plan: serde_json::Value =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    link_plan["schema_version"] = 5.into();
    link_plan["source_inputs"]["swoole_coroutine_context"] = "boost asm".into();
    replace_link_plan(root, link_plan);
}

#[test]
fn an_older_generation_is_named_without_validating_the_rest() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    PhpBuild::check_link_plan_schema(temp.path()).unwrap();
    stage_under_schema_5(temp.path());
    fs::write(temp.path().join(WORKER), b"replaced").unwrap();

    for error in [
        PhpBuild::check_link_plan_schema(temp.path()).unwrap_err(),
        PhpBuild::open(temp.path()).unwrap_err(),
    ] {
        assert!(
            matches!(
                &error,
                PhpBuildError::UnsupportedLinkPlanSchema { php_version, found: 5, .. }
                    if php_version == "8.5.14"
            ),
            "{error:?}"
        );
    }
}

#[test]
fn an_older_plan_without_a_recorded_digest_is_not_named_older() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    stage_under_schema_5(temp.path());
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    replace_runtime_metadata(temp.path(), metadata);

    assert!(matches!(
        PhpBuild::check_link_plan_schema(temp.path()),
        Err(PhpBuildError::MissingLinkPlanDigest)
    ));
    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::MissingLinkPlanDigest)
    ));
}

#[test]
fn refuses_a_generation_staged_under_a_newer_link_plan_schema() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let path = temp.path().join("prefix/lib/ripht-link-plan.json");
    let mut link_plan: serde_json::Value =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    link_plan["schema_version"] = 99.into();
    replace_link_plan(temp.path(), link_plan);

    assert_eq!(
        PhpBuild::open(temp.path()).unwrap_err().code(),
        "runtime_built_by_newer_ripht"
    );
}

#[test]
fn rejects_a_hard_linked_generation_manifest() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let manifest = temp.path().join("ripht-build-lock.json");
    let alias = temp.path().join("build-lock-alias.json");
    fs::hard_link(&manifest, &alias).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::UnsafeFileIdentity {
            label: "ripht-build-lock.json",
            ..
        })
    ));
}

#[test]
fn rejects_a_hard_linked_runtime_artifact() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::hard_link(temp.path().join(WORKER), temp.path().join("worker-alias")).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::UnsafeFileIdentity {
            label: "worker",
            ..
        })
    ));
}

#[test]
fn accepts_the_top_level_php_include_layout() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::create_dir_all(temp.path().join("prefix/include")).unwrap();
    fs::rename(
        temp.path().join("prefix/include/php"),
        temp.path().join("prefix/php"),
    )
    .unwrap();

    assert!(PhpBuild::open(temp.path()).is_ok());
}

fn load_bundle(path: &Path) -> Result<(), PhpBuildError> {
    PhpBuild::open(path).map(|_| ())
}

type Validator = fn(&Path) -> Result<(), PhpBuildError>;

fn store_at(root: &Path) -> BuildStore<Validator> {
    BuildStore::open(root, load_bundle as Validator).unwrap()
}

fn install_variant(
    store: &Path,
    variant: &str,
    activation: Option<RuntimeActivationMode>,
) -> BuildId {
    install_generation(store, load_bundle, activation, |root| {
        write_variant_bundle(root, variant)
    })
}

#[cfg(unix)]
#[test]
fn current_must_be_a_relative_in_store_link() {
    let temp = tempdir().unwrap();
    let generation = install_variant(temp.path(), "a", Some(RuntimeActivationMode::Initialize));

    assert_eq!(
        fs::read_link(temp.path().join("current")).unwrap(),
        Path::new("generations").join(generation.as_str())
    );

    let bundle = PhpBuild::current(temp.path()).unwrap();

    assert_eq!(
        bundle.root(),
        temp.path()
            .join("generations")
            .join(generation.as_str())
            .canonicalize()
            .unwrap()
    );
}

#[cfg(unix)]
#[test]
fn load_current_refuses_a_generation_name_that_is_not_a_digest() {
    let temp = tempdir().unwrap();
    let generation = temp.path().join("generations/abc");
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/abc", temp.path().join("current")).unwrap();

    assert!(matches!(
        PhpBuild::current(temp.path()),
        Err(PhpBuildError::Lease(
            BuildStoreError::CurrentUnusable { .. }
        ))
    ));
}

#[cfg(unix)]
#[test]
fn load_current_refuses_a_generation_that_is_not_frozen() {
    let temp = tempdir().unwrap();
    let name = "a".repeat(64);
    let generation = temp.path().join("generations").join(&name);
    write_bundle(&generation);
    std::os::unix::fs::symlink(format!("generations/{name}"), temp.path().join("current")).unwrap();

    assert!(matches!(
        PhpBuild::current(temp.path()),
        Err(PhpBuildError::Lease(BuildStoreError::BuildNotReady {
            state: BuildState::Publishing,
            ..
        }))
    ));
}

#[cfg(unix)]
#[test]
fn a_current_bundle_keeps_its_generation_from_collection_until_the_last_clone_drops() {
    let temp = tempdir().unwrap();
    let store = store_at(temp.path());
    let leased = install_variant(temp.path(), "a", Some(RuntimeActivationMode::Initialize));
    let bundle = PhpBuild::current(temp.path()).unwrap();
    let current = install_variant(
        temp.path(),
        "b",
        Some(RuntimeActivationMode::ReplaceCurrent),
    );

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert!(report.retired.is_empty());
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == leased && kept.reason == RuntimeGcKeepReason::Leased)
    );

    let clone = bundle.clone();

    drop(bundle);

    assert!(
        store
            .gc(RuntimeGcOptions::default())
            .unwrap()
            .retired
            .is_empty()
    );

    drop(clone);

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert_eq!(report.retired, [leased]);
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == current && kept.reason == RuntimeGcKeepReason::Current)
    );
}

#[cfg(unix)]
#[test]
fn the_named_default_and_legacy_current_are_independent() {
    let temp = tempdir().unwrap();
    let store = store_at(temp.path());
    let legacy = install_variant(
        temp.path(),
        "legacy",
        Some(RuntimeActivationMode::Initialize),
    );
    let named = install_variant(temp.path(), "named", None);
    let name = BuildName::parse("stable").unwrap();

    assert!(PhpBuild::selected(temp.path()).unwrap().is_none());
    store.name_build(&name, &named).unwrap();
    store.select_named(&name, &named).unwrap();
    assert!(
        PhpBuild::selected(temp.path())
            .unwrap()
            .unwrap()
            .root()
            .ends_with(named.as_str())
    );
    assert!(
        PhpBuild::current(temp.path())
            .unwrap()
            .root()
            .ends_with(legacy.as_str())
    );
}

/// Unix checks the same beside its legacy `current` link, in
/// `the_named_default_and_legacy_current_are_independent`.
#[cfg(windows)]
#[test]
fn the_selected_build_is_the_named_default() {
    let temp = tempdir().unwrap();
    let store = store_at(temp.path());
    let named = install_variant(temp.path(), "named", None);
    let name = BuildName::parse("stable").unwrap();

    assert!(PhpBuild::selected(temp.path()).unwrap().is_none());
    store.name_build(&name, &named).unwrap();
    store.select_named(&name, &named).unwrap();

    assert_eq!(
        PhpBuild::selected(temp.path()).unwrap().unwrap().root(),
        store.generation_path(&named).canonicalize().unwrap()
    );
}

#[test]
fn a_named_bundle_and_a_bundle_loaded_by_id_both_hold_leases() {
    let temp = tempdir().unwrap();
    let store = store_at(temp.path());
    let named = install_variant(temp.path(), "named", None);
    let exact = install_variant(temp.path(), "exact", None);
    let name = BuildName::parse("stable").unwrap();
    store.name_build(&name, &named).unwrap();

    let named_bundle = PhpBuild::named(temp.path(), &name).unwrap();
    let exact_bundle = PhpBuild::by_id(temp.path(), &exact).unwrap();

    assert!(named_bundle.root().ends_with(named.as_str()));
    assert!(exact_bundle.root().ends_with(exact.as_str()));
    assert!(matches!(
        store.remove_name(&name),
        Err(BuildStoreError::LeaseContended)
    ));
    assert!(
        store
            .gc(RuntimeGcOptions::default())
            .unwrap()
            .retired
            .is_empty()
    );

    drop(named_bundle);
    drop(exact_bundle);
    store.remove_name(&name).unwrap();
    assert_eq!(
        store.gc(RuntimeGcOptions::default()).unwrap().retired.len(),
        2
    );
}

#[test]
fn a_plain_load_holds_no_lease() {
    let temp = tempdir().unwrap();
    let store = store_at(temp.path());
    let unleased = install_variant(temp.path(), "a", None);
    let bundle = PhpBuild::open(store.generation_path(&unleased)).unwrap();

    assert_eq!(
        store.gc(RuntimeGcOptions::default()).unwrap().retired,
        [unleased]
    );
    drop(bundle);
}

/// The host keeps the lease while the worker it starts runs from the
/// generation's own worker executable.
#[test]
fn a_published_build_starts_its_own_worker_and_stays_leased() {
    let temp = tempdir().unwrap();
    let application = tempdir().unwrap();
    let store = store_at(temp.path());
    let smoke = fs::read(env!("CARGO_BIN_EXE_ripht-host-smoke")).unwrap();
    let id = install_generation(temp.path(), load_bundle, None, |root| {
        write_bundle_with_worker(root, &smoke)
    });
    let bundle = PhpBuild::by_id(temp.path(), &id).unwrap();
    let marker = application.path().join("worker-pids");
    fs::create_dir(application.path().join("public")).unwrap();
    fs::write(application.path().join("public/index.php"), "<?php").unwrap();
    let command = bundle
        .worker_command(application.path())
        .unwrap()
        .arg("--worker")
        .arg("normal")
        .arg(&marker)
        .env(
            "RIPHT_SMOKE_RUNTIME_FINGERPRINT",
            bundle.metadata().runtime_fingerprint(),
        )
        .env(
            "RIPHT_SMOKE_RUNTIME_PHP_VERSION",
            bundle.metadata().php_version(),
        );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        let host = within_deadline(
            "the worker handshake",
            HostRuntime::<serde_json::Value, serde_json::Value>::start(
                PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
                    .process_model(ProcessModel::Exec)
                    .startup_timeout(Duration::from_secs(20))
                    .build()
                    .unwrap(),
                vec![command],
                serde_json::json!({"application": "bundle"}),
                ServeResolver::new(application.path(), &ResolverConfig::default()).unwrap(),
            ),
        )
        .await
        .unwrap();

        let pid = fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
        );
        let executable = system
            .process(Pid::from_u32(pid))
            .and_then(|process| process.exe())
            .unwrap()
            .canonicalize()
            .unwrap();

        assert_eq!(executable, bundle.root().join(WORKER));
        assert!(
            store
                .gc(RuntimeGcOptions::default())
                .unwrap()
                .kept
                .iter()
                .any(|kept| kept.build_id == id && kept.reason == RuntimeGcKeepReason::Leased)
        );

        within_deadline(
            "the host shutdown",
            host.shutdown(ShutdownRequest::forced(Some("test cleanup".to_string()))),
        )
        .await
        .unwrap();
    });
}

/// Awaits `future`, failing the test once 30 s pass.
async fn within_deadline<T>(label: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .unwrap_or_else(|_| panic!("{label} did not finish within 30 s"))
}

#[test]
fn incomplete_static_prefix_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(static_library(temp.path())).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::Io { .. })
    ));
}

#[test]
fn invalid_link_plan_is_rejected_after_artifact_shape_validation() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::write(
        temp.path().join("prefix/lib/ripht-link-plan.json"),
        r#"{"schema_version":3}"#,
    )
    .unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::DigestMismatch {
            label: "link plan",
            ..
        })
    ));
}

/// macOS may derive a plan from `php-config` when none is staged.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_generation_without_a_link_plan_is_accepted() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());

    // Remove the plan and the digest that attests to it.
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    // A prefix with neither carries no directives and no way to derive them,
    // which is a different generation entirely. `php-config` is what makes the
    // plan optional rather than absent.
    let php_config = temp.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    fs::write(&php_config, "#!/bin/sh\necho '-lz'\n").unwrap();
    fs::set_permissions(&php_config, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        temp.path().join("prefix/lib/libclang_rt.osx.a"),
        b"builtins",
    )
    .unwrap();
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    replace_runtime_metadata(temp.path(), metadata);

    PhpBuild::open(temp.path()).expect("a generation with no staged link plan must load");
}

/// Prefix admission must run the complete macOS derivation before a worker can
/// inherit a generation that will fail during its own SAPI build.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_generation_with_an_unusable_derived_plan_is_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    let php_config = temp.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    fs::write(&php_config, "#!/bin/sh\necho '-lz'\n").unwrap();
    fs::set_permissions(&php_config, fs::Permissions::from_mode(0o755)).unwrap();
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    replace_runtime_metadata(temp.path(), metadata);

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::InvalidLinkPlan { detail, .. })
            if detail.contains("RIPHT_LINK_PLAN_REQUIRED")
                && detail.contains("exactly one is required")
    ));
}

/// A planless generation must not execute configuration outside its immutable
/// root while deciding whether its prefix is usable.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_generation_rejects_an_escaping_php_config_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let generation = tempdir().unwrap();
    write_bundle(generation.path());
    fs::remove_file(generation.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    let outside = tempdir().unwrap();
    let outside_php_config = outside.path().join("php-config");
    fs::write(&outside_php_config, "#!/bin/sh\necho '-lz'\n").unwrap();
    fs::set_permissions(&outside_php_config, fs::Permissions::from_mode(0o755)).unwrap();
    let php_config = generation.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    symlink(outside_php_config, &php_config).unwrap();

    let metadata_path = generation.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    replace_runtime_metadata(generation.path(), metadata);

    assert!(matches!(
        PhpBuild::open(generation.path()),
        Err(PhpBuildError::SymlinkArtifact {
            label: "php-config",
            path,
        }) if path.ends_with("prefix/bin/php-config")
    ));
}

/// Linux must refuse the same php-config-only bundle before a worker exists.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_generation_without_a_link_plan_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    let php_config = temp.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    fs::write(&php_config, "#!/bin/sh\nexit 0\n").unwrap();
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    replace_runtime_metadata(temp.path(), metadata);

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::InvalidLinkPlan { detail, .. })
            if detail.contains("RIPHT_LINK_PLAN_REQUIRED")
    ));
}

/// A staged plan with no digest behind it is still refused.
///
/// A staged plan is an attestation, and a plan file with no digest vouching
/// for it attests to nothing.
#[test]
fn missing_link_plan_digest_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    replace_runtime_metadata(temp.path(), metadata);

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::MissingLinkPlanDigest)
    ));
}

#[test]
fn link_plan_digest_without_a_staged_plan_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::UnexpectedLinkPlanDigest)
    ));
}

#[cfg(unix)]
#[test]
fn non_executable_php_is_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let php = temp.path().join("php");
    let mut permissions = fs::metadata(&php).unwrap().permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&php, permissions).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::NotExecutable(path)) if path.ends_with("php")
    ));
}

/// A Windows generation's PHP binary is its Ripht worker, which runs PHP
/// arguments through `run`.
#[cfg(windows)]
#[test]
fn a_windows_php_command_runs_php_through_the_worker() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let bundle = PhpBuild::open(temp.path()).unwrap();

    let command = bundle.php_command().unwrap();

    let command = command.as_std();
    assert_eq!(Path::new(command.get_program()), bundle.root().join(WORKER));
    assert_eq!(command.get_args().collect::<Vec<_>>(), [OsStr::new("run")]);
    fs::write(temp.path().join(WORKER), b"replaced").unwrap();
    assert!(matches!(
        bundle.php_command(),
        Err(PhpBuildError::DigestMismatch { .. })
    ));
}

/// PHP's curl extension fails to start without `SystemRoot`, so a Windows
/// worker keeps it and nothing else of the host's environment.
#[cfg(windows)]
#[test]
fn a_windows_bundle_worker_starts_with_the_system_root_alone() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let bundle = PhpBuild::open(temp.path()).unwrap();

    let command = ripht_host::WorkerCommand::from_php_build(&bundle).unwrap();

    let system_root = std::env::var_os("SystemRoot").unwrap();
    assert_eq!(
        command.environment().iter().collect::<Vec<_>>(),
        [(&OsString::from("SystemRoot"), &system_root)]
    );
}

/// Windows runs a file as a program only by its `.exe` name.
#[cfg(windows)]
#[test]
fn a_windows_executable_without_an_exe_name_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::rename(temp.path().join(WORKER), temp.path().join("worker.bin")).unwrap();
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(temp.path().join("ripht-runtime.json")).unwrap()).unwrap();
    metadata["artifacts"]["worker"] = "worker.bin".into();
    metadata["artifacts"]["php"] = "worker.bin".into();
    replace_runtime_metadata(temp.path(), metadata);

    for result in [
        PhpBuild::open(temp.path()).map(drop),
        PhpBuild::open_in_worker(temp.path()).map(drop),
    ] {
        assert!(
            matches!(&result, Err(PhpBuildError::NotExecutable(path)) if path.ends_with("worker.bin")),
            "{result:?}"
        );
    }
}

#[test]
fn a_worker_load_leaves_the_executable_digests_to_the_host() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::write(temp.path().join(WORKER), b"#!/bin/sh\nexit 1\n").unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::DigestMismatch {
            label: "worker",
            ..
        })
    ));
    assert!(PhpBuild::open_in_worker(temp.path()).is_ok());
}

#[test]
fn a_worker_load_leaves_the_link_plan_archives_to_the_host() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::write(static_library(temp.path()), b"!<arch>\nreplaced").unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::InvalidLinkPlan { .. })
    ));
    assert!(PhpBuild::open_in_worker(temp.path()).is_ok());
}

#[test]
fn a_worker_load_still_validates_the_manifests() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::write(temp.path().join("notices/php_LICENSE.txt"), b"substitute").unwrap();

    assert!(matches!(
        PhpBuild::open_in_worker(temp.path()),
        Err(PhpBuildError::LicenseBundle(_))
    ));
}

#[cfg(unix)]
#[test]
fn a_worker_load_refuses_a_non_executable_or_symlinked_php() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let php = temp.path().join("php");
    let mut permissions = fs::metadata(&php).unwrap().permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&php, permissions).unwrap();
    assert!(matches!(
        PhpBuild::open_in_worker(temp.path()),
        Err(PhpBuildError::NotExecutable(path)) if path.ends_with("php")
    ));

    let outside = temp.path().join("outside-php");
    fs::rename(&php, &outside).unwrap();
    symlink(&outside, &php).unwrap();
    assert!(matches!(
        PhpBuild::open_in_worker(temp.path()),
        Err(PhpBuildError::SymlinkArtifact {
            label: "artifact",
            ..
        })
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_php_executable_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let outside = temp.path().join("outside-php");
    fs::rename(temp.path().join("php"), &outside).unwrap();
    symlink(&outside, temp.path().join("php")).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::SymlinkArtifact {
            label: "artifact",
            ..
        })
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_required_artifact_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let outside = temp.path().join("outside.a");
    fs::write(&outside, b"outside").unwrap();
    fs::remove_file(temp.path().join("prefix/lib/libphp.a")).unwrap();
    symlink(&outside, temp.path().join("prefix/lib/libphp.a")).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::SymlinkArtifact { .. })
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_required_directory_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let include = temp.path().join("prefix/include");
    let outside = temp.path().join("outside-include");
    fs::rename(&include, &outside).unwrap();
    symlink(&outside, &include).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::SymlinkArtifact { .. })
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_runtime_metadata_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let outside = temp.path().join("outside-runtime.json");
    fs::rename(temp.path().join("ripht-runtime.json"), &outside).unwrap();
    symlink(&outside, temp.path().join("ripht-runtime.json")).unwrap();

    assert!(matches!(
        PhpBuild::open(temp.path()),
        Err(PhpBuildError::SymlinkArtifact { .. })
    ));
}

/// Every worker is told it is a worker, whoever built the generation.
///
/// Workers spawn with a cleared environment, so this variable is the only
/// signal a re-executed binary has that it was started to serve rather than to
/// run a command line. It does not depend on which provider built the
/// generation.
#[test]
fn a_spawned_worker_is_told_it_is_a_worker() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());

    let bundle = PhpBuild::open(temp.path()).expect("bundle loads");
    let command = bundle.worker_command(temp.path()).expect("worker command");

    assert_eq!(
        command
            .environment()
            .get(OsStr::new(ripht_php_worker::WORKER_ENV))
            .map(OsString::as_os_str),
        Some(OsStr::new(ripht_php_worker::WORKER_TOKEN))
    );
}

#[test]
fn worker_command_rejects_a_replaced_worker_after_load() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let bundle = PhpBuild::open(temp.path()).unwrap();
    fs::write(temp.path().join(WORKER), b"#!/bin/sh\nexit 1\n").unwrap();

    assert!(matches!(
        bundle.worker_command(temp.path()),
        Err(PhpBuildError::DigestMismatch {
            label: "worker",
            ..
        })
    ));
}

#[cfg(unix)]
#[test]
fn php_command_rejects_a_replaced_php_after_load() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let bundle = PhpBuild::open(temp.path()).unwrap();
    fs::write(temp.path().join("php"), b"#!/bin/sh\nexit 1\n").unwrap();

    assert!(matches!(
        bundle.php_command(),
        Err(PhpBuildError::DigestMismatch { label: "php", .. })
    ));
}

#[cfg(unix)]
#[test]
fn the_php_command_child_inherits_only_its_stdio() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let php = b"#!/bin/sh\nexec sleep 5\n";
    let php_path = temp.path().join("php");
    fs::write(&php_path, php).unwrap();
    fs::set_permissions(&php_path, fs::Permissions::from_mode(0o755)).unwrap();
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(temp.path().join("ripht-runtime.json")).unwrap()).unwrap();
    metadata["artifact_digests"]["php"] = serde_json::json!(format!("{:x}", Sha256::digest(php)));
    replace_runtime_metadata(temp.path(), metadata);
    let (mut peer, stray) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    // SAFETY: F_SETFD with 0 clears the flags of the live descriptor `stray` owns.
    assert_eq!(
        unsafe { libc::fcntl(stray.as_raw_fd(), libc::F_SETFD, 0) },
        0
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let _child = PhpBuild::open(temp.path())
        .unwrap()
        .php_command()
        .unwrap()
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap();
    drop(stray);

    assert_eq!(
        peer.read(&mut [0_u8; 1])
            .expect("the PHP child holds a copy of the stray descriptor"),
        0
    );
}
