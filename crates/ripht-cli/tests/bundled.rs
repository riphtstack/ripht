#![cfg(all(
    feature = "test-support",
    any(target_os = "macos", target_os = "linux")
))]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ripht::execution::PHP_VERSION;
use ripht::{
    advanced::build::BuildStore,
    build::{BuildId, BuildName},
};

mod support;

use support::{
    TempDirectory, json_report, stage_under_schema, tempdir, write_bundle,
    write_bundle_with_worker_binary,
};

struct Release {
    root: TempDirectory,
    launcher: PathBuf,
    home: PathBuf,
}

impl Release {
    fn new(worker_matches: bool) -> Self {
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let home = root.path().join("home");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&home).unwrap();
        let launcher = bin.join("ripht");
        fs::copy(env!("CARGO_BIN_EXE_ripht"), &launcher).unwrap();
        let runtime = root.path().join("runtime");
        if worker_matches {
            write_bundle_with_worker_binary(&runtime, &launcher, PHP_VERSION);
        } else {
            write_bundle(&runtime);
        }
        std::os::unix::fs::symlink("ripht", bin.join("php")).unwrap();
        Self {
            root,
            launcher,
            home,
        }
    }

    fn run_as(&self, executable: &Path, args: &[&str]) -> Output {
        Command::new(executable)
            .current_dir(self.root.path())
            .env("HOME", &self.home)
            .env_remove("RIPHT_HOME")
            .env_remove("RIPHT_PHP_BUILD")
            .env_remove("RIPHT_RUNTIME_STORE")
            .args(args)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_as(&self.launcher, args)
    }

    /// Installs a build of this release's PHP as an older Ripht staged it, names
    /// it `name`, and makes it the default.
    fn install_older_default(&self, name: &str) -> BuildId {
        self.install_default_under_schema(name, 5)
    }

    fn install_default_under_schema(&self, name: &str, schema: u32) -> BuildId {
        let staged = self.root.path().join(format!("schema-{schema}"));
        write_bundle_with_worker_binary(&staged, &self.launcher, PHP_VERSION);
        stage_under_schema(&staged, schema);
        let store = self.store();
        let id = store.install(&staged, None).unwrap().build_id;
        let name = BuildName::parse(name).unwrap();
        store.name_build(&name, &id).unwrap();
        store.select_named(&name, &id).unwrap();
        id
    }

    fn store(&self) -> AnyStore {
        BuildStore::open(
            self.home.join(".ripht/builds"),
            accept_any as fn(&Path) -> _,
        )
        .unwrap()
    }
}

type AnyStore = BuildStore<fn(&Path) -> Result<(), std::io::Error>>;

fn accept_any(_: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

#[test]
fn setup_replaces_an_older_default_of_the_same_php_and_moves_it() {
    let release = Release::new(true);
    let older = release.install_older_default(PHP_VERSION);
    let source = release.root.path().to_str().unwrap();

    let setup = json_report(
        &release.run(&["setup", "--from", source, "--json"]),
        "setup",
        true,
    );

    assert_eq!(setup["data"]["replaced"], true);
    let default = release.store().default_build().unwrap().unwrap();
    assert_eq!(default.name.as_str(), PHP_VERSION);
    assert_ne!(default.build_id, older);
    let php = release.home.join(".ripht/bin/php");
    assert!(
        String::from_utf8_lossy(&release.run_as(&php, &["-v"]).stdout)
            .starts_with(&format!("PHP {PHP_VERSION}"))
    );
}

#[test]
fn an_older_default_is_refused_with_the_command_that_replaces_it() {
    let release = Release::new(true);
    release.install_older_default("legacy");
    let branch = ripht::advanced::build::PhpRelease::parse(PHP_VERSION)
        .unwrap()
        .branch();

    let refused = release.run(&["run", "-r", "echo 'ran';"]);

    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty(), "{stderr}");
    assert!(stderr.contains("was made by an older Ripht"), "{stderr}");
    assert!(
        stderr.contains(&format!("ripht use {branch} --global")),
        "{stderr}"
    );
}

#[test]
fn an_older_build_under_another_name_is_refused_with_the_command_for_its_php() {
    let release = Release::new(true);
    release.install_older_default("legacy");
    let branch = ripht::advanced::build::PhpRelease::parse(PHP_VERSION)
        .unwrap()
        .branch();

    let listed = release.run(&["builds"]);
    let selected = release.run(&["use", "legacy", "--global", "--json"]);

    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains(&format!("'ripht use {branch}'")),
        "{listed}"
    );
    let report = json_report(&selected, "use", false);
    assert_eq!(report["error"]["code"], "runtime_built_by_older_ripht");
    assert_eq!(
        report["error"]["next"],
        serde_json::json!(["ripht", "use", branch, "--global"])
    );
}

#[test]
fn a_default_made_by_a_newer_ripht_is_refused_without_a_replacement() {
    let release = Release::new(true);
    release.install_default_under_schema(PHP_VERSION, 99);

    let refused = release.run(&["run", "-r", "echo 'ran';"]);

    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty(), "{stderr}");
    assert!(stderr.contains("was made by a newer Ripht"), "{stderr}");
    assert!(stderr.contains("next: ripht builds"), "{stderr}");
}

#[test]
fn use_replaces_an_older_build_without_a_download() {
    let release = Release::new(true);
    let older = release.install_older_default(PHP_VERSION);
    fs::write(
        release.home.join(".ripht/config.toml"),
        "[release]\nbase_url = 'invalid'\n",
    )
    .unwrap();
    let listed = json_report(&release.run(&["builds", "--json"]), "builds", true);
    assert_eq!(listed["data"]["builds"][0]["made_by_older_ripht"], true);

    let output = release.run(&["use", PHP_VERSION, "--global", "--json"]);

    assert_eq!(
        json_report(&output, "use", true)["data"]["default"],
        PHP_VERSION
    );
    let default = release.store().default_build().unwrap().unwrap();
    assert_ne!(default.build_id, older);
    assert!(!release.home.join(".ripht/cache").exists());
}

