#![cfg(all(
    feature = "test-support",
    any(target_os = "macos", target_os = "linux")
))]

use std::fs;
use std::io::{Write, pipe};
use std::path::Path;

use ripht::advanced::build::PhpRelease;
use ripht::build::BuildName;
use ripht::execution::PHP_VERSION;
use serde_json::json;

mod support;
use support::{
    install_unselected_build, isolated_command, json_report, open_store, place_ripht,
    ripht_command, tempdir, write_bundle_with_worker_binary,
};

const LAUNCHER: &str = env!("CARGO_BIN_EXE_ripht");

#[test]
fn global_selection_uses_home_or_the_environment_store() {
    let root = tempdir().unwrap();
    let home = root.path().join("home");
    let store = home.join("builds");
    let project = root.path().join("project");
    let project_store = project.join("php-builds");
    fs::create_dir_all(&project_store).unwrap();
    fs::write(
        project.join("ripht.toml"),
        "[build]\nstore = \"php-builds\"\n",
    )
    .unwrap();
    let name = BuildName::parse("cedar").unwrap();
    for store in [&store, &project_store] {
        let id = install_unselected_build(store, |bundle| {
            write_bundle_with_worker_binary(bundle, Path::new(LAUNCHER), PHP_VERSION);
        });
        open_store(store).unwrap().name_build(&name, &id).unwrap();
    }
    let output = ripht_command(&project)
        .env("RIPHT_HOME", &home)
        .args(["use", "cedar", "--global", "--json"])
        .output()
        .unwrap();
    json_report(&output, "use", true);
    assert_eq!(
        open_store(&store)
            .unwrap()
            .default_build()
            .unwrap()
            .unwrap()
            .name,
        name
    );
    assert!(
        open_store(&project_store)
            .unwrap()
            .default_build()
            .unwrap()
            .is_none()
    );
    let overridden = ripht_command(&project)
        .env("RIPHT_HOME", &home)
        .env("RIPHT_BUILD_STORE", &project_store)
        .args(["use", "cedar", "--global", "--json"])
        .output()
        .unwrap();
    json_report(&overridden, "use", true);
    assert_eq!(
        open_store(&project_store)
            .unwrap()
            .default_build()
            .unwrap()
            .unwrap()
            .name,
        name
    );
    assert_eq!(
        fs::read_to_string(project.join("ripht.toml")).unwrap(),
        "[build]\nstore = \"php-builds\"\n"
    );
    let removal = ripht_command(&project)
        .args(["remove", "cedar", "--json"])
        .output()
        .unwrap();
    let report = json_report(&removal, "remove", false);
    assert_eq!(report["error"]["code"], "build_is_default");
    let next = report["error"]["next"].as_array().unwrap();
    assert_eq!(next[0], "env");
    let store = next[1]
        .as_str()
        .unwrap()
        .strip_prefix("RIPHT_BUILD_STORE=")
        .unwrap();
    assert_eq!(
        fs::canonicalize(store).unwrap(),
        fs::canonicalize(&project_store).unwrap()
    );
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    assert_eq!(&next[2..], &["ripht", "use", &branch, "--global"]);

    let relative = ripht_command(&project)
        .env("RIPHT_BUILD_STORE", "php-builds")
        .args(["use", "cedar", "--global", "--json"])
        .output()
        .unwrap();
    let report = json_report(&relative, "use", false);
    assert_eq!(
        report["error"]["message"],
        "RIPHT_BUILD_STORE must be an absolute path."
    );

    let conflicting = ripht_command(&project)
        .env("RIPHT_HOME", &home)
        .args(["use", "cedar", "--global", "--build-store"])
        .arg(&project_store)
        .arg("--json")
        .output()
        .unwrap();
    let report = json_report(&conflicting, "use", false);
    assert_eq!(report["error"]["code"], "global_build_store_conflict");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("absolute path")
    );
}

