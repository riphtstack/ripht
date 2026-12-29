#![cfg(all(
    feature = "test-support",
    any(target_os = "macos", target_os = "linux")
))]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use object::{Object, ObjectSection};
use ripht::execution::PHP_VERSION;
use ripht::{
    advanced::build::{BuildStore, PhpRelease},
    build::{BuildId, BuildName},
};

mod support;

use support::{
    TempDirectory, WAITING, finish_after_waiting, json_report, stage_under_schema, tempdir,
    write_bundle, write_bundle_with_worker_binary,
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
        let home = root.path().canonicalize().unwrap().join("home");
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

    fn command(&self, executable: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(executable);
        command
            .current_dir(self.root.path())
            .env("HOME", &self.home)
            .env_remove("RIPHT_HOME")
            .env_remove("RIPHT_PHP_BUILD")
            .env_remove("RIPHT_BUILD_STORE")
            .args(args);
        command
    }

    fn run_as(&self, executable: &Path, args: &[&str]) -> Output {
        self.command(executable, args).output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_as(&self.launcher, args)
    }

    /// Installs a build of this release's PHP that an older Ripht made, names
    /// it `name`, and makes it the default.
    fn install_older_default(&self, name: &str) -> BuildId {
        self.install_default(name, &self.older_build(Older::Unmarked))
    }

    /// A build of this release's PHP that `older` tells from one of this Ripht.
    fn older_build(&self, older: Older) -> PathBuf {
        let staged = self.root.path().join("older");
        let worker = match older {
            Older::LinkPlan => self.launcher.clone(),
            Older::Unmarked => env!("CARGO_BIN_EXE_ripht-cli-test-worker").into(),
            Older::Version => {
                let worker = self.root.path().join("older-ripht");
                fs::write(&worker, with_version_digits(&self.launcher, b'0')).unwrap();
                worker
            }
        };
        write_bundle_with_worker_binary(&staged, &worker, PHP_VERSION);
        if let Older::LinkPlan = older {
            stage_under_schema(&staged, 5);
        }
        staged
    }

    fn install_default(&self, name: &str, staged: &Path) -> BuildId {
        let store = self.store();
        let id = install_named(&store, name, staged);
        store
            .select_named(&BuildName::parse(name).unwrap(), &id)
            .unwrap();
        id
    }

    fn store(&self) -> AnyStore {
        self.store_at(&self.home.join(".ripht/builds"))
    }

    fn store_at(&self, root: &Path) -> AnyStore {
        BuildStore::open(root, accept_any as fn(&Path) -> _).unwrap()
    }

    /// Runs `ripht` with `arguments`, which fails, then the command it names,
    /// then the first one again. Returns the error.
    #[track_caller]
    fn follow_the_hint(
        &self,
        arguments: &[&str],
        variables: &[(&str, &str)],
        hint: &str,
    ) -> String {
        let run = || {
            self.command(&self.launcher, arguments)
                .envs(variables.iter().copied())
                .output()
                .unwrap()
        };

        let refused = run();
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(!refused.status.success(), "{arguments:?}");
        let (error, next) = stderr
            .split_once("\n  next: ")
            .unwrap_or_else(|| panic!("{arguments:?} names no command: {stderr}"));
        assert_eq!(next, format!("{hint}\n"), "{arguments:?}");

        self.run_in_shell(next);

        let again = run();
        assert!(
            again.status.success(),
            "{arguments:?} after {hint}: {}",
            String::from_utf8_lossy(&again.stderr)
        );
        error.to_owned()
    }

    #[track_caller]
    fn run_in_shell(&self, command: &str) {
        let bin = self.launcher.parent().unwrap();
        let output = self
            .command(Path::new("/bin/sh"), &["-c", command])
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn install_named(store: &AnyStore, name: &str, staged: &Path) -> BuildId {
    let id = store.install(staged).unwrap().build_id;
    store
        .name_build(&BuildName::parse(name).unwrap(), &id)
        .unwrap();
    id
}

/// How a build shows that an older Ripht made it.
#[derive(Clone, Copy, Debug)]
enum Older {
    /// Its link plan has an older schema.
    LinkPlan,
    /// Its executable holds no Ripht version.
    Unmarked,
    /// Its executable holds a lower Ripht version.
    Version,
}

/// `ripht`'s bytes with every digit of the version it holds set to `digit`.
fn with_version_digits(ripht: &Path, digit: u8) -> Vec<u8> {
    let mut bytes = fs::read(ripht).unwrap();
    let (start, size) = object::File::parse(&*bytes)
        .unwrap()
        .section_by_name(".ripht")
        .and_then(|section| section.file_range())
        .expect("ripht holds its version");
    let version = &mut bytes[start as usize..(start + size) as usize];
    assert_eq!(version, env!("CARGO_PKG_VERSION").as_bytes());
    for byte in version.iter_mut().filter(|byte| byte.is_ascii_digit()) {
        *byte = digit;
    }
    bytes
}

fn set_writable(build: &Path, writable: bool) {
    let mode = if writable { "u+w" } else { "a-w" };
    let status = Command::new("chmod").args(["-R", mode]).arg(build).status();
    assert!(status.unwrap().success());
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
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    for older in [Older::LinkPlan, Older::Unmarked, Older::Version] {
        let release = Release::new(true);
        release.install_default("custom", &release.older_build(older));

        let refused = release.run(&["run", "-r", "echo 'ran';"]);

        assert_eq!(refused.status.code(), Some(1), "{older:?}");
        assert_eq!(String::from_utf8_lossy(&refused.stdout), "", "{older:?}");
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            format!(
                "error: PHP {PHP_VERSION} was made by an older Ripht.\n  next: ripht use {branch} --global\n"
            ),
            "{older:?}"
        );
    }
}

#[test]
fn the_command_a_refusal_names_lets_the_refused_command_run() {
    let release = Release::new(true);
    let root = release.root.path().canonicalize().unwrap();
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    let run = ["run", "-r", "echo PHP_VERSION;"];
    let older = release.older_build(Older::Unmarked);
    install_named(&release.store(), "custom", &older);
    let pin = |file: &str, build: &str| {
        let file = root.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, format!("[php]\nbuild = \"{build}\"\n")).unwrap();
    };

    // The project file that `ripht` finds here, and one that only its option names.
    pin("ripht.toml", "custom");
    release.follow_the_hint(&run, &[], &format!("ripht use {branch}"));
    pin("other settings.toml", "custom");
    let other = root.join("other settings.toml");
    release.follow_the_hint(
        &[&["run", "--config", "other settings.toml"], &run[1..]].concat(),
        &[],
        &format!("ripht use {branch} --config '{}'", other.display()),
    );

    // An application in another directory.
    pin("app/ripht.toml", "custom");
    fs::create_dir(root.join("app/public")).unwrap();
    fs::write(root.join("app/public/index.php"), "ok").unwrap();
    release.follow_the_hint(
        &["doctor", "app"],
        &[],
        &format!(
            "ripht use {branch} --config {}",
            root.join("app/ripht.toml").display()
        ),
    );
}

