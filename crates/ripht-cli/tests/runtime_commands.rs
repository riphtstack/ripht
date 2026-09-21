//! `ripht runtime list|install|use|show|gc` against real, content-addressed stores.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::Value;

mod support;

use support::{
    TempDirectory, install_current_generation, install_unselected_generation, json_report,
    open_store, tempdir, write_variant_bundle,
};

/// A temporary store, and the `ripht` commands that run against it.
struct Fixture {
    temp: TempDirectory,
    store: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let store = temp.path().join("runtime/default");

        Self { temp, store }
    }

    fn current(&self, variant: &str) -> String {
        install_current_generation(&self.store, |root| write_variant_bundle(root, variant))
            .to_string()
    }

    fn unselected(&self, variant: &str) -> String {
        install_unselected_generation(&self.store, |root| write_variant_bundle(root, variant))
            .to_string()
    }

    fn generation_path(&self, id: &str) -> PathBuf {
        self.store.join("generations").join(id)
    }

    fn current_target(&self) -> PathBuf {
        fs::read_link(self.store.join("current")).unwrap()
    }

    /// Runs `ripht runtime --runtime-store <store> <args...>`.
    fn run(&self, args: &[&str]) -> Output {
        ripht(self.temp.path())
            .arg("runtime")
            .arg("--runtime-store")
            .arg(&self.store)
            .args(args)
            .output()
            .unwrap()
    }

    /// Runs with `--json` and checks the envelope.
    fn json(&self, command: &str, ok: bool, args: &[&str]) -> Value {
        let mut all = vec!["--json"];

        all.extend_from_slice(args);

        json_report(&self.run(&all), command, ok)
    }
}

fn ripht(directory: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ripht"));

    command
        .current_dir(directory)
        .env_remove("RIPHT_RUNTIME_STORE");

    command
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

fn generation_ids(report: &Value) -> Vec<&str> {
    report["data"]["generations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|generation| generation["id"].as_str().unwrap())
        .collect()
}

/// A store with a generation directory that is not a published tree.
fn write_unfrozen_generation(fixture: &Fixture, id: &str, variant: &str) {
    write_variant_bundle(&fixture.generation_path(id), variant);
}

fn flip_content_without_unfreezing(file: &Path) {
    fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(file, "tampered").unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o444)).unwrap();
}

#[test]
fn bare_runtime_is_show_of_the_current_generation() {
    let fixture = Fixture::new();
    let current = fixture.current("a");
    fixture.unselected("b");

    let bare = json_report(&fixture.run(&["--json"]), "runtime", true);
    let show = fixture.json("runtime.show", true, &["show"]);

    assert_eq!(bare["data"]["generation"]["id"], current.as_str());
    assert_eq!(bare["data"]["generation"]["selected"], true);
    assert_eq!(bare["data"]["profile"]["php_version"], "8.5.0");
    assert_eq!(bare["data"], show["data"]);

    let text = fixture.run(&[]);

    assert!(text.status.success());
    assert!(stdout(&text).contains(&format!("generation: {current}\n")));
    assert!(stdout(&text).contains("PHP 8.5.0"));
}

#[test]
fn the_shared_flags_work_before_and_after_the_subcommand() {
    let fixture = Fixture::new();
    let current = fixture.current("a");
    let store = fixture.store.to_str().unwrap();

    for args in [
        vec!["runtime", "--json", "--runtime-store", store, "list"],
        vec!["runtime", "--runtime-store", store, "list", "--json"],
        vec!["runtime", "list", "--json", "--runtime-store", store],
        vec!["runtime", "list", "--runtime-store", store, "--json"],
    ] {
        let output = ripht(fixture.temp.path()).args(args).output().unwrap();
        let report = json_report(&output, "runtime.list", true);

        assert_eq!(generation_ids(&report), [current.as_str()]);
    }

    let output = ripht(fixture.temp.path())
        .args(["runtime", "--json", "--runtime-store", store, "show"])
        .output()
        .unwrap();

    json_report(&output, "runtime.show", true);
}

