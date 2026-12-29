#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ripht::advanced::build::BuildCleanMode;
use ripht::build::BuildName;
use ripht::execution::PHP_VERSION;
use serde_json::Value;

mod support;

use support::{
    TempDirectory, WAITING, change_builds, finish_after_waiting, install_unselected_build,
    json_report, open_store, tempdir, write_bundle_with_worker_binary, write_variant_bundle,
};

struct Fixture {
    root: TempDirectory,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: tempdir().unwrap(),
        }
    }

    fn store(&self) -> PathBuf {
        self.root.path().join("home/builds")
    }

    fn project(&self) -> PathBuf {
        let project = self.root.path().join("app");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join("composer.json"), "{}").unwrap();
        project
    }

    fn bundle(&self) -> PathBuf {
        let path = self.root.path().join("bundle");
        write_bundle_with_worker_binary(&path, Path::new(env!("CARGO_BIN_EXE_ripht")), PHP_VERSION);
        path
    }

    fn command(&self, directory: &Path) -> Command {
        let mut command = support::ripht_command(directory);
        command
            .env("HOME", self.root.path())
            .env("RIPHT_HOME", self.root.path().join("home"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(self.root.path()).args(args).output().unwrap()
    }

    fn json(&self, args: &[&str], ok: bool) -> Value {
        let output = self
            .command(self.root.path())
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        json_report(&output, args[0], ok)
    }
}

#[test]
fn add_and_switch_between_the_project_and_global_build() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle();
    let build = fixture.json(&["add", bundle.to_str().unwrap()], true);
    let expected_id = build["data"]["build_id"].as_str().unwrap();
    assert_eq!(build["data"]["name"], PHP_VERSION);
    let installed = fixture.json(&["builds", "--verify"], true);
    assert_eq!(installed["data"]["builds"][0]["name"], PHP_VERSION);
    assert_eq!(
        installed["data"]["stored_builds"][0]["verification"]["outcome"],
        "verified"
    );
    assert_eq!(fixture.json(&["use"], true)["data"]["source"], "builtin");

    let store = open_store(&fixture.store()).unwrap();
    let id = ripht::build::BuildId::parse(expected_id).unwrap();
    let custom = BuildName::parse("cedar").unwrap();
    store.name_build(&custom, &id).unwrap();
    assert_eq!(
        fixture.json(&["use", "cedar", "--global"], true)["data"]["default"],
        "cedar"
    );

    let project = fixture.project();
    let config = project.join("ripht.toml");
    fs::write(&config, "# App settings\n[serve]\nworkers = 2\n").unwrap();
    let cargo_project = fixture.root.path().join("cargo-ripht.toml");
    fs::write(&cargo_project, "[php]\nbuild = \"cedar\"\n").unwrap();
    let branch = PHP_VERSION.rsplit_once('.').unwrap().0;
    let project_use = |args: &[&str]| {
        fixture
            .command(&project.join("src"))
            .env("RIPHT_PHP_PROJECT", &cargo_project)
            .args(args)
            .output()
            .unwrap()
    };
    let pinned = json_report(&project_use(&["use", branch, "--json"]), "use", true);
    assert_eq!(pinned["data"]["source"], "project");
    assert_eq!(pinned["data"]["default"], "cedar");
    assert_eq!(pinned["data"]["build_id"], expected_id);
    let contents = fs::read_to_string(&config).unwrap();
    assert!(contents.contains("# App settings\n[serve]\nworkers = 2"));
    assert!(contents.contains(&format!("build = \"{PHP_VERSION}\"")));
    let effective = json_report(&project_use(&["use", "--json"]), "use", true);
    assert_eq!(effective["data"], pinned["data"]);
    let php = project_use(&["run", "-n", "-r", "echo PHP_VERSION;"]);
    assert!(
        php.status.success(),
        "{}",
        String::from_utf8_lossy(&php.stderr)
    );
    assert_eq!(php.stdout, PHP_VERSION.as_bytes());
    let remove = project_use(&["remove", PHP_VERSION, "--json"]);
    assert_eq!(
        json_report(&remove, "remove", false)["error"]["code"],
        "build_in_use"
    );
    assert_eq!(
        fixture.json(&["remove", "cedar"], false)["error"]["code"],
        "build_is_default"
    );
}

