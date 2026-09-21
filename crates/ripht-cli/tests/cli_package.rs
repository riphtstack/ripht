use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use ripht::advanced::build::REQUIRED_PHP_HEADERS;
use ripht::build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeRecipe,
};
use ripht::runtime::{
    BuiltExtension, BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests,
    RuntimeArtifacts, RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfileMetadata,
    RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

#[cfg(unix)]
struct ExactChild {
    child: Option<std::process::Child>,
}

#[cfg(unix)]
impl ExactChild {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn child_mut(&mut self) -> &mut std::process::Child {
        self.child.as_mut().expect("live child")
    }

    fn terminate(&mut self, grace: Duration) -> std::io::Result<std::process::ExitStatus> {
        let child = self.child_mut();
        if let Some(status) = child.try_wait()? {
            self.child = None;
            return Ok(status);
        }

        let pid = child.id().to_string();
        let _ = Command::new("kill").args(["-TERM", &pid]).status();
        let deadline = std::time::Instant::now() + grace;
        loop {
            if let Some(status) = self.child_mut().try_wait()? {
                self.child = None;
                return Ok(status);
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        self.child_mut().kill()?;
        let status = self.child_mut().wait()?;
        self.child = None;

        Ok(status)
    }
}

#[cfg(unix)]
impl Drop for ExactChild {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.terminate(Duration::from_secs(2));
        }
    }
}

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

fn metadata(
    build_lock_sha256: &str,
    link_plan_digest: &str,
    worker_digest: &str,
    php_digest: &str,
    provider: &ProviderPin,
    extensions: BuiltExtensions,
) -> RuntimeProfileMetadata {
    RuntimeProfileMetadata::new(
        "sha256:runtime",
        build_lock_sha256,
        "8.5.0",
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        RuntimeTargetTriple::new(compatible_runtime_target_triple()).unwrap(),
        extensions,
        RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        RuntimeArtifactDigests::new(worker_digest, php_digest).unwrap(),
        RuntimeProvenance::new(provider.provider())
            .unwrap()
            .with_provider_version(provider.version())
            .unwrap()
            .with_link_plan_digest(link_plan_digest)
            .unwrap(),
    )
    .unwrap()
}

fn compatible_runtime_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        _ => panic!("unsupported test target"),
    }
}

fn provider_execution_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS, target_env()) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("aarch64", "linux", "musl") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", "musl") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", _) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", _) => "x86_64-unknown-linux-gnu",
        _ => panic!("unsupported test target"),
    }
}

fn target_env() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

fn link_directives() -> Vec<String> {
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];

    match std::env::consts::OS {
        "macos" => directives.extend([
            "rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string(),
            "rustc-link-lib=dylib=c++".to_string(),
            "rustc-link-lib=framework=CoreFoundation".to_string(),
            "rustc-link-lib=framework=CoreServices".to_string(),
            "rustc-link-lib=framework=SystemConfiguration".to_string(),
        ]),
        "linux" => directives.extend([
            "rustc-link-arg=-Wl,--whole-archive".to_string(),
            "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
            "rustc-link-arg=-Wl,--no-whole-archive".to_string(),
            "rustc-link-arg=-lstdc++".to_string(),
            "rustc-link-lib=dylib=c".to_string(),
            "rustc-link-lib=dylib=resolv".to_string(),
        ]),
        _ => directives.push("rustc-link-arg={prefix}/lib/libphp.a".to_string()),
    }

    directives
}

