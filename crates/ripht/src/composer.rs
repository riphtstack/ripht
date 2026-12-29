//! Composer on the PHP in your program.
//!
//! [`Composer::in_dir`] prepares a directory that you name, and [`Composer::command`] starts
//! Composer as a process of its own. Your program must call
//! [`run_if_named_php`](crate::command::run_if_named_php) first in `main`, because Composer and the
//! scripts of a project start PHP again under the name `php`.
//!
//! ```no_run
//! use std::io;
//! use std::process::ExitCode;
//!
//! use ripht::command::run_if_named_php;
//! use ripht::composer::Composer;
//!
//! fn main() -> io::Result<ExitCode> {
//!     if let Some(code) = run_if_named_php() {
//!         return Ok(code);
//!     }
//!
//!     let composer = Composer::in_dir("/var/lib/cedar/composer")?;
//!     let status = composer
//!         .command()
//!         .args(["install", "--no-dev"])
//!         .current_dir("/srv/reports")
//!         .status()?;
//!     println!("Composer ended with {status}");
//!     Ok(ExitCode::SUCCESS)
//! }
//! ```
//!
//! - **Settings**: Composer reads its usual settings, cache and `auth.json`. It needs `HOME`
//!   (`APPDATA` on Windows) or `COMPOSER_HOME`, which a system service often lacks; set
//!   `COMPOSER_HOME` on the command there.
//! - **Updates**: Composer is part of your program, so `composer self-update` ends with exit code
//!   1, and a newer Composer comes with a newer Ripht.
//! - **Ctrl-C**: Composer and your program both receive it. A program that only waits for the
//!   command ends first.
//! - **`sudo`**: On macOS and Linux, Composer runs `sudo -K` when it starts, which ends a cached
//!   `sudo` login. `COMPOSER_ALLOW_SUPERUSER=1` on the command avoids it, and also lets a
//!   project's plugins run when your program runs as root.
//! - **Tests**: An ordinary `#[test]` runs in the test program, which does not run PHP. Start your
//!   program there instead of calling [`Composer::command`].
//! - **Licenses**: The feature adds the
//!   [`ripht-composer`](https://docs.rs/ripht-composer) crate to your program. Ship its
//!   `LICENSES.txt` with your program.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
#[cfg(windows)]
use std::fs::hard_link as link;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::iter;
#[cfg(unix)]
use std::os::unix::fs::symlink as link;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use crate::command::php::{invoked_path, is_executable, is_php_name};

const PHP: &str = if cfg!(windows) { "php.exe" } else { "php" };
const ENTRY: &str = "composer";
/// Where macOS and Linux keep their commands. A shell looks there only when `PATH` is not set.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
/// A setting that PHP ignores. A process with this argument was started to run PHP, even when its
/// name is another one and its environment, with [`DEPTH`], is gone. Its children do not have it.
const STARTED_AS_PHP: &str = "ripht.started_as_php=1";
/// How many runs of Composer are open around a process, each started inside the one before.
const DEPTH: &str = "RIPHT_COMPOSER_DEPTH";
/// A project's own scripts go a few runs deep. Ten mean that a script starts itself again.
const MAX_DEPTH: u32 = 10;
#[cfg(windows)]
const BATCH: (&str, &str) = ("composer.bat", "@\"%~dp0php.exe\" \"%~dp0composer\" %*\r\n");

/// Composer, and a `php` that starts this program, ready in one directory.
#[derive(Clone, Debug)]
pub struct Composer {
    php: PathBuf,
    entry: PathBuf,
    /// `PATH` with the directory of both first.
    path: OsString,
}