#[test]
fn a_refusal_names_the_build_store_of_the_refused_command() {
    let release = Release::new(true);
    let root = release.root.path().canonicalize().unwrap();
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    let older = release.older_build(Older::Unmarked);
    let list = ["ext", "list", "--build-store", "other store"];
    let path = root.join("other store");
    let store = release.store_at(&path);
    let id = install_named(&store, "custom", &older);

    store
        .select_named(&BuildName::parse("custom").unwrap(), &id)
        .unwrap();
    release.follow_the_hint(
        &list,
        &[],
        &format!(
            "env 'RIPHT_BUILD_STORE={}' ripht use {branch} --global",
            path.display()
        ),
    );

    fs::write(root.join("ripht.toml"), "[php]\nbuild = \"custom\"\n").unwrap();
    release.follow_the_hint(
        &list,
        &[],
        &format!("ripht use {branch} --build-store '{}'", path.display()),
    );
}

#[test]
fn a_build_that_is_not_installed_names_where_it_was_asked_for_and_the_store() {
    let release = Release::new(true);
    let root = release.root.path().canonicalize().unwrap();
    let file = root.join("ripht.toml");
    let store = release.home.join(".ripht/builds");
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    let run = ["run", "-r", "echo PHP_VERSION;"];
    let missing = |name: &str, origin: &str| {
        format!(
            "error: PHP build '{name}' from {origin} is not installed in '{}'.",
            store.display()
        )
    };

    // This Ripht has the first version itself, and another patch of the second one's branch.
    let first_patch = format!("{branch}.0");
    for (pin, php) in [
        (PHP_VERSION, PHP_VERSION),
        (&first_patch, &branch),
        ("cedar", &branch),
    ] {
        fs::write(&file, format!("[php]\nbuild = \"{pin}\"\n")).unwrap();
        let refused = release.follow_the_hint(&run, &[], &format!("ripht use {php}"));
        let origin = format!("'{}'", file.display());
        assert_eq!(refused, missing(pin, &origin));
    }
    for name in ["8.2", "cedar"] {
        let refused = release
            .command(&release.launcher, &run)
            .env("RIPHT_PHP_BUILD", name)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(refused.stderr).unwrap(),
            format!(
                "{} Unset RIPHT_PHP_BUILD or set it to another PHP build.\n",
                missing(name, "RIPHT_PHP_BUILD")
            )
        );
    }
}