#[test]
fn the_store_root_comes_from_configuration_and_a_flag_overrides_it() {
    let fixture = Fixture::new();
    let current = fixture.current("a");
    let elsewhere = fixture.temp.path().join("elsewhere");

    let from_environment = ripht(fixture.temp.path())
        .args(["runtime", "list", "--json"])
        .env("RIPHT_RUNTIME_STORE", &fixture.store)
        .output()
        .unwrap();
    let report = json_report(&from_environment, "runtime.list", true);

    assert_eq!(generation_ids(&report), [current.as_str()]);

    let overridden = ripht(fixture.temp.path())
        .args(["runtime", "--runtime-store"])
        .arg(&elsewhere)
        .args(["list", "--json"])
        .env("RIPHT_RUNTIME_STORE", &fixture.store)
        .output()
        .unwrap();
    let report = json_report(&overridden, "runtime.list", true);

    assert!(generation_ids(&report).is_empty());
    assert!(!elsewhere.exists());

    let config = fixture.temp.path().join("ripht.toml");

    fs::write(
        &config,
        format!("[runtime]\nstore = '{}'\n", fixture.store.display()),
    )
    .unwrap();

    let from_file = ripht(fixture.temp.path())
        .args(["runtime", "list", "--json", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    let report = json_report(&from_file, "runtime.list", true);

    assert_eq!(generation_ids(&report), [current.as_str()]);
}

#[test]
fn an_unknown_config_key_fails_every_subcommand_without_echoing_its_value() {
    let temp = tempdir().unwrap();
    let config = temp.path().join("ripht.toml");

    fs::write(
        &config,
        "[runtime]\nsecret = \"private-config-value-77031\"\n",
    )
    .unwrap();

    for (subcommand, label) in [
        (vec!["list"], "runtime.list"),
        (vec!["install", "."], "runtime.install"),
        (vec!["use", "abcdefabcdef"], "runtime.use"),
        (vec!["show"], "runtime.show"),
        (vec!["gc"], "runtime.gc"),
    ] {
        let output = ripht(temp.path())
            .arg("runtime")
            .args(&subcommand)
            .args(["--json", "--config"])
            .arg(&config)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(1));

        let report = json_report(&output, label, false);

        assert_eq!(report["error"]["code"], "config_invalid");
        assert_eq!(report["error"]["phase"], "config");
        assert!(!stdout(&output).contains("private-config-value-77031"));
    }
}

#[test]
fn list_reports_every_generation_and_marks_the_current_one() {
    let fixture = Fixture::new();
    let first = fixture.current("a");
    let second = fixture.unselected("b");
    let report = fixture.json("runtime.list", true, &["list"]);
    let mut expected = [first.as_str(), second.as_str()];

    expected.sort_unstable();

    assert_eq!(
        keys(&report["data"]),
        BTreeSet::from([
            "current",
            "generations",
            "pending_transactions",
            "unrecognized"
        ])
    );
    assert_eq!(generation_ids(&report), expected);
    assert_eq!(
        report["data"]["current"],
        serde_json::json!({"status": "selected", "generation": first})
    );
    assert_eq!(report["data"]["pending_transactions"], 0);

    for generation in report["data"]["generations"].as_array().unwrap() {
        assert_eq!(
            keys(generation),
            BTreeSet::from(["id", "path", "reason", "selected", "state", "verification"])
        );
        assert_eq!(generation["state"], "ready");
        assert!(generation["verification"].is_null());
        assert_eq!(generation["selected"], generation["id"] == first.as_str());
    }

    let text = stdout(&fixture.run(&["list"]));
    let lines = text.lines().collect::<Vec<_>>();

    assert_eq!(lines[0], format!("current: {first}"));
    assert!(lines.contains(&format!("* {first} ready").as_str()));
    assert!(lines.contains(&format!("  {second} ready").as_str()));
}

#[test]
fn list_of_a_missing_store_is_empty_and_creates_nothing() {
    let fixture = Fixture::new();
    let report = fixture.json("runtime.list", true, &["list"]);

    assert_eq!(
        report["data"]["current"],
        serde_json::json!({"status": "absent"})
    );
    assert!(generation_ids(&report).is_empty());
    assert!(!fixture.store.exists());

    let text = fixture.run(&["list"]);

    assert!(text.status.success());
    assert!(stdout(&text).contains("no runtime generations"));
}

#[test]
fn list_reports_a_generation_that_is_not_published_and_a_damaged_current() {
    let fixture = Fixture::new();
    let published = fixture.unselected("a");
    let unfrozen = "b".repeat(64);

    write_unfrozen_generation(&fixture, &unfrozen, "b");
    std::os::unix::fs::symlink(
        format!("generations/{}", "c".repeat(64)),
        fixture.store.join("current"),
    )
    .unwrap();

    let report = fixture.json("runtime.list", true, &["list"]);
    let states = report["data"]["generations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|generation| {
            (
                generation["id"].as_str().unwrap(),
                generation["state"].as_str().unwrap(),
            )
        })
        .collect::<BTreeSet<_>>();

    assert_eq!(
        states,
        BTreeSet::from([
            (published.as_str(), "ready"),
            (unfrozen.as_str(), "publishing")
        ])
    );
    assert_eq!(report["data"]["current"]["status"], "damaged");
    assert_eq!(report["data"]["current"]["generation"], "c".repeat(64));
}

