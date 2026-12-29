//! `ripht setup --from <DIR>`: installs an unpacked Ripht release.
//!
//! Verifies that the release's `runtime/` build matches `bin/ripht` (or
//! `bin/ripht.exe`), publishes the PHP build into the served store under its
//! PHP version name (preserving any existing custom build unless
//! `--replace-existing` is passed or the existing build came from an older
//! Ripht or the replaced launcher), and selects it as the default: always on
//! Windows, elsewhere when none is set. On macOS and Linux, also atomically installs `ripht` and symlinks
//! `php` into the target `bin/` directory (leaving any pre-existing non-Ripht
//! `php` untouched). On Windows, the external installer places `ripht.exe` and
//! `php.exe` after this command publishes the runtime. Everything `ripht serve`
//! and `ripht composer` need in the Ripht home is there afterward, so the home
//! can be read-only.

use std::error::Error;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use ripht::PhpBuild;
use ripht::advanced::build::{BuildLease, BuildStore};
use ripht::execution::PHP_VERSION;
use ripht_runtime_manifest::{BuildId, BuildName};
use serde::Serialize;
#[cfg(unix)]
use tempfile::NamedTempFile;

use crate::bundled::{
    StoreError, Validator, ensure_php_build, executable_digest, repairing, store_failure, verify,
};
use crate::locations::{SERVED_STORE_DIR, home_problem, is_executable, ripht_home};
use crate::made_by::MadeBy;
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase};
use crate::release::RELEASE_TAG;
use crate::waiting::announce_store_wait;
use crate::{emit_json_response, render_problem, write_stdout};

const LAUNCHER: &str = if cfg!(windows) { "ripht.exe" } else { "ripht" };

pub(crate) fn install(
    source: &Path,
    bin: Option<&Path>,
    json: bool,
    replace_existing: bool,
) -> Result<(), Box<dyn Error>> {
    let launcher = source.join("bin").join(LAUNCHER);
    let runtime = source.join("runtime");
    ensure_own_release(source, &runtime, bin).map_err(|problem| {
        render_problem(
            json,
            CommandName::Setup,
            Some(ProblemPhase::Inputs),
            *problem,
        )
    })?;
    #[cfg_attr(
        windows,
        expect(unused_variables, reason = "Windows installs no launcher")
    )]
    let (digest, build) = verify(&launcher, &runtime).map_err(|problem| {
        render_problem(
            json,
            CommandName::Setup,
            Some(ProblemPhase::Inputs),
            *problem,
        )
    })?;
    let home = ripht_home().map_err(|error| {
        render_problem(
            json,
            CommandName::Setup,
            Some(ProblemPhase::Config),
            home_problem(&error),
        )
    })?;
    #[cfg(feature = "composer")]
    crate::composer::bundled::ensure_phar(&home).map_err(|error| {
        render_problem(
            json,
            CommandName::Setup,
            Some(ProblemPhase::Tools),
            crate::composer::bundled::unavailable(error),
        )
    })?;
    let bin = bin.map_or_else(|| home.join("bin"), Path::to_path_buf);
    let directory = std::path::absolute(&bin).map_err(|error| file_problem(json, &bin, &error))?;
    let destination = directory.join(LAUNCHER);
    let release = Release {
        runtime: &runtime,
        build: &build,
        home: &home,
        replace_existing,
        json,
    };

    #[cfg(unix)]
    {
        install_launcher(&release, &launcher, &directory, &destination, &digest)
    }
    #[cfg(windows)]
    {
        publish_only(&release, &launcher, &directory, &destination)
    }
}

