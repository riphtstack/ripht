use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use ripht_host::{
    ExtensionInputs, RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfileMetadata,
    RuntimeProvenance, RuntimeSapi, RuntimeTarget, ThreadModel,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn json_report(output: &Output, command: &str, ok: bool) -> serde_json::Value {
    assert!(
        output.stderr.is_empty(),
        "JSON mode emitted stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let keys = report
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        keys,
        BTreeSet::from(["command", "data", "error", "ok", "schema", "schema_version"])
    );
    assert_eq!(report["schema"], "ripht.cli");
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["command"], command);
    assert_eq!(report["ok"], ok);
    if ok {
        assert!(!report["data"].is_null());
        assert!(report["error"].is_null());
    } else {
        assert!(!report["error"].is_null());
        assert!(report["error"]["code"].is_string());
        assert!(report["error"]["message"].is_string());
    }
    report
}

fn metadata(link_plan_digest: &str, worker_digest: &str) -> RuntimeProfileMetadata {
    RuntimeProfileMetadata::new(
        "sha256:runtime",
        "8.5.0",
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        RuntimeTarget::new(std::env::consts::OS, std::env::consts::ARCH).unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
        RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        RuntimeArtifactDigests::new(
            worker_digest,
            "6d0e055a2039a08c4f88966ba92b1002ae4639a2b2892b8b4e44531f365e29eb",
        )
        .unwrap(),
        RuntimeProvenance::new("consumer-spc")
            .unwrap()
            .with_link_plan_digest(link_plan_digest)
            .unwrap(),
    )
    .unwrap()
}

fn write_bundle(root: &Path) {
    write_bundle_with_worker_marker(root, None);
}

