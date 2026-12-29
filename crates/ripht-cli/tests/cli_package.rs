use std::fs;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use ripht::execution::PHP_VERSION;

mod support;

#[cfg(unix)]
use support::{
    install_current_build, write_bundle, write_bundle_with_baseline,
    write_bundle_with_trace_markers, write_bundle_with_worker_marker,
};
use support::{json_report, tempdir};

#[cfg(unix)]
struct ChildGuard {
    child: Option<std::process::Child>,
}

#[cfg(unix)]
impl ChildGuard {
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
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.terminate(Duration::from_secs(2));
        }
    }
}

#[cfg(unix)]
#[test]
fn extension_list_json_uses_a_leaf_local_flag() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);

    let output = support::ripht_command(temp.path())
        .args([
            "ext",
            "list",
            "--json",
            "--build-store",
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
    install_current_build(&store, |generation| {
        write_bundle_with_baseline(generation, &["mbstring", "curl"])
    });
    let store = store.to_str().unwrap();

    let text = support::ripht_command(temp.path())
        .args(["ext", "list", "--build-store", store])
        .output()
        .unwrap();
    assert!(text.status.success());
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        format!(
            "curl (baseline) builtin {PHP_VERSION}\nmbstring (baseline) builtin {PHP_VERSION}\n"
        )
    );

    let json = support::ripht_command(temp.path())
        .args(["ext", "list", "--json", "--build-store", store])
        .output()
        .unwrap();
    let report = json_report(&json, "ext.list", true);
    assert_eq!(
        report["data"]["extensions"][0],
        serde_json::json!({
            "name": "curl",
            "sources": ["baseline"],
            "origin": "builtin",
            "version": PHP_VERSION,
            "artifact": null
        })
    );
    assert_eq!(report["data"]["extensions"].as_array().unwrap().len(), 2);
}

#[test]
fn json_command_load_failures_use_the_versioned_error_envelope() {
    let temp = tempdir().unwrap();
    let missing_store = temp.path().join("runtime/missing");
    #[cfg(unix)]
    let (message, next, next_line) = {
        let branch = ripht_runtime_manifest::PhpRelease::parse(PHP_VERSION)
            .unwrap()
            .branch();
        (
            "No PHP build is ready to use.",
            serde_json::json!([
                "env",
                format!("RIPHT_BUILD_STORE={}", missing_store.display()),
                "ripht",
                "use",
                branch,
                "--global"
            ]),
            format!(
                "  next: env RIPHT_BUILD_STORE={} ripht use {branch} --global\n",
                missing_store.display()
            ),
        )
    };
    // Windows serves from its own store, which `ripht use` never fills.
    #[cfg(windows)]
    let (message, next, next_line) = (
        "No PHP build is ready to use. Run `ripht setup --from <release-dir>` with the directory this Ripht was installed from.",
        serde_json::Value::Null,
        "  Set RIPHT_DEBUG=1 and run the command again to see the cause.\n",
    );

    let ext_list = || {
        let mut command = support::ripht_command(temp.path());
        command.args(["ext", "list", "--build-store"]);
        command.arg(&missing_store);
        command
    };
    let extension_output = ext_list().arg("--json").output().unwrap();

    assert!(!extension_output.status.success());
    let extension_report = json_report(&extension_output, "ext.list", false);
    assert!(extension_report["data"].is_null());
    assert_eq!(extension_report["error"]["code"], "build_load_failed");
    assert_eq!(extension_report["error"]["message"], message);
    assert_eq!(extension_report["error"]["next"], next);

    let text = ext_list().output().unwrap();
    assert!(!text.status.success());
    assert!(text.stdout.is_empty());
    assert_eq!(
        String::from_utf8(text.stderr).unwrap(),
        format!("error: {message}\n{next_line}")
    );
}

#[cfg(unix)]
#[test]
fn doctor_json_reports_a_missing_lock_file() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"ext-curl":"*"}}"#).unwrap();

    let output = support::ripht_command(temp.path())
        .args([
            "doctor",
            "--json",
            "--build-store",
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
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"ext-curl":"*"}}"#).unwrap();

    let output = support::ripht_command(temp.path())
        .args([
            "doctor",
            "--build-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Generate composer.lock"));
    assert!(stderr.contains("ripht serve: PHP"));
    assert_eq!(stderr.matches("error:").count(), 1);
}