#[test]
fn a_relative_home_gives_a_configuration_error() {
    let root = tempdir().unwrap();
    for variable in ["RIPHT_HOME", "RIPHT_BUILD_STORE"] {
        let output = ripht_command(root.path())
            .env(variable, "local-builds")
            .args(["builds", "--json"])
            .output()
            .unwrap();
        let report = json_report(&output, "builds", false);
        let message = report["error"]["message"].as_str().unwrap();
        assert!(message.contains(variable), "{report}");
        assert!(message.contains("absolute"), "{report}");
    }
}

#[test]
fn every_command_that_needs_the_home_refuses_a_relative_one_alike() {
    let root = tempdir().unwrap();
    for arguments in [
        &["builds"][..],
        &["use", "8.5", "--build-store", "builds"],
        &["spc", "--version"],
    ] {
        let output = ripht_command(root.path())
            .env("RIPHT_HOME", "local-builds")
            .args(arguments)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "error: RIPHT_HOME must be an absolute path.\n",
            "{arguments:?}"
        );
    }

    let download = ripht_command(root.path())
        .env("RIPHT_HOME", "local-builds")
        .args(["use", "8.5", "--build-store", "builds", "--json"])
        .output()
        .unwrap();
    let report = json_report(&download, "use", false);
    assert_eq!(report["error"]["code"], "php_home_unavailable");
}

