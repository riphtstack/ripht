//! A program that runs Composer on its own PHP. Its directory is given as a relative path with a
//! space and a quote in its name, and no other `php` or `composer` comes first on `PATH`.

use std::env::{self, consts::EXE_SUFFIX};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::Barrier;
use std::thread;

use ripht::command::run_if_named_php;
use ripht::composer::Composer;
use serde_json::json;

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

const ROLE: &str = "CEDAR_ROLE";
const CEDAR: &str = "Cedar's tools";
/// Makes this program only prepare Composer. An argument reaches a process that has no
/// environment.
const PREPARE_ONLY: &str = "prepare-composer-only";
/// Has one byte for each start of the program that runs Composer again.
const STARTS: &str = "starts";

fn main() -> Outcome<ExitCode> {
    if env::args_os().any(|argument| argument == PREPARE_ONLY) {
        return Ok(prepare_only());
    }
    let role = env::var(ROLE).unwrap_or_default();
    if let Some(code) = run_if_named_php() {
        return Ok(code);
    }
    match role.as_str() {
        #[cfg(windows)]
        "presses ctrl-c" => {
            let pid = env::args().nth(1).ok_or("a process ID")?.parse()?;
            terminal::press_ctrl_c_on(pid)?;
            Ok(ExitCode::SUCCESS)
        }
        "waits for composer" => {
            #[cfg(windows)]
            terminal::accept_ctrl_c()?;
            let status = Composer::in_dir(CEDAR)?
                .command()
                .args(env::args_os().skip(1))
                .status()?;
            Ok(ExitCode::from(u8::try_from(
                status.code().ok_or("Composer ended by a signal")?,
            )?))
        }
        "runs composer again" => run_composer_again(),
        "checks" => {
            check()?;
            eprintln!("composer_program: passed");
            Ok(ExitCode::SUCCESS)
        }
        _ => {
            let root = tempfile::tempdir()?;
            let status = clean(Command::new(env::current_exe()?), root.path())
                .env(ROLE, "checks")
                .status()?;
            Ok(if status.success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

/// `command` in `root`, with only the variables that Composer and the system need.
fn clean(mut command: Command, root: &Path) -> Command {
    command
        .current_dir(root)
        .env_clear()
        .env("HOME", root.join("home"))
        .env("COMPOSER_HOME", root.join("composer-home"))
        .env("COMPOSER_CACHE_DIR", root.join("composer-cache"))
        .env("COMPOSER_ALLOW_SUPERUSER", "1")
        .env("COMPOSER_DISABLE_NETWORK", "1")
        .env("COMPOSER_NO_INTERACTION", "1");
    #[cfg(unix)]
    command.env("PATH", "/usr/bin:/bin");
    #[cfg(windows)]
    for name in ["PATH", "SystemRoot", "ComSpec", "PATHEXT", "TEMP", "TMP"] {
        command.envs(env::var_os(name).map(|value| (name, value)));
    }
    command
}

fn check() -> Outcome {
    write_project()?;
    let composer = Composer::in_dir(CEDAR)?;

    the_directory_holds_php_and_composer(&composer)?;
    composer_installs_a_project(&composer)?;
    scripts_and_package_commands_run_on_this_program(&composer)?;
    exit_codes_are_composers(&composer)?;
    self_update_is_refused(&composer)?;
    php_runs_a_script(&composer)?;
    php_starts_without_a_warning(&composer)?;
    changed_files_are_written_again(&composer)?;
    #[cfg(unix)]
    a_right_link_stays_when_a_script_changed(&composer)?;
    many_threads_can_prepare_one_directory()?;
    a_program_that_does_not_run_as_php_is_refused(&composer)?;
    a_script_can_start_this_program(&composer)?;
    a_script_that_starts_this_program_again_and_again_is_refused()?;
    a_directory_that_path_cannot_hold_is_refused()?;
    #[cfg(unix)]
    {
        scripts_find_system_commands_without_path()?;
        a_read_only_directory_that_holds_the_files_is_enough()?;
        a_directory_that_cannot_be_written_is_named()?;
    }
    ctrl_c::ends_a_script()?;
    ctrl_c::ends_a_download()
}

fn write_project() -> Outcome {
    let run = |method: &str| format!("Cedar\\Reports::{method}");
    let shown = if cfg!(windows) {
        "echo %PHP_BINARY%"
    } else {
        "echo $PHP_BINARY"
    };
    let program = env::current_exe()?;
    let program = program.display();
    fs::create_dir("home")?;
    fs::create_dir_all("project/src")?;
    fs::create_dir_all("greet/bin")?;
    fs::write(
        "project/composer.json",
        json!({
            "name": "cedar/reports",
            "repositories": [
                {"type": "path", "url": "../greet", "options": {"symlink": false}},
                {"packagist.org": false}
            ],
            "require": {"cedar/greet": "1.0.0"},
            "autoload": {"psr-4": {"Cedar\\": "src/"}},
            "scripts": {
                "at-php-code": "@php -r \"echo PHP_BINARY;\"",
                "at-php-command": "@php vendor/bin/greet",
                "at-composer": "@composer --version",
                "plain-composer": "composer --version",
                "shell-composer": "cd . && composer --version",
                "shown-binary": shown,
                "package-command": "greet",
                "php-code": "php -r \"echo PHP_BINARY;\"",
                "exec-binary": run("execBinary"),
                "exec-php": run("execPhp"),
                "fail": "@php -r \"exit(7);\"",
                "update-composer": "@composer self-update",
                "system-command": "ls",
                "this-program": format!("cd .. && \"{program}\" {PREPARE_ONLY}"),
                "this-program-again": format!("cd .. && \"{program}\""),
            },
        })
        .to_string(),
    )?;
    fs::write(
        "project/src/Reports.php",
        r#"<?php

declare(strict_types=1);

namespace Cedar;

final class Reports
{
    public static function execBinary(): void
    {
        self::printOutput(escapeshellarg(PHP_BINARY));
    }

    public static function execPhp(): void
    {
        self::printOutput('php');
    }

    private static function printOutput(string $php): void
    {
        exec("{$php} -r \"echo PHP_BINARY;\"", $lines, $code);
        echo implode("\n", $lines), $code === 0 ? '' : " ended with {$code}";
    }
}
"#,
    )?;
    fs::write(
        "greet/composer.json",
        json!({"name": "cedar/greet", "version": "1.0.0", "bin": ["bin/greet"]}).to_string(),
    )?;
    fs::write(
        "greet/bin/greet",
        "#!/usr/bin/env php\n<?php\n\ndeclare(strict_types=1);\n\necho PHP_BINARY;\n",
    )?;
    Ok(())
}

fn the_directory_holds_php_and_composer(composer: &Composer) -> Outcome {
    let php = php(composer);
    let program_dir = php.parent().ok_or("php has a directory")?;
    let id = program_dir
        .file_name()
        .ok_or("the directory has a name")?
        .to_string_lossy();

    assert_eq!(program_dir.parent(), Some(cedar()?.as_path()));
    assert_eq!(id.len(), 16, "{id}");
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()), "{id}");
    let mut expected = vec!["composer".to_owned(), format!("php{EXE_SUFFIX}")];
    if cfg!(windows) {
        expected.insert(1, "composer.bat".to_owned());
    }
    assert_eq!(names(program_dir)?, expected);
    assert_eq!(names(&cedar()?)?.len(), 2, "one PHAR, one program");
    Ok(())
}

fn composer_installs_a_project(composer: &Composer) -> Outcome {
    let output = in_project(composer.command().arg("install"))?;

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(Path::new("project/vendor/bin/greet").is_file());
    Ok(())
}

fn scripts_and_package_commands_run_on_this_program(composer: &Composer) -> Outcome {
    let php = php(composer).display().to_string();
    let version = format!("Composer version {} ", ripht_composer::VERSION);

    for (script, printed) in [
        ("at-php-code", &php),
        ("at-php-command", &php),
        ("at-composer", &version),
        ("plain-composer", &version),
        ("shell-composer", &version),
        ("shown-binary", &php),
        ("package-command", &php),
        ("php-code", &php),
        ("exec-binary", &php),
        ("exec-php", &php),
    ] {
        let output = in_project(composer.command().args(["run-script", script]))?;

        assert_eq!(output.status.code(), Some(0), "{script}: {output:?}");
        let stdout = text(&output.stdout);
        if printed == &php {
            assert_eq!(stdout.trim_end(), printed, "{script}: {output:?}");
        } else {
            assert!(stdout.starts_with(printed), "{script}: {output:?}");
        }
    }
    Ok(())
}

fn exit_codes_are_composers(composer: &Composer) -> Outcome {
    let missing = ["require", "--dry-run", "cedar/missing:1.0.0"];
    for (arguments, code) in [
        (&["show"][..], 0),
        (&["no-such-command"], 1),
        (&missing, 2),
        (&["run-script", "fail"], 7),
    ] {
        let output = in_project(composer.command().args(arguments))?;

        assert_eq!(
            output.status.code(),
            Some(code),
            "{arguments:?}: {output:?}"
        );
    }
    Ok(())
}

fn self_update_is_refused(composer: &Composer) -> Outcome {
    let refusal = format!(
        "Composer {} is part of this program and updates with it.\n",
        ripht_composer::VERSION
    );

    for arguments in [
        &["self-update"][..],
        &["selfupdate", "--rollback"],
        &["--no-interaction", "self-update"],
        &["run-script", "update-composer"],
    ] {
        let output = in_project(composer.command().args(arguments))?;

        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        let stderr = text(&output.stderr);
        assert!(stderr.contains(&refusal), "{arguments:?}: {stderr}");
    }
    Ok(())
}

fn php_runs_a_script(composer: &Composer) -> Outcome {
    let output = in_project(composer.php().args(["vendor/bin/greet"]))?;
    assert_eq!(text(&output.stdout), php(composer).display().to_string());

    let code = "passthru('php -r \"echo getenv(\\'PHP_BINARY\\');\"');";
    let output = in_project(composer.php().args(["-r", code]))?;
    assert_eq!(text(&output.stdout), php(composer).display().to_string());
    Ok(())
}

fn changed_files_are_written_again(composer: &Composer) -> Outcome {
    let php = php(composer);
    let program_dir = php.parent().ok_or("php has a directory")?;
    fs::remove_file(&php)?;
    fs::write(&php, "another php")?;
    fs::write(program_dir.join("composer"), "<?php exit(9);")?;

    let composer = Composer::in_dir(CEDAR)?;

    let output = in_project(composer.command().arg("--version"))?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(names(program_dir)?.len(), if cfg!(windows) { 3 } else { 2 });
    Ok(())
}

/// macOS can refuse to start a program while its link is replaced.
#[cfg(unix)]
fn a_right_link_stays_when_a_script_changed(composer: &Composer) -> Outcome {
    use std::os::unix::fs::MetadataExt;

    let php = php(composer);
    let link = fs::symlink_metadata(&php)?.ino();
    fs::write(php.with_file_name("composer"), "<?php exit(9);")?;

    let composer = Composer::in_dir(CEDAR)?;

    let output = in_project(composer.command().arg("--version"))?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(fs::symlink_metadata(&php)?.ino(), link, "the same link");
    Ok(())
}

fn many_threads_can_prepare_one_directory() -> Outcome {
    let start = Barrier::new(20);

    thread::scope(|scope| {
        let threads: Vec<_> = (0..20)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    Composer::in_dir("shared")?.php().arg("-v").output()
                })
            })
            .collect();
        for thread in threads {
            let output = thread.join().expect("the thread ends")?;
            assert!(output.status.success(), "{output:?}");
        }
        Ok(())
    })
}

