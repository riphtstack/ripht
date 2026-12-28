//! The folder PHP code runs in.
//!
//! A web request runs its script in the script's own folder, as php-fpm and
//! `php -S` do, and leaves the process in the folder it was in. A CLI request
//! runs in the process's folder, as `php FILE` does.
//!
//! Its own binary: the process has one current folder.

use std::path::{Path, PathBuf};

use ripht_php_sapi::{
    CliRequest, Engine, ExecutionContext, ScriptRouter, WebRequest,
};
use tempfile::TempDir;

/// An application the process runs in, with a script in `public`.
struct Application {
    directory: TempDir,
}

impl Application {
    fn new(script: &str) -> Self {
        let directory = tempfile::tempdir().expect("application directory");
        let public = directory
            .path()
            .join("public");
        std::fs::create_dir(&public).expect("create public");
        std::fs::write(public.join("index.php"), format!("<?php {script}"))
            .expect("write the script");
        std::fs::write(public.join("part.php"), "<?php return 'part';")
            .expect("write the included file");
        let application = Self { directory };
        std::env::set_current_dir(application.root())
            .expect("enter the application");
        application
    }

    fn root(&self) -> PathBuf {
        resolved(self.directory.path())
    }

    fn public(&self) -> PathBuf {
        self.root().join("public")
    }

    fn web_request(&self) -> ExecutionContext {
        WebRequest::get()
            .build(
                self.public()
                    .join("index.php"),
            )
            .expect("a web request")
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        // Windows removes no folder a process is in.
        let _ = std::env::set_current_dir(std::env::temp_dir());
    }
}

fn resolved(path: &Path) -> PathBuf {
    dunce::canonicalize(path).expect("resolve the path")
}

fn process_folder() -> PathBuf {
    std::env::current_dir().expect("the process's folder")
}

/// Which folder the process is in, whatever its path.
#[cfg(unix)]
fn process_folder_inode() -> u64 {
    use std::os::unix::fs::MetadataExt;

    std::fs::metadata(".")
        .expect("the process's folder")
        .ino()
}

#[cfg(unix)]
fn set_mode(folder: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode))
        .expect("set the folder's permissions");
}

fn printed(request: ExecutionContext) -> String {
    Engine::execute(request)
        .expect("the request runs")
        .text()
}

#[test]
fn a_web_request_runs_in_its_scripts_folder() {
    let application =
        Application::new("echo getcwd(), '|', include './part.php';");
    let expected = format!("{}|part", application.public().display());

    assert_eq!(printed(application.web_request()), expected);
    assert_eq!(process_folder(), application.root());

    let relative = WebRequest::get()
        .build("public/index.php")
        .expect("a web request");
    assert_eq!(printed(relative), expected, "a relative script path");
    assert_eq!(process_folder(), application.root());
}

#[test]
fn a_cli_request_runs_in_the_processs_folder() {
    let application = Application::new("echo getcwd();");
    printed(application.web_request());

    let request = CliRequest::new()
        .build("public/index.php")
        .expect("a CLI request");

    assert_eq!(
        printed(request),
        application
            .root()
            .display()
            .to_string()
    );
}

#[test]
fn a_cli_scripts_chdir_stays() {
    let application = Application::new("chdir('public');");
    let request = CliRequest::new()
        .build("public/index.php")
        .expect("a CLI request");

    printed(request);

    assert_eq!(process_folder(), application.public());
}

#[test]
fn a_program_the_script_starts_runs_in_the_scripts_folder() {
    let application = Application::new(
        "echo trim(shell_exec(PHP_OS_FAMILY === 'Windows' ? 'cd' : 'pwd -P'));",
    );

    assert_eq!(
        printed(application.web_request()),
        application
            .public()
            .display()
            .to_string()
    );
}

/// However the script ends, and wherever it went.
#[test]
fn a_web_request_leaves_the_process_in_its_folder() {
    for script in [
        "chdir('/');",
        "chdir('/'); exit(3);",
        "chdir('/'); throw new Exception('uncaught');",
        "chdir('/'); undefined_function();",
        "chdir('/'); ini_set('memory_limit', '8M'); str_repeat('x', 32 << 20);",
        "chdir('/'); set_time_limit(1); while (true) {}",
        "register_shutdown_function(fn () => chdir('/'));",
        "$last = new class { public function __destruct() { chdir('/'); } };",
        "ob_start(function ($body) { chdir('/'); return $body; }); echo 'body';",
    ] {
        let application = Application::new(script);

        printed(application.web_request());

        assert_eq!(process_folder(), application.root(), "{script}");
    }
}

/// As under php-fpm: PHP leaves the script's folder once the script has ended.
#[test]
fn shutdown_functions_run_in_the_processs_folder() {
    let application = Application::new(
        "register_shutdown_function(fn () => print(getcwd()));",
    );

    assert_eq!(
        printed(application.web_request()),
        application
            .root()
            .display()
            .to_string()
    );
}

/// `php -S` runs its router in the process's folder, so that a relative path to
/// it works, and undoes the router's own `chdir()`.
#[test]
fn a_router_runs_in_the_processs_folder() {
    let application = Application::new("echo getcwd();");
    let root = application.root();
    let tools = root.join("tools");
    std::fs::create_dir(&tools).expect("create the router's folder");
    let routed = |answer: &str| {
        std::fs::write(
            tools.join("router.php"),
            format!(
                "<?php
                echo getcwd(), '|';
                register_shutdown_function(fn () => print('|' . getcwd()));
                chdir('/');
                return {answer};"
            ),
        )
        .expect("write the router");
        let mut request = application.web_request();
        request.router = Some(ScriptRouter {
            script: "tools/router.php".into(),
            runs_script_on_decline: true,
        });
        printed(request)
    };
    let (root, public) = (root.display(), application.public());

    assert_eq!(
        routed("false"),
        format!("{root}|{}|{root}", public.display()),
        "the script runs after the router"
    );
    assert_eq!(
        routed("true"),
        format!("{root}||{root}"),
        "the router runs alone"
    );
    assert_eq!(process_folder(), application.root());
}