/// Refuses a release of another Ripht, whose build this one cannot use. A build
/// that cannot be read is left to `verify`.
fn ensure_own_release(
    source: &Path,
    runtime: &Path,
    #[cfg_attr(
        windows,
        expect(unused_variables, reason = "Windows installs no launcher")
    )]
    bin: Option<&Path>,
) -> Result<(), Box<Problem>> {
    let age = match MadeBy::read(runtime) {
        Ok(MadeBy::Older { .. }) => "an older",
        Ok(MadeBy::Newer { .. }) => "a newer",
        Ok(MadeBy::Same) | Err(_) => return Ok(()),
    };
    let problem = Problem::reported(
        CliProblemCode::SetupReleaseMismatch,
        format!(
            "'{}' holds the release of {age} Ripht, and Ripht {} installs only {RELEASE_TAG}.",
            source.display(),
            env!("CARGO_PKG_VERSION")
        ),
    );
    #[cfg(windows)]
    let problem = problem.advice("Get that one from https://github.com/riphtstack/ripht/releases.");
    #[cfg(unix)]
    let problem = {
        let source = source.display().to_string();
        let mut own_setup = vec![
            format!("{source}/bin/{LAUNCHER}"),
            "setup".to_owned(),
            "--from".to_owned(),
            source,
        ];
        if let Some(bin) = bin {
            own_setup.extend(["--bin".to_owned(), bin.display().to_string()]);
        }
        problem.next(own_setup)
    };
    Err(Box::new(problem))
}

/// The release being installed and how `ripht setup` was asked to install it.
struct Release<'a> {
    runtime: &'a Path,
    build: &'a PhpBuild,
    home: &'a Path,
    replace_existing: bool,
    json: bool,
}

/// What publishing the release's build did to the build named for its PHP version.
struct Published {
    lease: BuildLease,
    /// The name moved from another build to the release's.
    replaced: bool,
    /// The name stayed with another build of the same PHP version.
    kept_existing: bool,
    /// The release's build already held the name.
    #[cfg_attr(unix, expect(dead_code, reason = "only the Windows report names it"))]
    already_installed: bool,
}

impl Release<'_> {
    /// Publishes the release's build and names it for its PHP version. A build
    /// already holding the name keeps it unless its files are gone, it was made
    /// by an older Ripht, it is the build of the launcher being replaced, or
    /// `replace_existing`.
    fn publish(
        &self,
        name: &BuildName,
        previous: Option<&str>,
    ) -> Result<(BuildStore<Validator>, Published), Box<dyn Error>> {
        let store_error = |error: StoreError| store_failure(self.json, CommandName::Setup, &error);
        let validator: Validator = ensure_php_build;
        let store =
            BuildStore::open(self.home.join(SERVED_STORE_DIR), validator).map_err(store_error)?;
        if !self.json {
            announce_store_wait(store.root());
        }
        let published = match store.lease_named(name) {
            Ok(existing) => {
                let made_by = MadeBy::read(existing.path());
                let is_older = matches!(made_by, Ok(MadeBy::Older { .. }));
                let existing_build = PhpBuild::open(existing.path());
                let already_installed = existing_build
                    .as_ref()
                    .is_ok_and(|build| build.metadata() == self.build.metadata());
                let replaces_launcher = !already_installed
                    && previous.is_some_and(|previous| {
                        existing_build.as_ref().is_ok_and(|build| {
                            build.metadata().artifact_digests().worker() == previous
                        })
                    });
                if !already_installed && (self.replace_existing || is_older || replaces_launcher) {
                    self.replace(&store, name, existing.build_id())?
                } else {
                    Published {
                        lease: existing,
                        replaced: false,
                        kept_existing: !already_installed,
                        already_installed,
                    }
                }
            }
            Err(StoreError::BuildMissing { build_id }) => self.replace(&store, name, &build_id)?,
            Err(StoreError::BuildNotFound { .. }) => {
                match store.install_named(self.runtime, name) {
                    Ok(_) | Err(StoreError::BuildNameTaken { .. }) => {}
                    Err(error) => return Err(store_error(error)),
                }
                Published {
                    lease: store.lease_named_worker(name).map_err(store_error)?,
                    replaced: false,
                    kept_existing: false,
                    already_installed: false,
                }
            }
            Err(error) => return Err(store_error(error)),
        };
        Ok((store, published))
    }

    /// Installs the release's build and moves `name` to it from `named`.
    fn replace(
        &self,
        store: &BuildStore<Validator>,
        name: &BuildName,
        named: &BuildId,
    ) -> Result<Published, Box<dyn Error>> {
        let store_error = |error: StoreError| store_failure(self.json, CommandName::Setup, &error);
        let outcome = repairing(store, || store.install(self.runtime).map_err(Box::new))
            .map_err(|error| store_error(*error))?;
        store
            .replace_name(name, named, &outcome.build_id)
            .map_err(store_error)?;
        Ok(Published {
            lease: store.lease_named_worker(name).map_err(store_error)?,
            replaced: true,
            kept_existing: false,
            already_installed: false,
        })
    }
}

