use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use ripht_app::{
    App, ApplicationPlan, EnvironmentBuilder, EnvironmentSource, PlanError, ProjectRoot,
    RuntimeIdentity, SourceIdentity,
};
use static_assertions::{assert_impl_all, assert_not_impl_any};
use tempfile::TempDir;

assert_not_impl_any!(ApplicationPlan: Default);
assert_impl_all!(ApplicationPlan: Send, Sync);

const RUNTIME_DIGEST: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SOURCE_DIGEST: &str =
    "blake3:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn project(console: bool, web: bool) -> TempDir {
    let fixture = tempfile::tempdir().expect("fixture");
    fs::write(fixture.path().join("composer.json"), "{}").expect("manifest");

    if console {
        fs::write(fixture.path().join("artisan"), "<?php\n").expect("console");
    }
    if web {
        fs::create_dir(fixture.path().join("public")).expect("public directory");
        fs::write(fixture.path().join("public/index.php"), "<?php\n").expect("controller");
    }

    fixture
}

fn plan(path: &Path) -> ApplicationPlan {
    let app = App::discover(path).expect("discovery");
    let mut environment = EnvironmentBuilder::new();
    environment
        .add_values(
            EnvironmentSource::named("fixture"),
            [("SECRET", "private-value-48291")],
        )
        .expect("environment");
    let runtime = RuntimeIdentity::new("8.5", RUNTIME_DIGEST).expect("runtime");

    app.into_plan(environment.build(), runtime)
}

#[test]
fn plan_captures_project_environment_and_runtime_without_php() {
    let fixture = project(true, true);
    let plan = plan(fixture.path());

    assert_eq!(plan.root(), fixture.path().canonicalize().expect("root"));
    assert_eq!(plan.runtime().php_version(), "8.5");
    assert_eq!(plan.runtime().fingerprint(), RUNTIME_DIGEST);
    assert_eq!(
        plan.environment()
            .get(OsStr::new("SECRET"))
            .expect("secret")
            .value()
            .as_os_str(),
        OsStr::new("private-value-48291")
    );
    assert!(plan.require_console().is_ok());
    assert!(plan.require_web().is_ok());
    assert!(plan.source().is_none());
    assert!(!format!("{plan:?}").contains("private-value-48291"));
}

#[test]
fn mode_requirements_are_typed_and_independent() {
    let fixture = project(false, true);
    let web_plan = plan(fixture.path());
    assert_eq!(
        web_plan.require_console(),
        Err(PlanError::MissingConsoleEntrypoint)
    );
    assert!(web_plan.require_web().is_ok());

    let fixture = project(true, false);
    let plan = plan(fixture.path());
    assert!(plan.require_console().is_ok());
    assert_eq!(plan.require_web(), Err(PlanError::MissingWebEntrypoint));
}

#[test]
fn invalid_runtime_identities_fail_before_plan_construction() {
    let alternate = RUNTIME_DIGEST.replacen("sha256:", "blake3:", 1);
    assert!(RuntimeIdentity::new("8.5.9", alternate.clone()).is_ok());
    assert!(RuntimeIdentity::new("8.6.0beta3", alternate.clone()).is_ok());
    assert!(RuntimeIdentity::new("8.6.0RC1", alternate).is_ok());
    let uppercase_digest = RUNTIME_DIGEST
        .to_ascii_uppercase()
        .replacen("SHA256:", "sha256:", 1);
    assert_eq!(
        RuntimeIdentity::new("8.5", uppercase_digest)
            .expect("uppercase hexadecimal digest")
            .fingerprint(),
        RUNTIME_DIGEST
    );

    for version in [
        "",
        "8",
        "8.5.0.1",
        "8.x",
        "0.5",
        "08.5",
        " 8.5",
        "8.99999999999999999999999999",
        "8.6.0beta",
        "8.6.0-beta3",
        "8.6.0rc1",
    ] {
        assert_eq!(
            RuntimeIdentity::new(version, RUNTIME_DIGEST),
            Err(PlanError::InvalidPhpVersion)
        );
    }

    for digest in [
        "",
        "sha256:abc",
        "md5:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg",
    ] {
        assert_eq!(
            RuntimeIdentity::new("8.5", digest),
            Err(PlanError::InvalidRuntimeFingerprint)
        );
    }
}

#[test]
fn source_identity_requires_matching_root_valid_digest_and_positive_generation() {
    let fixture = project(false, false);
    let other = project(false, false);
    let root = ProjectRoot::try_from_path(fixture.path()).expect("root");

    assert_eq!(
        SourceIdentity::new(root.clone(), "blake3:short", 1),
        Err(PlanError::InvalidSourceFingerprint)
    );
    assert_eq!(
        SourceIdentity::from_blake3(root.clone(), "blake3:short", 1),
        Err(PlanError::InvalidSourceFingerprint)
    );
    assert_eq!(
        SourceIdentity::from_blake3(root.clone(), &"g".repeat(64), 1),
        Err(PlanError::InvalidSourceFingerprint)
    );
    assert_eq!(
        SourceIdentity::new(root.clone(), SOURCE_DIGEST, 0),
        Err(PlanError::InvalidSourceGeneration)
    );
    assert!(SourceIdentity::new(root.clone(), RUNTIME_DIGEST, 1).is_ok());
    assert_eq!(
        SourceIdentity::from_blake3(root.clone(), &"A".repeat(64), 1)
            .expect("bare BLAKE3 fingerprint")
            .fingerprint(),
        format!("blake3:{}", "a".repeat(64))
    );

    let source = SourceIdentity::new(root, SOURCE_DIGEST, 1).expect("source");
    let attached_plan = plan(fixture.path()).with_source(source).expect("attached");
    assert_eq!(attached_plan.source().expect("source").generation(), 1);

    let duplicate = SourceIdentity::new(
        ProjectRoot::try_from_path(fixture.path()).expect("root"),
        SOURCE_DIGEST,
        2,
    )
    .expect("second source");
    assert!(matches!(
        attached_plan.clone().with_source(duplicate),
        Err(PlanError::SourceAlreadyAttached)
    ));

    let foreign = SourceIdentity::new(
        ProjectRoot::try_from_path(other.path()).expect("foreign root"),
        SOURCE_DIGEST,
        1,
    )
    .expect("foreign source");
    assert!(matches!(
        plan(fixture.path()).with_source(foreign),
        Err(PlanError::SourceRootMismatch)
    ));
}

#[test]
fn a_new_project_generation_keeps_the_previous_plan_unchanged() {
    let fixture = project(true, false);
    let first = plan(fixture.path());
    let fingerprint = first.descriptor().fingerprint().to_string();

    fs::write(fixture.path().join("artisan"), "<?php echo 'changed';\n").expect("change");
    let second = plan(fixture.path());

    assert_eq!(first.descriptor().fingerprint().to_string(), fingerprint);
    assert_ne!(second.descriptor().fingerprint().to_string(), fingerprint);
}