#[test]
fn a_branch_in_the_environment_names_the_command_that_installs_it() {
    let release = Release::new(true);
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    let variable = [("RIPHT_PHP_BUILD", branch.as_str())];

    release.follow_the_hint(
        &["run", "-r", "echo PHP_VERSION;"],
        &variable,
        &format!("ripht use {branch}"),
    );
}

/// The build store holds only a `current` build, so nothing reads who made it
/// before its worker starts.
#[test]
fn a_worker_of_an_older_ripht_that_does_not_start_is_named_as_one() {
    let release = Release::new(true);
    let store = release.home.join("other");
    support::install_current_build(&store, |build| {
        let worker = Path::new(env!("CARGO_BIN_EXE_ripht-cli-test-worker"));
        write_bundle_with_worker_binary(build, worker, PHP_VERSION);
    });
    fs::create_dir(release.root.path().join("public")).unwrap();
    fs::write(release.root.path().join("public/index.php"), "ok").unwrap();
    let store = store.to_str().unwrap();
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    let hint = format!("env RIPHT_BUILD_STORE={store} ripht use {branch} --global");
    let reason = format!("PHP {PHP_VERSION} was made by an older Ripht.");

    let serve = release.run(&["serve", "--build-store", store, "--address", "127.0.0.1:0"]);
    assert!(!serve.status.success());
    let log = String::from_utf8(serve.stderr).unwrap();
    assert!(log.contains(&reason) && log.contains(&hint), "{log}");

    let refused = release.follow_the_hint(&["doctor", "--build-store", store], &[], &hint);
    assert!(refused.contains(&reason), "{refused}");
}

#[test]
fn use_replaces_a_damaged_build_of_this_release() {
    type Damage = fn(&Path);
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    let run = &["run", "-r", "echo 'ran';"][..];
    let release = Release::new(true);
    let runtime = release.root.path().join("runtime");
    let id = release.install_default(PHP_VERSION, &runtime);
    let build = release.store().build_path(&id);
    let damages: [(&[&str], Damage); 4] = [
        (run, |build| fs::remove_dir_all(build).unwrap()),
        (run, |build| fs::write(build.join("worker"), "").unwrap()),
        (run, |build| {
            fs::write(build.join("ripht-runtime.json"), "{").unwrap();
        }),
        // PHP runs without its link plan, and `ripht ext` checks the whole build.
        (&["ext", "list"], |build| {
            fs::remove_file(build.join("prefix/lib/ripht-link-plan.json")).unwrap();
        }),
    ];

    for (arguments, damage) in damages {
        set_writable(&build, true);
        damage(&build);
        if build.exists() {
            set_writable(&build, false);
        }

        let hint = format!("ripht use {branch} --global");
        let refused = release.follow_the_hint(arguments, &[], &hint);
        let start = format!("error: PHP build '{PHP_VERSION}' is damaged. ");
        assert!(refused.starts_with(&start), "{refused}");
    }

    // The damaged copies are gone once nothing uses them.
    assert!(release.run(&["clean"]).status.success());
    let kept = fs::read_dir(build.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(kept, [build]);
}

#[test]
fn use_keeps_a_damaged_build_that_somebody_made() {
    let release = Release::new(true);
    let own = release.root.path().join("own");
    let worker = release.root.path().join("own-ripht");
    let mut bytes = fs::read(&release.launcher).unwrap();
    bytes.push(0);
    fs::write(&worker, bytes).unwrap();
    write_bundle_with_worker_binary(&own, &worker, PHP_VERSION);
    let id = release.install_default(PHP_VERSION, &own);
    install_named(&release.store(), "own", &own);
    let build = release.store().build_path(&id);
    set_writable(&build, true);
    fs::remove_file(build.join("worker")).unwrap();
    set_writable(&build, false);

    for name in [PHP_VERSION, "own"] {
        let refused = release.run(&["use", name]);
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(!refused.status.success());
        assert!(
            stderr.starts_with(&format!("error: PHP build '{name}' is damaged. ")),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!(
                " Remove it with `ripht remove {name}` and build it again."
            )),
            "{stderr}"
        );
    }
    assert!(build.join("ripht-runtime.json").exists());
}