#[cfg(unix)]
#[test]
fn doctor_json_executes_the_application_probe() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let output = support::test_worker_command(temp.path())
        .env_remove("RIPHT_PHP_SAPI_PREFIX")
        .args([
            "doctor",
            "--json",
            "--build-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
        .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", PHP_VERSION)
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
fn doctor_reports_cargo_config_and_checks_exact_php_builds() {
    use ripht::build::BuildName;
    use std::path::Path;
    use support::{
        install_unselected_build, open_store, provider_execution_target_triple, ripht_command,
        write_bundle_with_worker_binary_for_target,
    };

    let temp = tempdir().unwrap();
    let app = temp.path().join("app");
    let store = temp.path().join("php-builds");
    let bundle = |root: &Path, variant| {
        write_bundle_with_worker_binary_for_target(
            root,
            Path::new(env!("CARGO_BIN_EXE_ripht")),
            PHP_VERSION,
            provider_execution_target_triple(),
        );
        fs::write(root.join("variant"), variant).unwrap();
    };
    let first = install_current_build(&store, |root| bundle(root, "cedar"));
    let second = install_unselected_build(&store, |root| bundle(root, "maple"));
    let typed_store = open_store(&store).unwrap();
    typed_store
        .name_build(&BuildName::parse("cedar").unwrap(), &first)
        .unwrap();

    fs::create_dir_all(app.join(".cargo")).unwrap();
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();
    fs::write(app.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(
        app.join("ripht.toml"),
        "[build]\nstore = \"../php-builds\"\n[php]\nbuild = \"cedar\"\n",
    )
    .unwrap();
    let projection = app.join(".cargo/config.toml");
    fs::write(
        &projection,
        "[env]\nRIPHT_PHP_PROJECT = { value = \"ripht.toml\", relative = true }\n",
    )
    .unwrap();

    let doctor = || {
        ripht_command(temp.path())
            .env_remove("RIPHT_PHP_SAPI_PREFIX")
            .env_remove("RIPHT_PHP_PROJECT")
            .args(["doctor", "--json"])
            .arg(&app)
            .output()
            .unwrap()
    };
    let ok = json_report(&doctor(), "doctor", true);
    let choices = &ok["data"]["builds"];
    assert_eq!(choices["agreement"], "match");
    assert_eq!(choices["cargo"]["source"], "from .cargo/config.toml");
    for name in ["run", "serve", "cargo"] {
        assert_eq!(choices[name]["php_version"], PHP_VERSION);
        assert_eq!(choices[name]["build_id"], first.as_str());
    }

    fs::write(&projection, format!(
        "[env]\nRIPHT_PHP_BUILD = \"{second}\"\nRIPHT_PHP_PROJECT = {{ value = \"ripht.toml\", relative = true }}\n"
    )).unwrap();
    let refused = json_report(&doctor(), "doctor", false);
    assert_eq!(refused["data"]["builds"]["agreement"], "different");
    assert_eq!(
        refused["error"]["message"],
        "`ripht run`, `ripht serve`, and Cargo do not use the same PHP build."
    );
    assert_eq!(
        refused["data"]["builds"]["cargo"]["php_version"],
        PHP_VERSION
    );
    assert_eq!(
        refused["data"]["builds"]["cargo"]["build_id"],
        second.as_str()
    );
}

#[cfg(unix)]
#[test]
fn doctor_uses_project_config_then_environment_then_one_run_flag() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);

    let project = temp.path().join("project");
    let app = project.join("app");
    fs::create_dir_all(app.join("web")).unwrap();
    fs::write(app.join("web/app.php"), "<?php echo 'ok';").unwrap();
    fs::write(
        project.join("ripht.toml"),
        "[app]\npublic = \"web\"\nfront_controller = \"web/app.php\"\n[build]\nstore = \"../runtime/default\"\n[serve]\naddress = \"127.0.0.1:0\"\nworkers = 1\n",
    )
    .unwrap();

    let probe = |environment_entry: Option<&str>, flag_entry: Option<&str>, success: bool| {
        let mut command = support::test_worker_command(temp.path());
        command
            .env("HOME", temp.path())
            .args(["doctor", "--json", "--probe-path", "/missing"])
            .arg(&app)
            .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
            .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", PHP_VERSION)
            .env_remove("RIPHT_APP_PUBLIC")
            .env_remove("RIPHT_APP_FRONT_CONTROLLER")
            .env_remove("RIPHT_SERVE_ADDRESS")
            .env_remove("RIPHT_SERVE_WORKERS");
        if let Some(entry) = environment_entry {
            command.env("RIPHT_APP_FRONT_CONTROLLER", entry);
        }
        if let Some(entry) = flag_entry {
            command.args(["--front-controller", entry]);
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
        probe(Some("web/absent.php"), Some("web/app.php"), true)["data"]["application_probe"]["status"],
        200
    );
}

#[test]
fn unknown_config_key_fails_before_runtime_loading_without_echoing_its_value() {
    let temp = tempdir().unwrap();
    let config = temp.path().join("ripht.toml");
    fs::write(
        &config,
        "[build]\nsecret = \"private-config-value-48291\"\n",
    )
    .unwrap();
    let commands: &[(&[&str], &str)] = &[
        (&["ext", "list"], "ext.list"),
        #[cfg(unix)]
        (&["builds"], "builds"),
    ];

    for (arguments, label) in commands {
        let output = support::ripht_command(temp.path())
            .args(*arguments)
            .args(["--json", "--config"])
            .arg(&config)
            .output()
            .unwrap();

        assert!(!output.status.success(), "{label}");
        let report = json_report(&output, label, false);
        assert_eq!(report["error"]["code"], "config_key_unknown", "{label}");
        assert_eq!(report["error"]["phase"], "config", "{label}");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("private-config-value-48291"),
            "{label}"
        );
    }
}

#[cfg(unix)]
#[test]
fn doctor_json_names_why_no_php_build_is_ready() {
    let temp = tempdir().unwrap();
    let app = temp.path().join("app");
    fs::create_dir_all(&app).unwrap();

    let output = support::ripht_command(temp.path())
        .args([
            "doctor",
            "--json",
            "--build-store",
            temp.path().join("missing").to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let report = json_report(&output, "doctor", false);
    assert!(report["data"].is_null());
    assert_eq!(report["error"]["code"], "build_load_failed");
    assert_eq!(report["error"]["phase"], "build");
    assert!(!report["error"]["message"].as_str().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn doctor_uses_custom_document_root_entry_and_accepts_application_error_status() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("web")).unwrap();
    fs::write(app.join("web/app.php"), "<?php http_response_code(500);").unwrap();

    let output = support::test_worker_command(temp.path())
        .env_remove("RIPHT_PHP_SAPI_PREFIX")
        .args([
            "doctor",
            "--json",
            "--public",
            "web",
            "--front-controller",
            "web/app.php",
            "--probe-path",
            "/status-500",
            "--build-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
        .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", PHP_VERSION)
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
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let output = support::test_worker_command(temp.path())
        .args([
            "doctor",
            "--json",
            "--probe-path",
            "/status-mismatch",
            "--build-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
        ])
        .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "sha256:runtime")
        .env("RIPHT_SMOKE_RUNTIME_PHP_VERSION", PHP_VERSION)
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
fn ext_check_runs_composer_with_the_php_of_the_build() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"php":"^8.5"}}"#).unwrap();
    fs::write(app.join("composer.lock"), "{}\n").unwrap();

    let composer = temp.path().join("composer.phar");
    fs::write(&composer, "composer fixture\n").unwrap();
    let composer_output = temp.path().join("composer-output.json");
    fs::write(
        &composer_output,
        r#"[{"name":"php","version":"8.5.14","status":"success"}]"#,
    )
    .unwrap();
    let php_args = temp.path().join("php-args.log");

    let output = support::ripht_command(temp.path())
        .args([
            "ext",
            "check",
            "--json",
            "--build-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
            "--composer",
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
    assert!(args.contains("--no-plugins"));
    assert!(args.contains("--lock"));
    assert!(args.contains("--format=json"));
    assert!(args.contains("--no-dev"));

    fs::write(&composer_output, "not a report").unwrap();
    for command in [&["ext", "check"][..], &["doctor"], &["serve"]] {
        for dev in [&[][..], &["--dev"]] {
            let output = support::ripht_command(temp.path())
                .args(command)
                .args(dev)
                .args(["--build-store", store.to_str().unwrap()])
                .args(["--composer", composer.to_str().unwrap()])
                .arg(&app)
                .env("RIPHT_TEST_PHP_ARGS", &php_args)
                .env("RIPHT_TEST_COMPOSER_OUTPUT", &composer_output)
                .output()
                .unwrap();

            assert_eq!(output.status.code(), Some(1), "{command:?} {dev:?}");
            let args = fs::read_to_string(&php_args).unwrap();
            assert_eq!(
                args.contains("--no-dev"),
                dev.is_empty(),
                "{command:?} {dev:?}: {args}"
            );
        }
    }
}

/// Composer's own `composer` is an executable PHAR that names the `php` on
/// `PATH`. A build without `phar` cannot open it, so that `php` still runs it.
#[cfg(unix)]
#[test]
fn ext_check_runs_a_named_composer_on_the_selected_build() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), "{}").unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let selected_output = temp.path().join("selected.json");
    fs::write(&selected_output, r#""the selected build""#).unwrap();
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, contents) in [
        ("composer", "#!/usr/bin/env php\n"),
        ("php", "#!/bin/sh\necho '\"php on PATH\"'\n"),
    ] {
        fs::write(bin.join(name), contents).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let php_that_ran_composer = |store: &str, baseline: &[&str]| {
        let store = temp.path().join(store);
        install_current_build(&store, |root| write_bundle_with_baseline(root, baseline));
        let output = support::ripht_command(temp.path())
            .args(["ext", "check", "--json"])
            .arg("--build-store")
            .arg(&store)
            .arg("--composer")
            .arg(bin.join("composer"))
            .arg(&app)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("RIPHT_TEST_PHP_ARGS", temp.path().join("php-args.log"))
            .env("RIPHT_TEST_COMPOSER_OUTPUT", &selected_output)
            .output()
            .unwrap();
        json_report(&output, "ext.check", true)["data"]["composer"]["details"].clone()
    };

    assert_eq!(
        php_that_ran_composer("with-phar", &["phar"]),
        "the selected build"
    );
    assert_eq!(php_that_ran_composer("without-phar", &[]), "php on PATH");
}

/// The application's own `composer.phar` comes first, and a `composer` on `PATH` never runs.
#[cfg(all(unix, feature = "composer"))]
#[test]
fn ext_check_runs_the_composer_in_ripht_on_the_selected_build() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let store = temp.path().join("builds");
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), "{}").unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let on_path = temp.path().join("composer");
    fs::write(&on_path, "#!/bin/sh\nexit 9\n").unwrap();
    fs::set_permissions(&on_path, fs::Permissions::from_mode(0o755)).unwrap();
    let output = temp.path().join("output.json");
    fs::write(&output, "[]").unwrap();
    let php_args = temp.path().join("php-args.log");
    let phar_that_ran = || {
        let output = support::ripht_command(temp.path())
            .args(["ext", "check", "--json", "--build-store"])
            .arg(&store)
            .arg(&app)
            .env("PATH", format!("{}:/usr/bin:/bin", temp.path().display()))
            .env("RIPHT_TEST_PHP_ARGS", &php_args)
            .env("RIPHT_TEST_COMPOSER_OUTPUT", &output)
            .output()
            .unwrap();
        let report = json_report(&output, "ext.check", true);
        assert_eq!(report["data"]["composer"]["status"], "passed");
        let args = fs::read_to_string(&php_args).unwrap();
        std::path::PathBuf::from(args.lines().next().unwrap())
    };

    let phar = phar_that_ran();
    assert!(phar.is_file(), "{phar:?}");
    assert!(
        phar.starts_with(temp.path().join(".ripht-test-home/composer")),
        "{phar:?}"
    );

    let local = app.canonicalize().unwrap().join("composer.phar");
    fs::write(&local, "").unwrap();
    assert_eq!(phar_that_ran(), local);
}