fn write_bundle_with_worker_marker(root: &Path, worker_marker: Option<&Path>) {
    fs::create_dir_all(root.join("prefix/include/php/main")).unwrap();
    fs::create_dir_all(root.join("prefix/include/php/Zend")).unwrap();
    fs::create_dir_all(root.join("prefix/lib")).unwrap();
    // Header list comes from the contract, never restated — a local copy here
    // is what broke when the contract gained `Zend/zend_observer.h`.
    for header in ripht_php_sapi::REQUIRED_PHP_HEADERS {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    fs::write(root.join("prefix/lib/libphp.a"), b"fixture").unwrap();
    fs::write(
        root.join("prefix/lib/consumer-link-plan.json"),
        serde_json::json!({
            "schema_version": 4,
            "target": {"os": std::env::consts::OS, "arch": std::env::consts::ARCH},
            "archives": [{
                "path": "lib/libphp.a",
                "sha256": "f16d05ec6b29248d2c61adb1e9263f78e4f7bace1b955014a2d17872cfe4064d"
            }],
            "directives": [
                "rustc-link-search=native={prefix}/lib",
                "rustc-link-arg={prefix}/lib/libphp.a"
            ],
            "directives_sha256": "3cfa8e1bb2fcc9e069f1764427e2329135f2d0cb9a3bbc8beccb589f0bd97f78",
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
        })
        .to_string(),
    )
    .unwrap();
    let link_plan_digest = format!(
        "{:x}",
        Sha256::digest(fs::read(root.join("prefix/lib/consumer-link-plan.json")).unwrap())
    );
    let smoke_binary = env!("CARGO_BIN_EXE_ripht-host-smoke").replace('\'', "'\\''");
    let marker_line = worker_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("echo worker-started >> '{marker}'\n")
    });
    fs::write(
        root.join("worker"),
        format!(
            "#!/bin/sh\n{marker_line}RIPHT_SMOKE_RUNTIME_FINGERPRINT=sha256:runtime RIPHT_SMOKE_RUNTIME_PHP_VERSION=8.5.0 exec '{smoke_binary}' --worker normal\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("php"),
        br#"#!/bin/sh
printf '%s\n' "$@" > "$RIPHT_TEST_PHP_ARGS"
cat "$RIPHT_TEST_COMPOSER_OUTPUT"
exit "${RIPHT_TEST_PHP_EXIT:-0}"
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [root.join("worker"), root.join("php")] {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }
    let worker_digest = format!(
        "{:x}",
        Sha256::digest(fs::read(root.join("worker")).unwrap())
    );
    fs::write(
        root.join("ripht-runtime.json"),
        metadata(&link_plan_digest, &worker_digest)
            .to_json()
            .unwrap(),
    )
    .unwrap();
}

#[cfg(unix)]
fn write_provider_fixture(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let provider = root.join("fake-consumer.sh");
    let capabilities = root.join("capabilities.json");
    fs::write(
        &capabilities,
        serde_json::json!({
            "schema": "consumer.build_capabilities",
            "schema_version": 2,
            "provider": "consumer",
            "capability": "runtime-build",
            "capability_version": 2,
            "binary": { "version": "0.3.0-alpha.1" },
            "options": [
                {"name":"--source","kind":"path","arity":"value","repeatable":false},
                {"name":"--ripht-source","kind":"path","arity":"value","repeatable":false},
                {"name":"--php-bin","kind":"path","arity":"value","repeatable":false},
                {"name":"--composer-bin","kind":"path","arity":"value","repeatable":false},
                {"name":"--cargo-bin","kind":"path","arity":"value","repeatable":false},
                {"name":"--rustc-bin","kind":"path","arity":"value","repeatable":false},
                {"name":"--spc-bin","kind":"path","arity":"value","repeatable":false},
                {"name":"--target","kind":"enum","arity":"value","repeatable":false,"values":["host"]},
                {"name":"--profile","kind":"enum","arity":"value","repeatable":false,"values":["debug","release"]},
                {"name":"--output","kind":"path","arity":"value","repeatable":false},
                {"name":"--name","kind":"string","arity":"value","repeatable":false},
                {"name":"--extension","kind":"string","arity":"value","repeatable":true},
                {"name":"--plan","kind":"flag","arity":"flag","repeatable":false},
                {"name":"--no-cache","kind":"flag","arity":"flag","repeatable":false},
                {"name":"--force","kind":"flag","arity":"flag","repeatable":false},
                {"name":"--allow-dirty","kind":"flag","arity":"flag","repeatable":false}
            ]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &provider,
        r#"#!/bin/sh
set -eu
printf 'BEGIN\n' >> "$RIPHT_TEST_INVOCATIONS"
printf '%s\n' "$@" >> "$RIPHT_TEST_INVOCATIONS"

if [ "${1:-}" != "build" ]; then
    echo "unexpected provider command" >&2
    exit 2
fi
shift

if [ "${1:-}" = "--capabilities" ]; then
    if [ "${RIPHT_TEST_STALE:-0}" = "1" ]; then
        echo "unknown Consumer command 'build'" >&2
        exit 2
    fi
    cat "$RIPHT_TEST_CAPABILITIES"
    exit 0
fi

output=
name=default
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output) output="$2"; shift 2 ;;
        --name) name="$2"; shift 2 ;;
        *) shift ;;
    esac
done

touch "$RIPHT_TEST_BUILD_MARKER"
if [ "${RIPHT_TEST_EMIT_BUNDLE:-0}" = "1" ]; then
    generation="$output/$name/generations/fixture"
    mkdir -p "$generation"
    cp -R "$RIPHT_TEST_FIXTURE"/. "$generation"
    ln -s generations/fixture "$output/$name/current"
fi
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&provider).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&provider, permissions).unwrap();

    (provider, capabilities)
}

#[cfg(unix)]
#[test]
fn runtime_json_uses_the_versioned_response_envelope() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "runtime",
            "--json",
            "--runtime-store",
            store.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    let report = json_report(&output, "runtime", true);
    assert_eq!(report["data"]["profile"]["php_version"], "8.5.0");
    assert!(report["error"].is_null());
}

