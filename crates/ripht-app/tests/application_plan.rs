use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use ripht_app::{ApplicationPlan, EnvVars, PlanError, Project, RuntimeIdentity};
use static_assertions::{assert_impl_all, assert_not_impl_any};
use tempfile::TempDir;

assert_not_impl_any!(ApplicationPlan: Default);
assert_impl_all!(ApplicationPlan: Send, Sync);

const RUNTIME_DIGEST: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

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
    let app = Project::discover(path).expect("discovery");
    let env_vars = EnvVars::builder().values("fixture", [("SECRET", "private-value-48291")]);
    let runtime = RuntimeIdentity::new("8.5", RUNTIME_DIGEST).expect("runtime");

    app.into_plan(env_vars.build().expect("env vars"), runtime)
}

#[test]
fn plan_captures_project_env_vars_and_runtime_without_php() {
    let fixture = project(true, true);
    let plan = plan(fixture.path());

    assert_eq!(plan.root(), fixture.path().canonicalize().expect("root"));
    assert_eq!(plan.runtime().php_version(), "8.5");
    assert_eq!(plan.runtime().fingerprint(), RUNTIME_DIGEST);
    assert_eq!(
        plan.env_vars()
            .get("SECRET")
            .expect("secret")
            .value()
            .as_os_str(),
        OsStr::new("private-value-48291")
    );
    assert!(plan.console_entrypoint().is_ok());
    assert!(plan.web_entrypoint().is_ok());
    assert!(!format!("{plan:?}").contains("private-value-48291"));
}

#[test]
fn mode_requirements_are_typed_and_independent() {
    let fixture = project(false, true);
    let web_plan = plan(fixture.path());
    assert_eq!(
        web_plan.console_entrypoint(),
        Err(PlanError::MissingConsoleEntrypoint)
    );
    assert!(web_plan.web_entrypoint().is_ok());

    let fixture = project(true, false);
    let plan = plan(fixture.path());
    assert!(plan.console_entrypoint().is_ok());
    assert_eq!(plan.web_entrypoint(), Err(PlanError::MissingWebEntrypoint));
}

#[test]
fn invalid_runtime_identities_fail_before_plan_construction() {
    let alternate = RUNTIME_DIGEST.replacen("sha256:", "blake3:", 1);
    assert!(RuntimeIdentity::new("8.5.9", alternate.clone()).is_ok());
    assert!(RuntimeIdentity::new("8.6.0RC4", alternate.clone()).is_ok());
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
fn a_new_project_generation_keeps_the_previous_plan_unchanged() {
    let fixture = project(true, false);
    let first = plan(fixture.path());
    let fingerprint = first.project().fingerprint().to_string();

    fs::write(fixture.path().join("artisan"), "<?php echo 'changed';\n").expect("change");
    let second = plan(fixture.path());

    assert_eq!(first.project().fingerprint().to_string(), fingerprint);
    assert_ne!(second.project().fingerprint().to_string(), fingerprint);
}
