//! `ripht use` on Windows: downloads and pins Ripht's prebuilt Windows PHP
//! prefix for Cargo to statically link.
//!
//! Unpacks the release prefix zip into the Windows prefix store, writes
//! `[php] build` into the project's `ripht.toml`, and updates the Cargo
//! workspace's `.cargo/config.toml` with `RIPHT_PHP_PROJECT` and
//! `-C target-feature=+crt-static` (checking for conflicting `build.rustflags`
//! first). `php` and `ripht run` continue using the PHP built into `ripht.exe`.

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ripht::Config;
use ripht::advanced::execution::php_path;
use ripht::config::ConfigOverrides;
use ripht_runtime_manifest::cargo_selection::BUILD_ENV;
use ripht_runtime_manifest::{
    BuildId, BuildName, BuildSelection, PhpRelease, ensure_php_prefix, php_version, query_libs,
    resolve_build_name,
};

use crate::build_args::{SelectionSource, UseArgs, UseReport};
use crate::locations::{
    build_store_path, global_build_store_path, home_problem, resolve_php_config, ripht_home,
    settings_problem,
};
use crate::prefix_store::PrefixStore;
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase, Source, printable};
use crate::project::{cargo, project_build, project_file, set_project_build};
use crate::release::{RELEASE_TAG, Release, ReleaseSettings, RequestedPhp};
use crate::unusable_build::use_here;
use crate::waiting::announce_store_wait;
use crate::{emit_json_response, render_problem, write_stdout};

const LABEL: CommandName = CommandName::Use;
const PREFIX_ARCHIVE: &str = concat!("ripht-prefix-", env!("CARGO_PKG_VERSION"), "-php");
const PLATFORM_SUFFIX: &str = "-windows-x86_64.zip";

pub(crate) fn select(
    args: UseArgs,
    config_file: Option<&Path>,
) -> Result<ExitCode, Box<dyn Error>> {
    let json = args.options.json;
    let failed = |problem| render_problem(json, LABEL, Some(ProblemPhase::Config), problem);
    if args.global && args.options.build_store.is_some() {
        return Err(failed(Problem::reported(
            CliProblemCode::GlobalBuildStoreConflict,
            "Remove --build-store when using --global. Set RIPHT_BUILD_STORE or RIPHT_HOME to an absolute path to change where Ripht keeps its global builds.",
        )));
    }
    let (config, store_root) = if args.global {
        let root = global_build_store_path().map_err(|error| failed(home_problem(&error)))?;
        (None, root)
    } else {
        let mut overrides = ConfigOverrides::default();
        overrides.build_store = args.options.build_store;
        let config = resolve_php_config(Path::new("."), config_file, overrides)
            .map_err(|error| failed(settings_problem(error.as_ref())))?;
        let root = build_store_path(&config).map_err(|error| failed(home_problem(&error)))?;
        (Some(config), root)
    };
    let project = config.as_ref().and_then(project_file);
    if project.is_some() {
        // The lock on the project's settings is in the home directory.
        ripht_home().map_err(|error| failed(home_problem(&error)))?;
    }
    let store = PrefixStore::open(&store_root, ensure_linkable).map_err(|error| {
        failed(Problem::io(
            CliProblemCode::BuildStoreUnavailable,
            format!(
                "Ripht could not open its PHP builds in '{}'.",
                php_path(&store_root).display()
            ),
            &error,
        ))
    })?;
    let command = UseCommand {
        json,
        store,
        project,
        config,
    };
    match args.name {
        Some(requested) => command.choose(&requested, args.global)?,
        None => command.show()?,
    }
    Ok(ExitCode::SUCCESS)
}

/// Whether Cargo can link the PHP prefix: the check `ripht-php-sapi`'s build runs.
fn ensure_linkable(prefix: &Path) -> Result<(), String> {
    ensure_php_prefix(prefix, "windows", "x86_64", "msvc", query_libs)
}

struct UseCommand {
    json: bool,
    store: PrefixStore,
    project: Option<PathBuf>,
    /// The project's settings, without `--global`.
    config: Option<Config>,
}