/// Windows refuses the new name. Elsewhere the process stays in the folder, and
/// a new folder under the old name changes nothing.
#[test]
fn a_process_folder_renamed_during_a_request_stays_the_processs_folder() {
    for replaced in [false, true] {
        for script_is_in_it in [false, true] {
            let application = Application::new("");
            let start = application
                .root()
                .join("start");
            let renamed = application
                .root()
                .join("renamed");
            std::fs::create_dir(&start).expect("create the process's folder");
            std::env::set_current_dir(&start).expect("enter it");
            let folder = if script_is_in_it {
                start.clone()
            } else {
                application.public()
            };
            let script = folder.join("rename.php");
            std::fs::write(
                &script,
                "<?php
                register_shutdown_function(fn () => print(getcwd()));
                if (@rename($_GET['start'], $_GET['renamed']) && $_GET['replaced']) {
                    mkdir($_GET['start']);
                }",
            )
            .expect("write the script");
            let query = format!(
                "start={}&renamed={}&replaced={}",
                start.display(),
                renamed.display(),
                u8::from(replaced)
            );
            let request = WebRequest::get()
                .uri(format!("/rename.php?{query}"))
                .build(&script)
                .expect("a web request");

            let shutdown_folder = printed(request);

            let expected = if cfg!(windows) { start } else { renamed };
            assert_eq!(process_folder(), expected);
            assert_eq!(shutdown_folder, expected.display().to_string());
        }
    }
}

/// Behind a closed folder, or at the end of a path longer than the system takes.
#[cfg(unix)]
#[test]
fn a_process_folder_no_path_leads_to_stays_the_processs_folder() {
    // SAFETY: takes no argument.
    if unsafe { libc::geteuid() } == 0 {
        return; // A superuser may enter every folder.
    }
    let long_name = "d".repeat(200);
    // Linux still names a folder below one the process may not enter, and PHP
    // opens a relative script by that name.
    let below_a_closed_folder = if cfg!(target_os = "linux") {
        "Failed opening required 'public/index.php'"
    } else {
        "relative"
    };

    for (mode, folders, answer) in [
        (0o000, vec!["start"], below_a_closed_folder),
        (0o755, vec![long_name.as_str(); 25], "relative"),
    ] {
        let application = Application::new("echo include './part.php';");
        let above = application
            .root()
            .join("above");
        std::fs::create_dir(&above).expect("create the folder above");
        std::env::set_current_dir(&above).expect("enter it");
        for folder in folders {
            std::fs::create_dir(folder).expect("create a folder");
            std::env::set_current_dir(folder).expect("enter it");
        }
        std::fs::create_dir("public").expect("create public");
        std::fs::write("public/index.php", "<?php echo 'relative';")
            .expect("write the script");
        let start = process_folder_inode();
        set_mode(&above, mode);

        for _ in 0..2 {
            let relative = WebRequest::get()
                .build("public/index.php")
                .expect("a web request");
            let text = printed(relative);
            assert!(text.contains(answer), "{text}");
            assert_eq!(process_folder_inode(), start);

            assert_eq!(printed(application.web_request()), "part");
            assert_eq!(process_folder_inode(), start);
        }
        set_mode(&above, 0o755);
    }
}

#[cfg(unix)]
#[test]
fn a_web_request_stays_in_a_folder_the_process_could_not_enter_again() {
    // SAFETY: takes no argument.
    if unsafe { libc::geteuid() } == 0 {
        return; // A superuser may enter every folder.
    }
    let application =
        Application::new("echo (@include './part.php') ?: 'no part';");
    let start = application
        .root()
        .join("start");
    std::fs::create_dir(&start).expect("create the process's folder");
    std::env::set_current_dir(&start).expect("enter it");

    set_mode(&start, 0o000);
    let text = printed(application.web_request());
    set_mode(&start, 0o755);

    assert_eq!(text, "no part");
    assert_eq!(process_folder(), start);
}

/// A folder that gives no listing still runs its scripts.
#[cfg(unix)]
#[test]
fn a_script_in_an_unlistable_folder_runs() {
    let application = Application::new("echo file_get_contents('part.php');");
    let public = application.public();

    set_mode(&public, 0o311);
    let text = printed(application.web_request());
    set_mode(&public, 0o755);

    assert_eq!(text, "<?php return 'part';");
    assert_eq!(process_folder(), application.root());
}

#[cfg(unix)]
#[test]
fn a_folder_deleted_during_the_request_stops_no_request() {
    let application = Application::new(
        "unlink(__DIR__ . '/part.php'); unlink(__FILE__); echo rmdir(__DIR__) ? 'deleted' : 'kept';",
    );

    assert_eq!(printed(application.web_request()), "deleted");
    assert_eq!(process_folder(), application.root(), "the script's folder");

    let application = Application::new("echo getcwd();");
    let gone = application
        .root()
        .join("gone");
    std::fs::create_dir(&gone).expect("create the process's folder");
    std::env::set_current_dir(&gone).expect("enter it");
    std::fs::remove_dir(&gone).expect("delete it");

    for _ in 0..2 {
        assert_eq!(
            printed(application.web_request()),
            application
                .public()
                .display()
                .to_string(),
            "the process's folder"
        );
    }
}