#[test]
fn every_build_command_works_in_the_store_that_build_store_names() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle();
    let craft = fixture.root.path().join("craft.yml");
    fs::write(&craft, format!("php-version: {PHP_VERSION}\n")).unwrap();
    let store = fixture.root.path().join("cedar");
    let report = |args: &[&str], ok: bool| {
        fixture.json(
            &[args, &["--build-store", store.to_str().unwrap()]].concat(),
            ok,
        )
    };

    let added = report(&["add", bundle.to_str().unwrap()], true);
    let id = added["data"]["build_id"].as_str().unwrap();
    fs::write(fixture.root.path().join("composer.json"), "{}").unwrap();
    assert_eq!(report(&["use", PHP_VERSION], true)["data"]["build_id"], id);
    assert_eq!(report(&["use"], true)["data"]["build_id"], id);
    let global = report(&["use", PHP_VERSION, "--global"], false);
    assert_eq!(global["error"]["code"], "global_build_store_conflict");
    let custom = format!("custom-{PHP_VERSION}");
    open_store(&store)
        .unwrap()
        .name_build(
            &BuildName::parse(&custom).unwrap(),
            &ripht::build::BuildId::parse(id).unwrap(),
        )
        .unwrap();
    let craft = craft.to_str().unwrap();
    for (arguments, code) in [
        (&["build", craft][..], "build_name_taken"),
        (&["build", craft, "--name", PHP_VERSION], "build_name_taken"),
        (&["build", craft, "--name", "8.5"], "build_name_reserved"),
    ] {
        assert_eq!(report(arguments, false)["error"]["code"], code);
    }
    report(&["remove", &custom], true);
    report(&["clean"], true);

    assert!(!fixture.store().exists());
}

