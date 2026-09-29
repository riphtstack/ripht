//! Runtime binaries and fixture copies for the PHP packages under `php/`.
//!
//! The PHP packages never build Rust. Their tests and examples run against executables this task
//! builds from the workspace and copies into each package: the shipped `ripht` (default features,
//! so the `console` endpoint is on), the test-only `test-host`, and `ripht-console-render`. The
//! console session fixture is copied fresh on every run so a package never tests a stale shape.
//!
//! Each binary is built by its own `cargo build -p <package>` so features never unify across the
//! three packages: the `ripht` placed in `php/` is exactly the `ripht` a user installs. The
//! caller's environment reaches Cargo untouched, including `CARGO_TARGET_DIR` and offline mode.

use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use cargo_metadata::{MetadataCommand, TargetKind};
use clap::Args;

use crate::{DynResult, find_executable};

const SESSION_CONFIG: &str = "crates/ripht-console/tests/fixtures/session-config.json";

/// Build the PHP packages' runtime binaries and fixture copies.
#[derive(Debug, Args)]
pub(crate) struct PhpRuntime {
    /// Build the binaries with the release profile.
    #[arg(long)]
    release: bool,
}

/// One workspace binary the PHP packages execute.
struct RuntimeBinary {
    package: &'static str,
    target: &'static str,
}

const RIPHT: RuntimeBinary = RuntimeBinary {
    package: "ripht-cli",
    target: "ripht",
};
const TEST_HOST: RuntimeBinary = RuntimeBinary {
    package: "ripht-php-test-host",
    target: "test-host",
};
const CONSOLE_RENDER: RuntimeBinary = RuntimeBinary {
    package: "ripht-console",
    target: "ripht-console-render",
};

/// Executables Cargo reported for one run of the task.
struct RuntimeExecutables {
    ripht: PathBuf,
    test_host: PathBuf,
    console_render: PathBuf,
}

/// One file this task writes under `php/`.
struct Install {
    source: PathBuf,
    destination: PathBuf,
}

pub(crate) fn run(args: PhpRuntime) -> DynResult<()> {
    let workspace = crate::workspace_root()?;
    let executables = RuntimeExecutables {
        ripht: build(&workspace, &RIPHT, args.release)?,
        test_host: build(&workspace, &TEST_HOST, args.release)?,
        console_render: build(&workspace, &CONSOLE_RENDER, args.release)?,
    };

    for destination in install_all(&workspace, &executables)? {
        println!("{}", destination.display());
    }
    Ok(())
}

/// Writes every planned file and returns the destinations in the order written.
fn install_all(workspace: &Path, executables: &RuntimeExecutables) -> DynResult<Vec<PathBuf>> {
    let mut written = Vec::new();
    for install in install_plan(workspace, executables) {
        copy(&install)?;
        written.push(install.destination);
    }
    Ok(written)
}

/// The complete set of copies, in the order they are written.
fn install_plan(workspace: &Path, executables: &RuntimeExecutables) -> [Install; 6] {
    let runtime = workspace.join("php/ripht-php");
    let console = workspace.join("php/ripht-php-console");
    let session_config = workspace.join(SESSION_CONFIG);
    let install = |source: &Path, destination: PathBuf| Install {
        source: source.to_path_buf(),
        destination,
    };

    [
        install(&executables.ripht, runtime.join("bin/ripht")),
        install(&executables.ripht, console.join("bin/ripht")),
        install(&executables.test_host, runtime.join("tests/bin/test-host")),
        install(
            &executables.console_render,
            console.join("bin/ripht-console-render"),
        ),
        install(
            &session_config,
            runtime.join("tests/fixtures/session-config.json"),
        ),
        install(
            &session_config,
            console.join("tests/fixtures/session-config.json"),
        ),
    ]
}

/// Writes one planned file, replacing whatever is there.
///
/// The old destination is unlinked before the copy rather than truncated in place. On macOS an
/// in-place overwrite keeps the inode, and the kernel's cached code signature for that inode then
/// no longer matches the new bytes: the next exec of the replaced binary is killed with SIGKILL.
/// A fresh inode avoids that. `fs::copy` carries the source's permission bits, so an executable
/// stays executable.
fn copy(install: &Install) -> DynResult<()> {
    let Install {
        source,
        destination,
    } = install;
    let failed = |step: &str, error: io::Error| {
        io::Error::other(format!(
            "php-runtime: {step} {} -> {} failed: {error}",
            source.display(),
            destination.display()
        ))
    };

    let parent = destination
        .parent()
        .ok_or_else(|| io::Error::other("php-runtime: destination has no parent directory"))?;
    fs::create_dir_all(parent).map_err(|error| failed("create directory for", error))?;

    match fs::remove_file(destination) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed("remove previous copy for", error).into()),
    }

    fs::copy(source, destination).map_err(|error| failed("copy", error))?;
    Ok(())
}