impl Composer {
    /// Prepares Composer in `dir`, which is created when it is missing.
    ///
    /// Files that are missing or changed are written, so a read-only `dir` works once it holds
    /// them. Several programs, processes and threads can share `dir`. It takes about 4 MB; on
    /// Windows, a `dir` on another drive than your program also holds a copy of your program.
    /// Delete `dir` when Windows cannot start the `php.exe` there: only its size is checked.
    ///
    /// Name a directory that only its owner can write: anyone else who can write there can change
    /// what your program starts.
    ///
    /// # Errors
    ///
    /// Fails when a file has to be written and `dir` does not allow it, when `PATH` cannot hold
    /// `dir` because of a `:` in its name (`"` on Windows), and in a process that was started as
    /// `php` and did not run PHP: it would start itself again without end. Fails too when ten runs
    /// of Composer are open inside each other, as when a script in `composer.json` starts your
    /// program and your program runs Composer again.
    pub fn in_dir(dir: impl Into<PathBuf>) -> io::Result<Self> {
        if was_started_as_php() {
            return Err(io::Error::other(
                "this program was started as php and did not run PHP; call ripht::command::run_if_named_php first in main, and keep the arg0 of the command",
            ));
        }
        let depth = depth();
        if depth >= MAX_DEPTH {
            return Err(io::Error::other(format!(
                "cannot start Composer: {depth} runs of it are open inside each other; look in composer.json for a script that starts this program, which runs Composer again"
            )));
        }
        let dir = std::path::absolute(dir.into())?;
        let dir = ripht_php_sapi::php_path(&dir);
        Self::prepare(&dir).map_err(|error| cannot_prepare(&dir, &error))
    }

    fn prepare(dir: &Path) -> io::Result<Self> {
        let program = env::current_exe()?;
        let program = program.canonicalize().map_err(|error| {
            io::Error::new(error.kind(), format!("{}: {error}", program.display()))
        })?;
        let program_dir = dir.join(program_id(&program, &program)?);
        let path = env::var_os("PATH").or_else(|| cfg!(unix).then(|| SYSTEM_PATH.into()));
        let path = path.iter().flat_map(env::split_paths);
        let path = env::join_paths(iter::once(program_dir.clone()).chain(path))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;

        ensure_files(dir, &program_dir, &program)?;
        Ok(Self {
            php: program_dir.join(PHP),
            entry: program_dir.join(ENTRY),
            path,
        })
    }

    /// Starts Composer on this program's PHP; add Composer's arguments.
    ///
    /// Composer and the scripts it runs find this `php` and this `composer` first on `PATH`.
    ///
    /// Keep the command's program, `arg0`, arguments and environment, and only add to them. Without
    /// them your program can start itself instead of PHP, again and again without end.
    pub fn command(&self) -> Command {
        let mut command = self.php();
        command.arg(&self.entry);
        command
    }

    /// Starts this program's PHP; add a script and its arguments.
    ///
    /// The script runs on plain PHP, as
    /// [`run_if_named_php`](crate::command::run_if_named_php) describes. Keep this command whole too,
    /// as [`command`](Self::command) says.
    pub fn php(&self) -> Command {
        let mut command = Command::new(&self.php);
        command
            .args(["-d", STARTED_AS_PHP])
            .env("PHP_BINARY", &self.php)
            .env("PATH", &self.path)
            .env(DEPTH, depth().saturating_add(1).to_string());
        command
    }
}

/// Writes the files that [`Composer::in_dir`] needs in `dir` when `program` calls it. On Windows,
/// `program` can still be missing when it will be a hard link to `file`; elsewhere `file` is
/// `program`.
#[doc(hidden)]
pub fn prepare_for(dir: &Path, program: &Path, file: &Path) -> io::Result<()> {
    let dir = ripht_php_sapi::php_path(dir);
    let prepare = || {
        let (Some(directory), Some(name)) = (program.parent(), program.file_name()) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let program = directory.canonicalize()?.join(name);
        let file = if cfg!(windows) { file } else { &program };
        ensure_files(&dir, &dir.join(program_id(&program, file)?), file)
    };
    prepare().map_err(|error| cannot_prepare(&dir, &error))
}

fn cannot_prepare(dir: &Path, error: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot prepare Composer in {}: {error}", dir.display()),
    )
}

/// Whether `argv0` names the `php` that [`Composer::in_dir`] made for this program, in any
/// directory.
#[doc(hidden)]
pub fn is_php_of_composer(argv0: &OsStr) -> bool {
    if !is_php_name(argv0) {
        return false;
    }
    let id = env::current_exe()
        .and_then(|program| program.canonicalize())
        .and_then(|program| program_id(&program, &program));
    match (invoked_path(argv0), id) {
        (Some(php), Ok(id)) => php
            .parent()
            .is_some_and(|directory| directory.ends_with(id)),
        _ => false,
    }
}

