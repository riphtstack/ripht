//! `ripht run --child-entry`: which arguments are Ripht's, which autoload file the
//! children load, how many run at once, and what is refused first.

mod support;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use support::{isolated_command, json_output, lines, output_within};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(60);
const ENTRY: &str = "App\\Task::run";

/// Its child waits for one message and responds with its application's directory.
const AUTOLOAD: &str = r#"<?php
namespace App;
final class Task
{
    public static function run(): int
    {
        $handle = (int) getenv('RIPHT_CHILD_HANDLE');
        ripht_fd_read($handle, 2);
        ripht_fd_write($handle, basename(dirname(__DIR__)));

        return 0;
    }
}
"#;

/// Starts up to nine children that run at once, then ends each of them.
const START_CHILDREN: &str = r#"<?php
$children = [];
while (count($children) < 9) {
    $run = ripht_process_run();
    if (!isset($run['handle'])) {
        break;
    }
    $children[] = $run;
}
$applications = [];
foreach ($children as $child) {
    ripht_fd_write($child['handle'], 'go');
    $applications[] = ripht_fd_read($child['handle'], 4096)['data'] ?? null;
    ripht_process_reap($child['pid']);
}
echo json_encode([
    'children' => count($children),
    'applications' => array_unique($applications),
    'refusal' => $run['reason'] ?? null,
]);
"#;

/// A directory with the Composer applications `store` and `blog`, and `plain`
/// outside any application.
fn applications() -> TempDir {
    let root = tempfile::tempdir().expect("temporary directory");

    for name in ["store", "blog"] {
        let application = root.path().join(name);
        fs::create_dir_all(application.join("vendor")).expect("create vendor");
        fs::create_dir(application.join("public")).expect("create public");
        fs::write(application.join("composer.json"), "{}").expect("write composer.json");
        fs::write(application.join("vendor/autoload.php"), AUTOLOAD).expect("write autoload.php");
        fs::write(application.join("public/index.php"), START_CHILDREN).expect("write index.php");
    }
    fs::create_dir(root.path().join("plain")).expect("create plain");

    root
}

fn ripht_run(arguments: &[&str], root: &Path, directory: &str) -> Command {
    let mut command = isolated_command(env!("CARGO_BIN_EXE_ripht"), &root.join("home"));
    command
        .arg("run")
        .args(arguments)
        .current_dir(root.join(directory))
        .stdin(Stdio::null());
    command
}

fn run(arguments: &[&str], root: &Path, directory: &str) -> Output {
    output_within(&mut ripht_run(arguments, root, directory), DEADLINE)
}

#[test]
fn a_script_starts_as_many_children_as_it_asks_for() {
    let root = applications();

    for (directory, program) in [
        ("store", &["public/index.php"][..]),
        ("blog", &["../store/public/index.php"]),
        ("store", &["-r", "require 'public/index.php';"]),
    ] {
        let options = ["-d", "memory_limit=64M", "--child-entry", ENTRY];
        let output = run(&[&options, program].concat(), root.path(), directory);

        assert_eq!(
            json_output(&output),
            json!({"children": 9, "applications": ["store"], "refusal": null}),
            "{program:?} in {directory}"
        );
    }
}

#[test]
fn a_script_gets_the_child_entry_after_its_name() {
    let root = applications();
    fs::write(
        root.path().join("plain/main.php"),
        "<?php echo json_encode(array_slice($argv, 1));",
    )
    .expect("write main.php");
    let code = "echo json_encode(array_slice($argv, 1));";

    for program in [&["main.php"][..], &["-f", "main.php"], &["-r", code]] {
        let arguments = [program, &["--child-entry", ENTRY]].concat();
        let output = run(&arguments, root.path(), "plain");

        assert_eq!(
            json_output(&output),
            json!(["--child-entry", ENTRY]),
            "{program:?}"
        );
    }
}

#[test]
fn the_usage_of_ripht_run_names_its_own_options() {
    let root = applications();

    for arguments in [&["--help"][..], &["--unknown"]] {
        let output = run(arguments, root.path(), "plain");
        let usage = String::from_utf8_lossy(&output.stdout);

        for option in ["--config", "--child-entry", "--trace", "--trace-exclude"] {
            assert!(
                usage.contains(&format!("\n  {option} <")),
                "{option} is missing: {usage}"
            );
        }
    }
}