/// Composer refuses to start when neither `HOME` nor `COMPOSER_HOME` is set, and
/// loads the plugins it finds there. An application's script can fail or change files.
#[cfg(all(unix, feature = "composer"))]
#[test]
fn ext_check_runs_composer_without_a_home_plugins_or_scripts() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("builds");
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(
        app.join("composer.json"),
        r#"{"require":{"php":">=8.4"},"scripts":{"pre-command-run":"exit 9"}}"#,
    )
    .unwrap();
    fs::write(
        app.join("composer.lock"),
        r#"{"packages":[],"packages-dev":[],"platform":{"php":">=8.4"},"platform-dev":{}}"#,
    )
    .unwrap();
    let composer_home = temp.path().join("composer-home");
    fs::create_dir(&composer_home).unwrap();
    fs::write(composer_home.join("composer.json"), "not JSON").unwrap();
    for home in [None, Some(&composer_home)] {
        let mut command = support::ripht_command(temp.path());
        command
            .args(["ext", "check", "--json", "--build-store"])
            .arg(&store)
            .arg(&app)
            .env("RIPHT_TEST_PHP", support::stock_php())
            .env_remove("HOME")
            .env_remove("COMPOSER_HOME");
        if let Some(home) = home {
            command.env("COMPOSER_HOME", home);
        }
        let report = json_report(&command.output().unwrap(), "ext.check", true);

        assert_eq!(report["data"]["composer"]["status"], "passed");
        assert_eq!(report["data"]["composer"]["details"][0]["name"], "php");
    }
}