#[test]
fn verify_rehashes_and_a_content_mismatch_fails_the_command() {
    let fixture = Fixture::new();
    let sound = fixture.current("a");
    let tampered = fixture.unselected("b");

    let report = fixture.json("runtime.list", true, &["list", "--verify"]);

    for generation in report["data"]["generations"].as_array().unwrap() {
        assert_eq!(
            generation["verification"],
            serde_json::json!({"outcome": "verified"})
        );
    }

    flip_content_without_unfreezing(&fixture.generation_path(&tampered).join("variant"));

    let plain = fixture.json("runtime.list", true, &["list"]);

    assert!(
        plain["data"]["generations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|generation| generation["verification"].is_null())
    );

    let output = fixture.run(&["list", "--verify", "--json"]);

    assert_eq!(output.status.code(), Some(1));

    let report = json_report(&output, "runtime.list", false);

    assert_eq!(report["error"]["code"], "verification_failed");

    let by_id = |id: &str| {
        report["data"]["generations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|generation| generation["id"] == id)
            .unwrap()["verification"]
            .clone()
    };

    assert_eq!(by_id(&sound), serde_json::json!({"outcome": "verified"}));
    assert_eq!(by_id(&tampered)["outcome"], "identity_mismatch");
    assert_eq!(by_id(&tampered)["actual"].as_str().unwrap().len(), 64);

    let human = fixture.run(&["show", &tampered[..12], "--verify"]);

    assert_eq!(human.status.code(), Some(1));
    assert!(stdout(&human).contains("verification: identity mismatch"));
    assert!(stderr(&human).contains("failed verification"));
    assert_eq!(stderr(&human).matches("error:").count(), 1);
}

#[test]
fn show_resolves_a_prefix_and_defaults_to_the_current_generation() {
    let fixture = Fixture::new();
    let first = fixture.current("a");
    let second = fixture.unselected("b");

    let by_prefix = fixture.json("runtime.show", true, &["show", &second[..12]]);

    assert_eq!(by_prefix["data"]["generation"]["id"], second.as_str());
    assert_eq!(by_prefix["data"]["generation"]["selected"], false);
    assert_eq!(
        keys(&by_prefix["data"]),
        BTreeSet::from(["generation", "profile"])
    );
    assert_eq!(by_prefix["data"]["profile"]["php_version"], "8.5.0");

    let by_id = fixture.json("runtime.show", true, &["show", &first]);
    let default = fixture.json("runtime.show", true, &["show"]);

    assert_eq!(by_id["data"], default["data"]);
    assert_eq!(default["data"]["generation"]["selected"], true);

    let verified = fixture.json("runtime.show", true, &["show", "--verify"]);

    assert_eq!(
        verified["data"]["generation"]["verification"],
        serde_json::json!({"outcome": "verified"})
    );
}

#[test]
fn show_reports_a_generation_that_is_not_ready_without_a_profile() {
    let fixture = Fixture::new();
    let unfrozen = "d".repeat(64);

    write_unfrozen_generation(&fixture, &unfrozen, "d");

    let report = fixture.json("runtime.show", true, &["show", &unfrozen]);

    assert_eq!(report["data"]["generation"]["state"], "publishing");
    assert!(report["data"]["profile"].is_null());
}

#[test]
fn show_without_a_usable_current_reports_a_load_failure() {
    let fixture = Fixture::new();

    fixture.unselected("a");

    let absent = fixture.run(&["--json", "show"]);

    assert_eq!(absent.status.code(), Some(1));
    assert_eq!(
        json_report(&absent, "runtime.show", false)["error"]["code"],
        "runtime_load_failed"
    );

    let bare = fixture.run(&["--json"]);

    assert_eq!(
        json_report(&bare, "runtime", false)["error"]["code"],
        "runtime_load_failed"
    );

    let human = fixture.run(&[]);

    assert_eq!(human.status.code(), Some(1));
    assert!(human.stdout.is_empty());
    assert!(stderr(&human).starts_with("error: "));
}

#[test]
fn selector_failures_are_typed_for_show_and_use() {
    let fixture = Fixture::new();
    let shared_prefix = "a".repeat(12);
    let too_long = "0".repeat(65);
    let stem_zero = format!("{shared_prefix}{}", "0".repeat(52));
    let stem_one = format!("{shared_prefix}{}", "1".repeat(52));

    fixture.current("a");
    write_unfrozen_generation(&fixture, &stem_zero, "x");
    write_unfrozen_generation(&fixture, &stem_one, "y");

    for (command, subcommand) in [("runtime.show", "show"), ("runtime.use", "use")] {
        let cases = [
            ("ffffffffffff", "runtime_not_found"),
            (shared_prefix.as_str(), "selector_ambiguous"),
            ("abc", "selector_invalid"),
            ("ABCDEFABCDEF", "selector_invalid"),
            (too_long.as_str(), "selector_invalid"),
        ];

        for (selector, code) in cases {
            let output = fixture.run(&["--json", subcommand, selector]);

            assert_eq!(output.status.code(), Some(1), "{subcommand} {selector}");

            let report = json_report(&output, command, false);

            assert_eq!(report["error"]["code"], code, "{subcommand} {selector}");
            assert!(report["data"].is_null());
        }
    }

    let ambiguous = fixture.json("runtime.use", false, &["use", &shared_prefix]);
    let message = ambiguous["error"]["message"].as_str().unwrap();

    assert!(message.contains(&stem_zero) && message.contains(&stem_one));

    let human = fixture.run(&["use", "abc"]);

    assert_eq!(human.status.code(), Some(1));
    assert!(human.stdout.is_empty());
    assert!(stderr(&human).starts_with("error: generation selector must have"));
}

#[test]
fn install_publishes_without_selecting_and_a_second_install_reuses_it() {
    let fixture = Fixture::new();
    let current = fixture.current("a");
    let source = fixture.temp.path().join("source-b");

    write_variant_bundle(&source, "b");

    let source = source.to_str().unwrap();
    let installed = fixture.json("runtime.install", true, &["install", source]);
    let id = installed["data"]["generation"].as_str().unwrap().to_owned();

    assert_eq!(
        keys(&installed["data"]),
        BTreeSet::from(["disposition", "generation"])
    );
    assert_eq!(installed["data"]["disposition"], "published");
    assert_ne!(id, current);
    assert_eq!(id.len(), 64);
    assert_eq!(
        fixture.current_target(),
        Path::new("generations").join(&current)
    );
    assert!(fixture.generation_path(&id).is_dir());

    let again = fixture.json("runtime.install", true, &["install", source]);

    assert_eq!(again["data"]["generation"], id.as_str());
    assert_eq!(again["data"]["disposition"], "reused");

    let text = fixture.run(&["install", source]);

    assert!(text.status.success());
    assert_eq!(stdout(&text), format!("already installed {id}\n"));
}

#[test]
fn install_into_a_new_store_creates_it_and_leaves_current_absent() {
    let fixture = Fixture::new();
    let source = fixture.temp.path().join("source-a");

    write_variant_bundle(&source, "a");

    let report = fixture.json(
        "runtime.install",
        true,
        &["install", source.to_str().unwrap()],
    );
    let id = report["data"]["generation"].as_str().unwrap();

    assert!(fixture.generation_path(id).is_dir());
    assert!(fs::symlink_metadata(fixture.store.join("current")).is_err());

    let listed = fixture.json("runtime.list", true, &["list"]);

    assert_eq!(listed["data"]["current"]["status"], "absent");
    assert_eq!(generation_ids(&listed), [id]);
}

#[test]
fn install_refuses_a_source_that_is_not_a_runtime() {
    let fixture = Fixture::new();
    let empty = fixture.temp.path().join("empty");

    fs::create_dir_all(&empty).unwrap();

    let report = fixture.json(
        "runtime.install",
        false,
        &["install", empty.to_str().unwrap()],
    );

    assert_eq!(report["error"]["code"], "runtime_invalid");

    let missing = fixture.json(
        "runtime.install",
        false,
        &[
            "install",
            fixture.temp.path().join("absent").to_str().unwrap(),
        ],
    );

    assert_eq!(missing["error"]["code"], "runtime_tree_invalid");

    let linked = fixture.temp.path().join("linked");

    write_variant_bundle(&linked, "z");
    std::os::unix::fs::symlink("prefix", linked.join("alias")).unwrap();

    let report = fixture.json(
        "runtime.install",
        false,
        &["install", linked.to_str().unwrap()],
    );

    assert_eq!(report["error"]["code"], "runtime_tree_invalid");

    let human = fixture.run(&["install", empty.to_str().unwrap()]);

    assert_eq!(human.status.code(), Some(1));
    assert!(human.stdout.is_empty());
    assert!(stderr(&human).starts_with("error: runtime generation validation failed"));
}

#[test]
fn use_switches_current_atomically_and_reports_the_previous_generation() {
    let fixture = Fixture::new();
    let first = fixture.current("a");
    let second = fixture.unselected("b");
    let switched = fixture.json("runtime.use", true, &["use", &second[..12]]);

    assert_eq!(
        keys(&switched["data"]),
        BTreeSet::from(["generation", "previous", "switched"])
    );
    assert_eq!(switched["data"]["generation"], second.as_str());
    assert_eq!(switched["data"]["switched"], true);
    assert_eq!(
        switched["data"]["previous"],
        serde_json::json!({"status": "selected", "generation": first})
    );
    assert_eq!(
        fixture.current_target(),
        Path::new("generations").join(&second)
    );

    let unchanged = fixture.json("runtime.use", true, &["use", &second]);

    assert_eq!(unchanged["data"]["switched"], false);

    let text = fixture.run(&["use", &first]);

    assert_eq!(
        stdout(&text),
        format!("current: {first}\nprevious: {second}\n")
    );

    let text = fixture.run(&["use", &first]);

    assert_eq!(stdout(&text), format!("already current: {first}\n"));

    let stop = AtomicBool::new(false);
    let observed = thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let current = fixture.store.join("current");
            let mut seen = BTreeSet::new();

            while !stop.load(Ordering::Relaxed) {
                // While a rename replaces the link, `readlink` on APFS can fail
                // with EINVAL. The link is never absent and never names anything
                // but one of the two generations.
                match fs::read_link(&current) {
                    Ok(target) => {
                        seen.insert(target);
                    }
                    Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
                    Err(error) => panic!("current was unreadable: {error}"),
                }
            }

            seen
        });

        for _ in 0..8 {
            fixture.run(&["use", &second]);
            fixture.run(&["use", &first]);
        }

        stop.store(true, Ordering::Relaxed);

        reader.join().unwrap()
    });

    let allowed = [&first, &second]
        .map(|id| Path::new("generations").join(id))
        .into_iter()
        .collect::<BTreeSet<_>>();

    assert!(!observed.is_empty());
    assert!(observed.is_subset(&allowed), "{observed:?}");
}