#[cfg(unix)]
#[test]
fn extension_list_json_uses_a_leaf_local_flag() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "ext",
            "list",
            "--json",
            "--runtime-store",
            store.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    let report = json_report(&output, "ext.list", true);
    assert!(report["data"]["extensions"].is_array());
    assert!(report["error"].is_null());
}

#[test]
fn json_command_load_failures_use_the_versioned_error_envelope() {
    let temp = tempdir().unwrap();
    let missing_store = temp.path().join("runtime/missing");

    let runtime_output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "runtime",
            "--json",
            "--runtime-store",
            missing_store.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!runtime_output.status.success());
    let runtime_report = json_report(&runtime_output, "runtime", false);
    assert!(runtime_report["data"].is_null());
    assert_eq!(runtime_report["error"]["code"], "runtime_load_failed");

    let extension_output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "ext",
            "list",
            "--json",
            "--runtime-store",
            missing_store.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!extension_output.status.success());
    let extension_report = json_report(&extension_output, "ext.list", false);
    assert!(extension_report["data"].is_null());
    assert_eq!(extension_report["error"]["code"], "runtime_load_failed");
}

#[test]
fn runtime_inspection_flags_are_rejected_before_provider_execution() {
    for args in [
        vec!["runtime", "--json", "build"],
        vec!["runtime", "--runtime-store", "store", "build"],
        vec!["runtime", "build", "--json"],
        vec!["runtime", "build", "--runtime-store", "store"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
            .args(args)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn doctor_json_reports_a_missing_lock_file() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"ext-curl":"*"}}"#).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "doctor",
            "--json",
            "--runtime-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let report = json_report(&output, "doctor", false);
    assert_eq!(report["data"]["composer"]["status"], "failed");
    assert_eq!(report["data"]["composer"]["lock"], "missing");
}

#[cfg(unix)]
#[test]
fn doctor_human_failures_use_stderr_without_profile_stdout() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"ext-curl":"*"}}"#).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "doctor",
            "--runtime-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("composer.lock is required"));
    assert!(stderr.contains("runtime doctor found unsatisfied requirements"));
    assert_eq!(stderr.matches("error:").count(), 1);
}

#[cfg(unix)]
#[test]
fn doctor_json_executes_the_application_probe() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "doctor",
            "--json",
            "--runtime-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
        .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", "8.5.0")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report = json_report(&output, "doctor", true);
    assert_eq!(report["data"]["worker_startup"], "ok");
    assert_eq!(report["data"]["application_probe"]["path"], "/");
    assert_eq!(report["data"]["application_probe"]["outcome"], "ok");
    assert_eq!(report["data"]["application_probe"]["status"], 200);
}

#[cfg(unix)]
#[test]
fn doctor_json_reports_preflight_failures_as_json() {
    let temp = tempdir().unwrap();
    let app = temp.path().join("app");
    fs::create_dir_all(&app).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "doctor",
            "--json",
            "--runtime-store",
            temp.path().join("missing").to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let report = json_report(&output, "doctor", false);
    assert!(report["data"].is_null());
    assert_eq!(report["error"]["code"], "preflight_failed");
    assert_eq!(report["error"]["phase"], "runtime");
    assert!(!report["error"]["message"].as_str().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn doctor_uses_custom_document_root_entry_and_accepts_application_error_status() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("web")).unwrap();
    fs::write(app.join("web/app.php"), "<?php http_response_code(500);").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "doctor",
            "--json",
            "--document-root",
            "web",
            "--entry-script",
            "app.php",
            "--probe-path",
            "/status-500",
            "--runtime-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
        .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", "8.5.0")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = json_report(&output, "doctor", true);
    assert_eq!(report["data"]["application_probe"]["path"], "/status-500");
    assert_eq!(report["data"]["application_probe"]["status"], 500);
}