#[cfg(all(unix, feature = "composer"))]
#[test]
fn a_check_names_the_directory_where_ripht_cannot_write_composer() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("builds");
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), "{}").unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let home = temp.path().join(".ripht-test-home");
    fs::create_dir(&home).unwrap();
    fs::write(home.join("composer"), "a file").unwrap();
    let error = format!(
        "Ripht could not write Composer to '{}': Not a directory (os error 20)",
        home.join("composer").display()
    );
    let run = |command: &[&str]| {
        support::ripht_command(temp.path())
            .args(command)
            .arg("--build-store")
            .arg(&store)
            .arg(&app)
            .output()
            .unwrap()
    };

    let report = json_report(&run(&["ext", "check", "--json"]), "ext.check", false);
    assert_eq!(report["data"]["composer"]["status"], "error");
    assert_eq!(report["data"]["composer"]["error"], error);
    assert_eq!(report["error"]["message"], error);
    let stderr = run(&["ext", "check"]).stderr;
    assert_eq!(
        String::from_utf8(stderr).unwrap(),
        format!("error: {error}\n")
    );

    let output = run(&["serve", "--log-format", "json", "--address", "127.0.0.1:0"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let log = String::from_utf8(output.stderr).unwrap();
    let event = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["event"] == "server.error")
        .unwrap_or_else(|| panic!("no server.error event: {log}"));
    assert_eq!(event["reason_code"], "composer_unavailable");
    assert_eq!(event["error"], error);
}