fn directives_sha256(directives: &[String]) -> String {
    let mut digest = Sha256::new();
    for directive in directives {
        digest.update(directive);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

fn static_php_archive() -> Vec<u8> {
    let mut archive = b"!<arch>\n".to_vec();

    for name in ["zend_jit.o/", "swoole_stdext.o/"] {
        let body = b"fixture";
        let header = format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            0,
            0,
            0,
            "100644",
            body.len()
        );
        assert_eq!(header.len(), 60);
        archive.extend_from_slice(header.as_bytes());
        archive.extend_from_slice(body);

        if !body.len().is_multiple_of(2) {
            archive.push(b'\n');
        }
    }

    archive
}

fn write_bundle(root: &Path) {
    write_bundle_with_worker_markers(root, None, None, None);
}

fn write_bundle_with_worker_marker(root: &Path, worker_marker: Option<&Path>) {
    write_bundle_with_worker_markers(root, worker_marker, None, None);
}

fn write_bundle_with_trace_markers(root: &Path, observer_marker: &Path, config_marker: &Path) {
    write_bundle_with_worker_markers(root, None, Some(observer_marker), Some(config_marker));
}

fn write_bundle_with_worker_markers(
    root: &Path,
    worker_marker: Option<&Path>,
    trace_marker: Option<&Path>,
    trace_config_marker: Option<&Path>,
) {
    write_bundle_with_extensions(root, worker_marker, trace_marker, trace_config_marker, &[]);
}

/// Writes a bundle whose recipe requests `baseline` and whose build lock and
/// profile record each requested extension as bundled with PHP 8.5.0.
fn write_bundle_with_baseline(root: &Path, baseline: &[&str]) {
    write_bundle_with_extensions(root, None, None, None, baseline);
}

fn write_bundle_with_extensions(
    root: &Path,
    worker_marker: Option<&Path>,
    trace_marker: Option<&Path>,
    trace_config_marker: Option<&Path>,
    baseline: &[&str],
) {
    fs::create_dir_all(root.join("prefix/include/php/main")).unwrap();
    fs::create_dir_all(root.join("prefix/include/php/Zend")).unwrap();
    fs::create_dir_all(root.join("prefix/lib")).unwrap();
    // Header list comes from the contract, never restated — a local copy here
    // is what broke when the contract gained `Zend/zend_observer.h`.
    for header in REQUIRED_PHP_HEADERS {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    fs::write(
        root.join("prefix/include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )
    .unwrap();
    let archive = static_php_archive();
    fs::write(root.join("prefix/lib/libphp.a"), &archive).unwrap();
    let archive_digest = format!("{:x}", Sha256::digest(&archive));
    let runtime_target = RuntimeTargetTriple::new(compatible_runtime_target_triple()).unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.0",
        runtime_target.clone(),
        ExtensionInputs {
            baseline: baseline.iter().map(|name| name.to_string()).collect(),
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .build()
    .unwrap();
    let provider = ProviderPin::new(
        "test-provider",
        "1.0.0",
        RuntimeTargetTriple::new(provider_execution_target_triple()).unwrap(),
        "1".repeat(64),
    )
    .unwrap();
    let closure = BuiltExtensions::new(recipe.extensions().iter().map(|extension| {
        BuiltExtension::builtin(
            extension.name().clone(),
            extension.sources().iter().copied(),
            Some("8.5.0".to_string()),
        )
        .unwrap()
    }))
    .unwrap();
    let build_lock = RuntimeBuildLock::new_with_resolved_extensions(
        &recipe,
        provider.clone(),
        closure.clone(),
        vec![
            ResolvedArtifact::new(
                "php",
                ResolvedArtifactKind::Source,
                "https://example.com/php.tar.gz",
                "2".repeat(64),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let build_lock_sha256 = build_lock.sha256().unwrap();
    let directives = link_directives();
    let link_plan_path = root.join("prefix/lib/ripht-link-plan.json");
    fs::write(
        &link_plan_path,
        serde_json::json!({
            "schema_version": 5,
            "target": {
                "os": runtime_target.os().unwrap(),
                "arch": runtime_target.arch(),
                "env": runtime_target.environment().unwrap_or_default()
            },
            "archives": [{
                "path": "lib/libphp.a",
                "sha256": archive_digest
            }],
            "directives": directives,
            "directives_sha256": directives_sha256(&directives),
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""},
            "source_inputs": {
                "php_version": "8.5.0",
                "php_tarball": "php-8.5.0.tar.xz",
                "php_tarball_hash": "fixture-upstream-digest",
                "patched_files_sha256": "3".repeat(64),
                "build_lock_sha256": &build_lock_sha256,
                "staticphp_builder_sha256": provider.executable_sha256(),
                "swoole_coroutine_context": "boost asm"
            }
        })
        .to_string(),
    )
    .unwrap();
    let link_plan_digest = format!("{:x}", Sha256::digest(fs::read(link_plan_path).unwrap()));
    let smoke_binary = env!("CARGO_BIN_EXE_ripht-cli-test-worker").replace('\'', "'\\''");
    let marker_line = worker_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("echo worker-started >> '{marker}'\n")
    });
    let trace_line = trace_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("printf '%s\\n' \"${{RIPHT_WORKER_FUNCTION_TRACING-unset}}\" >> '{marker}'\n")
    });
    let trace_config = trace_config_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("RIPHT_TEST_TRACE_CONFIG_MARKER='{marker}' ")
    });
    fs::write(
        root.join("worker"),
        format!(
            "#!/bin/sh\n{marker_line}{trace_line}{trace_config}RIPHT_SMOKE_RUNTIME_FINGERPRINT=sha256:runtime RIPHT_SMOKE_RUNTIME_PHP_VERSION=8.5.0 exec '{smoke_binary}' --worker normal\n"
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
    let php_digest = format!("{:x}", Sha256::digest(fs::read(root.join("php")).unwrap()));
    let runtime = metadata(
        &build_lock_sha256,
        &link_plan_digest,
        &worker_digest,
        &php_digest,
        &provider,
        closure,
    );
    let notice = b"PHP fixture license\n";
    let notice_name = "php_LICENSE.txt";
    let licenses = RuntimeLicenseManifest::new(
        &runtime,
        provider,
        vec![
            RuntimeLicenseEntry::new(
                "php",
                "PHP-3.01",
                notice_name,
                format!("{:x}", Sha256::digest(notice)),
            )
            .unwrap(),
        ],
    )
    .unwrap();

    fs::write(root.join("ripht-recipe.json"), recipe.to_json().unwrap()).unwrap();
    fs::write(
        root.join("ripht-build-lock.json"),
        build_lock.to_json().unwrap(),
    )
    .unwrap();
    fs::write(root.join("ripht-runtime.json"), runtime.to_json().unwrap()).unwrap();
    fs::write(
        root.join("ripht-licenses.json"),
        licenses.to_json().unwrap(),
    )
    .unwrap();
    fs::create_dir(root.join("notices")).unwrap();
    fs::write(root.join("notices").join(notice_name), notice).unwrap();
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

#[cfg(unix)]
#[test]
fn extension_list_renders_the_typed_records() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle_with_baseline(&generation, &["mbstring", "curl"]);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();
    let store = store.to_str().unwrap();

    let text = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args(["ext", "list", "--runtime-store", store])
        .output()
        .unwrap();
    assert!(text.status.success());
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        "curl (baseline) builtin 8.5.0\nmbstring (baseline) builtin 8.5.0\n"
    );

    let json = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args(["ext", "list", "--json", "--runtime-store", store])
        .output()
        .unwrap();
    let report = json_report(&json, "ext.list", true);
    assert_eq!(
        report["data"]["extensions"][0],
        serde_json::json!({
            "name": "curl",
            "sources": ["baseline"],
            "origin": "builtin",
            "version": "8.5.0",
            "artifact": null
        })
    );
    assert_eq!(report["data"]["extensions"].as_array().unwrap().len(), 2);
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
fn doctor_uses_project_config_then_environment_then_one_run_flag() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    write_bundle(&generation);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("web")).unwrap();
    fs::write(app.join("web/app.php"), "<?php echo 'ok';").unwrap();
    fs::write(
        app.join("ripht.toml"),
        "[app]\npublic = \"web\"\nfront_controller = \"web/app.php\"\n[runtime]\nstore = \"../runtime/default\"\n[serve]\naddress = \"127.0.0.1:0\"\nworkers = 1\n",
    )
    .unwrap();

    let probe = |environment_entry: Option<&str>, flag_entry: Option<&str>, success: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ripht"));
        command
            .args(["doctor", "--json", "--probe-path", "/missing"])
            .arg(&app)
            .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
            .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", "8.5.0")
            .env_remove("RIPHT_APP_PUBLIC")
            .env_remove("RIPHT_APP_FRONT_CONTROLLER")
            .env_remove("RIPHT_RUNTIME_STORE")
            .env_remove("RIPHT_SERVE_ADDRESS")
            .env_remove("RIPHT_SERVE_WORKERS");
        if let Some(entry) = environment_entry {
            command.env("RIPHT_APP_FRONT_CONTROLLER", entry);
        }
        if let Some(entry) = flag_entry {
            command.args(["--entry-script", entry]);
        }

        let output = command.output().unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        json_report(&output, "doctor", success)
    };

    assert_eq!(
        probe(None, None, true)["data"]["application_probe"]["status"],
        200
    );
    let invalid = probe(Some("web/absent.php"), None, false);
    assert_eq!(invalid["data"]["application_probe"]["outcome"], "failed");
    assert_eq!(invalid["data"]["application_probe"]["phase"], "resolver");
    assert_eq!(
        probe(Some("web/absent.php"), Some("app.php"), true)["data"]["application_probe"]["status"],
        200
    );
}