#[test]
fn a_killed_project_switch_keeps_the_previous_cargo_pin() {
    let fixture = Fixture::new();
    let workspace = fixture.root.path().join("workspace");
    let member = workspace.join("app");
    let cargo = workspace.join(".cargo");
    fs::create_dir_all(member.join("src")).unwrap();
    fs::create_dir_all(&cargo).unwrap();
    fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname = \"cedar-cable\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(member.join("src/lib.rs"), "").unwrap();
    let legacy = cargo.join("config");
    fs::write(
        &legacy,
        "# Workspace settings\n[env]\nCEDAR_CABLE = \"test\"\n",
    )
    .unwrap();

    let added = fixture.json(&["add", fixture.bundle().to_str().unwrap()], true);
    let id = ripht::build::BuildId::parse(added["data"]["build_id"].as_str().unwrap()).unwrap();
    open_store(&fixture.store())
        .unwrap()
        .name_build(&BuildName::parse("cedar").unwrap(), &id)
        .unwrap();
    let pin = member.join("ripht.toml");
    let previous = format!("[php]\nbuild = \"{PHP_VERSION}\"\n");
    fs::write(&pin, &previous).unwrap();

    let lock = File::open(&member).unwrap();
    lock.lock().unwrap();
    let mut switch = fixture
        .command(&member)
        .args(["use", "cedar", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let reference = loop {
        let contents = fs::read_to_string(&legacy).unwrap();
        if contents.contains("RIPHT_PHP_PROJECT") {
            break contents;
        }
        if switch.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            let _ = switch.kill();
            let output = switch.wait_with_output().unwrap();
            panic!(
                "Cargo reference was not written: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(10));
    };
    switch.kill().unwrap();
    assert!(!switch.wait().unwrap().success());
    drop(lock);
    assert_eq!(fs::read_to_string(&pin).unwrap(), previous);
    assert!(reference.contains("# Workspace settings\n[env]\nCEDAR_CABLE = \"test\""));
    assert!(
        reference.contains(r#"RIPHT_PHP_PROJECT = { value = "app/ripht.toml", relative = true }"#)
    );
    assert!(!cargo.join("config.toml").exists());

    let output = fixture
        .command(&member)
        .args(["use", "cedar", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        json_report(&output, "use", true)["data"]["build_id"],
        id.as_str()
    );
    assert_eq!(
        fs::read_to_string(&pin).unwrap(),
        "[php]\nbuild = \"cedar\"\n"
    );
    assert_eq!(fs::read_to_string(&legacy).unwrap(), reference);
}

#[test]
fn a_switch_that_cannot_connect_cargo_says_why() {
    let fixture = Fixture::new();
    fixture.json(&["add", fixture.bundle().to_str().unwrap()], true);
    let app = fixture.project().canonicalize().unwrap();
    fs::write(app.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::create_dir(app.join(".cargo")).unwrap();
    let settings = app.join(".cargo/config.toml");

    for (text, reason) in [
        (
            "[env]\nRIPHT_PHP_PROJECT = 'other/ripht.toml'\n",
            "RIPHT_PHP_PROJECT is already set. This Cargo workspace can use only one Ripht project file.",
        ),
        ("env = 3\n", "[env] must be a table"),
    ] {
        fs::write(&settings, text).unwrap();

        let output = fixture
            .command(&app)
            .args(["use", PHP_VERSION])
            .output()
            .unwrap();

        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!(
                "error: Ripht could not connect Cargo to '{}'.\n  [cargo] '{}': {reason}\n",
                app.join("ripht.toml").display(),
                settings.display()
            )
        );
        assert_eq!(fs::read_to_string(&settings).unwrap(), text);
        assert!(!app.join("ripht.toml").exists());
    }
}

#[test]
fn a_failed_worker_probe_leaves_the_default_and_project_pin_unchanged() {
    let fixture = Fixture::new();
    let project = fixture.project();
    let prior = fixture.bundle();
    assert!(
        fixture
            .run(&["add", prior.to_str().unwrap()])
            .status
            .success()
    );
    assert!(
        fixture
            .run(&["use", PHP_VERSION, "--global"])
            .status
            .success()
    );

    let id = install_unselected_build(&fixture.store(), |tree| {
        write_variant_bundle(tree, "probe-fails")
    });
    let store = open_store(&fixture.store()).unwrap();
    store
        .name_build(&BuildName::parse("bad-probe").unwrap(), &id)
        .unwrap();
    let config = project.join("ripht.toml");
    let initial = format!("[php]\nbuild = '{PHP_VERSION}'\n");
    fs::write(&config, &initial).unwrap();
    for args in [
        &["use", "bad-probe", "--json"][..],
        &["use", "bad-probe", "--global", "--json"][..],
    ] {
        let output = fixture.command(&project).args(args).output().unwrap();
        assert_eq!(
            json_report(&output, "use", false)["error"]["code"],
            "php_probe_failed"
        );
    }
    assert_eq!(fs::read_to_string(config).unwrap(), initial);
    assert_eq!(
        store.default_build().unwrap().unwrap().name.as_str(),
        PHP_VERSION
    );
}

#[test]
fn add_accepts_a_release_archive_and_reuses_the_same_build() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle();
    let archive = fixture.root.path().join("php.tar.gz");
    let encoder =
        flate2::write::GzEncoder::new(File::create(&archive).unwrap(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(encoder);
    tar.append_dir_all("release/runtime", bundle).unwrap();
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    link.set_mode(0o777);
    tar.append_link(&mut link, "release/bin/php", "ripht")
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    let add = || fixture.json(&["add", archive.to_str().unwrap()], true);
    let first = add();
    let again = add();
    assert_eq!(first["data"]["name"], PHP_VERSION);
    assert_eq!(first["data"]["disposition"], "published");
    assert_eq!(again["data"]["disposition"], "reused");
    assert_eq!(first["data"]["build_id"], again["data"]["build_id"]);
}

#[test]
fn clean_keeps_named_builds_and_previews_collection() {
    let fixture = Fixture::new();
    let store_path = fixture.store();
    let named = install_unselected_build(&store_path, |tree| write_variant_bundle(tree, "named"));
    let unused = install_unselected_build(&store_path, |tree| write_variant_bundle(tree, "unused"));
    let store = open_store(&store_path).unwrap();
    store
        .name_build(&BuildName::parse("maple").unwrap(), &named)
        .unwrap();
    let path = store_path.join("generations").join(unused.as_str());
    let preview = fixture.json(&["clean", "--dry-run"], true);
    assert_eq!(
        preview["data"]["removed"],
        serde_json::json!([unused.as_str()])
    );
    assert!(path.exists());
    assert_eq!(
        fixture.json(&["clean"], true)["data"]["removed"],
        preview["data"]["removed"]
    );
    assert!(!path.exists());
    assert_eq!(
        fixture.json(&["builds"], true)["data"]["builds"][0]["name"],
        "maple"
    );
    fixture.json(&["remove", "maple"], true);
    assert_eq!(
        fixture.json(&["clean"], true)["data"]["removed"],
        serde_json::json!([named.as_str()])
    );
}

#[test]
fn clean_removes_what_other_ripht_versions_downloaded() {
    let fixture = Fixture::new();
    let releases = fixture.root.path().join("home/cache/releases");
    let current = concat!("v", env!("CARGO_PKG_VERSION"));
    for release in ["v0.0.1", "v0.0.2", current] {
        fs::create_dir_all(releases.join(release)).unwrap();
        fs::write(releases.join(release).join("php.tar.gz"), [0; 1_500_000]).unwrap();
    }
    let downloading = File::open(releases.join("v0.0.2")).unwrap();
    downloading.lock().unwrap();
    let old = serde_json::json!([{ "release": "v0.0.1", "bytes": 1_500_000, "error": null }]);

    let preview = fixture.json(&["clean", "--dry-run"], true);
    assert_eq!(preview["data"]["downloads"], old);
    assert!(releases.join("v0.0.1").exists());

    let clean = fixture.run(&["clean"]);
    assert_eq!(
        String::from_utf8_lossy(&clean.stdout),
        "removed the downloads of Ripht v0.0.1 (1.5 MB)\n"
    );
    assert!(!releases.join("v0.0.1").exists());
    assert!(releases.join("v0.0.2/php.tar.gz").exists());
    assert!(releases.join(current).join("php.tar.gz").exists());
}

#[test]
fn clean_says_why_a_php_link_stays() {
    let fixture = Fixture::new();
    let store_path = fixture.store();
    let unused = install_unselected_build(&store_path, |tree| write_variant_bundle(tree, "unused"));
    let link = store_path.join("php").join(unused.as_str());
    fs::create_dir_all(&link).unwrap();
    fs::write(link.join("php"), "").unwrap();
    fs::set_permissions(&link, fs::Permissions::from_mode(0o555)).unwrap();

    let first = fixture.json(&["clean"], true);
    let second = fixture.run(&["clean"]);
    fs::set_permissions(&link, fs::Permissions::from_mode(0o755)).unwrap();

    let refused = "Permission denied (os error 13)";
    assert_eq!(
        first["data"]["removed"],
        serde_json::json!([unused.as_str()])
    );
    assert_eq!(
        first["data"]["leftovers"],
        serde_json::json!([{
            "name": format!("php/{unused}"),
            "outcome": "not_removed",
            "detail": refused,
        }])
    );
    assert_eq!(
        String::from_utf8(second.stdout).unwrap(),
        format!("leftover php/{unused}: not removed: {refused}\n")
    );
}

#[test]
fn builds_uses_the_configured_store_and_a_flag_can_override_it() {
    let fixture = Fixture::new();
    let default = fixture.store();
    let root = fixture.root.path();
    let config = root.join("ripht.toml");
    let custom = root.join("custom");
    let id = install_unselected_build(&custom, |tree| write_variant_bundle(tree, "custom"));
    fs::write(&config, "[build]\nstore = 'custom'\n").unwrap();
    let reply = fixture.json(&["builds"], true);
    assert_eq!(reply["data"]["stored_builds"][0]["build_id"], id.as_str());
    let reply = fixture.json(
        &["builds", "--build-store", default.to_str().unwrap()],
        true,
    );
    assert_eq!(reply["data"]["stored_builds"], serde_json::json!([]));
    assert!(!default.exists());
}

#[test]
fn a_staged_build_requires_a_valid_artifact() {
    let fixture = Fixture::new();
    let artifact = fixture.root.path().join("artifact");
    fs::create_dir(&artifact).unwrap();
    let reply = fixture.json(
        &[
            "add",
            artifact.to_str().unwrap(),
            "--ripht",
            env!("CARGO_BIN_EXE_ripht"),
        ],
        false,
    );
    assert_eq!(reply["error"]["phase"], "inputs");
    assert_eq!(reply["error"]["code"], "prefix_invalid");
    assert!(!fixture.store().exists());
}

#[test]
fn builds_follows_ripht_home_across_projects() {
    let fixture = Fixture::new();
    let home_store = fixture.root.path().join(".ripht/builds");
    let default = install_unselected_build(&home_store, |tree| write_variant_bundle(tree, "home"));
    let relocated = install_unselected_build(&fixture.store(), |tree| {
        write_variant_bundle(tree, "relocated")
    });

    for name in ["cedar", "maple"] {
        let project = fixture.root.path().join(name);
        fs::create_dir(&project).unwrap();
        let mut command = fixture.command(&project);
        command.args(["builds", "--json"]);
        for (home, id) in [
            (None, &default),
            (Some(fixture.root.path().join("home")), &relocated),
        ] {
            match home {
                Some(home) => command.env("RIPHT_HOME", home),
                None => command.env_remove("RIPHT_HOME"),
            };
            let report = json_report(&command.output().unwrap(), "builds", true);
            assert_eq!(report["data"]["stored_builds"][0]["build_id"], id.as_str());
        }
        assert!(!project.join(".ripht").exists());
    }
}

#[test]
fn clean_keeps_the_build_serve_is_using_until_serve_exits() {
    let fixture = Fixture::new();
    let id = install_unselected_build(&fixture.store(), |tree| {
        write_bundle_with_worker_binary(tree, Path::new(env!("CARGO_BIN_EXE_ripht")), PHP_VERSION);
    });
    let root = fixture.root.path();
    let app = root.join("site");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ready';").unwrap();
    let log = root.join("server.log");
    let server = fixture
        .command(root)
        .args(["serve", "--log-format", "json", "--address", "127.0.0.1:0"])
        .arg(app)
        .env("RIPHT_PHP_BUILD", id.as_str())
        .stderr(File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let mut server = TestChild(server);
    server.wait_for(|| {
        fs::read_to_string(&log).unwrap().lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| event["event"] == "server.ready")
        })
    });
    let held = fixture.json(&["clean"], true);
    assert_eq!(held["data"]["removed"], serde_json::json!([]));
    assert_eq!(held["data"]["kept"][0]["reason"], "leased");

    // SAFETY: the PID names the live child owned by this test.
    assert_eq!(
        unsafe { libc::kill(server.0.id().try_into().unwrap(), libc::SIGTERM) },
        0
    );
    assert!(support::exit_within(&mut server.0, Duration::from_secs(30)).success());
    let released = fixture.json(&["clean"], true);
    assert_eq!(
        released["data"]["removed"],
        serde_json::json!([id.as_str()])
    );
}

#[test]
fn remove_says_that_a_program_uses_the_build() {
    let fixture = Fixture::new();
    let store = open_store(&fixture.store()).unwrap();
    let name = BuildName::parse("cedar").unwrap();
    store.install_named(&fixture.bundle(), &name).unwrap();
    let lease = store.lease_named(&name).unwrap();

    let refused = fixture.json(&["remove", "cedar"], false);
    drop(lease);

    assert_eq!(refused["error"]["code"], "build_in_use");
    assert_eq!(
        refused["error"]["message"],
        "This PHP build is in use. Try again when the programs that use it have ended."
    );
    fixture.json(&["remove", "cedar"], true);
}

#[test]
fn builds_verify_reports_that_php_build_files_have_changed() {
    let fixture = Fixture::new();
    let id = install_unselected_build(&fixture.store(), |tree| {
        write_variant_bundle(tree, "original")
    });
    let marker = fixture
        .store()
        .join("generations")
        .join(id.as_str())
        .join("variant");
    let mode = fs::metadata(&marker).unwrap().permissions();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&marker, "changed").unwrap();
    fs::set_permissions(&marker, mode).unwrap();

    let report = fixture.json(&["builds", "--verify"], false);
    assert_eq!(report["error"]["code"], "verification_failed");
    assert_eq!(
        report["data"]["stored_builds"][0]["verification"]["outcome"],
        "identity_mismatch"
    );
    let output = fixture.run(&["builds", "--verify"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("PHP builds failed verification"));
}

#[test]
fn add_refuses_a_directory_without_a_php_build() {
    let fixture = Fixture::new();
    let report = fixture.json(&["add", "."], false);
    assert_eq!(report["error"]["code"], "build_invalid");
    assert!(!fixture.store().exists());
}

#[test]
fn builds_leaves_an_absent_home_untouched() {
    let fixture = Fixture::new();
    let home = fixture.root.path().join("home");
    let report = fixture.json(&["builds"], true);
    assert_eq!(report["data"]["builds"], serde_json::json!([]));
    assert!(!home.exists());
}

#[test]
fn builds_reports_an_unreadable_working_directory_as_json() {
    let fixture = Fixture::new();
    let working = fixture.root.path().join("removed");
    fs::create_dir(&working).unwrap();
    let output = support::isolated_command("/bin/sh", &fixture.root.path().join("home"))
        .args([
            "-c",
            "rmdir \"$PWD\" && exec \"$@\"",
            "sh",
            env!("CARGO_BIN_EXE_ripht"),
            "builds",
            "--json",
        ])
        .current_dir(working)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        json_report(&output, "builds", false)["error"]["code"],
        "config_directory_unavailable"
    );
}

/// The directory a PHP build was staged in, which holds `php` and `stage.json`.
///
/// # Panics
///
/// When `CI` is set and there is none, so that a wrong layout never passes there.
fn staged_prefix_artifact() -> Option<PathBuf> {
    let artifact = std::env::var_os("RIPHT_PHP_SAPI_PREFIX")
        .and_then(|prefix| Path::new(&prefix).parent().map(Path::to_path_buf))
        .filter(|artifact| artifact.join("stage.json").is_file());
    if artifact.is_none() {
        let hint = "set RIPHT_PHP_SAPI_PREFIX to the php directory beside a stage.json";
        assert!(std::env::var_os("CI").is_none(), "{hint}");
        println!("skipped: {hint}");
    }
    artifact
}

#[test]
fn add_reports_a_worker_version_mismatch_and_the_rebuild_command() {
    let Some(artifact) = staged_prefix_artifact() else {
        return;
    };
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let worker = root.join("worker");
    fs::write(root.join("probe-cwd-marker"), "").unwrap();
    fs::write(
        &worker,
        r#"#!/bin/sh
test ! -e probe-cwd-marker || exit 1
test "$RIPHT_PHP_BUILD" = builtin || exit 1
printf '%s\n' '{"php_version":"0.0.0","sapi":"cli","zts":false,"extensions":[],"zend_extensions":[],"functions":{"mb_ereg":true}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    let output = fixture
        .command(root)
        .args(["add", "--json"])
        .arg(&artifact)
        .arg("--ripht")
        .arg(worker)
        .env_remove("RIPHT_DEBUG")
        .output()
        .unwrap();
    let report = json_report(&output, "add", false);
    let error = &report["error"];
    assert_eq!(error["code"], "worker_invalid");
    assert_eq!(error["phase"], "inputs");
    assert!(
        error["detail"]
            .as_str()
            .unwrap()
            .contains("found PHP 0.0.0 cli zts=false"),
        "{error}"
    );
    let prefix = std::path::absolute(artifact.join("php")).unwrap();
    assert_eq!(
        error["next"],
        serde_json::json!([
            "env",
            format!("RIPHT_PHP_SAPI_PREFIX={}", prefix.display()),
            "cargo",
            "build",
            "--locked",
            "--release",
            "-p",
            "ripht-cli",
            "--bin",
            "ripht",
        ])
    );
    assert!(!fixture.store().exists());
}

#[test]
fn killing_add_during_its_worker_probe_leaves_installed_builds_unchanged() {
    let Some(artifact) = staged_prefix_artifact() else {
        return;
    };
    let fixture = Fixture::new();
    let root = fixture.root.path();
    install_unselected_build(&fixture.store(), |tree| {
        write_variant_bundle(tree, "installed")
    });
    let before = fixture.json(&["builds"], true);
    let worker = root.join("worker");
    let started = root.join("probe-started");
    let release = root.join("probe-release");
    let quote = |path: &Path| path.to_string_lossy().replace('\'', "'\\''");
    fs::write(&worker, format!(
        "#!/bin/sh\n: > '{}'\ni=0\nwhile [ ! -e '{}' ] && [ \"$i\" -lt 300 ]; do /bin/sleep 0.05; i=$((i + 1)); done\n",
        quote(&started), quote(&release),
    )).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    let scratch = root.join("scratch");
    fs::create_dir(&scratch).unwrap();
    let mut child = TestChild(
        fixture
            .command(root)
            .arg("add")
            .arg(artifact)
            .arg("--ripht")
            .arg(worker)
            .env("TMPDIR", scratch)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    child.wait_for(|| started.exists());
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    fs::write(release, b"").unwrap();
    assert_eq!(fixture.json(&["builds"], true), before);
}

#[test]
fn a_command_says_once_that_it_waits_for_another_one() {
    let fixture = Fixture::new();
    let store = open_store(&fixture.store()).unwrap();
    let bundle = fixture.bundle();
    let build = store.install(&bundle).unwrap().build_id;
    for name in ["cedar", "maple"] {
        store
            .name_build(&BuildName::parse(name).unwrap(), &build)
            .unwrap();
    }
    for args in [
        &["use", "cedar", "--global"][..],
        &["add", bundle.to_str().unwrap()],
        &["remove", "maple"],
    ] {
        let mut command = fixture.command(fixture.root.path());
        let (status, stderr) = finish_after_waiting(command.args(args), store.root());

        assert_eq!(stderr, WAITING, "{args:?}");
        assert!(status.success(), "{args:?}: {status}");
    }
}

#[test]
fn a_waiting_command_writes_only_its_json() {
    let fixture = Fixture::new();
    let store = open_store(&fixture.store()).unwrap();
    store
        .install_named(&fixture.bundle(), &BuildName::parse("cedar").unwrap())
        .unwrap();
    let lock = change_builds(store.root());
    let child = fixture
        .command(fixture.root.path())
        .args(["use", "cedar", "--global", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !has_open(&child, &store.root().join(".publication.lock")) {
        assert!(
            Instant::now() < deadline,
            "the command never opened the lock"
        );
        thread::sleep(Duration::from_millis(20));
    }
    lock.unlock().unwrap();
    let output = support::finish_within(child, Duration::from_secs(60));

    json_report(&output, "use", true);
}

#[test]
fn clean_never_removes_a_build_that_is_being_added() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle();
    let store = open_store(&fixture.store()).unwrap();
    let added = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !added.load(Ordering::Relaxed) {
                let _ = store.clean(BuildCleanMode::Apply);
            }
        });
        let outputs = (0..5)
            .map(|_| {
                let output = fixture.run(&["add", bundle.to_str().unwrap()]);
                let _ = store.remove_name(&BuildName::parse(PHP_VERSION).unwrap());
                output
            })
            .collect::<Vec<_>>();
        added.store(true, Ordering::Relaxed);
        for output in outputs {
            assert!(output.status.success(), "{output:?}");
        }
    });
}

/// Whether `process` has `file` open.
fn has_open(process: &Child, file: &Path) -> bool {
    let file = file.canonicalize().unwrap();
    if cfg!(target_os = "linux") {
        return fs::read_dir(format!("/proc/{}/fd", process.id()))
            .unwrap()
            .filter_map(|open| fs::read_link(open.ok()?.path()).ok())
            .any(|open| open == file);
    }
    let open = Command::new("/usr/sbin/lsof")
        .args(["-Fn", "-p", &process.id().to_string()])
        .output()
        .unwrap();
    String::from_utf8(open.stdout)
        .unwrap()
        .lines()
        .any(|line| line.strip_prefix('n') == file.to_str())
}

struct TestChild(Child);

impl TestChild {
    fn wait_for(&mut self, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready() {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "child exited before becoming ready"
            );
            assert!(Instant::now() < deadline, "child did not become ready");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