#[test]
fn use_with_a_build_store_says_what_other_commands_need() {
    let release = Release::new(true);
    let root = release.root.path().canonicalize().unwrap();
    let file = root.join("ripht.toml");
    let store = root.join("other store");
    fs::write(&file, "").unwrap();
    fs::create_dir(root.join("public")).unwrap();
    fs::write(root.join("public/index.php"), "ok").unwrap();

    let selected = release.run(&["use", PHP_VERSION, "--build-store", "other store"]);

    assert_eq!(
        String::from_utf8(selected.stdout).unwrap(),
        format!(
            "PHP {PHP_VERSION} (from {})\nDefault: not set\n\
             Commands without --build-store look in '{}'. \
             Repeat `--build-store '{store}'`, or set `'RIPHT_BUILD_STORE={store}'`, which `ripht run` needs.\n",
            file.display(),
            release.home.join(".ripht/builds").display(),
            store = store.display()
        )
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        format!("[php]\nbuild = \"{PHP_VERSION}\"\n")
    );
    let run = ["run", "-r", "echo PHP_VERSION;"];
    let ran = release
        .command(&release.launcher, &run)
        .env("RIPHT_BUILD_STORE", &store)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(ran.stdout).unwrap(), PHP_VERSION);
    let missed = release.run(&run);
    assert!(
        String::from_utf8(missed.stderr)
            .unwrap()
            .contains("is not installed in")
    );

    let checked = release.run(&["doctor", "--build-store", "other store", "--json"]);
    let report = json_report(&checked, "doctor", true);
    let builds = &report["data"]["builds"];
    assert_eq!(
        builds["run"]["source"],
        format!(
            "from {}, with RIPHT_BUILD_STORE={}",
            file.display(),
            store.display()
        ),
        "{report}"
    );
    assert_eq!(builds["run"]["build_id"], builds["serve"]["build_id"]);
}

#[test]
fn every_command_reports_an_older_build_the_same_way() {
    let release = Release::new(true);
    release.install_older_default("custom");
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    let older = release.root.path().join("older");
    let older = older.to_str().unwrap();

    for (arguments, command, replaced) in [
        (&["use", "--json"][..], "use", true),
        (&["use", "custom", "--global", "--json"], "use", false),
        (&["use", "custom", "--json"], "use", false),
        (&["add", older, "--json"], "add", false),
        (&["doctor", "--json"], "doctor", true),
        (&["ext", "list", "--json"], "ext.list", true),
    ] {
        let report = json_report(&release.run(arguments), command, false);

        let error = &report["error"];
        let mut message = format!("PHP {PHP_VERSION} was made by an older Ripht.");
        let mut next = serde_json::json!(["ripht", "use", branch, "--global"]);
        if !replaced {
            message.push_str(" Build it again with this Ripht.");
            next = serde_json::Value::Null;
        }
        assert_eq!(error["code"], "build_from_older_ripht", "{arguments:?}");
        assert_eq!(error["message"], message, "{arguments:?}");
        assert_eq!(error["next"], next, "{arguments:?}");
    }
}

#[test]
fn the_build_list_names_the_commands_that_remove_every_older_build() {
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    for (name, pin, notes) in [
        (
            "custom",
            None,
            format!(
                "Replace custom with `ripht use {branch} --global && ripht remove custom`.\n\
                 Remove spare with `ripht remove spare`.\n"
            ),
        ),
        (
            "custom",
            Some("custom"),
            format!(
                "Replace custom with `ripht use {branch} && ripht use {branch} --global && ripht remove custom`.\n\
                 Remove spare with `ripht remove spare`.\n"
            ),
        ),
        (
            PHP_VERSION,
            None,
            format!(
                "Replace {PHP_VERSION} with `ripht use {branch} --global`.\n\
                 Remove spare with `ripht remove spare`.\n"
            ),
        ),
    ] {
        let release = Release::new(true);
        let older = release.older_build(Older::Unmarked);
        release.install_default(name, &older);
        install_named(&release.store(), "spare", &older);
        if let Some(pin) = pin {
            let file = release.root.path().join("ripht.toml");
            fs::write(file, format!("[php]\nbuild = \"{pin}\"\n")).unwrap();
        }

        let listed = String::from_utf8(release.run(&["builds"]).stdout).unwrap();
        assert_eq!(
            listed,
            format!(
                "{name} (default, made by an older Ripht)\nspare (made by an older Ripht)\n{notes}"
            )
        );
        for command in listed.split('`').skip(1).step_by(2) {
            release.run_in_shell(command);
        }

        let listed = String::from_utf8(release.run(&["builds"]).stdout).unwrap();
        assert_eq!(listed, format!("{PHP_VERSION} (default)\n"));
    }
}