/// Neither the script nor the autoload file exists.
#[test]
fn a_missing_script_is_named_before_the_autoload_file() {
    let root = applications();

    for arguments in [
        &["--child-entry", ENTRY, "missing.php"][..],
        &["--child-entry", ENTRY, "-S", "127.0.0.1:0", "missing.php"],
    ] {
        let output = run(arguments, root.path(), "plain");

        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim_end(),
            "Could not open input file: missing.php",
            "{arguments:?}"
        );
    }
}

#[test]
#[cfg(unix)]
fn a_script_reached_through_a_link_has_the_children_of_its_own_application() {
    let root = applications();
    let link = root.path().join("plain/start");
    std::os::unix::fs::symlink("../store/public/index.php", &link).expect("link the script");

    let output = run(&["--child-entry", ENTRY, "start"], root.path(), "plain");

    assert_eq!(json_output(&output)["applications"], json!(["store"]));
}

/// The files of an application copied without its `composer.json`.
#[test]
fn a_missing_composer_json_is_named_before_the_autoload_file() {
    let root = applications();
    fs::remove_file(root.path().join("store/composer.json")).expect("remove composer.json");
    let arguments = ["--child-entry", ENTRY, "public/index.php"];
    let refusal = || {
        let output = run(&arguments, root.path(), "store");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        String::from_utf8(output.stderr).expect("UTF-8")
    };

    assert_eq!(
        refusal().trim_end(),
        "No composer.json was found for --child-entry App\\Task::run. \
         PHP children load the autoload file of a Composer project."
    );

    fs::write(root.path().join("store/composer.json"), "{}").expect("write composer.json");
    fs::remove_file(root.path().join("store/vendor/autoload.php")).expect("remove autoload.php");
    assert_eq!(
        refusal().trim_end(),
        "No vendor/autoload.php was found for --child-entry App\\Task::run. \
         Run `ripht composer install` first."
    );
}

#[test]
fn a_child_entry_that_cannot_run_is_refused_with_its_form() {
    let root = applications();

    for (arguments, message) in [
        (
            &["--child-entry", "not-a-method", "public/index.php"][..],
            "Invalid --child-entry `not-a-method`: expected Class::method or Namespace\\Class::method.",
        ),
        (
            &["--child-entry=self::run", "public/index.php"],
            "Invalid --child-entry `self::run`: expected Class::method or Namespace\\Class::method.",
        ),
        (
            &["--child-entry"],
            "Missing value for --child-entry: expected Class::method or Namespace\\Class::method.",
        ),
    ] {
        let output = run(arguments, root.path(), "store");

        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr).trim_end(), message);
    }
}

/// The command runs in `blog` and serves `store`. A visitor's request may start
/// eight children at once.
#[test]
fn the_development_server_loads_the_application_it_serves() {
    let root = applications();
    let served = root.path().join("store").join("public");
    let mut command = ripht_run(
        &[
            "-S",
            "127.0.0.1:0",
            "-t",
            served.to_str().expect("a UTF-8 path"),
            "--child-entry",
            ENTRY,
        ],
        root.path(),
        "blog",
    );
    let mut server = Server(
        command
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the server starts"),
    );
    let log = lines(server.0.stderr.take().expect("stderr is piped"));
    let banner = log
        .recv_timeout(DEADLINE)
        .expect("the server writes its banner");
    let address = banner
        .split_once("(http://")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(address, _)| address)
        .unwrap_or_else(|| panic!("no address in the banner: {banner}"));

    assert_eq!(
        get_json(address),
        json!({"children": 8, "applications": ["store"], "refusal": "child_capacity"})
    );
}

struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn get_json(address: &str) -> Value {
    let mut stream = TcpStream::connect(address).expect("connect to the server");
    stream
        .set_read_timeout(Some(DEADLINE))
        .expect("limit the wait for the response");
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .expect("send the request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("the server responds");
    let (_, body) = response
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no response body: {response}"));

    serde_json::from_str(body).unwrap_or_else(|error| panic!("{error}: {response}"))
}
