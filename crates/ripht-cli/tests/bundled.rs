#![cfg(all(
    feature = "test-support",
    any(target_os = "macos", target_os = "linux")
))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ripht::execution::PHP_VERSION;

mod support;

use support::{TempDirectory, json_report, tempdir, write_bundle, write_bundle_with_worker_binary};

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