fn was_started_as_php() -> bool {
    let mut arguments = env::args_os();
    arguments.next().is_some_and(|name| is_php_name(&name))
        || arguments.any(|argument| argument == STARTED_AS_PHP)
}

fn depth() -> u32 {
    env::var(DEPTH)
        .ok()
        .and_then(|depth| depth.parse().ok())
        .unwrap_or(0)
}

/// Names the directory of `program`. A hard link stays on the old file when an update replaces
/// `program`, so on Windows the name changes with `file`, which `program` is or will be.
fn program_id(program: &Path, file: &Path) -> io::Result<String> {
    let mut hasher = DefaultHasher::new();
    program.hash(&mut hasher);
    if cfg!(windows) {
        let file = fs::metadata(file)?;
        (file.len(), file.modified()?).hash(&mut hasher);
    }
    Ok(format!("{:016x}", hasher.finish()))
}

fn entry_script(phar: &Path, dir: &Path) -> String {
    let phar = phar.strip_prefix(dir).expect("the PHAR is in `dir`");
    include_str!("composer/entry.php")
        .replace("{version}", ripht_composer::VERSION)
        .replace("{phar}", &phar.to_string_lossy())
}

fn ensure_files(dir: &Path, program_dir: &Path, program: &Path) -> io::Result<()> {
    let phar = ripht_composer::ensure_phar(dir)?;
    let scripts = [
        (ENTRY, &*entry_script(&phar, dir)),
        #[cfg(windows)]
        BATCH,
    ];
    ensure_program_dir(program_dir, program, &scripts)
}

/// Puts `scripts`, by name and text, and a link to `program` in `dir`.
fn ensure_program_dir(dir: &Path, program: &Path, scripts: &[(&str, &str)]) -> io::Result<()> {
    if is_ready(dir, program, scripts) {
        return Ok(());
    }

    fs::create_dir_all(dir)?;
    let php = dir.join(PHP);
    // macOS can refuse to start a program while its link is replaced, so a right link stays.
    let is_linked = link(program, &php).is_ok() || links_to(&php, program);
    let staging = TempDir::new_in(dir)?;
    for (name, text) in scripts {
        write_script(&staging.path().join(name), text)?;
    }
    if !is_linked {
        link_or_copy(program, &staging.path().join(PHP))?;
    }
    let names = scripts.iter().map(|(name, _)| *name);
    for name in names.chain((!is_linked).then_some(PHP)) {
        // Windows does not replace a file while it is open, as when another process just wrote it.
        if let Err(error) = fs::rename(staging.path().join(name), dir.join(name))
            && !is_ready(dir, program, scripts)
        {
            return Err(error);
        }
    }
    Ok(())
}

fn is_ready(dir: &Path, program: &Path, scripts: &[(&str, &str)]) -> bool {
    links_to(&dir.join(PHP), program)
        && scripts.iter().all(|(name, text)| {
            let script = dir.join(name);
            is_executable(&script) && fs::read(script).is_ok_and(|bytes| bytes == text.as_bytes())
        })
}

#[cfg(unix)]
fn links_to(php: &Path, program: &Path) -> bool {
    fs::read_link(php).is_ok_and(|target| target == program)
}

/// A hard link and a copy have the size of `program`, and [`program_id`] tells its versions apart.
#[cfg(windows)]
fn links_to(php: &Path, program: &Path) -> bool {
    match (fs::metadata(php), fs::metadata(program)) {
        (Ok(php), Ok(program)) => php.len() == program.len(),
        _ => false,
    }
}

/// A hard link needs no special rights on Windows, but stays on one drive.
fn link_or_copy(program: &Path, php: &Path) -> io::Result<()> {
    let linked = link(program, php);
    if cfg!(windows) {
        linked.or_else(|_| fs::copy(program, php).map(drop))
    } else {
        linked
    }
}

#[cfg(unix)]
fn write_script(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o777)
        .open(path)?
        .write_all(text.as_bytes())
}

#[cfg(windows)]
fn write_script(path: &Path, text: &str) -> io::Result<()> {
    fs::write(path, text)
}