#[cfg(unix)]
#[test]
fn ext_check_without_composer_metadata_is_not_applicable() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();

    let output = support::ripht_command(temp.path())
        .args([
            "ext",
            "check",
            "--json",
            "--build-store",
            store.to_str().unwrap(),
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
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"ext-curl":"*"}}"#).unwrap();

    let output = support::ripht_command(temp.path())
        .args([
            "ext",
            "check",
            "--json",
            "--build-store",
            store.to_str().unwrap(),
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
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"php":"^8.5"}}"#).unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let composer = temp.path().join("composer");
    fs::write(
        &composer,
        "#!/bin/sh\nprintf '  password=secret-composer-value\\nmissing ext-curl  \\n' >&2\nexit 1\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&composer).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&composer, permissions).unwrap();

    let output = support::ripht_command(temp.path())
        .args([
            "serve",
            "--log-format",
            "json",
            "--build-store",
            store.to_str().unwrap(),
            "--composer",
            composer.to_str().unwrap(),
            "--address",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("secret-composer-value"));
    let event = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["event"] == "server.error")
        .unwrap_or_else(|| panic!("no server.error event: {stderr}"));
    assert_eq!(event["event"], "server.error");
    assert_eq!(event["error_code"], "serve_failed");
    assert_eq!(event["reason_code"], "composer_exit_nonzero");
    assert!(
        event["error"]
            .as_str()
            .unwrap()
            .contains("did not pass the Composer requirements check")
    );
    assert!(event["error"].as_str().unwrap().ends_with(&format!(
        "Run `ripht ext check {}` to see what Composer reports.",
        app.canonicalize().unwrap().display()
    )));
    let checked = support::ripht_command(temp.path())
        .args([
            "ext",
            "check",
            "--json",
            "--build-store",
            store.to_str().unwrap(),
            app.to_str().unwrap(),
            "--composer",
            composer.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let report = json_report(&checked, "ext.check", false);
    assert_eq!(report["error"]["source"], "composer");
    assert_eq!(
        report["error"]["detail"],
        "  password=secret-composer-value\nmissing ext-curl  \n"
    );
    assert!(report["error"]["next"].is_null());
}

/// Composer writes both entries for one application: a missing extension and
/// a PHP too old for a package.
#[cfg(unix)]
#[test]
fn a_failed_requirements_check_names_what_the_build_lacks() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();
    fs::write(app.join("composer.json"), "{}").unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let composer = temp.path().join("composer");
    let entry = |name, version, status, source, constraint| {
        serde_json::json!({
            "name": name,
            "version": version,
            "status": status,
            "failed_requirement": {
                "source": source,
                "type": "requires",
                "target": name,
                "constraint": constraint
            },
            "provider": null
        })
    };
    let printed = serde_json::json!([
        entry("ext-maple", "n/a", "missing", "__root__", "*"),
        entry("php", PHP_VERSION, "failed", "cedar/cable", "^9.0"),
        {"name": "ext-json", "version": PHP_VERSION, "status": "success", "failed_requirement": null, "provider": null}
    ]);
    fs::write(
        &composer,
        format!("#!/bin/sh\ncat <<'JSON'\n{printed}\nJSON\nexit 2\n"),
    )
    .unwrap();
    fs::set_permissions(&composer, fs::Permissions::from_mode(0o755)).unwrap();

    for command in [&["ext", "check"][..], &["doctor"], &["serve"]] {
        let output = support::ripht_command(temp.path())
            .args(command)
            .arg("--build-store")
            .arg(&store)
            .arg("--composer")
            .arg(&composer)
            .arg(&app)
            .output()
            .unwrap();

        assert!(!output.status.success(), "{command:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains(&format!(
                "This PHP build did not pass the Composer requirements check. In composer.lock, \
                 the application needs ext-maple, which is missing; \
                 cedar/cable needs php ^9.0, and this build has {PHP_VERSION}."
            )),
            "{command:?}: {stderr}"
        );
        assert!(!stderr.contains("next:"), "{command:?}: {stderr}");
    }
}