#[test]
fn use_refuses_a_generation_that_is_not_ready_and_repairs_a_damaged_current() {
    let fixture = Fixture::new();
    let unfrozen = "e".repeat(64);

    write_unfrozen_generation(&fixture, &unfrozen, "e");

    let refused = fixture.run(&["--json", "use", &unfrozen[..12]]);

    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        json_report(&refused, "runtime.use", false)["error"]["code"],
        "runtime_not_ready"
    );
    assert!(fs::symlink_metadata(fixture.store.join("current")).is_err());

    let sound = fixture.unselected("a");

    std::os::unix::fs::symlink(
        format!("generations/{}", "f".repeat(64)),
        fixture.store.join("current"),
    )
    .unwrap();

    let repaired = fixture.json("runtime.use", true, &["use", &sound]);

    assert_eq!(repaired["data"]["switched"], true);
    assert_eq!(repaired["data"]["previous"]["status"], "selected");
    assert_eq!(
        fixture.current_target(),
        Path::new("generations").join(&sound)
    );
}

#[test]
fn a_dry_run_changes_nothing_and_gc_keeps_only_the_current_generation() {
    let fixture = Fixture::new();
    let stale = fixture.unselected("a");
    let current = fixture.current("b");
    let before = store_snapshot(&fixture.store);

    let dry = fixture.json("runtime.gc", true, &["gc", "--dry-run"]);

    assert_eq!(
        keys(&dry["data"]),
        BTreeSet::from([
            "current",
            "dry_run",
            "kept",
            "leftovers",
            "pending_transactions",
            "retired"
        ])
    );
    assert_eq!(dry["data"]["dry_run"], true);
    assert_eq!(dry["data"]["retired"], serde_json::json!([stale]));
    assert_eq!(
        dry["data"]["kept"],
        serde_json::json!([{"generation": current, "reason": "current", "detail": null}])
    );
    assert_eq!(store_snapshot(&fixture.store), before);

    let dry_text = stdout(&fixture.run(&["gc", "--dry-run"]));

    assert!(dry_text.contains(&format!("would retire {stale}")));
    assert_eq!(store_snapshot(&fixture.store), before);

    let real = fixture.json("runtime.gc", true, &["gc"]);

    assert_eq!(real["data"]["dry_run"], false);
    assert_eq!(real["data"]["retired"], serde_json::json!([stale]));
    assert!(!fixture.generation_path(&stale).exists());
    assert!(fixture.generation_path(&current).is_dir());

    let text = fixture.run(&["gc"]);

    assert_eq!(stdout(&text), format!("kept {current} (current)\n"));

    let empty = Fixture::new();

    assert_eq!(stdout(&empty.run(&["gc"])), "nothing to collect\n");
}