#[cfg(unix)]
#[test]
fn doctor_rejects_a_php_status_projection_mismatch() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "doctor",
            "--json",
            "--probe-path",
            "/status-mismatch",
            "--runtime-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
        .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", "8.5.0")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let report = json_report(&output, "doctor", false);
    assert_eq!(report["data"]["application_probe"]["phase"], "response");
    assert_eq!(report["data"]["application_probe"]["observed_status"], 200);
    assert_eq!(report["data"]["application_probe"]["report_status"], 201);
}

#[cfg(unix)]
#[test]
fn ext_check_runs_composer_through_the_runtime_php_artifact() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"php":"^8.5"}}"#).unwrap();
    fs::write(app.join("composer.lock"), "{}\n").unwrap();

    let composer = temp.path().join("composer.phar");
    fs::write(&composer, "composer fixture\n").unwrap();
    let composer_output = temp.path().join("composer-output.json");
    fs::write(
        &composer_output,
        r#"[{"name":"php","version":"8.5.0","status":"success"}]"#,
    )
    .unwrap();
    let php_args = temp.path().join("php-args.log");

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "ext",
            "check",
            "--json",
            "--runtime-store",
            store.to_str().unwrap(),
            "--app",
            app.to_str().unwrap(),
            "--composer-bin",
            composer.to_str().unwrap(),
        ])
        .env("RIPHT_TEST_PHP_ARGS", &php_args)
        .env("RIPHT_TEST_COMPOSER_OUTPUT", &composer_output)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = json_report(&output, "ext.check", true);
    assert_eq!(report["data"]["composer"]["status"], "passed");
    assert_eq!(report["data"]["composer"]["lock"], "used");
    assert_eq!(report["data"]["composer"]["dev"], false);

    let args = fs::read_to_string(&php_args).unwrap();
    assert!(args.contains(composer.to_str().unwrap()));
    assert!(args.contains("check-platform-reqs"));
    assert!(args.contains("--lock"));
    assert!(args.contains("--format=json"));
    assert!(args.contains("--no-dev"));

    let dev_output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "ext",
            "check",
            "--dev",
            "--runtime-store",
            store.to_str().unwrap(),
            "--app",
            app.to_str().unwrap(),
            "--composer-bin",
            composer.to_str().unwrap(),
        ])
        .env("RIPHT_TEST_PHP_ARGS", &php_args)
        .env("RIPHT_TEST_COMPOSER_OUTPUT", &composer_output)
        .output()
        .unwrap();

    assert!(dev_output.status.success());
    let dev_args = fs::read_to_string(&php_args).unwrap();
    assert!(!dev_args.contains("--no-dev"));
}

#[cfg(unix)]
#[test]
fn ext_check_without_composer_metadata_is_not_applicable() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "ext",
            "check",
            "--json",
            "--runtime-store",
            store.to_str().unwrap(),
            "--app",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    let report = json_report(&output, "ext.check", true);
    assert_eq!(report["data"]["composer"]["status"], "not_applicable");
    assert_eq!(report["data"]["composer"]["lock"], "not_applicable");
}

#[cfg(unix)]
#[test]
fn ext_check_json_reports_a_missing_lock() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"ext-curl":"*"}}"#).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "ext",
            "check",
            "--json",
            "--runtime-store",
            store.to_str().unwrap(),
            "--app",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let report = json_report(&output, "ext.check", false);
    assert_eq!(report["data"]["composer"]["status"], "failed");
    assert_eq!(report["data"]["composer"]["lock"], "missing");
    assert_eq!(report["error"]["code"], "composer_unsatisfied");
}