/// Neither the setting nor a path is part of what the file system reports.
#[cfg(unix)]
#[test]
fn an_application_path_that_cannot_be_served_is_named_with_its_setting() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let store = root.join("runtime/default");
    install_current_build(&store, write_bundle);
    let app = root.join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();
    fs::write(app.join("public/notes.txt"), "ok").unwrap();
    fs::write(app.join("other.php"), "<?php echo 'ok';").unwrap();
    std::os::unix::fs::symlink("../other.php", app.join("public/link.php")).unwrap();
    let settings = app.join("ripht.toml");

    for (file, arguments, setting, path, reason) in [
        (
            "",
            &["--public", "none", "--front-controller", "none/index.php"][..],
            "[app] public from the command line",
            "none",
            "does not exist",
        ),
        (
            "[app]\npublic = \"public\"\nfront_controller = \"public/main.php\"\n",
            &[],
            "[app] front_controller from FILE (line 3, column 20)",
            "public/main.php",
            "does not exist",
        ),
        (
            "",
            &["--front-controller", "public/notes.txt"],
            "[app] front_controller from the command line",
            "public/notes.txt",
            "is not a PHP file",
        ),
        (
            "",
            &["--front-controller", "public/link.php"],
            "[app] front_controller from the command line",
            "public/link.php",
            "leads outside the public directory",
        ),
    ] {
        fs::write(&settings, file).unwrap();
        for command in ["serve", "doctor"] {
            let output = support::ripht_command(&root)
                .arg(command)
                .args(arguments)
                .arg("--build-store")
                .arg(&store)
                .arg(&app)
                .output()
                .unwrap();

            assert!(!output.status.success(), "{command} {arguments:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            let expected = format!(
                "{} is '{}', which {reason}.",
                setting.replace("FILE", settings.to_str().unwrap()),
                app.join(path).display()
            );
            assert!(stderr.contains(&expected), "{command}: {stderr}");
        }
    }
}

#[cfg(unix)]
#[test]
fn an_address_that_serve_cannot_listen_on_is_named() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);
    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = taken.local_addr().unwrap().to_string();

    for (address, reason) in [
        (taken.as_str(), "is already in use"),
        // An address reserved for documentation, which no computer has.
        ("192.0.2.1:8747", "does not belong to this computer"),
    ] {
        let output = support::ripht_command(temp.path())
            .args(["serve", "--address", address, "--build-store"])
            .arg(&store)
            .arg(&app)
            .output()
            .unwrap();

        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        let expected = format!("The address {address} {reason}. Choose another with --address.");
        assert!(stderr.contains(&expected), "{stderr}");
    }
}

