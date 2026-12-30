//! `ripht setup --from` and `ripht serve` on Windows: setup publishes an unpacked
//! release's PHP build into the store and links nothing, `ripht serve` and
//! `ripht doctor` run the selected build's workers, Ctrl-Break drains a request
//! in flight, its PHP children included, a second Ctrl-C stops at once, and
//! closing the console drains too, or lets the drain go on. A killed `ripht`
//! leaves no PHP child running.
//!
//! The release's runtime is a fixture generation whose worker is this build's
//! `ripht.exe`. Console events go only to a process group or console this test
//! created; `close_console_helper` is the process that attaches to a server's
//! console to press Ctrl-C or close its window.

#![cfg(windows)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::iter;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ripht::advanced::build::BuildStore;
use ripht::execution::PHP_VERSION;
use ripht_runtime_manifest::{
    BuildId, BuildName, BuildSelection, NAMES_FILE, PHP_SECURITY_FLOOR, SELECTION_FILE,
    format_build_names, format_build_selection,
};

mod support;

use support::{
    TempDirectory, isolated_command, json_report, tempdir, write_bundle_with_worker_binary,
};

/// The bound on every wait.
const DEADLINE: Duration = Duration::from_secs(30);
/// Windows ends a process 5 s after its console closes.
const CLOSE_BOUND: Duration = Duration::from_secs(4);
/// By then a server has heard that its console closed.
const CLOSE_ARRIVES: Duration = Duration::from_millis(500);
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CTRL_C_EVENT: u32 = 0;
const CTRL_BREAK_EVENT: u32 = 1;
const WM_CLOSE: u32 = 0x0010;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
const STATUS_CONTROL_C_EXIT: i32 = 0xC000_013A_u32.cast_signed();
/// `close_console_helper`'s exit code when the server's console has no window
/// to close: a pseudo console's window ignores `WM_CLOSE`.
const NO_WINDOW_TO_CLOSE: i32 = 3;
const CHILD_ENTRY: [&str; 2] = ["--child-entry", r"TestChild\Entry::main"];
/// Names the server and event `close_console_helper` sends.
const SEND_ENV: &str = "RIPHT_TEST_CONSOLE_EVENT";