fn php_starts_without_a_warning(composer: &Composer) -> Outcome {
    let output = in_project(composer.php().arg("-i"))?;

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(text(&output.stderr), "");
    let stdout = text(&output.stdout);
    assert!(stdout.starts_with("phpinfo()\n"), "{stdout}");
    Ok(())
}

/// Starts no process, so a test that starts it ends even when nothing refuses it.
fn prepare_only() -> ExitCode {
    match Composer::in_dir(CEDAR) {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            println!("{error}");
            ExitCode::from(3)
        }
    }
}

fn a_program_that_does_not_run_as_php_is_refused(composer: &Composer) -> Outcome {
    let without_environment = || {
        let mut php = composer.php();
        php.env_clear();
        php
    };
    let mut only_the_name = Command::new(php(composer));
    only_the_name.env_clear();
    let mut wrapped = Command::new(env::current_exe()?);
    wrapped.args(composer.php().get_args());

    for (name, mut program) in [
        ("php", composer.php()),
        ("no environment", without_environment()),
        ("only the name", only_the_name),
        ("a wrapper", wrapped),
        #[cfg(unix)]
        ("another name", renamed(composer.php())),
        #[cfg(unix)]
        (
            "another name, no environment",
            renamed(without_environment()),
        ),
    ] {
        let output = program.arg(PREPARE_ONLY).output()?;

        assert_eq!(output.status.code(), Some(3), "{name}: {output:?}");
        assert_eq!(
            text(&output.stdout),
            "this program was started as php and did not run PHP; call \
             ripht::command::run_if_named_php first in main, and keep the arg0 of the command\n",
            "{name}"
        );
    }
    Ok(())
}