#[test]
fn a_build_made_by_a_newer_ripht_asks_for_an_update() {
    for newer in ["link plan", "version"] {
        let release = Release::new(true);
        let staged = release.root.path().join("newer");
        if newer == "version" {
            let worker = release.root.path().join("newer-ripht");
            fs::write(&worker, with_version_digits(&release.launcher, b'9')).unwrap();
            write_bundle_with_worker_binary(&staged, &worker, PHP_VERSION);
        } else {
            write_bundle_with_worker_binary(&staged, &release.launcher, PHP_VERSION);
            stage_under_schema(&staged, 99);
        }
        release.install_default(PHP_VERSION, &staged);
        let message =
            format!("PHP {PHP_VERSION} was made by a newer Ripht. Update Ripht to use it.");

        let refused = release.run(&["run", "-r", "echo 'ran';"]);
        assert!(!refused.status.success(), "{newer}");
        assert!(refused.stdout.is_empty(), "{newer}");
        assert_eq!(
            String::from_utf8(refused.stderr).unwrap(),
            format!("error: {message}\n"),
            "{newer}"
        );
        for (arguments, command) in [
            (&["use", PHP_VERSION, "--json"][..], "use"),
            (&["add", staged.to_str().unwrap(), "--json"], "add"),
            (&["ext", "list", "--json"], "ext.list"),
        ] {
            let error = &json_report(&release.run(arguments), command, false)["error"];
            assert_eq!(
                error["code"], "build_from_newer_ripht",
                "{newer} {arguments:?}"
            );
            assert_eq!(error["message"], message, "{newer} {arguments:?}");
            assert_eq!(
                error["next"],
                serde_json::Value::Null,
                "{newer} {arguments:?}"
            );
        }
        assert_eq!(
            String::from_utf8(release.run(&["builds"]).stdout).unwrap(),
            format!("{PHP_VERSION} (default, made by a newer Ripht)\n"),
            "{newer}"
        );
        let listed = json_report(&release.run(&["builds", "--json"]), "builds", true);
        assert_eq!(listed["data"]["builds"][0]["made_by_newer_ripht"], true);
    }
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

/// A container image often runs with a read-only file system.
#[cfg(feature = "composer")]
#[test]
fn a_read_only_home_is_enough_once_setup_has_run() {
    let release = Release::new(true);
    let source = release.root.path().to_str().unwrap();
    json_report(
        &release.run(&["setup", "--from", source, "--json"]),
        "setup",
        true,
    );
    let app = release.root.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"), "ready").unwrap();
    fs::write(app.join("composer.json"), "{}").unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let requirements = release.root.path().join("requirements.json");
    fs::write(&requirements, "[]").unwrap();
    let home = release.home.join(".ripht");

    set_writable(&home, false);
    let output = release
        .command(&home.join("bin/ripht"), &["doctor", "--json"])
        .current_dir(&app)
        .env("RIPHT_TEST_PHP_ARGS", "/dev/null")
        .env("RIPHT_TEST_COMPOSER_OUTPUT", &requirements)
        .output();
    let versions = [None, Some("builtin")].map(|build| {
        release
            .command(&home.join("bin/ripht"), &["composer", "--version"])
            .envs(build.map(|build| ("RIPHT_PHP_BUILD", build)))
            .env("COMPOSER_HOME", release.root.path().join("composer-home"))
            .env("COMPOSER_ALLOW_SUPERUSER", "1")
            .output()
    });
    set_writable(&home, true);

    let report = json_report(&output.unwrap(), "doctor", true);
    assert_eq!(report["data"]["composer"]["status"], "passed");
    assert_eq!(report["data"]["application_probe"]["status"], 200);
    for output in versions {
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(
            output.stdout.starts_with(b"Composer version "),
            "{output:?}"
        );
    }
}

#[test]
fn a_build_that_a_read_only_home_cannot_set_up_names_the_directory_and_the_reason() {
    let release = Release::new(true);
    release.install_default("own", &release.root.path().join("runtime"));
    let home = release.home.join(".ripht");

    set_writable(&home, false);
    let refused = release.run(&["run", "-r", "echo 'ready';"]);
    set_writable(&home, true);

    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        format!(
            "error: Ripht could not set up the php command for this build at '{}'.\n  [os] \
             Permission denied (os error 13)\n",
            home.join("builds/php").display()
        )
    );
}