#[test]
fn setup_installs_the_release_and_reuses_its_launcher() {
    let release = Release::new(true);
    let source = release.root.path().to_str().unwrap();
    let setup = ["setup", "--from", source, "--json"];
    let first = json_report(&release.run(&setup), "setup", true);
    assert_eq!(first["data"]["managed_php"], true);
    assert_eq!(first["data"]["selected"], true);
    let bin = release.home.join(".ripht/bin");
    let launcher = bin.join("ripht");
    let php = bin.join("php");
    let inode = fs::metadata(&launcher).unwrap().ino();
    assert_eq!(fs::read_link(&php).unwrap(), Path::new("ripht"));
    assert!(
        String::from_utf8_lossy(&release.run_as(&php, &["-v"]).stdout)
            .starts_with(&format!("PHP {PHP_VERSION}"))
    );
    let again = json_report(&release.run(&setup), "setup", true);
    assert_eq!(again["data"]["selected"], false);
    assert_eq!(fs::metadata(&launcher).unwrap().ino(), inode);
}

#[test]
fn setup_reinstalls_a_named_build_whose_files_are_gone() {
    let release = Release::new(true);
    let setup = [
        "setup",
        "--from",
        release.root.path().to_str().unwrap(),
        "--json",
    ];
    json_report(&release.run(&setup), "setup", true);
    let store = release.store();
    let lost = store.default_build().unwrap().unwrap().build_id;
    let files = store.generation_path(&lost);
    let writable = Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(&files)
        .status()
        .unwrap();
    assert!(writable.success());
    fs::remove_dir_all(&files).unwrap();

    let again = json_report(&release.run(&setup), "setup", true);

    assert_eq!(again["data"]["replaced"], true, "{again}");
    let php = release.home.join(".ripht/bin/php");
    assert!(
        String::from_utf8_lossy(&release.run_as(&php, &["-v"]).stdout)
            .starts_with(&format!("PHP {PHP_VERSION}"))
    );
}

#[test]
fn setup_keeps_the_selected_build_and_an_unmanaged_php_command() {
    let release = Release::new(true);
    assert!(release.run(&["ext", "list"]).status.success());
    let home = release.home.join(".ripht");
    let store =
        BuildStore::open(home.join("builds"), |_: &Path| Ok::<(), std::io::Error>(())).unwrap();
    let current = store.default_build().unwrap().unwrap();
    let name = BuildName::parse("project-php").unwrap();
    store.name_build(&name, &current.build_id).unwrap();
    store.select_named(&name, &current.build_id).unwrap();

    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let php = bin.join("php");
    fs::write(&php, b"unmanaged PHP").unwrap();
    let args = [
        "setup",
        "--from",
        release.root.path().to_str().unwrap(),
        "--json",
    ];
    let setup = json_report(&release.run(&args), "setup", true);
    assert_eq!(setup["data"]["managed_php"], false);
    assert_eq!(setup["data"]["selected"], false);
    assert_eq!(fs::read(&php).unwrap(), b"unmanaged PHP");
    assert_eq!(store.default_build().unwrap().unwrap().name, name);
    assert!(bin.join("ripht").is_file());
}

#[test]
fn bundled_php_stays_read_only_until_a_managed_build_is_needed() {
    let release = Release::new(true);
    fs::set_permissions(&release.home, fs::Permissions::from_mode(0o500)).unwrap();
    let inline = release.run(&["run", "-n", "-r", "echo PHP_VERSION;"]);
    let php = release.launcher.with_file_name("php");
    let version = release.run_as(&php, &["-v"]);
    fs::set_permissions(&release.home, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(inline.status.success());
    assert_eq!(inline.stdout, PHP_VERSION.as_bytes());
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with(&format!("PHP {PHP_VERSION}")));
    assert!(!release.home.join(".ripht").exists());

    let first = release.run(&["ext", "list"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let notices = String::from_utf8_lossy(&first.stderr);
    let lines = notices.lines().collect::<Vec<_>>();
    assert_eq!(
        lines,
        [
            format!("Setting up PHP {PHP_VERSION} that came with Ripht (one time)…"),
            format!(
                "Using PHP {PHP_VERSION} (came with Ripht) as your default. Change it with `ripht use`."
            ),
        ]
    );
    let selected = json_report(&release.run(&["use", "--json"]), "use", true);
    assert_eq!(selected["data"]["default"], PHP_VERSION);
    assert_eq!(selected["data"]["source"], "global");
    json_report(&release.run(&["ext", "list", "--json"]), "ext.list", true);
}

#[test]
fn first_use_refuses_a_php_build_for_a_different_launcher() {
    let release = Release::new(false);
    let failed = release.run(&["ext", "list", "--json"]);
    let report = json_report(&failed, "ext.list", false);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("different executable")
    );
    assert!(!release.home.join(".ripht").exists());
}

#[test]
fn use_installs_the_matching_bundled_version_without_a_download() {
    let release = Release::new(true);
    let home = release.home.join(".ripht");
    fs::create_dir(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        "[release]\nbase_url = 'invalid'\n",
    )
    .unwrap();
    let output = release.run(&["use", PHP_VERSION, "--global", "--json"]);
    assert_eq!(
        json_report(&output, "use", true)["data"]["default"],
        PHP_VERSION
    );
    assert!(!home.join("cache").exists());
}