impl UseCommand {
    fn choose(&self, requested: &str, global: bool) -> Result<(), Box<dyn Error>> {
        let name = BuildName::parse(requested).map_err(|_| {
            self.problem(
                None,
                Problem::reported(
                    CliProblemCode::SelectorInvalid,
                    format!(
                        "'{}' is not a valid PHP build name. Use up to 64 letters, numbers, dots, dashes, or underscores, starting with a letter or number, and not `builtin`.",
                        printable(requested)
                    ),
                ),
            )
        })?;
        let project = self.project.as_deref().filter(|_| !global);
        let workspace = match project {
            Some(file) => self.ensure_cargo_workspace(file)?,
            None => None,
        };
        let names = self
            .store
            .names()
            .map_err(|error| self.store_failed(&error))?;
        let (version, id) = match resolve_build_name(&names, &name) {
            Some((version, id)) if self.store.is_ready(id) => (version.clone(), id.clone()),
            _ => self.install(requested)?,
        };
        let default = self
            .store
            .default_build()
            .map_err(|error| self.store_failed(&error))?;
        let Some(file) = project else {
            let selection = BuildSelection {
                name: version.clone(),
                build_id: id.clone(),
            };
            self.store_to_change()
                .select(&selection)
                .map_err(|error| self.store_failed(&error))?;
            self.render(
                version.as_str(),
                Some(&id),
                None,
                SelectionSource::Global,
                Some(&version),
            )?;
            self.announce(
                "A Cargo project links it once its .cargo/config.toml has [target.x86_64-pc-windows-msvc] rustflags = [\"-C\", \"target-feature=+crt-static\"]; ripht use <version> in a project writes that line and pins the version there.",
            );
            return Ok(());
        };
        if let Some(workspace) = &workspace {
            self.connect_cargo(file, workspace)?;
        }
        let pin = if PhpRelease::parse(&format!("{name}.0")).is_some() {
            version.as_str()
        } else {
            name.as_str()
        };
        set_project_build(file, pin).map_err(|error| {
            self.problem(
                Some(ProblemPhase::Config),
                Problem::io(
                    CliProblemCode::ConfigWriteFailed,
                    format!("Ripht could not save '{}'.", file.display()),
                    &error,
                ),
            )
        })?;
        self.render(
            version.as_str(),
            Some(&id),
            Some(file),
            SelectionSource::Project,
            default.as_ref().map(|selection| &selection.name),
        )
    }

    /// Reports that the store has no PHP build `name`, which `origin` asked for.
    fn not_installed(&self, name: &str, origin: &str) -> Problem {
        let problem = Problem::not_installed(name, origin, self.store.root());
        let released = RequestedPhp::parse(name).is_some_and(|php| php.is_released());

        match &self.config {
            Some(config) if released => problem.next(use_here(config, name)),
            _ => problem.advice(
                "On Windows, `ripht use` installs PHP from Ripht's release: name a PHP version such as 8.5.",
            ),
        }
    }

    /// The store, for a change that waits while another command makes one.
    fn store_to_change(&self) -> &PrefixStore {
        if !self.json {
            announce_store_wait(self.store.root());
        }
        &self.store
    }