/// The running `ripht` could not use the build it installed, and the release's
/// own `ripht` can.
#[test]
fn setup_refuses_the_release_of_another_ripht_and_names_the_command_that_installs_it() {
    for (digit, age) in [(b'0', "an older"), (b'9', "a newer")] {
        let release = Release::new(true);
        let other = release.root.path().join("other release");
        let launcher = other.join("bin/ripht");
        fs::create_dir_all(other.join("bin")).unwrap();
        fs::copy(&release.launcher, &launcher).unwrap();
        fs::write(&launcher, with_version_digits(&release.launcher, digit)).unwrap();
        // macOS starts no program that differs from what was signed.
        if cfg!(target_os = "macos") {
            let sign = ["--force", "--sign", "-"];
            let signed = Command::new("/usr/bin/codesign")
                .args(sign)
                .arg(&launcher)
                .output();
            assert!(signed.unwrap().status.success());
        }
        write_bundle_with_worker_binary(&other.join("runtime"), &launcher, PHP_VERSION);
        let setup = ["setup", "--from", "other release", "--bin", "bin"];
        let expected = format!(
            "error: 'other release' holds the release of {age} Ripht, and Ripht {0} installs only v{0}.",
            env!("CARGO_PKG_VERSION")
        );

        let hint = "'other release/bin/ripht' setup --from 'other release' --bin bin";
        assert_eq!(release.follow_the_hint(&setup, &[], hint), expected);
        let installed = fs::read(&release.launcher).unwrap();
        assert_eq!(installed, fs::read(&launcher).unwrap());
    }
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
    let files = store.build_path(&lost);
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
fn setup_names_a_php_link_whose_target_is_gone() {
    let release = Release::new(true);
    let bin = release.root.path().join("commands");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink("moved-ripht", bin.join("php")).unwrap();
    let args = [
        "setup",
        "--from",
        release.root.path().to_str().unwrap(),
        "--bin",
        bin.to_str().unwrap(),
    ];

    let setup = release.run(&args);

    assert!(setup.status.success());
    let stdout = String::from_utf8_lossy(&setup.stdout);
    assert!(
        stdout.contains("commands/php' links to 'moved-ripht', which does not exist. Delete that link and run this command again"),
        "{stdout}"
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
fn a_first_use_says_that_it_waits_for_another_command() {
    let release = Release::new(true);
    let other = release.root.path().join("other");
    write_bundle(&other);
    let store = release.store();
    store
        .install_named(&other, &BuildName::parse("cedar").unwrap())
        .unwrap();
    let mut first = release.command(&release.launcher, &["ext", "list"]);
    let (status, stderr) = finish_after_waiting(&mut first, store.root());

    assert!(status.success(), "{status}: {stderr}");
    assert_eq!(stderr.matches(WAITING).count(), 1, "{stderr}");
    assert_eq!(
        store.default_build().unwrap().unwrap().name.as_str(),
        PHP_VERSION
    );
}

#[test]
fn a_first_use_that_cannot_install_php_says_why() {
    let release = Release::new(true);
    let builds = release.home.canonicalize().unwrap().join(".ripht/builds");
    fs::create_dir_all(&builds).unwrap();
    fs::write(builds.join("names.toml"), "'8.5.14' = 3\n").unwrap();

    let failed = json_report(&release.run(&["ext", "list", "--json"]), "ext.list", false);

    assert_eq!(failed["error"]["code"], "bundled_php_failed");
    let message = failed["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!(
            "The list of your PHP builds in '{}' is damaged: expected a build ID.",
            builds.join("names.toml").display()
        )),
        "{message}"
    );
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