/// The request line holds the path as it was written.
#[cfg(unix)]
#[test]
fn doctor_names_the_option_of_a_path_it_cannot_request() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);

    for path in ["/a b", "/a\r\nHost: b", "/a?b", "/a#b", "/\u{e4}", "a"] {
        let output = support::ripht_command(temp.path())
            .args(["doctor", "--json", "--probe-path", path, "--build-store"])
            .arg(&store)
            .output()
            .unwrap();

        let report = json_report(&output, "doctor", false);
        assert_eq!(report["error"]["code"], "probe_path_invalid", "{path}");
        let message = report["error"]["message"].as_str().unwrap();
        assert!(message.contains("--probe-path"), "{path}: {message}");
    }
}

#[cfg(unix)]
#[test]
fn serve_rejects_a_missing_lock_before_binding() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("composer.json"), r#"{"require":{"php":"^8.5"}}"#).unwrap();

    let output = support::ripht_command(temp.path())
        .args([
            "serve",
            "--build-store",
            store.to_str().unwrap(),
            "--address",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Generate composer.lock"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("listening"));

    let json_output = support::ripht_command(temp.path())
        .args([
            "serve",
            "--log-format",
            "json",
            "--build-store",
            store.to_str().unwrap(),
            "--address",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!json_output.status.success());
    assert!(json_output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&json_output.stderr);
    let event = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["event"] == "server.error")
        .unwrap_or_else(|| panic!("no server.error event: {stderr}"));
    assert_eq!(event["event"], "server.error");
    assert_eq!(event["error_code"], "serve_failed");
    assert_eq!(event["reason_code"], "composer_lock_missing");
    assert!(
        event["error"]
            .as_str()
            .unwrap()
            .contains("Generate composer.lock")
    );
}

#[cfg(unix)]
#[test]
fn serve_binds_before_starting_workers() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("runtime/default");
    let worker_marker = temp.path().join("worker-started.log");
    install_current_build(&store, |generation| {
        write_bundle_with_worker_marker(generation, Some(&worker_marker))
    });

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = occupied.local_addr().unwrap().to_string();
    let output = support::ripht_command(temp.path())
        .args([
            "serve",
            "--build-store",
            store.to_str().unwrap(),
            "--address",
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
    let observer_marker = temp.path().join("trace-observer.log");
    let config_marker = temp.path().join("trace-config.jsonl");
    install_current_build(&store, |generation| {
        write_bundle_with_trace_markers(generation, &observer_marker, &config_marker)
    });

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();
    fs::write(
        app.join("ripht.toml"),
        "[build]\nstore = '../runtime/default'\n[serve]\naddress = '127.0.0.1:0'\nworkers = 1\n[serve.trace]\ninclude = ['File\\\\First', 'File\\\\Second']\nexclude = ['File\\\\Hidden']\n",
    )
    .unwrap();

    let child = support::test_worker_command(temp.path())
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
    let mut child = ChildGuard::new(child);
    let log = support::lines(child.child_mut().stderr.take().unwrap());
    let address = support::listening_address(&log);
    let mut request = std::net::TcpStream::connect(address).unwrap();
    request
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    request
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    request.read_to_end(&mut response).unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200 OK"));
    assert!(response.ends_with(b"ok"));

    assert!(child.terminate(Duration::from_secs(30)).unwrap().success());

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
    let worker_marker = temp.path().join("worker-started.log");
    install_current_build(&store, |generation| {
        write_bundle_with_worker_marker(generation, Some(&worker_marker))
    });

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();
    fs::write(
        app.join("ripht.toml"),
        "[build]\nstore = '../runtime/default'\n[serve]\naddress = '127.0.0.1:0'\nworkers = 2\n",
    )
    .unwrap();

    let mut child = support::test_worker_command(temp.path())
        .arg("serve")
        .arg(&app)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = support::lines(child.stderr.take().unwrap());
    support::listening_address(&log);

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
    install_current_build(&store, write_bundle);

    let app = temp.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let mut child = support::test_worker_command(temp.path())
        .args([
            "serve",
            "--build-store",
            store.to_str().unwrap(),
            "--address",
            "127.0.0.1:0",
            app.to_str().unwrap(),
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = support::lines(child.stderr.take().unwrap());
    let address = support::listening_address(&log);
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
    let status = support::exit_within(&mut child, Duration::from_secs(20));
    assert!(status.success(), "serve exited with {status}");
}