#[test]
fn unknown_config_key_fails_before_runtime_loading_without_echoing_its_value() {
    let temp = tempdir().unwrap();
    let config = temp.path().join("ripht.toml");
    fs::write(
        &config,
        "[runtime]\nsecret = \"private-config-value-48291\"\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args(["runtime", "--json", "--config"])
        .arg(&config)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let report = json_report(&output, "runtime", false);
    assert_eq!(report["error"]["code"], "config_invalid");
    assert_eq!(report["error"]["phase"], "config");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-config-value-48291"));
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
fn serve_trace_flags_override_config_and_reach_an_armed_worker_in_order() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let generation = store.join("generations/one");
    fs::create_dir_all(&generation).unwrap();
    let observer_marker = temp.path().join("trace-observer.log");
    let config_marker = temp.path().join("trace-config.jsonl");
    write_bundle_with_trace_markers(&generation, &observer_marker, &config_marker);
    std::os::unix::fs::symlink("generations/one", store.join("current")).unwrap();

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();
    fs::write(
        app.join("ripht.toml"),
        "[runtime]\nstore = '../runtime/default'\n[serve]\naddress = '127.0.0.1:0'\nworkers = 1\n[serve.trace]\ninclude = ['File\\\\First', 'File\\\\Second']\nexclude = ['File\\\\Hidden']\n",
    )
    .unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args([
            "serve",
            "--trace",
            "Cli\\First",
            "--trace",
            "Cli\\Second",
            "--trace-exclude",
            "Cli\\Hidden\\First",
            "--trace-exclude",
            "Cli\\Hidden\\Second",
        ])
        .arg(&app)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = ExactChild::new(child);
    let stderr = child.child_mut().stderr.take().unwrap();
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
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    request
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    request.read_to_end(&mut response).unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200 OK"));
    assert!(response.ends_with(b"ok"));

    assert!(child.terminate(Duration::from_secs(2)).unwrap().success());

    assert_eq!(
        fs::read_to_string(observer_marker)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["enabled"]
    );
    let records = fs::read_to_string(config_marker).unwrap();
    let records = records
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["generation"], 1);
    assert_eq!(
        records[0]["include"],
        serde_json::json!(["Cli\\First", "Cli\\Second"])
    );
    assert_eq!(
        records[0]["exclude"],
        serde_json::json!(["Cli\\Hidden\\First", "Cli\\Hidden\\Second"])
    );
}

#[cfg(unix)]
#[test]
fn serve_uses_project_config_and_handles_sigterm_with_graceful_worker_shutdown() {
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
    fs::write(
        app.join("ripht.toml"),
        "[runtime]\nstore = '../runtime/default'\n[serve]\naddress = '127.0.0.1:0'\nworkers = 2\n",
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .arg("serve")
        .arg(&app)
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
    assert_eq!(
        fs::read_to_string(worker_marker).unwrap().lines().count(),
        2
    );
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
