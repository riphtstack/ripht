//! `ripht composer`: Composer gets its arguments as they are, its exit code is `ripht`'s, and
//! the scripts and package commands of a project run on the PHP that Ripht selected. No `php`
//! and no `composer` is on `PATH`.

#![cfg(feature = "composer")]

mod support;

use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::json;
use support::{TempDirectory, tempdir};

/// A project that needs one package from the directory beside it.
struct Project {
    root: TempDirectory,
}

impl Project {
    fn new() -> Self {
        let root = tempdir().expect("temporary directory");
        let project = root.path().join("project");
        let greet = root.path().join("greet");
        for directory in [&project, &greet.join("bin"), &root.path().join("home")] {
            fs::create_dir_all(directory).expect("directory");
        }
        fs::write(
            project.join("composer.json"),
            json!({
                "name": "cedar/reports",
                "repositories": [
                    {"type": "path", "url": "../greet", "options": {"symlink": false}},
                    {"packagist.org": false}
                ],
                "require": {"cedar/greet": "1.0.0"},
                "autoload": {"classmap": ["Reports.php"]},
                "scripts": {
                    "at-php": "@php -r \"echo PHP_BINARY;\"",
                    "plain-php": "php -r \"echo PHP_BINARY;\"",
                    "nested-php": "@php nested.php",
                    "composers-php": "Cedar\\Reports::printPhp",
                    "package-command": "greet",
                    "at-composer": "@composer --version",
                    "plain-composer": "composer --version",
                    "arguments": "@php arguments.php",
                    "fail": "@php -r \"exit(7);\"",
                    "update-composer": "@composer self-update",
                    "wait": "@php wait.php",
                },
            })
            .to_string(),
        )
        .expect("composer.json");
        for (file, code) in [
            ("nested.php", "passthru('php -r \"echo PHP_BINARY;\"');"),
            (
                "Reports.php",
                "namespace Cedar;\n\nfinal class Reports\n{\n    \
                 public static function printPhp(): void\n    {\n        \
                 echo PHP_BINARY;\n    }\n}",
            ),
        ] {
            let code = format!("<?php\n\ndeclare(strict_types=1);\n\n{code}\n");
            fs::write(project.join(file), code).expect(file);
        }
        fs::write(
            greet.join("composer.json"),
            json!({"name": "cedar/greet", "version": "1.0.0", "bin": ["bin/greet"]}).to_string(),
        )
        .expect("the package's composer.json");
        fs::write(
            greet.join("bin/greet"),
            "#!/usr/bin/env php\n<?php\n\ndeclare(strict_types=1);\n\necho PHP_BINARY;\n",
        )
        .expect("the package's command");

        Self { root }
    }