#[cfg(unix)]
#[test]
fn serve_json_redacts_external_composer_diagnostics() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"php":"^8.5"}}"#).unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let composer = temp.path().join("composer");
    fs::write(
        &composer,
        "#!/bin/sh\nprintf 'password=secret-composer-value\\n' >&2\nexit 1\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&composer).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&composer, permissions).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "serve",
            "--log-format",
            "json",
            "--runtime-store",
            store.to_str().unwrap(),
            "--composer-bin",
            composer.to_str().unwrap(),
            "--addr",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("secret-composer-value"));
    let event: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(event["event"], "server.error");
    assert_eq!(event["error_code"], "serve_failed");
    assert_eq!(event["reason_code"], "composer_exit_nonzero");
    assert!(
        event["error"]
            .as_str()
            .unwrap()
            .contains("stderr_truncated=false")
    );
}

#[cfg(unix)]
#[test]
fn serve_rejects_a_missing_lock_before_binding() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"php":"^8.5"}}"#).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "serve",
            "--runtime-store",
            store.to_str().unwrap(),
            "--addr",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("lock=missing"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("listening"));

    let json_output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "serve",
            "--log-format",
            "json",
            "--runtime-store",
            store.to_str().unwrap(),
            "--addr",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!json_output.status.success());
    assert!(json_output.stdout.is_empty());
    let event: serde_json::Value = serde_json::from_slice(&json_output.stderr).unwrap();
    assert_eq!(event["event"], "server.error");
    assert_eq!(event["error_code"], "serve_failed");
    assert_eq!(event["reason_code"], "composer_lock_missing");
    assert!(event["error"].as_str().unwrap().contains("lock=missing"));
}

#[cfg(unix)]
#[test]
fn serve_binds_before_starting_workers() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    let worker_marker = temp.path().join("worker-started.log");
    write_bundle_with_worker_marker(&generation, Some(&worker_marker));
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = occupied.local_addr().unwrap().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "serve",
            "--runtime-store",
            store.to_str().unwrap(),
            "--addr",
            &address,
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(!worker_marker.exists());
}

#[cfg(unix)]
#[test]
fn serve_handles_sigterm_with_graceful_worker_shutdown() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "serve",
            "--runtime-store",
            store.to_str().unwrap(),
            "--addr",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("ripht listening on") {
                let _ = ready_tx.send(());
                return;
            }
        }
    });

    if ready_rx.recv_timeout(Duration::from_secs(5)).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("serve did not become ready");
    }

    let pid = child.id().to_string();
    let signal = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(signal.success());

    let status = child.wait().unwrap();
    assert!(status.success(), "serve exited with {status}");
}

#[cfg(unix)]
#[test]
fn serve_starts_shutdown_before_an_active_request_finishes() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "serve",
            "--runtime-store",
            store.to_str().unwrap(),
            "--addr",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if event["event"] == "server.ready"
                && let Some(address) = event["address"].as_str()
            {
                let _ = ready_tx.send(address.to_string());
                return;
            }
        }
    });

    let address = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("serve did not become ready");
    let mut request = std::net::TcpStream::connect(address).unwrap();
    request
        .write_all(b"GET /hang HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();

    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "serve did not drain active request"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "serve exited with {status}");
}