/// Builds one binary alone and returns the executable Cargo reported for it.
fn build(workspace: &Path, binary: &RuntimeBinary, release: bool) -> DynResult<PathBuf> {
    let package_id = MetadataCommand::new()
        .current_dir(workspace)
        .no_deps()
        .exec()?
        .packages
        .into_iter()
        .find(|package| package.name == binary.package)
        .map(|package| package.id.repr)
        .ok_or_else(|| {
            io::Error::other(format!(
                "php-runtime: workspace has no {} package",
                binary.package
            ))
        })?;

    let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo")));
    command
        .current_dir(workspace)
        .args(["build", "--package", binary.package, "--bin", binary.target])
        .arg("--message-format=json-render-diagnostics")
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    if release {
        command.arg("--release");
    }

    let output = command.output().map_err(|error| {
        io::Error::other(format!(
            "php-runtime: could not start cargo for {}: {error}",
            binary.target
        ))
    })?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "php-runtime: build of {} ({}) failed with {}",
            binary.target, binary.package, output.status
        ))
        .into());
    }

    find_executable(
        output.stdout.as_slice(),
        &package_id,
        binary.target,
        &TargetKind::Bin,
    )?
    .ok_or_else(|| {
        io::Error::other(format!(
            "php-runtime: cargo reported no executable for {} ({})",
            binary.target, binary.package
        ))
        .into()
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Task};

    #[cfg(unix)]
    fn executable(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;

        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn cli_parses_php_runtime_with_and_without_release() {
        for (arguments, release) in [
            (&["xtask", "php-runtime"][..], false),
            (&["xtask", "php-runtime", "--release"][..], true),
        ] {
            let Task::PhpRuntime(args) = Cli::try_parse_from(arguments).unwrap().command else {
                panic!("unexpected task for {arguments:?}");
            };
            assert_eq!(args.release, release);
        }
    }

    #[cfg(unix)]
    #[test]
    fn install_writes_every_package_copy_and_keeps_binaries_executable() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path();
        let built = workspace.join("target/debug");
        let executables = RuntimeExecutables {
            ripht: built.join("ripht"),
            test_host: built.join("test-host"),
            console_render: built.join("ripht-console-render"),
        };
        executable(&executables.ripht, b"ripht");
        executable(&executables.test_host, b"test-host");
        executable(&executables.console_render, b"render");
        let fixture = workspace.join(SESSION_CONFIG);
        fs::create_dir_all(fixture.parent().unwrap()).unwrap();
        fs::write(&fixture, b"{\"fresh\":true}").unwrap();

        let stale = workspace.join("php/ripht-php/tests/fixtures/session-config.json");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, b"{\"fresh\":false}").unwrap();
        let running = workspace.join("php/ripht-php/bin/ripht");
        let running_inode = workspace.join("running-inode");
        executable(&running, b"previous ripht");
        fs::hard_link(&running, &running_inode).unwrap();

        let written = install_all(workspace, &executables).unwrap();

        assert_eq!(fs::read(&running_inode).unwrap(), b"previous ripht");

        let fresh: &[u8] = b"{\"fresh\":true}";
        let expected: [(&str, &[u8], bool); 6] = [
            ("php/ripht-php/bin/ripht", b"ripht", true),
            ("php/ripht-php-console/bin/ripht", b"ripht", true),
            ("php/ripht-php/tests/bin/test-host", b"test-host", true),
            (
                "php/ripht-php-console/bin/ripht-console-render",
                b"render",
                true,
            ),
            (
                "php/ripht-php/tests/fixtures/session-config.json",
                fresh,
                false,
            ),
            (
                "php/ripht-php-console/tests/fixtures/session-config.json",
                fresh,
                false,
            ),
        ];
        let relative = written
            .iter()
            .map(|path| path.strip_prefix(workspace).unwrap().to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(relative, expected.map(|(path, _, _)| path));
        for (path, bytes, is_binary) in expected {
            let destination = workspace.join(path);
            assert_eq!(fs::read(&destination).unwrap(), bytes, "{path}");
            if is_binary {
                assert_eq!(mode(&destination), 0o755, "{path}");
            }
        }
    }

    #[test]
    fn a_missing_source_refuses_and_names_the_copy() {
        let root = tempfile::tempdir().unwrap();
        let install = Install {
            source: root.path().join("absent"),
            destination: root.path().join("php/ripht-php/bin/ripht"),
        };

        let error = copy(&install).unwrap_err().to_string();

        assert!(error.starts_with("php-runtime: copy "), "{error}");
        assert!(error.contains("absent"), "{error}");
    }
}
