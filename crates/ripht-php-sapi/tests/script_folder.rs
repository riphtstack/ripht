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
    let router = application
        .root()
        .join("router.php");
    std::fs::write(
        &router,
        "<?php echo getcwd(), '|'; chdir('/'); return false;",
    )
    .expect("write the router");
    let routed = |runs_script_on_decline| {
        let mut request = application.web_request();
        request.router = Some(ScriptRouter {
            script: "router.php".into(),
            runs_script_on_decline,
        });
        printed(request)
    };
    let root = application.root();

    assert_eq!(
        routed(true),
        format!("{}|{}", root.display(), application.public().display())
    );
    assert_eq!(process_folder(), root);

    routed(false);
    assert_eq!(process_folder(), root, "the router ran alone");
}

/// A folder that gives no listing still runs its scripts.
#[cfg(unix)]
#[test]
fn a_script_in_an_unlistable_folder_runs() {
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::PermissionsExt;

    let application = Application::new("echo file_get_contents('part.php');");
    let public = application.public();

    set_permissions(&public, Permissions::from_mode(0o311))
        .expect("take the listing away");
    let text = printed(application.web_request());
    set_permissions(&public, Permissions::from_mode(0o755))
        .expect("give the listing back");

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