    /// Downloads the release's PHP prefix for `requested`, installs it, and names it
    /// by its PHP version.
    fn install(&self, requested: &str) -> Result<(BuildName, BuildId), Box<dyn Error>> {
        let Some(wanted) = RequestedPhp::parse(requested) else {
            return Err(self.problem(None, self.not_installed(requested, "")));
        };
        let fail = |error: io::Error| {
            let code = CliProblemCode::PhpDownloadFailed;
            let what = format!("Ripht could not download PHP {requested}.");
            let problem = if error.kind() == io::ErrorKind::InvalidData {
                Problem::reported(code, format!("{what} {error}"))
            } else {
                Problem::reported(code, what).external(Source::Os, error)
            };
            self.problem(Some(ProblemPhase::Download), problem)
        };
        let home = ripht_home()
            .map_err(|error| self.problem(Some(ProblemPhase::Config), home_problem(&error)))?;
        let settings = ReleaseSettings::read(&home).map_err(fail)?;
        self.announce(&format!(
            "Looking for PHP {requested} in Ripht {RELEASE_TAG}…"
        ));
        let release = Release::fetch(&settings).map_err(fail)?;
        let Some((version, file)) = release.php_file(wanted, PREFIX_ARCHIVE, PLATFORM_SUFFIX)
        else {
            return Err(self.problem(
                Some(ProblemPhase::Download),
                Problem::reported(
                    CliProblemCode::PhpDownloadUnavailable,
                    format!("Ripht {RELEASE_TAG} has no PHP {requested} download for Windows."),
                ),
            ));
        };
        let id = release
            .checksum(file)
            .and_then(|checksum| BuildId::parse(checksum).map_err(io::Error::other))
            .map_err(fail)?;
        let archive = release
            .verified_archive(
                &home.join("cache").join("releases").join(RELEASE_TAG),
                file,
                (!self.json).then_some("Downloading the PHP build…"),
            )
            .map_err(fail)?;
        let install_failed = |problem| self.problem(None, problem);
        self.store_to_change()
            .install(archive, &id, file)
            .map_err(|error| {
                install_failed(Problem::io(
                    CliProblemCode::PhpInstallFailed,
                    format!("Ripht could not install PHP {version}."),
                    &error,
                ))
            })?;
        let declared = php_version(&self.store.prefix(&id));
        if declared.as_deref() != Some(version) {
            return Err(install_failed(Problem::reported(
                CliProblemCode::PhpInstallFailed,
                format!(
                    "{file} is named for PHP {version}, but its headers declare {}.",
                    declared.as_deref().unwrap_or("no version")
                ),
            )));
        }
        let name = BuildName::parse(version).expect("a PHP release is a valid build name");
        self.store_to_change()
            .name(&name, &id)
            .map_err(|error| self.store_failed(&error))?;
        Ok((name, id))
    }

    /// The project's Cargo workspace, once its settings can take the crt-static
    /// rustflags Ripht's Windows PHP build needs.
    fn ensure_cargo_workspace(&self, file: &Path) -> Result<Option<PathBuf>, Box<dyn Error>> {
        let failed = |error: io::Error| self.cargo_failed(file, error);
        let Some(workspace) = cargo::workspace(file).map_err(failed)? else {
            return Ok(None);
        };
        let directory = std::env::current_dir().map_err(failed)?;
        let cargo_home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
        let conflict = cargo::crt_static_conflict(&workspace, &directory, cargo_home.as_deref())
            .map_err(failed)?;
        if let Some(conflict) = conflict {
            return Err(self.problem(
                Some(ProblemPhase::Config),
                Problem::reported(CliProblemCode::CargoRustflagsConflict, conflict),
            ));
        }
        Ok(Some(workspace))
    }

    /// Points the project's Cargo workspace at its `ripht.toml` and makes it link
    /// the static C runtime.
    fn connect_cargo(&self, file: &Path, workspace: &Path) -> Result<(), Box<dyn Error>> {
        cargo::reference_in(file, workspace).map_err(|error| self.cargo_failed(file, error))?;
        for variable in [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS",
        ] {
            if std::env::var_os(variable).is_some() {
                self.announce(&format!(
                    "{variable} is set, so Cargo ignores the rustflags in .cargo/config.toml. Add -C target-feature=+crt-static to {variable} to link this PHP build."
                ));
            }
        }
        Ok(())
    }

    fn cargo_failed(&self, file: &Path, error: io::Error) -> Box<dyn Error> {
        self.problem(
            Some(ProblemPhase::Config),
            Problem::reported(
                CliProblemCode::ConfigWriteFailed,
                format!("Ripht could not connect Cargo to '{}'.", file.display()),
            )
            .external(Source::Cargo, error),
        )
    }