#[cfg(unix)]
#[test]
fn runtime_build_forwards_the_complete_provider_contract_and_loads_the_bundle() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("consumer-source");
    let ripht_source = temp.path().join("ripht-source");
    let fixture = temp.path().join("fixture");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&ripht_source).unwrap();
    fs::create_dir_all(&fixture).unwrap();
    write_bundle(&fixture);

    let (provider, capabilities) = write_provider_fixture(temp.path());
    let invocations = temp.path().join("invocations.log");
    let build_marker = temp.path().join("build.marker");
    let output = temp.path().join("runtime-output");
    let tool = temp.path().join("tool");
    fs::write(&tool, "fixture").unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .current_dir(temp.path())
        .args([
            "runtime",
            "build",
            "--consumer-bin",
            provider.to_str().unwrap(),
            "--source",
            source.to_str().unwrap(),
            "--ripht-source",
            ripht_source.to_str().unwrap(),
            "--output",
            "runtime-output",
            "--name",
            "custom",
            "--profile",
            "debug",
            "--extension",
            "redis",
            "--extension",
            "swoole",
            "--php-bin",
            tool.to_str().unwrap(),
            "--composer-bin",
            tool.to_str().unwrap(),
            "--cargo-bin",
            tool.to_str().unwrap(),
            "--rustc-bin",
            tool.to_str().unwrap(),
            "--spc-bin",
            tool.to_str().unwrap(),
            "--target",
            "host",
            "--force",
            "--no-cache",
            "--allow-dirty",
        ])
        .env("RIPHT_TEST_CAPABILITIES", &capabilities)
        .env("RIPHT_TEST_INVOCATIONS", &invocations)
        .env("RIPHT_TEST_BUILD_MARKER", &build_marker)
        .env("RIPHT_TEST_FIXTURE", &fixture)
        .env("RIPHT_TEST_EMIT_BUNDLE", "1")
        .output()
        .unwrap();

    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("runtime bundle ready"));
    assert!(output.join("custom/current").exists());
    let invocations = fs::read_to_string(invocations).unwrap();
    assert!(invocations.contains("--capabilities"));
    assert_eq!(invocations.matches("--capabilities").count(), 1);
    assert!(invocations.contains("--output\n"));
    assert!(invocations.contains(&format!("{}\n", output.display())));
    for flag in [
        "--source",
        "--ripht-source",
        "--profile",
        "debug",
        "--target",
        "host",
        "--extension",
        "redis",
        "swoole",
        "--php-bin",
        "--composer-bin",
        "--cargo-bin",
        "--rustc-bin",
        "--spc-bin",
        "--force",
        "--no-cache",
        "--allow-dirty",
    ] {
        assert!(
            invocations.contains(flag),
            "missing forwarded argument: {flag}"
        );
    }
}

#[cfg(unix)]
#[test]
fn stale_provider_capability_failure_happens_before_build() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("consumer-source");
    let ripht_source = temp.path().join("ripht-source");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&ripht_source).unwrap();
    let (provider, capabilities) = write_provider_fixture(temp.path());
    let invocations = temp.path().join("invocations.log");
    let build_marker = temp.path().join("build.marker");

    let result = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .current_dir(temp.path())
        .args([
            "runtime",
            "build",
            "--consumer-bin",
            provider.to_str().unwrap(),
            "--source",
            source.to_str().unwrap(),
            "--ripht-source",
            ripht_source.to_str().unwrap(),
        ])
        .env("RIPHT_TEST_CAPABILITIES", &capabilities)
        .env("RIPHT_TEST_INVOCATIONS", &invocations)
        .env("RIPHT_TEST_BUILD_MARKER", &build_marker)
        .env("RIPHT_TEST_STALE", "1")
        .output()
        .unwrap();

    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("runtime-build capability"));
    assert!(!build_marker.exists());
    assert!(!temp.path().join(".ripht/runtime").exists());
}

#[cfg(unix)]
#[test]
fn provider_success_without_a_valid_bundle_is_rejected() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("consumer-source");
    let ripht_source = temp.path().join("ripht-source");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&ripht_source).unwrap();
    let (provider, capabilities) = write_provider_fixture(temp.path());
    let invocations = temp.path().join("invocations.log");
    let build_marker = temp.path().join("build.marker");

    let result = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .current_dir(temp.path())
        .args([
            "runtime",
            "build",
            "--consumer-bin",
            provider.to_str().unwrap(),
            "--source",
            source.to_str().unwrap(),
            "--ripht-source",
            ripht_source.to_str().unwrap(),
        ])
        .env("RIPHT_TEST_CAPABILITIES", &capabilities)
        .env("RIPHT_TEST_INVOCATIONS", &invocations)
        .env("RIPHT_TEST_BUILD_MARKER", &build_marker)
        .output()
        .unwrap();

    assert!(!result.status.success());
    assert!(build_marker.exists());
    assert!(String::from_utf8_lossy(&result.stderr).contains("invalid runtime bundle"));
}