#[cfg(unix)]
fn renamed(mut php: Command) -> Command {
    use std::os::unix::process::CommandExt;

    php.arg0("cedar");
    php
}

fn a_script_can_start_this_program(composer: &Composer) -> Outcome {
    let output = in_project(composer.command().args(["run-script", "this-program"]))?;

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    Ok(())
}

/// Runs a script that starts this program again. It ends by itself after a few starts, so a test
/// that starts it ends even when nothing refuses it.
fn run_composer_again() -> Outcome<ExitCode> {
    let mut starts = File::options().create(true).append(true).open(STARTS)?;
    starts.write_all(b".")?;
    if starts.metadata()?.len() > 14 {
        return Err("Composer was never refused".into());
    }
    let status = Composer::in_dir(CEDAR)?
        .command()
        .args(["--working-dir=project", "run-script", "this-program-again"])
        .status()?;
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn a_script_that_starts_this_program_again_and_again_is_refused() -> Outcome {
    let output = Command::new(env::current_exe()?)
        .env(ROLE, "runs composer again")
        .output()?;

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains(
            "cannot start Composer: 10 runs of it are open inside each other; look in \
             composer.json for a script that starts this program, which runs Composer again"
        ),
        "{stderr}"
    );
    assert_eq!(fs::metadata(STARTS)?.len(), 11, "ten runs of Composer");
    Ok(())
}