    /// Reports the PHP build Cargo links here: the one `RIPHT_PHP_BUILD` names, else
    /// the project's pin, else the default.
    fn show(&self) -> Result<(), Box<dyn Error>> {
        let names = self
            .store
            .names()
            .map_err(|error| self.store_failed(&error))?;
        let default = self
            .store
            .default_build()
            .map_err(|error| self.store_failed(&error))?;
        let pin = match &self.project {
            Some(file) => project_build(file).map_err(|error| {
                self.problem(
                    Some(ProblemPhase::Config),
                    Problem::io(
                        CliProblemCode::ConfigInvalid,
                        format!("Ripht could not read '{}'.", file.display()),
                        &error,
                    ),
                )
            })?,
            None => None,
        };
        let environment = std::env::var(BUILD_ENV)
            .ok()
            .filter(|name| !name.is_empty());
        let (chosen, source, file) = match (&environment, &pin, &self.project) {
            (Some(name), _, _) => (Some(name.as_str()), SelectionSource::Environment, None),
            (None, Some(pin), Some(file)) => (
                Some(pin.as_str()),
                SelectionSource::Project,
                Some(file.as_path()),
            ),
            _ => (None, SelectionSource::Global, None),
        };
        let (version, id, source) = match chosen {
            Some(chosen) => {
                let resolved = BuildName::parse(chosen)
                    .ok()
                    .and_then(|name| resolve_build_name(&names, &name));
                let Some((version, id)) = resolved else {
                    let origin = file.map_or_else(
                        || format!(" from {BUILD_ENV}"),
                        |file| format!(" from '{}'", file.display()),
                    );
                    return Err(self.problem(None, self.not_installed(chosen, &origin)));
                };
                (version.as_str(), Some(id), source)
            }
            None => match &default {
                Some(selection) => (selection.name.as_str(), Some(&selection.build_id), source),
                None => (
                    ripht::execution::PHP_VERSION,
                    None,
                    SelectionSource::Builtin,
                ),
            },
        };
        self.render(
            version,
            id,
            file,
            source,
            default.as_ref().map(|selection| &selection.name),
        )
    }

    fn render(
        &self,
        version: &str,
        id: Option<&BuildId>,
        file: Option<&Path>,
        source: SelectionSource,
        default: Option<&BuildName>,
    ) -> Result<(), Box<dyn Error>> {
        let default = default.map(BuildName::as_str);
        if self.json {
            emit_json_response(
                LABEL,
                true,
                Some(UseReport {
                    version,
                    source,
                    build_id: id.map(BuildId::as_str),
                    file,
                    default,
                    build_store: None,
                }),
                None,
            )?;
            return Ok(());
        }
        let builtin = ripht::execution::PHP_VERSION;
        let selected = match (source, file) {
            (SelectionSource::Project, Some(file)) => {
                format!("PHP {version} for Cargo (from {})", file.display())
            }
            (SelectionSource::Environment, _) => {
                format!("PHP {version} for Cargo (from {BUILD_ENV})")
            }
            (SelectionSource::Global, _) => format!("PHP {version} for Cargo (from your default)"),
            (SelectionSource::Builtin, _) | (SelectionSource::Project, None) => {
                "No PHP build is selected for Cargo. Run ripht use <version> in your project."
                    .to_owned()
            }
        };
        write_stdout(|stdout| {
            writeln!(
                stdout,
                "{selected}\nDefault: {}\nripht run uses its built-in PHP {builtin}.",
                default.unwrap_or("not set")
            )
        })?;
        Ok(())
    }

    fn announce(&self, message: &str) {
        if !self.json {
            let _ = writeln!(io::stderr().lock(), "{message}");
        }
    }

    fn store_failed(&self, error: &io::Error) -> Box<dyn Error> {
        let code = CliProblemCode::BuildStoreUnavailable;
        let problem = if error.kind() == io::ErrorKind::InvalidData {
            Problem::reported(code, error.to_string())
        } else {
            Problem::io(
                code,
                "Ripht could not read or update its PHP builds.",
                error,
            )
        };
        self.problem(None, problem)
    }

    fn problem(&self, phase: Option<ProblemPhase>, problem: Problem) -> Box<dyn Error> {
        render_problem(self.json, LABEL, phase, problem)
    }
}