#[test]
fn gc_skips_a_generation_a_live_lease_holds() {
    let fixture = Fixture::new();
    let leased = fixture.current("a");
    let other = fixture.unselected("b");
    let lease = open_store(&fixture.store).unwrap().acquire_lease().unwrap();

    assert_eq!(lease.generation().as_str(), leased);
    fixture.json("runtime.use", true, &["use", &other]);

    let held = fixture.json("runtime.gc", true, &["gc"]);

    assert_eq!(held["data"]["retired"], serde_json::json!([]));
    assert!(
        held["data"]["kept"].as_array().unwrap().contains(
            &serde_json::json!({"generation": leased, "reason": "leased", "detail": null})
        )
    );
    assert!(fixture.generation_path(&leased).is_dir());

    drop(lease);

    let released = fixture.json("runtime.gc", true, &["gc"]);

    assert_eq!(released["data"]["retired"], serde_json::json!([leased]));
    assert!(!fixture.generation_path(&leased).exists());
}

/// A child process that is killed and reaped when the test ends.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_running_serve_holds_its_generation_until_it_exits() {
    let fixture = Fixture::new();
    let served = fixture.current("a");
    let other = fixture.unselected("b");
    let app = fixture.temp.path().join("app");

    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "<?php echo 'ok';").unwrap();

    let mut child = ripht(fixture.temp.path())
        .args([
            "serve",
            "--log-format",
            "json",
            "--addr",
            "127.0.0.1:0",
            "--runtime-store",
        ])
        .arg(&fixture.store)
        .arg(&app)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut child = KillOnDrop(child);
    let (ready_tx, ready_rx) = mpsc::channel();

    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let ready = serde_json::from_str::<Value>(&line)
                .is_ok_and(|event| event["event"] == "server.ready");

            if ready {
                let _ = ready_tx.send(());
            }
        }
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("serve did not become ready");

    fixture.json("runtime.use", true, &["use", &other]);

    let held = fixture.json("runtime.gc", true, &["gc"]);

    assert_eq!(held["data"]["retired"], serde_json::json!([]));
    assert!(fixture.generation_path(&served).is_dir());

    let terminated = Command::new("kill")
        .args(["-TERM", &child.0.id().to_string()])
        .status()
        .unwrap();

    assert!(terminated.success());
    assert!(child.0.wait().unwrap().success());

    let released = fixture.json("runtime.gc", true, &["gc"]);

    assert_eq!(released["data"]["retired"], serde_json::json!([served]));
}