fn a_directory_that_path_cannot_hold_is_refused() -> Outcome {
    let named = if cfg!(windows) { "a\"b" } else { "a:b" };

    let error = Composer::in_dir(named).expect_err("PATH cannot hold it");

    assert!(
        error.to_string().starts_with("cannot prepare Composer in "),
        "{error}"
    );
    assert!(!Path::new(named).exists(), "nothing is written");
    Ok(())
}

#[cfg(unix)]
fn scripts_find_system_commands_without_path() -> Outcome {
    let output = Command::new(env::current_exe()?)
        .args(["--working-dir=project", "run-script", "system-command"])
        .env(ROLE, "waits for composer")
        .env_remove("PATH")
        .output()?;

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    Ok(())
}

#[cfg(unix)]
fn a_read_only_directory_that_holds_the_files_is_enough() -> Outcome {
    let program_dir = php(&Composer::in_dir(CEDAR)?).with_file_name("");
    let directories = [cedar()?, program_dir];
    for directory in &directories {
        set_mode(directory, 0o555)?;
    }

    let composer = Composer::in_dir(CEDAR).map(|composer| composer.command().arg("-V").output());

    for directory in &directories {
        set_mode(directory, 0o755)?;
    }
    let output = composer??;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

#[cfg(unix)]
fn a_directory_that_cannot_be_written_is_named() -> Outcome {
    fs::create_dir("locked")?;
    set_mode(Path::new("locked"), 0o555)?;

    let error = Composer::in_dir("locked/composer").expect_err("nothing can be written");

    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        error.to_string(),
        format!(
            "cannot prepare Composer in {}: Permission denied (os error 13)",
            env::current_dir()?.join("locked/composer").display()
        )
    );
    assert!(error.source().is_none(), "the text holds the cause");
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn php(composer: &Composer) -> PathBuf {
    composer.php().get_program().into()
}

fn cedar() -> io::Result<PathBuf> {
    Ok(env::current_dir()?.join(CEDAR))
}

fn names(directory: &Path) -> io::Result<Vec<String>> {
    let mut names = fs::read_dir(directory)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

fn in_project(command: &mut Command) -> io::Result<Output> {
    command
        .current_dir(env::current_dir()?.join("project"))
        .stdin(Stdio::null())
        .output()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Ctrl-C in a terminal that this program and Composer share.
mod ctrl_c {
    use std::fs;
    use std::io::{ErrorKind, Read};
    use std::net::TcpListener;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::Outcome;
    use super::terminal::InTerminal;

    const LIMIT: Duration = Duration::from_secs(30);

    pub(super) fn ends_a_script() -> Outcome {
        let server = TcpListener::bind("127.0.0.1:0")?;
        fs::create_dir("report")?;
        fs::write(
            "report/composer.json",
            json!({"scripts": {"report": "@php report.php"}}).to_string(),
        )?;
        fs::write(
            "report/report.php",
            format!(
                "<?php\n\ndeclare(strict_types=1);\n\n\
                 $server = stream_socket_client('tcp://{}');\nsleep(60);\ntouch('finished');\n",
                server.local_addr()?
            ),
        )?;

        ends(&server, &["--working-dir=report", "run-script", "report"])?;

        assert!(!Path::new("report/finished").exists());
        Ok(())
    }

    pub(super) fn ends_a_download() -> Outcome {
        let server = TcpListener::bind("127.0.0.1:0")?;
        fs::create_dir("download")?;
        fs::write(
            "download/composer.json",
            json!({
                "config": {"secure-http": false},
                "repositories": [
                    {"type": "composer", "url": format!("http://{}", server.local_addr()?)},
                    {"packagist.org": false}
                ],
                "require": {"cedar/slow": "*"},
            })
            .to_string(),
        )?;

        ends(&server, &["--working-dir=download", "update"])
    }

    /// Presses Ctrl-C while the PHP that Composer runs, or Composer itself, waits for `server`.
    fn ends(server: &TcpListener, arguments: &[&str]) -> Outcome {
        server.set_nonblocking(true)?;
        let mut program = InTerminal::start(arguments)?;
        let mut accepted = None;
        wait_until("PHP connects", || {
            accepted = server.accept().ok();
            Ok(accepted.is_some())
        })?;
        let (mut php, _) = accepted.ok_or("PHP connected")?;

        program.press_ctrl_c()?;

        let mut ended = None;
        wait_until("the program ends", || {
            ended = program.child.try_wait()?;
            Ok(ended.is_some())
        })?;
        program.assert_interrupted(ended.ok_or("the program ended")?);
        php.set_nonblocking(false)?;
        php.set_read_timeout(Some(LIMIT))?;
        if let Err(error) = php.read_to_end(&mut Vec::new())
            && matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
        {
            return Err("the PHP that waits for the server did not end".into());
        }
        #[cfg(unix)]
        wait_until("no child is left", || Ok(program.has_no_process()))?;
        Ok(())
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> Outcome<bool>) -> Outcome {
        let until = Instant::now() + LIMIT;
        while !done()? {
            if Instant::now() > until {
                return Err(format!("timed out waiting until {what}").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

#[cfg(unix)]
mod terminal {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, ExitStatus};
    use std::ptr::null_mut;
    use std::thread;

    use super::{Outcome, ROLE};

    /// This program in a terminal of its own, waiting for Composer. What is left of its process
    /// group is killed when the test ends.
    pub(super) struct InTerminal {
        pub(super) child: Child,
        group: libc::pid_t,
        window: File,
    }

    impl InTerminal {
        pub(super) fn start(arguments: &[&str]) -> Outcome<Self> {
            let (window, terminal) = open_terminal()?;
            let mut command = Command::new(std::env::current_exe()?);
            command
                .args(arguments)
                .env(ROLE, "waits for composer")
                .env_remove("COMPOSER_DISABLE_NETWORK")
                .env("TERM", "xterm")
                .stdin(terminal.try_clone()?)
                .stdout(terminal.try_clone()?)
                .stderr(terminal);
            // SAFETY: the closure makes only async-signal-safe system calls.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command.spawn()?;
            let mut shown = window.try_clone()?;
            // It reads what the programs print until the last of them ends.
            thread::spawn(move || while matches!(shown.read(&mut [0; 4096]), Ok(1..)) {});
            Ok(Self {
                group: libc::pid_t::try_from(child.id())?,
                child,
                window,
            })
        }

        pub(super) fn press_ctrl_c(&mut self) -> Outcome {
            Ok(self.window.write_all(b"\x03")?)
        }

        pub(super) fn assert_interrupted(&self, status: ExitStatus) {
            assert_eq!(status.signal(), Some(libc::SIGINT));
        }

        /// Whether its process group is empty.
        pub(super) fn has_no_process(&self) -> bool {
            // SAFETY: signal 0 only asks whether the group has a process.
            let found = unsafe { libc::kill(-self.group, 0) } == 0;
            !found && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
    }

    impl Drop for InTerminal {
        fn drop(&mut self) {
            // SAFETY: the group is the one this test started.
            unsafe { libc::kill(-self.group, libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }

    /// A new pseudo-terminal: the end that shows it, and the end its programs run on.
    fn open_terminal() -> io::Result<(File, OwnedFd)> {
        let (mut window, mut terminal) = (0, 0);
        // SAFETY: openpty writes the two descriptors and takes null for its defaults.
        let opened = unsafe {
            libc::openpty(
                &raw mut window,
                &raw mut terminal,
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if opened != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty has just opened both, and nothing else owns them.
        let (window, terminal) =
            unsafe { (OwnedFd::from_raw_fd(window), OwnedFd::from_raw_fd(terminal)) };
        // A copy in the program would keep the terminal open.
        // SAFETY: fcntl changes only this descriptor's flags.
        if unsafe { libc::fcntl(window.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok((File::from(window), terminal))
    }
}

#[cfg(windows)]
mod terminal {
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, ExitStatus, Stdio};

    use windows_sys::Win32::Foundation::STATUS_CONTROL_C_EXIT;
    use windows_sys::Win32::System::Console::{
        AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_NO_WINDOW};

    use super::{Outcome, ROLE};

    /// This program on a console of its own, waiting for Composer.
    pub(super) struct InTerminal {
        pub(super) child: Child,
    }

    impl InTerminal {
        pub(super) fn start(arguments: &[&str]) -> Outcome<Self> {
            let child = Command::new(std::env::current_exe()?)
                .args(arguments)
                .env(ROLE, "waits for composer")
                .env_remove("COMPOSER_DISABLE_NETWORK")
                .creation_flags(CREATE_NEW_CONSOLE)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            Ok(Self { child })
        }

        /// Starts a helper on the program's console, since a process has only one.
        pub(super) fn press_ctrl_c(&mut self) -> Outcome {
            let status = Command::new(std::env::current_exe()?)
                .arg(self.child.id().to_string())
                .env(ROLE, "presses ctrl-c")
                .creation_flags(CREATE_NO_WINDOW)
                .status()?;
            assert!(status.success(), "{status}");
            Ok(())
        }

        pub(super) fn assert_interrupted(&self, status: ExitStatus) {
            assert_eq!(status.code(), Some(STATUS_CONTROL_C_EXIT), "{status}");
        }
    }

    impl Drop for InTerminal {
        fn drop(&mut self) {
            let _ = self.child.kill();
        }
    }

    /// Lets Ctrl-C end this program and its children, which inherit an earlier refusal.
    pub(super) fn accept_ctrl_c() -> io::Result<()> {
        // SAFETY: the call takes no handler and changes only this process.
        match unsafe { SetConsoleCtrlHandler(None, 0) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    /// Presses Ctrl-C on the console of the process `pid`.
    pub(super) fn press_ctrl_c_on(pid: u32) -> io::Result<()> {
        // SAFETY: the calls change only this process's console, and it ignores Ctrl-C itself.
        let sent = unsafe {
            FreeConsole();
            AttachConsole(pid) != 0
                && SetConsoleCtrlHandler(None, 1) != 0
                && GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) != 0
        };
        if sent {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}
