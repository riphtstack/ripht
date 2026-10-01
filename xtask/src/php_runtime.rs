//! Runtime binaries and fixture copies for the PHP packages under `php/`.
//!
//! The PHP packages never build Rust. Their tests and examples run against executables this task
//! builds from the workspace and copies into each package: the shipped `ripht` (default features,
//! so the `console` endpoint is on), the test-only `test-host`, and `ripht-console-render`. The
//! console session fixture is copied fresh on every run so a package never tests a stale shape.
//! Each installed binary carries the platform's executable suffix, so Windows gets
//! `tests/bin/test-host.exe` where Unix gets `tests/bin/test-host`.
//!
//! Each binary is built by its own `cargo build -p <package>` so features never unify across the
//! three packages: the `ripht` placed in `php/` is exactly the `ripht` a user installs. The
//! caller's environment reaches Cargo untouched, including `CARGO_TARGET_DIR` and offline mode.
//!
//! `--php-version <VERSION>` builds a second `ripht` for an application that needs another PHP
//! version. It builds `ripht` alone, sets `RIPHT_PHP_VERSION` so the SAPI build selects that
//! version's prefix, and installs one file, `php/ripht-php/bin/ripht<VERSION without the dot>`
//! (`8.6` installs `bin/ripht86`). Cargo builds it in `<target dir>/php-<VERSION>`, where the
//! target dir is the caller's `CARGO_TARGET_DIR` or the workspace `target`: one target dir per
//! prefix, so the two builds never overwrite each other's SAPI artifacts. The accepted versions
//! are the SAPI build's `RIPHT_PHP_VERSION` values. The flag refuses to run when the caller sets
//! `RIPHT_PHP_SAPI_PREFIX`, because an explicit prefix wins over the version selector and the
//! installed binary would carry whatever PHP that prefix holds under a name that claims another.