#[test]
fn a_home_directory_needs_an_absolute_path() {
    let root = tempdir().unwrap();
    let ripht = |arguments: &[&str]| {
        ripht_command(root.path())
            .env_remove("RIPHT_HOME")
            .env("HOME", "home")
            .args(arguments)
            .output()
            .unwrap()
    };
    for arguments in [&["builds"][..], &["use", "8.5"], &["setup"]] {
        let output = ripht(arguments);

        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "error: Ripht cannot find your home directory. Set RIPHT_HOME to an absolute path.\n",
            "{arguments:?}"
        );
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
    }
    assert_eq!(ripht(&["run", "-r", "echo 'ran';"]).stdout, b"ran");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn management_reports_allow_a_reader_to_close_stdout() {
    let root = tempdir().unwrap();
    for args in [&["use"][..], &["use", "--json"][..]] {
        let (reader, writer) = pipe().unwrap();
        drop(reader);
        let output = ripht_command(root.path())
            .args(args)
            .stdout(writer)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
    let (reader, writer) = pipe().unwrap();
    drop(reader);
    let failure = ripht_command(root.path())
        .args(["remove", "missing", "--json"])
        .stdout(writer)
        .output()
        .unwrap();
    assert_eq!(failure.status.code(), Some(1), "{failure:?}");
    assert!(failure.stderr.is_empty(), "{failure:?}");
}

#[test]
fn ext_list_asks_to_reinstall_ripht_beside_a_damaged_bundled_build() {
    let root = tempdir().unwrap();
    let home = root.path().join("home");
    let bin = home.join("bin");
    let runtime = home.join("runtime");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&runtime).unwrap();
    fs::write(runtime.join("ripht-runtime.json"), "damaged").unwrap();
    let launcher = bin.join("ripht");
    place_ripht(&launcher);
    let output = isolated_command(&launcher, &home)
        .current_dir(root.path())
        .args(["ext", "list", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "ext.list", false);
    let message = report["error"]["message"].as_str().unwrap();
    assert!(message.contains(runtime.to_str().unwrap()), "{report}");
    assert!(message.contains("Reinstall Ripht"), "{report}");
}

#[test]
fn cargo_doctor_uses_the_invocation_directory_without_loading_an_app() {
    let root = tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let app = workspace.join("app");
    for directory in [&workspace, &app] {
        fs::create_dir_all(directory.join(".cargo")).unwrap();
    }
    fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"cedar-web\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::create_dir(app.join("src")).unwrap();
    fs::write(app.join("src/lib.rs"), "").unwrap();
    fs::write(
        workspace.join(".cargo/config.toml"),
        "[env]\nRIPHT_PHP_SAPI_PREFIX = { value = \"missing-php\", relative = true, force = true }\n",
    )
    .unwrap();
    let prefix = support::build_prefix();
    let projection = format!(
        "[env]\nRIPHT_PHP_SAPI_PREFIX = {{ value = {}, force = true }}\n",
        json!(prefix)
    );
    fs::write(app.join(".cargo/config.toml"), projection).unwrap();
    let from_root = ripht_command(&workspace)
        .args([
            "doctor",
            "--cargo",
            "--manifest-path",
            "app/Cargo.toml",
            "--json",
        ])
        .output()
        .unwrap();
    let report = json_report(&from_root, "doctor", false);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing-php"),
        "{report}"
    );
    let from_app = ripht_command(&app)
        .args(["doctor", "--cargo", "--json"])
        .output()
        .unwrap();
    let report = json_report(&from_app, "doctor", true);
    assert_eq!(report["data"]["cargo"]["php_version"], PHP_VERSION);

    fs::write(
        workspace.join(".cargo/config.toml"),
        "include = \"php.toml\"\n",
    )
    .unwrap();
    let output = ripht_command(&app)
        .args(["doctor", "--cargo", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "doctor", false);
    assert_eq!(report["error"]["code"], "cargo_check_inconclusive");
    assert_eq!(report["error"]["next"], json!(["cargo", "check"]));

    let settings = workspace.join(".cargo/config.toml");
    fs::write(&settings, "[env]\nRIPHT_PHP_PROJECT =\n").unwrap();
    let output = ripht_command(&app)
        .args(["doctor", "--cargo", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "doctor", false);
    assert_eq!(
        report["error"]["message"],
        format!(
            "Cargo check inconclusive ({}: TOML parse error at line 2, column 20: string values must be quoted, expected literal string)",
            settings.canonicalize().unwrap().display()
        )
    );
}

#[test]
fn cargo_doctor_names_the_settings_that_ask_for_different_php_versions() {
    let root = tempdir().unwrap();
    let app = root.path().join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(app.join("src/lib.rs"), "").unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"cedar-web\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let prefix = support::build_prefix();
    let store = root.path().join("builds");
    let id = "a".repeat(64);
    let build = store.join("by-id").join(&id);
    fs::create_dir_all(&build).unwrap();
    std::os::unix::fs::symlink(prefix, build.join("prefix")).unwrap();
    let requested = if PHP_VERSION.starts_with("8.4.") {
        "8.5"
    } else {
        "8.4"
    };
    let doctor = |settings: &[(&str, &str)]| {
        let output = ripht_command(&app)
            .env_remove("RIPHT_PHP_SAPI_PREFIX")
            .env("RIPHT_PHP_VERSION", requested)
            .envs(settings.iter().copied())
            .args(["doctor", "--cargo", "--json"])
            .output()
            .unwrap();
        let report = json_report(&output, "doctor", false);

        report["error"]["message"].as_str().unwrap().to_owned()
    };

    let explicit = doctor(&[("RIPHT_PHP_SAPI_PREFIX", prefix.to_str().unwrap())]);
    assert!(
        explicit.contains(&format!(
            "RIPHT_PHP_SAPI_PREFIX selects this prefix. Unset RIPHT_PHP_VERSION to link PHP {PHP_VERSION}, or set RIPHT_PHP_SAPI_PREFIX to a PHP {requested} prefix."
        )),
        "{explicit}"
    );
    let named = doctor(&[
        ("RIPHT_BUILD_STORE", store.to_str().unwrap()),
        ("RIPHT_PHP_BUILD", &id),
    ]);
    assert!(
        named.contains(&format!(
            "RIPHT_PHP_BUILD selects this build. Unset RIPHT_PHP_VERSION to link PHP {PHP_VERSION}, or set RIPHT_PHP_BUILD to a PHP {requested} build."
        )),
        "{named}"
    );
}

#[test]
fn a_same_schema_release_upgrade_refreshes_the_installed_worker() {
    let root = tempdir().unwrap();
    let home = root.path().join("home");
    let installed = home.join("bin");
    fs::create_dir_all(&installed).unwrap();
    let old_launcher = installed.join("ripht");
    write_other_ripht(&old_launcher);
    let store = home.join("builds");
    let old = install_unselected_build(&store, |bundle| {
        write_bundle_with_worker_binary(bundle, &old_launcher, PHP_VERSION);
    });
    let builds = open_store(&store).unwrap();
    let name = BuildName::parse(PHP_VERSION).unwrap();
    builds.name_build(&name, &old).unwrap();
    builds.select_named(&name, &old).unwrap();
    fs::rename(store.join("by-id"), store.join("generations")).unwrap();
    fs::write(
        store.join("selection.toml"),
        format!("name = \"{name}\"\ngeneration = \"{old}\"\n"),
    )
    .unwrap();

    let release = root.path().join("release");
    fs::create_dir_all(release.join("bin")).unwrap();
    let launcher = release.join("bin/ripht");
    place_ripht(&launcher);
    write_bundle_with_worker_binary(&release.join("runtime"), &launcher, PHP_VERSION);

    let output = isolated_command(&launcher, &home)
        .current_dir(root.path())
        .args(["setup", "--from"])
        .arg(&release)
        .arg("--json")
        .output()
        .unwrap();
    let report = json_report(&output, "setup", true);
    assert_eq!(report["data"]["replaced"], true, "{report}");
    let selected = builds.default_build().unwrap().unwrap();
    assert_ne!(selected.build_id, old);
    assert_eq!(selected.name, name);
    assert_eq!(builds.named_builds().unwrap()[&name], selected.build_id);
    assert!(builds.build_path(&old).is_dir());
}

#[test]
fn setup_keeps_a_custom_build_until_replacement_is_requested() {
    let root = tempdir().unwrap();
    let home = root.path().join("home");
    let store = home.join("builds");
    let custom = root.path().join("custom-ripht");
    write_other_ripht(&custom);
    let old = install_unselected_build(&store, |bundle| {
        write_bundle_with_worker_binary(bundle, &custom, PHP_VERSION);
    });
    let builds = open_store(&store).unwrap();
    let name = BuildName::parse(PHP_VERSION).unwrap();
    let selected = BuildName::parse("cedar").unwrap();
    for name in [&name, &selected] {
        builds.name_build(name, &old).unwrap();
    }
    let default = builds.select_named(&selected, &old).unwrap();

    let release = root.path().join("release");
    fs::create_dir_all(release.join("bin")).unwrap();
    let launcher = release.join("bin/ripht");
    place_ripht(&launcher);
    write_bundle_with_worker_binary(&release.join("runtime"), &launcher, PHP_VERSION);

    let setup = |flags: &[&str]| {
        isolated_command(&launcher, &home)
            .current_dir(root.path())
            .args(["setup", "--from"])
            .arg(&release)
            .arg("--json")
            .args(flags)
            .output()
            .unwrap()
    };
    let kept = json_report(&setup(&[]), "setup", true);
    assert_eq!(kept["data"]["kept_existing"], true, "{kept}");
    assert_eq!(builds.named_builds().unwrap()[&name], old);

    let replaced = json_report(&setup(&["--replace-existing"]), "setup", true);
    assert_eq!(replaced["data"]["replaced"], true, "{replaced}");
    assert_ne!(builds.named_builds().unwrap()[&name], old);
    assert_eq!(builds.default_build().unwrap(), Some(default));

    let retried = json_report(&setup(&["--replace-existing"]), "setup", true);
    assert_eq!(retried["data"]["replaced"], false, "{retried}");
    assert_eq!(retried["data"]["kept_existing"], false, "{retried}");
}

/// A different executable of this Ripht version. Nothing starts it.
fn write_other_ripht(path: &Path) {
    fs::copy(LAUNCHER, path).unwrap();
    let mut file = fs::File::options().append(true).open(path).unwrap();
    file.write_all(&[0]).unwrap();
}