#[link(name = "kernel32")]
unsafe extern "system" {
    fn AttachConsole(process: u32) -> i32;
    fn FreeConsole() -> i32;
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    fn GetConsoleProcessList(processes: *mut u32, count: u32) -> u32;
    fn GetConsoleWindow() -> *mut std::ffi::c_void;
    fn SetConsoleCtrlHandler(handler: *const std::ffi::c_void, add: i32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
    fn TerminateProcess(process: RawHandle, exit_code: u32) -> i32;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetClassNameW(window: *mut std::ffi::c_void, class: *mut u16, capacity: i32) -> i32;
    fn PostMessageW(window: *mut std::ffi::c_void, message: u32, w: usize, l: isize) -> i32;
}

const INDEX: &str = r#"<?php
$root = dirname(__DIR__);
if (isset($_GET['hold'])) {
    touch($root . '/held');
    $until = microtime(true) + 20;
    while (!is_file($root . '/release') && microtime(true) < $until) {
        usleep(5000);
        clearstatcache();
    }
    echo 'held';
    return;
}
if (isset($_GET['child'])) {
    $run = ripht_process_run();
    $response = '';
    while (($read = ripht_fd_read($run['handle'], 1024))['ok'] && $read['data'] !== '') {
        $response .= $read['data'];
    }
    echo $response, '|', json_encode(ripht_process_reap($run['pid']));
    return;
}
echo file_exists('index.php') ? 'ready' : 'no index.php in ' . getcwd();
"#;

/// A PHP child that passes on what a child of its own writes once released.
const CHILD_WITH_CHILD: &str = r#"<?php
namespace TestChild;

final class Entry
{
    public static function main(): int
    {
        $root = dirname(__DIR__);
        $page = (int) getenv('RIPHT_CHILD_HANDLE');
        if (@mkdir($root . '/outer')) {
            $run = ripht_process_run();
            while (($read = ripht_fd_read($run['handle'], 1024))['ok'] && $read['data'] !== '') {
                ripht_fd_write($page, $read['data']);
            }
            ripht_fd_write($page, ' and outer');

            return 0;
        }
        touch($root . '/held');
        $until = microtime(true) + 20;
        while (!is_file($root . '/release') && microtime(true) < $until) {
            usleep(5000);
            clearstatcache();
        }
        ripht_fd_write($page, 'inner');

        return 0;
    }
}
"#;

/// A PHP child that starts a program, writes both PIDs and waits.
const CHILD_WITH_PROGRAM: &str = r#"<?php
namespace TestChild;

final class Entry
{
    public static function main(): int
    {
        $root = dirname(__DIR__);
        $nul = ['file', 'NUL', 'r+'];
        $program = proc_open(['ping', '-n', '60', '127.0.0.1'], [$nul, $nul, $nul], $pipes);
        $pids = [getmypid(), proc_get_status($program)['pid']];
        file_put_contents($root . '/pids', json_encode($pids));
        touch($root . '/held');
        sleep(60);

        return 0;
    }
}
"#;

/// A Composer that starts a program which holds its error output, writes both PIDs, and
/// passes once `finish-composer` exists. `ping` prints, so it gets no standard output.
const LEAVING_COMPOSER: &str = r#"<?php
$program = proc_open(['ping', '-n', '60', '127.0.0.1'], [['file', 'NUL', 'r'], ['file', 'NUL', 'w'], STDERR], $pipes);
file_put_contents('pids', json_encode([getmypid(), proc_get_status($program)['pid']]));
touch('held');
while (!is_file('finish-composer')) {
    usleep(10000);
    clearstatcache();
}
echo '[]';
"#;

/// An unpacked release: `bin\ripht.exe` and the `runtime\` built for it, a
/// Ripht home of its own, and an application.
struct Release {
    root: TempDirectory,
}

impl Release {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let launcher = root.path().join("release").join("bin").join("ripht.exe");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_ripht"), &launcher).unwrap();
        write_bundle_with_worker_binary(
            &root.path().join("release").join("runtime"),
            &launcher,
            PHP_VERSION,
        );
        let app = root.path().join("app");
        fs::create_dir_all(app.join("public")).unwrap();
        fs::write(app.join("public").join("index.php"), INDEX).unwrap();
        fs::create_dir(root.path().join("home")).unwrap();
        Self { root }
    }

    fn release(&self) -> PathBuf {
        self.root.path().join("release")
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn app(&self) -> PathBuf {
        self.root.path().join("app")
    }

    /// Makes the application a Composer project whose PHP children run `autoload`'s
    /// `TestChild\Entry::main`.
    fn write_child(&self, autoload: &str) {
        let app = self.app();
        fs::create_dir(app.join("vendor")).unwrap();
        for (file, contents) in [
            ("composer.json", "{}"),
            ("composer.lock", "{}"),
            ("composer.phar", "[]"),
            ("vendor/autoload.php", autoload),
        ] {
            fs::write(app.join(file), contents).unwrap();
        }
    }

    /// Gives the application a Composer that runs [`CHILD_WITH_PROGRAM`].
    fn write_waiting_composer(&self) {
        self.write_child(CHILD_WITH_PROGRAM);
        fs::write(
            self.app().join("composer.phar"),
            r"<?php require 'vendor/autoload.php'; TestChild\Entry::main();",
        )
        .unwrap();
    }

    /// Starts `ripht composer` in a console of its own, and waits until the project's script
    /// `script` creates `held`.
    #[cfg(feature = "composer")]
    fn start_composer_script(&self, script: &str) -> Child {
        let app = self.app();
        fs::write(
            app.join("composer.json"),
            r#"{"scripts": {"wait": "@php wait.php"}}"#,
        )
        .unwrap();
        fs::write(app.join("wait.php"), script).unwrap();
        let ripht = self
            .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
            .env("COMPOSER_HOME", self.home())
            .env("COMPOSER_CACHE_DIR", self.home())
            .env("COMPOSER_ALLOW_SUPERUSER", "1")
            .env("COMPOSER_DISABLE_NETWORK", "1")
            .args(["composer", "run-script", "wait"])
            .creation_flags(CREATE_NEW_CONSOLE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert!(wait_until_held(&app), "the script does not run");
        ripht
    }

    /// `program` with this release's home, in the application.
    fn command(&self, program: &Path) -> Command {
        let mut command = isolated_command(program, &self.home());
        command.current_dir(self.app());
        command
    }

    fn ripht(&self, args: &[&str]) -> Output {
        self.command(Path::new(env!("CARGO_BIN_EXE_ripht")))
            .args(args)
            .output()
            .unwrap()
    }

    fn setup(&self) -> serde_json::Value {
        let release = self.release();
        json_report(
            &self.ripht(&["setup", "--from", release.to_str().unwrap(), "--json"]),
            "setup",
            true,
        )
    }

    fn store(&self) -> AnyStore {
        BuildStore::open(self.home().join("runtimes"), accept_any as fn(&Path) -> _).unwrap()
    }

    /// The store `ripht use` keeps for Cargo, holding one prefix-only build of
    /// this PHP version as its default.
    fn write_use_store(&self) -> BuildId {
        let store = self.home().join("builds");
        let id = BuildId::parse("c".repeat(64)).unwrap();
        fs::create_dir_all(store.join("generations").join(id.as_str()).join("prefix")).unwrap();
        let name = BuildName::parse(PHP_VERSION).unwrap();
        fs::write(
            store.join(NAMES_FILE),
            format_build_names(&BTreeMap::from([(name.clone(), id.clone())])),
        )
        .unwrap();
        fs::write(
            store.join(SELECTION_FILE),
            format_build_selection(&BuildSelection {
                name,
                build_id: id.clone(),
            }),
        )
        .unwrap();
        id
    }

    fn use_default(&self) -> serde_json::Value {
        json_report(&self.ripht(&["use", "--json"]), "use", true)["data"]["build_id"].clone()
    }
}

type AnyStore = BuildStore<fn(&Path) -> Result<(), std::io::Error>>;

fn accept_any(_: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

#[test]
fn setup_publishes_the_release_and_links_nothing() {
    let release = Release::new();

    let first = release.setup();
    let again = release.setup();

    let generation = first["data"]["build_id"].as_str().unwrap();
    assert_eq!(first["data"]["already_installed"], false);
    assert_eq!(first["data"]["selected"], true);
    let default = release.store().default_build().unwrap().unwrap();
    assert_eq!(default.name.as_str(), PHP_VERSION);
    assert_eq!(default.build_id.as_str(), generation);
    assert_eq!(again["data"]["build_id"], generation);
    assert_eq!(again["data"]["already_installed"], true);
    assert_eq!(again["data"]["selected"], false);
    assert!(!release.home().join("bin").exists());
}

#[test]
fn setup_makes_its_build_the_default() {
    let release = Release::new();
    let other = release.root.path().join("other");
    let launcher = release.release().join("bin").join("ripht.exe");
    let (_, version) = PHP_SECURITY_FLOOR
        .into_iter()
        .find(|(_, version)| *version != PHP_VERSION)
        .unwrap();
    write_bundle_with_worker_binary(&other, &launcher, version);
    let name = BuildName::parse(version).unwrap();
    let store = release.store();
    let id = store.install_named(&other, &name).unwrap().build_id;
    store.select_named(&name, &id).unwrap();

    let setup = release.setup();

    assert_eq!(setup["data"]["selected"], true);
    let doctor = json_report(&release.ripht(&["doctor", "--json"]), "doctor", true);
    assert_eq!(
        doctor["data"]["builds"]["serve"]["build_id"],
        setup["data"]["build_id"]
    );
    assert_eq!(doctor["data"]["application_probe"]["status"], 200);
}

#[test]
fn setup_beside_a_ripht_use_store_serves_its_own_build() {
    let release = Release::new();
    let cargo_build = release.write_use_store();

    let generation = release.setup()["data"]["build_id"].clone();
    let doctor = json_report(&release.ripht(&["doctor", "--json"]), "doctor", true);

    let serve = &doctor["data"]["builds"]["serve"];
    assert_eq!(serve["build_id"], generation);
    // Canonical on both sides: the test's TEMP may be an 8.3 short path.
    let prefix = fs::canonicalize(serve["prefix"].as_str().unwrap()).unwrap();
    let runtimes = fs::canonicalize(release.home().join("runtimes")).unwrap();
    assert!(prefix.starts_with(&runtimes), "{serve}");
    assert_eq!(doctor["data"]["application_probe"]["status"], 200);
    assert_eq!(release.use_default(), cargo_build.as_str());
}

#[test]
fn a_project_pin_from_ripht_use_serves_the_setup_build() {
    let release = Release::new();
    let generation = release.setup()["data"]["build_id"].clone();
    let branch = PHP_VERSION.rsplit_once('.').unwrap().0;

    for pin in [PHP_VERSION, branch] {
        fs::write(
            release.app().join("ripht.toml"),
            format!("[php]\nbuild = \"{pin}\"\n"),
        )
        .unwrap();
        let doctor = json_report(&release.ripht(&["doctor", "--json"]), "doctor", true);

        assert_eq!(
            doctor["data"]["builds"]["serve"]["build_id"], generation,
            "{pin}"
        );
        assert_eq!(doctor["data"]["application_probe"]["status"], 200, "{pin}");
    }
}

#[test]
fn ripht_use_opens_its_store_after_setup() {
    let release = Release::new();
    let generation = release.setup()["data"]["build_id"].clone();

    assert_eq!(release.use_default(), serde_json::Value::Null);
    let cargo_builds = release.home().join("builds").join("generations");
    assert!(!cargo_builds.join(generation.as_str().unwrap()).exists());
}

/// The installer makes `php.exe` a hard link of `ripht.exe`. Composer runs an
/// `@php` script with `PHP_BINARY`.
#[test]
fn php_binary_is_the_php_beside_ripht() {
    let release = Release::new();
    let bin = release.release().join("bin");
    let php = bin.join("php.exe");
    fs::hard_link(bin.join("ripht.exe"), &php).unwrap();
    let rerun = r#"passthru(escapeshellarg(PHP_BINARY) . " -r " . escapeshellarg("echo 6 * 7;"));"#;

    for (code, expected) in [("echo PHP_BINARY;", php.to_str().unwrap()), (rerun, "42")] {
        let output = release
            .command(&bin.join("ripht.exe"))
            .args(["run", "-r", code])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{output:?}"
        );
    }
}

#[test]
fn doctor_checks_the_php_that_cargo_links() {
    let release = Release::new();
    let app = release.app();
    let target = format!("{}-pc-windows-msvc", std::env::consts::ARCH);
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"cedar-web\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::create_dir(app.join(".cargo")).unwrap();

    for settings in [String::new(), format!("[build]\ntarget = \"{target}\"\n")] {
        fs::write(app.join(".cargo").join("config.toml"), &settings).unwrap();
        let output = release
            .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
            .env("RIPHT_PHP_SAPI_PREFIX", support::build_prefix())
            .args(["doctor", "--cargo", "--json"])
            .output()
            .unwrap();

        let report = json_report(&output, "doctor", true);
        assert_eq!(report["data"]["target"], target);
        assert_eq!(report["data"]["cargo"]["php_version"], PHP_VERSION);
    }
}

#[test]
fn doctor_runs_the_build_ripht_php_build_names() {
    let release = Release::new();
    release.setup();
    let other = release.root.path().join("other");
    let launcher = release.release().join("bin").join("ripht.exe");
    write_bundle_with_worker_binary(&other, &launcher, PHP_VERSION);
    fs::write(other.join("variant"), "other").unwrap();
    let store = release.store();
    let id = store.install(&other).unwrap().build_id;
    store
        .name_build(&BuildName::parse("other").unwrap(), &id)
        .unwrap();

    let output = release
        .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
        .env("RIPHT_PHP_BUILD", "other")
        .args(["doctor", "--json"])
        .output()
        .unwrap();

    let report = json_report(&output, "doctor", true);
    assert_eq!(report["data"]["builds"]["serve"]["build_id"], id.as_str());
    assert_eq!(report["data"]["application_probe"]["status"], 200);
}

/// Composer's Windows installer puts `composer.bat` beside `composer.phar`.
#[test]
fn the_requirements_check_runs_the_composer_it_is_given() {
    let release = Release::new();
    release.setup();
    let app = release.app();
    fs::write(app.join("composer.json"), "{}").unwrap();
    fs::write(app.join("composer.lock"), "{}").unwrap();
    let phar = r#"<?php echo json_encode(["phar" => strtolower(__FILE__), "directory" => getcwd(), "lock" => file_exists("composer.lock")]);"#;
    let directory = |name: &str, files: &[(&str, &str)]| {
        let directory = release.root.path().join(name);
        fs::create_dir(&directory).unwrap();
        for (file, contents) in files {
            fs::write(directory.join(file), contents).unwrap();
        }
        directory
    };
    let named = directory("named", &[("composer.phar", phar)]).join("composer.phar");
    let batch = directory(
        "batch",
        &[(
            "composer.bat",
            "@set \"argument=%~1\"\r\n@echo {\"argument\": \"%argument:\\=/%\"}\r\n",
        )],
    )
    .join("composer.bat");
    let check = |app: &Path, composer: Option<&Path>| {
        let output = release
            .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
            .args(["ext", "check", "--json"])
            .arg(app)
            .args(composer.map(|composer| format!("--composer={}", composer.display())))
            .output()
            .unwrap();
        json_report(&output, "ext.check", true)["data"]["composer"]["details"].clone()
    };
    let ran = |app: &Path, phar: &Path| {
        serde_json::json!({
            "phar": phar.to_str().unwrap().to_lowercase(),
            "directory": app,
            "lock": true,
        })
    };
    let app = dunce::canonicalize(app).unwrap();
    let named = dunce::canonicalize(named).unwrap();

    for app in iter::once(app.clone()).chain(on_a_share(&app)) {
        assert_eq!(check(&app, Some(&named)), ran(&app, &named));
        assert_eq!(
            check(&app, Some(&batch)),
            serde_json::json!({
                "argument": format!("--working-dir={}", app.display()).replace('\\', "/"),
            })
        );

        let local = app.join("composer.phar");
        fs::write(&local, phar).unwrap();
        assert_eq!(check(&app, None), ran(&app, &local));
        fs::remove_file(local).unwrap();
    }

    if let Some(named) = on_a_share(&named) {
        assert_eq!(check(&app, Some(&named)), ran(&app, &named));
    }
}

/// The installer creates `bin` before `ripht setup`, and links `ripht.exe` afterward.
#[cfg(feature = "composer")]
#[test]
fn ripht_composer_writes_nothing_after_setup() {
    let release = Release::new();
    let bin = release.home().join("bin");
    fs::create_dir(&bin).unwrap();
    release.setup();
    let ripht = bin.join("ripht.exe");
    fs::hard_link(release.release().join("bin").join("ripht.exe"), &ripht).unwrap();
    let written = || {
        let directory = release.home().join("composer");
        let mut files: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .flat_map(|entry| fs::read_dir(entry.unwrap().path()).unwrap())
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        files
    };
    let after_setup = written();

    let output = release
        .command(&ripht)
        .env("COMPOSER_HOME", release.root.path().join("composer-home"))
        .args(["composer", "--version"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(written(), after_setup);
}

/// Composer refuses to start when neither `APPDATA` nor `COMPOSER_HOME` is set.
#[cfg(feature = "composer")]
#[test]
fn the_requirements_check_brings_its_own_composer_and_runs_no_program_of_the_app() {
    let release = Release::new();
    release.setup();
    let app = release.app();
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
    // Composer measures the terminal with both.
    for tool in ["stty.bat", "mode.bat"] {
        fs::write(app.join(tool), "@echo %~n0>> \"%~dp0ran.txt\"\r\n").unwrap();
    }

    for app in iter::once(app.clone()).chain(on_a_share(&app)) {
        let output = release
            .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
            .env("PATH", release.home())
            .env_remove("APPDATA")
            .env_remove("COMPOSER_HOME")
            .args(["doctor", "--json"])
            .arg(app)
            .output()
            .unwrap();

        let report = json_report(&output, "doctor", true);
        assert_eq!(report["data"]["composer"]["status"], "passed");
        assert_eq!(report["data"]["composer"]["details"][0]["name"], "php");
        assert_eq!(report["data"]["application_probe"]["status"], 200);
    }
    let ran = fs::read_to_string(app.join("ran.txt")).unwrap_or_default();
    assert_eq!(ran, "");
}

#[cfg(feature = "composer")]
#[test]
fn composer_and_its_scripts_end_with_an_interrupted_or_killed_ripht() {
    let release = Release::new();
    release.write_child(CHILD_WITH_PROGRAM);
    let app = release.app();

    for killed in [false, true] {
        let mut ripht = release.start_composer_script(
            r"<?php require 'vendor/autoload.php'; TestChild\Entry::main();",
        );
        let started = child_and_program(&app);

        if killed {
            ripht.kill().unwrap();
            ripht.wait().unwrap();
        } else {
            send_console_event(ripht.id(), "ctrl-c");
            let status = support::exit_within(&mut ripht, DEADLINE);
            assert_eq!(status.code(), Some(STATUS_CONTROL_C_EXIT), "{status}");
        }

        for process in started {
            assert!(process.ends_within(DEADLINE), "killed: {killed}");
        }
        fs::remove_file(app.join("held")).unwrap();
    }
}

#[cfg(feature = "composer")]
#[test]
fn ripht_composer_succeeds_when_a_script_handles_ctrl_c() {
    let release = Release::new();
    let mut ripht = release.start_composer_script(
        "<?php sapi_windows_set_ctrl_handler(fn () => exit(0)); touch('held'); \
         while (true) { usleep(10_000); }",
    );

    send_console_event(ripht.id(), "ctrl-c");

    let status = support::exit_within(&mut ripht, DEADLINE);
    assert_eq!(status.code(), Some(0), "{status}");
}

#[test]
fn composer_ends_with_a_server_that_is_stopped_or_killed() {
    let release = Release::new();
    release.write_waiting_composer();
    release.setup();
    let app = release.app();

    for killed in [false, true] {
        let mut server = Server::spawn(&release, &app, &[], CREATE_NEW_CONSOLE);
        assert!(wait_until_held(&app), "no check\n{}", server.log());
        let composer = child_and_program(&app);

        if killed {
            server.child.kill().unwrap();
        } else {
            server.send("ctrl-c");
            let status = server.exit_within(DEADLINE);
            assert_eq!(status.code(), Some(0), "{}", server.log());
        }

        for process in composer {
            assert!(process.ends_within(DEADLINE), "killed: {killed}");
        }
        fs::remove_file(app.join("held")).unwrap();
    }
}

#[test]
fn a_program_that_composer_leaves_running_ends_with_the_check() {
    let release = Release::new();
    release.write_child("");
    fs::write(release.app().join("composer.phar"), LEAVING_COMPOSER).unwrap();
    release.setup();
    let app = release.app();
    let pass = |command: &str| {
        assert!(wait_until_held(&app), "{command}: no check");
        let left = child_and_program(&app);
        fs::write(app.join("finish-composer"), "").unwrap();

        for process in left {
            assert!(process.ends_within(DEADLINE), "{command}: a program stayed");
        }
        for file in ["held", "finish-composer"] {
            fs::remove_file(app.join(file)).unwrap();
        }
    };

    let mut server = Server::spawn(&release, &app, &[], 0);
    pass("serve");
    server.wait_until_ready();
    drop(server);

    for arguments in [["doctor"].as_slice(), &["ext", "check"]] {
        let mut started = release
            .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ripht = RunningProcess::open(started.id());
        pass(arguments[0]);

        assert!(ripht.ends_within(DEADLINE), "{arguments:?} goes on");
        assert!(started.wait().unwrap().success(), "{arguments:?}");
    }
}

#[test]
fn ctrl_c_ends_doctor_and_its_composer_check() {
    let release = Release::new();
    release.write_waiting_composer();
    release.setup();
    let mut started = release
        .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
        .arg("doctor")
        .creation_flags(CREATE_NEW_CONSOLE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let doctor = RunningProcess::open(started.id());
    assert!(wait_until_held(&release.app()), "no check");
    let composer = child_and_program(&release.app());

    send_console_event(started.id(), "ctrl-c");

    assert!(doctor.ends_within(DEADLINE), "doctor goes on");
    for process in composer {
        assert!(process.ends_within(DEADLINE), "Composer outlived doctor");
    }
    assert_eq!(started.wait().unwrap().code(), Some(STATUS_CONTROL_C_EXIT));
}

#[test]
fn a_release_s_own_launcher_installs_its_build_on_first_use() {
    let release = Release::new();
    let launcher = release.release().join("bin").join("ripht.exe");

    let output = release
        .command(&launcher)
        .args(["doctor", "--json"])
        .output()
        .unwrap();

    json_report(&output, "doctor", true);
    let default = release.store().default_build().unwrap().unwrap();
    assert_eq!(default.name.as_str(), PHP_VERSION);
}

#[test]
fn an_application_on_a_network_share_is_served() {
    let release = Release::new();
    let Some(share) = on_a_share(&release.app()) else {
        return;
    };
    release.setup();

    Server::start_in(&release, &share, &[], CREATE_NEW_PROCESS_GROUP);
}

#[test]
fn the_app_s_paths_take_backslashes() {
    let release = Release::new();
    release.setup();

    Server::start_in(
        &release,
        &release.app(),
        &[
            "--public",
            r".\public\",
            "--front-controller",
            r".\public\index.php",
        ],
        CREATE_NEW_PROCESS_GROUP,
    );
}

#[test]
fn a_request_starts_a_child_with_the_entry_serve_names() {
    let release = Release::new();
    release.setup();
    let app = release.app();
    fs::create_dir(app.join("vendor")).unwrap();
    fs::write(app.join("composer.json"), "{}").unwrap();
    fs::write(
        app.join("composer.lock"),
        r#"{"packages":[],"packages-dev":[],"platform":[]}"#,
    )
    .unwrap();
    fs::write(
        app.join("vendor").join("autoload.php"),
        r#"<?php
final class Task
{
    public static function run(): int
    {
        ripht_fd_write((int) getenv('RIPHT_CHILD_HANDLE'), 'from the child');

        return 0;
    }
}
"#,
    )
    .unwrap();
    fs::write(
        app.join("public").join("child.php"),
        r#"<?php
$child = ripht_process_run();
echo isset($child['handle']) ? ripht_fd_read($child['handle'], 64)['data'] : json_encode($child);
"#,
    )
    .unwrap();

    let server = Server::start_in(
        &release,
        &app,
        &["--child-entry", "Task::run"],
        CREATE_NEW_PROCESS_GROUP,
    );

    assert_eq!(
        get(server.address, "/child.php").as_deref(),
        Ok("from the child"),
        "{}",
        server.log()
    );
}

#[test]
fn ctrl_break_drains_the_request_in_flight() {
    if !has_console() {
        return;
    }
    let release = Release::new();
    release.setup();
    let mut server = Server::start(&release, CREATE_NEW_PROCESS_GROUP);
    let held = server.hold("/?hold");

    server.ctrl_break();
    server.wait_until_draining();
    server.release();

    assert_eq!(
        held.join().unwrap().as_deref(),
        Ok("held"),
        "{}",
        server.log()
    );
    let status = server.exit_within(DEADLINE);
    assert_eq!(status.code(), Some(0), "{}", server.log());
    assert!(
        server.log().contains(r#""event":"request.completed""#),
        "{}",
        server.log()
    );
}

/// The warning about the unknown variable comes right before the check of the PHP
/// build. A start that finished its check before Ctrl-Break arrived is repeated.
#[test]
fn ctrl_break_ends_a_start_during_its_build_check() {
    const STARTS: usize = 5;

    if !has_console() {
        return;
    }
    let release = Release::new();
    release.setup();

    let stopped_during_check = (0..STARTS).any(|_| {
        let mut server = Server::spawn_with(
            &release,
            &release.app(),
            &[],
            CREATE_NEW_PROCESS_GROUP,
            &[("RIPHT_SERVE_WORKER", "4")],
        );
        server.wait_until_logged("server.variable_unknown");

        server.ctrl_break();

        let status = server.exit_within(DEADLINE);
        assert_eq!(status.code(), Some(0), "{}", server.log());
        !server.log().contains("server.build_checked")
    });

    assert!(stopped_during_check, "every start finished its check first");
}

#[test]
fn a_second_ctrl_c_stops_at_once() {
    let release = Release::new();
    release.setup();
    let mut server = Server::start(&release, CREATE_NEW_CONSOLE);
    let held = server.hold("/?hold");

    server.send("ctrl-c");
    server.wait_until_draining();
    server.send("ctrl-c");

    server.exit_within(CLOSE_BOUND);
    assert_ne!(
        held.join().unwrap().as_deref(),
        Ok("held"),
        "{}",
        server.log()
    );
}

#[test]
fn closing_the_console_answers_the_request_in_flight() {
    let release = Release::new();
    release.setup();
    let mut server = Server::start(&release, CREATE_NEW_CONSOLE);
    let held = server.hold("/?hold");

    if !server.send("close") {
        return;
    }
    server.wait_until_draining();
    server.release();

    assert_eq!(
        held.join().unwrap().as_deref(),
        Ok("held"),
        "{}",
        server.log()
    );
    let status = server.exit_within(CLOSE_BOUND);
    assert_eq!(status.code(), Some(0), "{}", server.log());
}

/// People press Ctrl-C and close the window right away.
#[test]
fn closing_the_console_after_ctrl_c_lets_the_drain_go_on() {
    let release = Release::new();
    release.setup();
    let mut server = Server::start(&release, CREATE_NEW_CONSOLE);
    let held = server.hold("/?hold");

    server.send("ctrl-c");
    server.wait_until_draining();
    if !server.send("close") {
        return;
    }
    thread::sleep(CLOSE_ARRIVES);
    server.release();

    assert_eq!(
        held.join().unwrap().as_deref(),
        Ok("held"),
        "{}",
        server.log()
    );
    let status = server.exit_within(CLOSE_BOUND);
    assert_eq!(status.code(), Some(0), "{}", server.log());
}

#[test]
fn ctrl_break_lets_the_children_of_a_request_finish() {
    if has_console() {
        assert_children_finish(CREATE_NEW_PROCESS_GROUP, |server| {
            server.ctrl_break();
            true
        });
    }
}

#[test]
fn ctrl_c_lets_the_children_of_a_request_finish() {
    assert_children_finish(CREATE_NEW_CONSOLE, |server| server.send("ctrl-c"));
}

#[test]
fn closing_the_console_lets_the_children_of_a_request_finish() {
    assert_children_finish(CREATE_NEW_CONSOLE, |server| server.send("close"));
}

/// Stops a server while a page waits for its PHP child, which waits for a child of
/// its own. Both are on the server's console, and the page gets their whole response.
/// `stop` returns `false` when this console cannot run the scenario.
fn assert_children_finish(flags: u32, stop: impl FnOnce(&Server) -> bool) {
    let release = Release::new();
    release.write_child(CHILD_WITH_CHILD);
    release.setup();
    let mut server = Server::start_in(&release, &release.app(), &CHILD_ENTRY, flags);
    let held = server.hold("/?child");

    if !stop(&server) {
        return;
    }
    server.wait_until_draining();
    server.release();

    assert_eq!(
        held.join().unwrap().as_deref(),
        Ok(r#"inner and outer|{"ok":true,"exit":0}"#),
        "{}",
        server.log()
    );
    let status = server.exit_within(DEADLINE);
    assert_eq!(status.code(), Some(0), "{}", server.log());
}

#[test]
fn a_php_child_ends_with_a_killed_ripht_run() {
    let release = Release::new();
    let app = release.app();
    release.write_child(CHILD_WITH_PROGRAM);
    fs::write(
        app.join("parent.php"),
        "<?php ripht_process_run(); sleep(60);",
    )
    .unwrap();
    let mut started = release
        .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
        .arg("run")
        .args(CHILD_ENTRY)
        .arg("parent.php")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let ripht = RunningProcess::open(started.id());
    assert!(wait_until_held(&app), "the child never started");
    let [child, program] = child_and_program(&app);

    ripht.kill();
    started.wait().unwrap();

    assert!(child.ends_within(DEADLINE), "the child outlived ripht");
    assert!(
        !program.ends_within(Duration::from_secs(1)),
        "what the child started ended with it"
    );
}

#[test]
fn a_killed_server_leaves_nothing_a_request_started() {
    let release = Release::new();
    release.write_child(CHILD_WITH_PROGRAM);
    release.setup();
    let mut server = Server::start_in(&release, &release.app(), &CHILD_ENTRY, 0);
    let held = server.hold("/?child");
    let [child, program] = child_and_program(&server.app);

    server.child.kill().unwrap();

    assert!(child.ends_within(DEADLINE), "the child outlived the server");
    assert!(
        program.ends_within(DEADLINE),
        "what the child started outlived the server"
    );
    assert!(held.join().unwrap().is_err());
}

/// Attaches to the console of the process `RIPHT_TEST_CONSOLE_EVENT` names and
/// presses Ctrl-C on it or closes its window, as a user would. Without the
/// variable it does nothing; it exits [`NO_WINDOW_TO_CLOSE`] when that console
/// has no console host window.
#[test]
fn close_console_helper() {
    let Ok(request) = std::env::var(SEND_ENV) else {
        return;
    };
    let (pid, event) = request.split_once(':').unwrap();
    let pid: u32 = pid.parse().unwrap();
    // SAFETY: console calls on this process's own console attachment; Ctrl-C
    // goes to the console it attached to, which it ignores itself.
    let sent = unsafe {
        FreeConsole();
        assert_ne!(AttachConsole(pid), 0, "{}", std::io::Error::last_os_error());
        let sent = if event == "ctrl-c" {
            SetConsoleCtrlHandler(std::ptr::null(), 1);
            GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0)
        } else {
            let window = GetConsoleWindow();
            let mut class = [0_u16; 64];
            let length = GetClassNameW(window, class.as_mut_ptr(), 64);
            FreeConsole();
            let class = String::from_utf16_lossy(&class[..usize::try_from(length).unwrap_or(0)]);
            if class != "ConsoleWindowClass" {
                std::process::exit(NO_WINDOW_TO_CLOSE);
            }
            PostMessageW(window, WM_CLOSE, 0, 0)
        };
        FreeConsole();
        sent
    };
    assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
}

/// Whether this process has a console, without which it cannot send Ctrl-Break.
fn has_console() -> bool {
    let mut processes = [0_u32; 1];
    // SAFETY: the buffer holds the one entry the call is told it may write.
    let attached = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 1) != 0 };
    assert!(
        attached || std::env::var_os("CI").is_none(),
        "CI runs this test on a console"
    );
    attached
}

/// `path` through `\\localhost\C$`, which is drive C as a share, open to
/// administrators only.
#[allow(
    clippy::disallowed_macros,
    reason = "Test reports a scenario this account cannot run"
)]
fn on_a_share(path: &Path) -> Option<PathBuf> {
    let path = dunce::canonicalize(path).unwrap();
    let path = path.to_str().unwrap().replacen(':', "$", 1);
    let share = PathBuf::from(format!(r"\\localhost\{path}"));
    if share.exists() {
        return Some(share);
    }

    assert!(
        std::env::var_os("CI").is_none(),
        "CI runs this test as an administrator: {}",
        share.display()
    );
    eprintln!("skipped: {} needs an administrator", share.display());
    None
}

/// Waits until PHP says it holds; `false` when it never does.
fn wait_until_held(app: &Path) -> bool {
    let deadline = Instant::now() + DEADLINE;
    while !app.join("held").is_file() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

/// The processes [`CHILD_WITH_PROGRAM`] names.
fn child_and_program(app: &Path) -> [RunningProcess; 2] {
    let pids: [u32; 2] = serde_json::from_slice(&fs::read(app.join("pids")).unwrap()).unwrap();
    pids.map(RunningProcess::open)
}

/// A process opened while it ran, so its PID cannot name another one. Killed when
/// dropped.
struct RunningProcess(OwnedHandle);

impl RunningProcess {
    fn open(pid: u32) -> Self {
        // SAFETY: plain values; the handle is checked before it is owned.
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
        assert!(
            !process.is_null(),
            "open process {pid}: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `OpenProcess` succeeded, so the handle is open and owned here alone.
        let process = Self(unsafe { OwnedHandle::from_raw_handle(process) });
        assert!(!process.ends_within(Duration::ZERO), "{pid} has ended");
        process
    }

    fn ends_within(&self, bound: Duration) -> bool {
        let bound = u32::try_from(bound.as_millis()).unwrap();
        // SAFETY: the handle is open and allows waiting.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), bound) == WAIT_OBJECT_0 }
    }

    fn kill(&self) {
        // SAFETY: the handle is open and allows ending the process.
        unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    }
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Sends `event` to the console of `process` through [`close_console_helper`];
/// `false` when the console has no window to close.
#[allow(
    clippy::disallowed_macros,
    reason = "Test reports a scenario this console cannot run"
)]
fn send_console_event(process: u32, event: &str) -> bool {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "close_console_helper", "--nocapture"])
        .env(SEND_ENV, format!("{process}:{event}"))
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if output.status.code() == Some(NO_WINDOW_TO_CLOSE) {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI opens closable consoles"
        );
        eprintln!("skipped: this console has no window to close; one of Windows Console Host does");
        return false;
    }
    assert!(
        output.status.success(),
        "{event}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

/// `ripht serve` of the release's application, killed by its exact PID when
/// dropped while still running; its workers end with it, in their jobs.
struct Server {
    child: Child,
    address: SocketAddr,
    app: PathBuf,
    log: PathBuf,
}

impl Server {
    fn start(release: &Release, flags: u32) -> Self {
        Self::start_in(release, &release.app(), &[], flags)
    }

    fn start_in(release: &Release, app: &Path, options: &[&str], flags: u32) -> Self {
        let mut server = Self::spawn(release, app, options, flags);
        server.wait_until_ready();
        server
    }

    fn spawn(release: &Release, app: &Path, options: &[&str], flags: u32) -> Self {
        Self::spawn_with(release, app, options, flags, &[])
    }

    fn spawn_with(
        release: &Release,
        app: &Path,
        options: &[&str],
        flags: u32,
        env: &[(&str, &str)],
    ) -> Self {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let log = release.root.path().join("serve.log");
        let child = release
            .command(Path::new(env!("CARGO_BIN_EXE_ripht")))
            .current_dir(app)
            .args([
                "serve",
                "--workers",
                "1",
                "--log-format",
                "json",
                "--address",
            ])
            .arg(address.to_string())
            .args(options)
            .envs(env.iter().copied())
            .creation_flags(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            address,
            app: app.to_path_buf(),
            log,
        }
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + DEADLINE;
        let mut response = Err("no request sent".to_owned());
        while response.as_deref() != Ok("ready") {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the server ended with {status}\n{}", self.log());
            }
            assert!(
                Instant::now() < deadline,
                "the server never served: {response:?}\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(50));
            response = get_within(self.address, "/", Duration::from_secs(2));
        }
    }

    fn wait_until_logged(&self, event: &str) {
        let deadline = Instant::now() + DEADLINE;
        while !self.log().contains(event) {
            assert!(Instant::now() < deadline, "no {event}\n{}", self.log());
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Starts a request for `target`, which holds its worker until
    /// [`Self::release`], and returns once PHP is running it.
    fn hold(&self, target: &'static str) -> JoinHandle<Result<String, String>> {
        let address = self.address;
        let held = thread::spawn(move || get(address, target));
        assert!(
            wait_until_held(&self.app),
            "the held request never started\n{}",
            self.log()
        );
        held
    }

    fn release(&self) {
        fs::write(self.app.join("release"), "").unwrap();
    }

    /// Waits until the server stops accepting, as it does once it begins to stop.
    fn wait_until_draining(&self) {
        let deadline = Instant::now() + DEADLINE;
        while TcpStream::connect_timeout(&self.address, Duration::from_millis(200)).is_ok() {
            assert!(
                Instant::now() < deadline,
                "the server kept accepting\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn ctrl_break(&self) {
        // SAFETY: the group is the server's, started with
        // CREATE_NEW_PROCESS_GROUP; this process is not in it.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.child.id()) };
        assert_ne!(sent, 0, "Ctrl-Break: {}", std::io::Error::last_os_error());
    }

    /// [`send_console_event`] to the server.
    fn send(&self, event: &str) -> bool {
        send_console_event(self.child.id(), event)
    }

    fn exit_within(&mut self, bound: Duration) -> ExitStatus {
        let deadline = Instant::now() + bound;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("still running after {bound:?}; killed\n{}", self.log());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The body of a `200` response to `target`; anything else is an error.
fn get(address: SocketAddr, target: &str) -> Result<String, String> {
    get_within(address, target, DEADLINE)
}

/// As [`get`], giving up when the server is silent for `silence`.
fn get_within(address: SocketAddr, target: &str, silence: Duration) -> Result<String, String> {
    let request = || -> std::io::Result<String> {
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
        stream.set_read_timeout(Some(silence))?;
        write!(
            stream,
            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    };
    let response = request().map_err(|error| error.to_string())?;
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    if !head.starts_with("HTTP/1.1 200 ") {
        return Err(format!("not a 200: {head}"));
    }
    Ok(body.to_owned())
}