    fn installed() -> Self {
        let project = Self::new();
        let output = project.composer(&["install"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        project
    }

    /// Installs a build of this PHP under `name` and returns its executable.
    #[cfg(unix)]
    fn install_build(&self, name: &str) -> PathBuf {
        let store = self.home().join("ripht/builds");
        let id = support::install_unselected_build(&store, |root| {
            support::write_bundle_with_worker_binary(
                root,
                Path::new(env!("CARGO_BIN_EXE_ripht")),
                ripht::execution::PHP_VERSION,
            );
        });
        support::open_store(&store)
            .expect("the store")
            .name_build(
                &ripht_runtime_manifest::BuildName::parse(name).expect("build name"),
                &id,
            )
            .expect("the build's name");
        fs::canonicalize(&store)
            .expect("the store")
            .join("generations")
            .join(id.as_str())
            .join(support::WORKER)
    }

    fn directory(&self) -> PathBuf {
        self.root.path().join("project")
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn ripht(&self) -> Command {
        self.command(env!("CARGO_BIN_EXE_ripht"))
    }

    /// `program` in the project, with only the variables that Composer and the system need.
    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.directory())
            .env_clear()
            .env("HOME", self.home())
            .env("RIPHT_HOME", self.home().join("ripht"))
            .env("COMPOSER_HOME", self.home().join("composer"))
            .env("COMPOSER_CACHE_DIR", self.home().join("composer-cache"))
            .env("COMPOSER_ALLOW_SUPERUSER", "1")
            .env("COMPOSER_DISABLE_NETWORK", "1")
            .env("COMPOSER_NO_INTERACTION", "1")
            .stdin(Stdio::null());
        #[cfg(unix)]
        command.env("PATH", "/usr/bin:/bin");
        #[cfg(windows)]
        for name in ["PATH", "SystemRoot", "ComSpec", "PATHEXT", "TEMP", "TMP"] {
            command.envs(std::env::var_os(name).map(|value| (name, value)));
        }
        command
    }

    fn composer(&self, arguments: &[&str]) -> Output {
        self.ripht()
            .arg("composer")
            .args(arguments)
            .output()
            .expect("ripht runs")
    }

    /// What the project's script `name` prints.
    #[track_caller]
    fn run_script(&self, name: &str, arguments: &[&str]) -> String {
        let output = self.composer(&[&["run-script", name], arguments].concat());
        assert_eq!(output.status.code(), Some(0), "{name}: {output:?}");
        stdout(&output)
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_project_s_scripts_and_package_commands_run_on_ripht() {
    let project = Project::installed();
    let version = format!("Composer version {} ", ripht_composer::VERSION);

    let php = PathBuf::from(project.run_script("at-php", &[]));

    assert_eq!(
        php.file_name(),
        Some(format!("php{EXE_SUFFIX}").as_ref()),
        "{php:?}"
    );
    assert_eq!(
        php.parent().and_then(Path::parent),
        Some(project.home().join("ripht").join("composer").as_path())
    );
    for script in ["plain-php", "package-command"] {
        assert_eq!(Path::new(&project.run_script(script, &[])), php, "{script}");
    }
    for script in ["at-composer", "plain-composer"] {
        let printed = project.run_script(script, &[]);
        assert!(printed.starts_with(&version), "{script}: {printed}");
    }
}

#[test]
fn composer_gets_its_arguments_as_they_are() {
    let project = Project::new();
    fs::write(project.directory().join("other.toml"), "").expect("configuration");
    fs::write(
        project.directory().join("arguments.php"),
        "<?php\n\necho implode('|', array_slice($argv, 1));\n",
    )
    .expect("arguments.php");
    let version = format!("Composer version {} ", ripht_composer::VERSION);

    for before in [
        &[][..],
        &["--config", "other.toml"],
        &["--config=other.toml"],
    ] {
        for (arguments, printed) in [
            (&["--version"][..], &*version),
            (&["-V"], &version),
            (&["--help"], "Description:\n"),
            (&["install", "--help"], "Description:\n"),
        ] {
            let output = project
                .ripht()
                .args(before)
                .arg("composer")
                .args(arguments)
                .output()
                .expect("ripht runs");

            assert_eq!(output.status.code(), Some(0), "{arguments:?}: {output:?}");
            let stdout = stdout(&output);
            assert!(stdout.starts_with(printed), "{arguments:?}: {stdout}");
        }
    }
    assert_eq!(
        project.run_script("arguments", &["--", "--help", "--config=a", "--", "b"]),
        "--help|--config=a|--|b"
    );
}

#[test]
fn the_exit_code_is_composer_s() {
    let project = Project::installed();

    for (arguments, code) in [
        (&["show"][..], 0),
        (&["no-such-command"], 1),
        (&["require", "--dry-run", "cedar/missing:1.0.0"], 2),
        (&["run-script", "fail"], 7),
    ] {
        let output = project.composer(arguments);

        assert_eq!(
            output.status.code(),
            Some(code),
            "{arguments:?}: {output:?}"
        );
    }
}

#[test]
fn composer_updates_only_with_ripht() {
    let project = Project::new();
    let refusal = format!(
        "Composer {} is part of this program and updates with it.\n",
        ripht_composer::VERSION
    );

    for arguments in [&["self-update"][..], &["run-script", "update-composer"]] {
        let output = project.composer(arguments);

        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        let stderr = stderr(&output);
        assert!(stderr.contains(&refusal), "{arguments:?}: {stderr}");
    }
}

#[test]
fn a_run_inside_ten_others_names_what_to_look_for() {
    let project = Project::new();

    let output = project
        .ripht()
        .args(["composer", "--version"])
        .env("RIPHT_COMPOSER_DEPTH", "10")
        .output()
        .expect("ripht composer");

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        stderr(&output),
        "error: Ripht cannot start Composer: 10 runs of it are open inside each other; look in \
         composer.json for a script that starts this program, which runs Composer again\n"
    );
}

#[test]
fn a_directory_that_ripht_cannot_write_is_named() {
    let project = Project::new();
    let home = project.home().join("ripht");
    fs::create_dir(&home).expect("Ripht's home");
    fs::write(home.join("composer"), "a file").expect("a file in the way");

    let output = project.composer(&["--version"]);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = stderr(&output);
    let named = format!(
        "error: Ripht cannot prepare Composer in {}: ",
        home.join("composer").display()
    );
    assert!(stderr.starts_with(&named), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}

/// Ripht compares only the size of `php.exe`.
#[cfg(windows)]
#[test]
fn a_php_that_windows_cannot_start_names_the_directory_to_delete() {
    let project = Project::new();
    let composer = project.home().join("ripht").join("composer");
    assert!(project.composer(&["--version"]).status.success());
    let directory = fs::read_dir(&composer)
        .expect("Composer's directory")
        .map(|entry| entry.expect("an entry").path())
        .find(|entry| entry.join("php.exe").is_file())
        .expect("a directory with php.exe");
    let php = directory.join("php.exe");
    let size = fs::metadata(&php).expect("php.exe").len();
    fs::remove_file(&php).expect("php.exe can be deleted");
    fs::File::create(&php)
        .and_then(|php| php.set_len(size))
        .expect("a damaged php.exe");

    let output = project.composer(&["--version"]);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = stderr(&output);
    let advice = format!(
        "Delete '{}' and run the command again.",
        directory.display()
    );
    assert!(stderr.contains(&advice), "{stderr}");
    fs::remove_dir_all(&directory).expect("the directory can be deleted");
    assert!(project.composer(&["--version"]).status.success());
}

/// On Windows, PHP is part of `ripht.exe`.
#[cfg(unix)]
#[test]
fn composer_and_its_scripts_run_on_the_php_that_was_selected_at_the_start() {
    let project = Project::installed();
    let in_ripht = fs::canonicalize(env!("CARGO_BIN_EXE_ripht")).expect("ripht");
    let installed = project.install_build("cedar");
    let root = project.root.path();
    let other = root.join("other");
    fs::create_dir(&other).expect("another directory");
    let selects_a_build = "[php]\nbuild = \"cedar\"\n";
    let started = |directory: &Path, before: &[&str], script: &str| {
        let output = project
            .ripht()
            .current_dir(directory)
            .args(before)
            .args(["composer", "--working-dir=../project", "run-script", script])
            .output()
            .expect("ripht runs");
        assert_eq!(output.status.code(), Some(0), "{script}: {output:?}");
        fs::canonicalize(stdout(&output)).expect("php")
    };

    for (project_config, other_config, directory, before, php) in [
        (
            selects_a_build,
            "",
            project.directory(),
            &[][..],
            &installed,
        ),
        (selects_a_build, "", other.clone(), &[], &in_ripht),
        ("", selects_a_build, other.clone(), &[], &installed),
        (
            selects_a_build,
            "",
            project.directory(),
            &["--config=../other/ripht.toml"],
            &in_ripht,
        ),
        (
            "",
            selects_a_build,
            project.directory(),
            &["--config=../other/ripht.toml"],
            &installed,
        ),
    ] {
        fs::write(project.directory().join("ripht.toml"), project_config).expect("ripht.toml");
        fs::write(other.join("ripht.toml"), other_config).expect("ripht.toml");

        for script in [
            "composers-php",
            "at-php",
            "plain-php",
            "nested-php",
            "package-command",
        ] {
            assert_eq!(
                started(&directory, before, script),
                *php,
                "{script} in {directory:?} with {before:?}"
            );
        }
    }
}

#[cfg(unix)]
mod terminal {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Child;
    use std::thread;
    use std::time::{Duration, Instant};

    use nix::pty::{OpenptyResult, openpty};

    use super::*;

    const LIMIT: Duration = Duration::from_secs(30);

    /// A shell that runs `ripht composer` in a terminal of its own. The end of the test kills
    /// what is left.
    struct Shell {
        child: Child,
        window: Option<File>,
    }

    impl Shell {
        /// Waits until the script that Composer runs is waiting.
        fn waiting(project: &Project) -> Self {
            fs::write(
                project.directory().join("wait.php"),
                "<?php\n\ntouch('waiting');\nsleep(60);\n",
            )
            .expect("wait.php");
            let OpenptyResult { master, slave } = openpty(None, None).expect("open a pty");
            // SAFETY: fcntl changes only this descriptor's flags. A copy in `ripht` would keep
            // the terminal open.
            let kept = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            assert_eq!(kept, 0);
            let mut command = project.command("/bin/sh");
            command
                .args(["-c", "\"$0\" composer run-script wait; exit 9"])
                .arg(env!("CARGO_BIN_EXE_ripht"))
                .env("TERM", "xterm")
                .stdin(slave.try_clone().expect("stdin"))
                .stdout(slave.try_clone().expect("stdout"))
                .stderr(slave);
            // SAFETY: the closure makes only async-signal-safe system calls.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1
                        || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1
                        || libc::signal(libc::SIGHUP, libc::SIG_DFL) == libc::SIG_ERR
                        || libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let shell = Self {
                child: command.spawn().expect("the shell starts"),
                window: Some(File::from(master)),
            };
            wait_until("the script waits", || {
                project.directory().join("waiting").exists()
            });
            shell
        }

        /// Asserts that `signal` ended the shell and that nothing it started is left.
        fn assert_ended_by(&mut self, signal: libc::c_int) {
            let status = support::exit_within(&mut self.child, LIMIT);
            assert_eq!(status.signal(), Some(signal), "{status}");
            wait_until("no process is left", || !self.has_process());
        }

        fn has_process(&self) -> bool {
            // SAFETY: signal 0 only asks whether the group has a process.
            unsafe { libc::kill(-self.group(), 0) == 0 }
        }

        /// `setsid` gave the process group the PID of the shell.
        fn group(&self) -> libc::pid_t {
            libc::pid_t::try_from(self.child.id()).expect("PID")
        }
    }

    impl Drop for Shell {
        fn drop(&mut self) {
            // On macOS, a program with unread output stays until its terminal closes.
            drop(self.window.take());
            // SAFETY: the group is the one this test started.
            unsafe { libc::kill(-self.group(), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }

    #[track_caller]
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let until = Instant::now() + LIMIT;
        while !done() {
            assert!(Instant::now() < until, "timed out waiting until {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn ctrl_c_ends_composer_and_its_script() {
        let project = Project::new();
        let mut shell = Shell::waiting(&project);
        let window = shell.window.as_ref().expect("the terminal is open");
        let mut shown = window.try_clone().expect("the terminal's output");
        thread::spawn(move || while matches!(shown.read(&mut [0; 4096]), Ok(1..)) {});

        (&*window).write_all(b"\x03").expect("press Ctrl-C");

        shell.assert_ended_by(libc::SIGINT);
    }

    #[test]
    fn closing_the_terminal_ends_composer_and_its_script() {
        let project = Project::new();
        let mut shell = Shell::waiting(&project);

        drop(shell.window.take());

        shell.assert_ended_by(libc::SIGHUP);
    }
}