use std::{
    env::{self, consts::EXE_SUFFIX},
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use cargo_metadata::{MetadataCommand, TargetKind};
use clap::Args;
use ripht_runtime_manifest::{
    PHP_PREFIX_ENV, PHP_VERSION_ENV, PHP_VERSION_SELECTORS, PhpVersionSelectionError,
};

use crate::{DynResult, find_executable};

const SESSION_CONFIG: &str = "crates/ripht-console/tests/fixtures/session-config.json";

/// Build the PHP packages' runtime binaries and fixture copies.
#[derive(Debug, Args)]
pub(crate) struct PhpRuntime {
    /// Build the binaries with the release profile.
    #[arg(long)]
    release: bool,
    /// Build only `ripht`, linked against the prefix this PHP version selects, and install it as
    /// `php/ripht-php/bin/ripht<VERSION without the dot>`.
    #[arg(long, value_name = "VERSION")]
    php_version: Option<String>,
}

/// The PHP version one versioned run links `ripht` against, and where Cargo builds it.
#[derive(Debug)]
struct VersionedBuild {
    version: &'static str,
    target_dir: PathBuf,
}

/// Validates a requested version against the caller's environment before anything is built.
fn versioned_build(
    workspace: &Path,
    requested: &str,
    explicit_prefix: Option<&OsStr>,
    caller_target_dir: Option<&Path>,
) -> DynResult<VersionedBuild> {
    if let Some(prefix) = explicit_prefix {
        return Err(io::Error::other(format!(
            "php-runtime: --php-version {requested} refuses {PHP_PREFIX_ENV}={}: an explicit \
             prefix wins over {PHP_VERSION_ENV}, so the installed binary would link that prefix's \
             PHP under a name that claims {requested}; unset {PHP_PREFIX_ENV} to build it",
            prefix.display()
        ))
        .into());
    }

    let Some(version) = PHP_VERSION_SELECTORS
        .into_iter()
        .find(|selector| *selector == requested)
    else {
        let unsupported = PhpVersionSelectionError::Unsupported(requested.to_string());
        return Err(io::Error::other(format!("php-runtime: --php-version: {unsupported}")).into());
    };

    let target_root = caller_target_dir.map_or_else(|| workspace.join("target"), Path::to_path_buf);
    Ok(VersionedBuild {
        version,
        target_dir: target_root.join(format!("php-{version}")),
    })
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
    let written = match args.php_version.as_deref() {
        Some(requested) => {
            let versioned = versioned_build(
                &workspace,
                requested,
                env::var_os(PHP_PREFIX_ENV).as_deref(),
                env::var_os("CARGO_TARGET_DIR").as_deref().map(Path::new),
            )?;
            let ripht = build(&workspace, &RIPHT, args.release, Some(&versioned))?;
            write_all(versioned_install_plan(
                &workspace,
                &ripht,
                versioned.version,
            ))?
        }
        None => {
            let executables = RuntimeExecutables {
                ripht: build(&workspace, &RIPHT, args.release, None)?,
                test_host: build(&workspace, &TEST_HOST, args.release, None)?,
                console_render: build(&workspace, &CONSOLE_RENDER, args.release, None)?,
            };
            install_all(&workspace, &executables)?
        }
    };

    for destination in written {
        println!("{}", destination.display());
    }
    Ok(())
}

/// Writes every planned file and returns the destinations in the order written.
fn install_all(workspace: &Path, executables: &RuntimeExecutables) -> DynResult<Vec<PathBuf>> {
    write_all(install_plan(workspace, executables))
}

/// Copies each install in order and returns the destinations written.
fn write_all(plan: impl IntoIterator<Item = Install>) -> DynResult<Vec<PathBuf>> {
    let mut written = Vec::new();
    for install in plan {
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
        install(
            &executables.ripht,
            runtime.join(executable_path("bin/ripht")),
        ),
        install(
            &executables.ripht,
            console.join(executable_path("bin/ripht")),
        ),
        install(
            &executables.test_host,
            runtime.join(executable_path("tests/bin/test-host")),
        ),
        install(
            &executables.console_render,
            console.join(executable_path("bin/ripht-console-render")),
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

/// A package-relative binary path with the platform's executable suffix.
fn executable_path(path: &str) -> String {
    format!("{path}{EXE_SUFFIX}")
}

/// The single copy of a versioned run: `ripht` beside the default one, suffixed with the version.
fn versioned_install_plan(workspace: &Path, ripht: &Path, version: &str) -> [Install; 1] {
    let name = format!("ripht{}{EXE_SUFFIX}", version.replace('.', ""));
    [Install {
        source: ripht.to_path_buf(),
        destination: workspace.join("php/ripht-php/bin").join(name),
    }]
}

/// Writes one planned file, replacing whatever is there.
///
/// The old destination is unlinked before the copy rather than truncated in place. On macOS an
/// in-place overwrite keeps the inode, and the kernel's cached code signature for that inode then
/// fails to match the new bytes: the next exec of the replaced binary is killed with SIGKILL.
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
fn build(
    workspace: &Path,
    binary: &RuntimeBinary,
    release: bool,
    versioned: Option<&VersionedBuild>,
) -> DynResult<PathBuf> {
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

    let output = build_command(workspace, binary, release, versioned)
        .output()
        .map_err(|error| {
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

/// The `cargo build` for one binary. Only a versioned build adds to the caller's environment.
fn build_command(
    workspace: &Path,
    binary: &RuntimeBinary,
    release: bool,
    versioned: Option<&VersionedBuild>,
) -> Command {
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
    if let Some(VersionedBuild {
        version,
        target_dir,
    }) = versioned
    {
        command
            .env(PHP_VERSION_ENV, version)
            .env("CARGO_TARGET_DIR", target_dir);
    }
    command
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
    fn install_plan_names_every_binary_with_the_platform_suffix() {
        let workspace = Path::new("/workspace");
        let executables = RuntimeExecutables {
            ripht: PathBuf::from("ripht"),
            test_host: PathBuf::from("test-host"),
            console_render: PathBuf::from("ripht-console-render"),
        };

        let destinations = install_plan(workspace, &executables)
            .into_iter()
            .take(4)
            .map(|install| install.destination)
            .collect::<Vec<_>>();

        assert_eq!(
            destinations,
            [
                format!("php/ripht-php/bin/ripht{EXE_SUFFIX}"),
                format!("php/ripht-php-console/bin/ripht{EXE_SUFFIX}"),
                format!("php/ripht-php/tests/bin/test-host{EXE_SUFFIX}"),
                format!("php/ripht-php-console/bin/ripht-console-render{EXE_SUFFIX}"),
            ]
            .map(|path| workspace.join(path))
        );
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

    fn versioned(workspace: &Path) -> VersionedBuild {
        VersionedBuild {
            version: "8.6",
            target_dir: workspace.join("target/php-8.6"),
        }
    }

    fn command_env(command: &Command) -> Vec<(&OsStr, Option<&OsStr>)> {
        command.get_envs().collect()
    }

    #[test]
    fn cli_parses_php_version() {
        let arguments = ["xtask", "php-runtime", "--php-version", "8.6"];
        let Task::PhpRuntime(args) = Cli::try_parse_from(arguments).unwrap().command else {
            panic!("unexpected task for {arguments:?}");
        };
        assert_eq!(args.php_version.as_deref(), Some("8.6"));
        assert!(!args.release);
    }

    #[test]
    fn versioned_install_plan_is_one_copy_to_the_suffixed_ripht() {
        let workspace = Path::new("/workspace");
        let built = workspace.join("target/php-8.6/debug/ripht");

        let plan = versioned_install_plan(workspace, &built, "8.6");

        let [install] = &plan;
        assert_eq!(install.source, built);
        assert_eq!(
            install.destination,
            workspace.join(format!("php/ripht-php/bin/ripht86{EXE_SUFFIX}"))
        );
    }

    #[test]
    fn versioned_build_suffixes_the_caller_target_dir_or_the_workspace_target() {
        let workspace = Path::new("/workspace");

        let default = versioned_build(workspace, "8.6", None, None).unwrap();
        let caller =
            versioned_build(workspace, "8.6", None, Some(Path::new("/elsewhere"))).unwrap();

        assert_eq!(default.version, "8.6");
        assert_eq!(default.target_dir, workspace.join("target/php-8.6"));
        assert_eq!(caller.target_dir, Path::new("/elsewhere/php-8.6"));
    }

    #[test]
    fn versioned_command_builds_only_ripht_with_the_selector_and_its_own_target_dir() {
        let workspace = Path::new("/workspace");
        let versioned = versioned(workspace);

        let command = build_command(workspace, &RIPHT, false, Some(&versioned));

        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            &args[..5],
            ["build", "--package", "ripht-cli", "--bin", "ripht"]
        );
        let env = command_env(&command);
        assert!(env.contains(&(OsStr::new(PHP_VERSION_ENV), Some(OsStr::new("8.6")))));
        assert!(env.contains(&(
            OsStr::new("CARGO_TARGET_DIR"),
            Some(workspace.join("target/php-8.6").as_os_str())
        )));
        assert_eq!(env.len(), 2, "{env:?}");
    }

    #[test]
    fn unversioned_command_passes_the_caller_environment_untouched() {
        let workspace = Path::new("/workspace");

        let command = build_command(workspace, &TEST_HOST, true, None);

        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "build",
                "--package",
                "ripht-php-test-host",
                "--bin",
                "test-host",
                "--message-format=json-render-diagnostics",
                "--release",
            ]
        );
        assert!(command_env(&command).is_empty());
    }

    #[test]
    fn an_explicit_prefix_refuses_the_versioned_build() {
        let error = versioned_build(
            Path::new("/workspace"),
            "8.6",
            Some(OsStr::new("/opt/php")),
            None,
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.starts_with("php-runtime: --php-version 8.6 refuses"),
            "{error}"
        );
        assert!(error.contains(PHP_PREFIX_ENV), "{error}");
        assert!(error.contains("/opt/php"), "{error}");
    }

    #[test]
    fn an_unknown_version_refuses_the_versioned_build() {
        let error = versioned_build(Path::new("/workspace"), "8.7", None, None)
            .unwrap_err()
            .to_string();

        assert!(error.starts_with("php-runtime: --php-version"), "{error}");
        assert!(error.contains("RIPHT_PHP_VERSION_UNSUPPORTED"), "{error}");
        assert!(error.contains("8.5, 8.6"), "{error}");
    }
}