#[test]
fn gc_refuses_a_store_whose_current_is_unusable() {
    let fixture = Fixture::new();

    fixture.unselected("a");
    fs::write(fixture.store.join("current"), "not a link").unwrap();

    let output = fixture.run(&["--json", "gc"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        json_report(&output, "runtime.gc", false)["error"]["code"],
        "current_unusable"
    );
}

#[test]
fn build_stays_an_unrecognized_subcommand() {
    let fixture = Fixture::new();
    let output = fixture.run(&["build"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!stderr(&output).is_empty());
}

/// Every path under `root` with its mode, as the store's state.
fn store_snapshot(root: &Path) -> Vec<String> {
    let mut lines = Vec::new();

    snapshot_into(root, root, &mut lines);
    lines.sort();

    lines
}

fn snapshot_into(root: &Path, path: &Path, lines: &mut Vec<String>) {
    let metadata = fs::symlink_metadata(path).unwrap();
    let relative = path.strip_prefix(root).unwrap().display().to_string();

    if metadata.file_type().is_symlink() {
        lines.push(format!(
            "{relative} -> {}",
            fs::read_link(path).unwrap().display()
        ));

        return;
    }

    lines.push(format!(
        "{relative} {:o}",
        metadata.permissions().mode() & 0o7777
    ));

    if metadata.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            snapshot_into(root, &entry.unwrap().path(), lines);
        }
    }
}