/// Installs the launcher at `destination` and the `php` command beside it,
/// with the release's build.
#[cfg(unix)]
fn install_launcher(
    release: &Release<'_>,
    launcher: &Path,
    directory: &Path,
    destination: &Path,
    digest: &str,
) -> Result<(), Box<dyn Error>> {
    let json = release.json;
    fs::create_dir_all(directory).map_err(|error| file_problem(json, directory, &error))?;
    let lock_path = directory.join(".ripht-setup.lock");
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| file_problem(json, &lock_path, &error))?;
    crate::waiting::lock(&lock, !json).map_err(|error| file_problem(json, &lock_path, &error))?;

    let previous =
        installed_launcher(destination).map_err(|error| file_problem(json, destination, &error))?;
    let pending = if previous.as_deref() == Some(digest) {
        None
    } else {
        Some(
            stage_launcher(launcher, directory, digest)
                .map_err(|error| file_problem(json, destination, &error))?,
        )
    };

    let name = BuildName::parse(PHP_VERSION).expect("PHP version is a valid build name");
    let (store, published) = release.publish(&name, previous.as_deref())?;
    // A read-only home can run the build only when this link is there.
    crate::handoff::php_entry(&published.lease).map_err(|problem| {
        render_problem(json, CommandName::Setup, Some(ProblemPhase::Link), *problem)
    })?;

    if let Some(launcher) = pending {
        launcher
            .persist(destination)
            .map_err(|error| file_problem(json, destination, &error.error))?;
    }
    #[cfg(feature = "composer")]
    for program in [destination, &published.lease.worker()] {
        prepare_composer(release, program, program)?;
    }
    let php = directory.join("php");
    let managed_php =
        ensure_php_link(&php, destination).map_err(|error| file_problem(json, &php, &error))?;
    if !json {
        announce_store_wait(store.root());
    }
    let selected = store
        .select_named_if_unset(&name, published.lease.build_id())
        .map_err(|error| store_failure(json, CommandName::Setup, &error))?;
    let Published {
        replaced,
        kept_existing,
        ..
    } = published;
    if json {
        emit_json_response(
            CommandName::Setup,
            true,
            Some(&SetupInstallReport {
                launcher: destination.to_path_buf(),
                php,
                managed_php,
                selected,
                replaced,
                kept_existing,
            }),
            None,
        )?;
    } else {
        write_stdout(|stdout| {
            writeln!(stdout, "Ripht is installed at '{}'.", destination.display())?;
            write_outcome(stdout, &name, replaced, kept_existing)?;
            if let Some(target) = missing_target(&php) {
                writeln!(
                    stdout,
                    "'{}' links to '{}', which does not exist. Delete that link and run this command again to use 'php' from Ripht.",
                    php.display(),
                    target.display()
                )?;
            } else if !managed_php {
                writeln!(
                    stdout,
                    "'{}' already runs another PHP. Use 'ripht run' for PHP managed by Ripht.",
                    php.display()
                )?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Writes what `ripht composer` needs when `program`, which is or will be `file`, runs it.
#[cfg(feature = "composer")]
fn prepare_composer(
    release: &Release<'_>,
    program: &Path,
    file: &Path,
) -> Result<(), Box<dyn Error>> {
    crate::composer::bundled::prepare_for(release.home, program, file).map_err(|error| {
        render_problem(
            release.json,
            CommandName::Setup,
            Some(ProblemPhase::Tools),
            crate::composer::bundled::unavailable(error),
        )
    })
}

/// Publishes the release's build and makes the build named for its PHP version
/// the default: `ripht serve` runs only the PHP its own release was built with.
/// The installer puts `launcher` at `destination` in `directory` afterward. The
/// launcher that is there is read only to learn which build it replaces.
#[cfg(windows)]
#[cfg_attr(
    not(feature = "composer"),
    expect(unused_variables, reason = "only Composer needs the new launcher")
)]
fn publish_only(
    release: &Release<'_>,
    launcher: &Path,
    directory: &Path,
    destination: &Path,
) -> Result<(), Box<dyn Error>> {
    let json = release.json;
    #[cfg(feature = "composer")]
    {
        fs::create_dir_all(directory).map_err(|error| file_problem(json, directory, &error))?;
        prepare_composer(release, destination, launcher)?;
    }
    let previous =
        installed_launcher(destination).map_err(|error| file_problem(json, destination, &error))?;
    let name = BuildName::parse(PHP_VERSION).expect("PHP version is a valid build name");
    let (store, published) = release.publish(&name, previous.as_deref())?;
    let previous_default = store.default_build().ok().flatten();
    if !json {
        announce_store_wait(store.root());
    }
    let default = store
        .select_named(&name, published.lease.build_id())
        .map_err(|error| store_failure(json, CommandName::Setup, &error))?;
    let selected = previous_default.as_ref() != Some(&default);
    let build_id = published.lease.build_id().as_str();
    if json {
        return emit_json_response(
            CommandName::Setup,
            true,
            Some(&SetupBuildReport {
                build_id,
                already_installed: published.already_installed,
                selected,
                replaced: published.replaced,
                kept_existing: published.kept_existing,
            }),
            None,
        );
    }
    write_stdout(|stdout| {
        if published.already_installed {
            writeln!(
                stdout,
                "PHP {name} from this release is already installed as build {build_id}."
            )?;
        } else if !published.kept_existing {
            writeln!(
                stdout,
                "PHP {name} from this release is installed as build {build_id}."
            )?;
        }
        write_outcome(stdout, &name, published.replaced, published.kept_existing)?;
        if selected {
            writeln!(stdout, "PHP {name} is your default.")?;
        }
        Ok(())
    })?;
    Ok(())
}

fn write_outcome(
    stdout: &mut impl Write,
    name: &BuildName,
    replaced: bool,
    kept_existing: bool,
) -> io::Result<()> {
    if replaced {
        writeln!(
            stdout,
            "PHP {name} now uses the build that came with this Ripht."
        )?;
    }
    if kept_existing {
        writeln!(
            stdout,
            "PHP {name} is already installed. To replace it with this release, run `ripht setup --from <release-dir> --replace-existing`."
        )?;
    }
    Ok(())
}

#[cfg(windows)]
#[derive(Serialize)]
struct SetupBuildReport<'a> {
    build_id: &'a str,
    already_installed: bool,
    selected: bool,
    replaced: bool,
    kept_existing: bool,
}

#[cfg(unix)]
#[derive(Serialize)]
struct SetupInstallReport {
    launcher: PathBuf,
    php: PathBuf,
    managed_php: bool,
    selected: bool,
    replaced: bool,
    kept_existing: bool,
}

/// The digest of the launcher installed at `destination`, if there is one.
fn installed_launcher(destination: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if !metadata.is_file() => {
            Err(io::Error::other("The destination is not a regular file."))
        }
        Ok(_) if is_executable(destination) => executable_digest(destination).map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn stage_launcher(source: &Path, directory: &Path, digest: &str) -> io::Result<NamedTempFile> {
    let mut staged = NamedTempFile::new_in(directory)?;
    io::copy(&mut fs::File::open(source)?, staged.as_file_mut())?;
    if executable_digest(staged.path())? != digest {
        return Err(io::Error::other(
            "The Ripht executable changed while installing.",
        ));
    }
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

#[cfg(unix)]
fn ensure_php_link(link: &Path, launcher: &Path) -> io::Result<bool> {
    match symlink("ripht", link) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let managed = fs::symlink_metadata(link)?.is_symlink()
                && fs::canonicalize(link).ok() == Some(launcher.canonicalize()?);
            Ok(managed)
        }
        Err(error) => Err(error),
    }
}

/// Where `link` points when nothing is there.
#[cfg(unix)]
pub(crate) fn missing_target(link: &Path) -> Option<PathBuf> {
    let target = fs::read_link(link).ok()?;
    let error = fs::metadata(link).err()?;

    (error.kind() == io::ErrorKind::NotFound).then_some(target)
}

fn file_problem(json: bool, path: &Path, error: &io::Error) -> Box<dyn Error> {
    render_problem(
        json,
        CommandName::Setup,
        Some(ProblemPhase::Link),
        Problem::io(
            CliProblemCode::LinkFailed,
            format!("Ripht couldn't set up '{}'.", path.display()),
            error,
        ),
    )
}
