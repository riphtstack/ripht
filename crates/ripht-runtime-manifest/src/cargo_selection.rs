//! Resolves which managed PHP build Cargo links against.
//!
//! When you run `ripht use 8.5` in a project, the CLI pins `[php] build` in
//! `ripht.toml` and configures `.cargo/config.toml` so `cargo build` links
//! that exact PHP build from Ripht's build store. Both `ripht-php-sapi`'s
//! `build.rs` and `ripht doctor --cargo` call [`managed_php_prefix`] so Cargo
//! and the CLI resolve the same build in the same order:
//!
//! 1. [`BUILD_ENV`] (`RIPHT_PHP_BUILD`) environment override
//! 2. `[php] build` inside the `ripht.toml` named by [`PROJECT_ENV`]
//!    (`RIPHT_PHP_PROJECT`)
//! 3. The user's global default in `selection.toml` under the active build
//!    store ([`STORE_ENV`], `[build] store`, [`HOME_ENV`], or `~/.ripht/builds`)
//!
//! Note that setting [`PHP_PREFIX_ENV`] (`RIPHT_PHP_SAPI_PREFIX`) bypasses
//! managed build lookup entirely and points Cargo directly at a custom PHP
//! installation prefix. With [`PHP_VERSION_ENV`] (`RIPHT_PHP_VERSION`) set, the
//! build stops unless the prefix found either way holds that PHP branch.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::{
    BuildId, BuildName, NAMES_FILE, PHP_PREFIX_ENV, PHP_VERSION_ENV, PHP_VERSION_SELECTORS,
    PhpRelease, PhpReleaseError, PrefixReleaseError, PrefixSelectionError, PrefixValidationError,
    RECORD_BYTE_LIMIT, SELECTION_FILE, parse_build_names, parse_build_selection, php_version,
    resolve_build_name,
};
use toml_edit::{DocumentMut, Item};

/// Environment variable naming a PHP build (name, branch, or SHA-256
/// [`BuildId`]) for Cargo to link (`RIPHT_PHP_BUILD`).
pub const BUILD_ENV: &str = "RIPHT_PHP_BUILD";
/// Environment variable pointing to the project's `ripht.toml` file
/// (`RIPHT_PHP_PROJECT`).
pub const PROJECT_ENV: &str = "RIPHT_PHP_PROJECT";
/// Environment variable overriding the build-store directory that holds
/// installed PHP builds (`RIPHT_BUILD_STORE`).
pub const STORE_ENV: &str = "RIPHT_BUILD_STORE";
/// Environment variable overriding Ripht's home directory, which defaults to
/// `~/.ripht` (`RIPHT_HOME`).
pub const HOME_ENV: &str = "RIPHT_HOME";

/// Where [`managed_php_prefix`] found the selected PHP build.
pub enum CargoPhpSource {
    /// Selected via the [`BUILD_ENV`] (`RIPHT_PHP_BUILD`) environment variable.
    Environment,
    /// Pinned via `[php] build` in the given project `ripht.toml` file.
    Project(PathBuf),
    /// Taken from the user's global default in `selection.toml`.
    Default,
}

/// Managed PHP installation prefix resolved for Cargo to link against.
pub struct ManagedPhpPrefix {
    /// Path to the build's `prefix` directory (`.../by-id/<id>/prefix`).
    pub prefix: PathBuf,
    /// Content-addressed [`BuildId`] of the selected build generation.
    pub build_id: BuildId,
    /// Which configuration layer selected this build.
    pub source: CargoPhpSource,
}

/// How Cargo obtained the PHP prefix candidate that failed validation, used to
/// tailor the recovery advice in [`prefix_diagnostic`].
#[derive(Clone, Copy)]
pub enum CargoPrefixOrigin {
    /// Provided directly via [`PHP_PREFIX_ENV`] (`RIPHT_PHP_SAPI_PREFIX`).
    Explicit,
    /// Resolved via [`managed_php_prefix`] from the build that [`BUILD_ENV`]
    /// (`RIPHT_PHP_BUILD`) names.
    Environment,
    /// Resolved via [`managed_php_prefix`] from the build that `ripht use`
    /// selected for the project or as the default.
    Managed,
    /// Resolved via [`PHP_VERSION_ENV`] or the default fallback search
    /// directories.
    Fallback,
}

/// Formats a user-facing Cargo build error explaining why PHP prefix selection
/// failed and the exact command or environment fix to try next.
pub fn prefix_diagnostic(
    error: &PrefixSelectionError,
    origin: CargoPrefixOrigin,
    target_os: &str,
    requested_version: Option<&str>,
) -> String {
    let managed_branch = match (origin, error) {
        (
            CargoPrefixOrigin::Environment | CargoPrefixOrigin::Managed,
            PrefixSelectionError::ExplicitInvalid { prefix, .. },
        ) => php_version(prefix)
            .and_then(|version| PhpRelease::parse(&version))
            .map(|release| release.branch()),
        _ => None,
    };
    let branch = managed_branch
        .as_deref()
        .or(requested_version)
        .filter(|version| PHP_VERSION_SELECTORS.contains(version))
        .unwrap_or("<version>");
    let detail = match error {
        PrefixSelectionError::ExplicitInvalid { prefix, cause }
        | PrefixSelectionError::SelectedInvalid { prefix, cause, .. }
        | PrefixSelectionError::FallbackUnverified { prefix, cause } => {
            format!(
                "Cargo can't link the PHP build at '{}'.\n{cause}",
                prefix.display()
            )
        }
        PrefixSelectionError::NoUsableFallback { rejected } => {
            let mut detail =
                String::from("Cargo couldn't locate a static PHP build to link against.");
            for (prefix, cause) in rejected {
                use std::fmt::Write as _;
                let _ = write!(detail, "\n- {}: {cause}", prefix.display());
            }
            detail
        }
        PrefixSelectionError::UnsupportedTarget(target) => {
            return format!(
                "RIPHT_STATIC_PHP_TARGET_UNSUPPORTED: static PHP linking supports macOS, Linux, and Windows (MSVC). Cargo selected {target}."
            );
        }
    };
    let recovery = match (origin, only_cause(error), target_os) {
        (
            CargoPrefixOrigin::Explicit,
            Some(PrefixValidationError::BranchMismatch { selected, found }),
            _,
        ) => format!(
            "{PHP_PREFIX_ENV} selects this prefix. Unset {PHP_VERSION_ENV} to link PHP {found}, or set {PHP_PREFIX_ENV} to a PHP {selected} prefix."
        ),
        (
            CargoPrefixOrigin::Environment,
            Some(PrefixValidationError::BranchMismatch { selected, found }),
            _,
        ) => format!(
            "{BUILD_ENV} selects this build. Unset {PHP_VERSION_ENV} to link PHP {found}, or set {BUILD_ENV} to a PHP {selected} build."
        ),
        (
            CargoPrefixOrigin::Managed,
            Some(PrefixValidationError::BranchMismatch { selected, found }),
            _,
        ) => format!(
            "`ripht use` selected this build. Unset {PHP_VERSION_ENV} to link PHP {found}, or run `ripht use {selected}` in this project."
        ),
        (
            CargoPrefixOrigin::Environment | CargoPrefixOrigin::Managed,
            Some(PrefixValidationError::PhpRelease(PrefixReleaseError::Release(
                PhpReleaseError::BelowSecurityFloor { .. },
            ))),
            _,
        ) => format!(
            "Update Ripht, then run `ripht use {branch}` in this project: each Ripht release installs its own PHP builds."
        ),
        (_, _, "windows") => format!(
            "Run `ripht use {branch}` in this project to install and select a Windows PHP build, or set {PHP_PREFIX_ENV} to a staged Windows PHP prefix for the x86_64-pc-windows-msvc target, then retry Cargo."
        ),
        (CargoPrefixOrigin::Explicit, _, _) => format!(
            "Correct {PHP_PREFIX_ENV} to point to a supported static PHP prefix, or remove that override to use a build installed by Ripht. Run `ripht doctor --cargo` to check the effective Cargo configuration."
        ),
        (CargoPrefixOrigin::Environment | CargoPrefixOrigin::Managed, _, _) => format!(
            "Run `ripht builds --verify` to check installed builds. Run `ripht use {branch}` to select a supported build for this project. If {BUILD_ENV} selects a build, update that setting as well."
        ),
        (CargoPrefixOrigin::Fallback, _, _) => format!(
            "Install Ripht from https://github.com/riphtstack/ripht/releases, then retry Cargo. With Ripht installed, run `ripht use {branch} --global` to select PHP and `ripht doctor --cargo` to check it. Clear {PHP_VERSION_ENV} if it still names a legacy prefix."
        ),
    };
    format!("{detail}\n{recovery}")
}

/// Why the only prefix that could be linked was refused.
fn only_cause(error: &PrefixSelectionError) -> Option<&PrefixValidationError> {
    match error {
        PrefixSelectionError::ExplicitInvalid { cause, .. }
        | PrefixSelectionError::SelectedInvalid { cause, .. } => Some(cause),
        PrefixSelectionError::FallbackUnverified { .. }
        | PrefixSelectionError::NoUsableFallback { .. }
        | PrefixSelectionError::UnsupportedTarget(_) => None,
    }
}

/// Formats a user-facing Cargo build error when [`managed_php_prefix`] fails
/// to read or resolve the managed PHP selection.
pub fn selection_diagnostic(error: &io::Error, target_os: &str) -> String {
    if target_os == "windows" {
        return format!(
            "{error}\nRun `ripht use <version>` in this project to install and select a PHP build. Check {BUILD_ENV}, {PROJECT_ENV} and {STORE_ENV}, or set {PHP_PREFIX_ENV} to a staged Windows PHP prefix."
        );
    }
    format!(
        "{error}\nRun `ripht builds` to list installed PHP builds and `ripht use <version>` to select one. Check {BUILD_ENV}, {PROJECT_ENV} and {STORE_ENV} with `ripht doctor --cargo`."
    )
}

/// Resolves the managed PHP build Cargo should link against, calling `watch`
/// with every config or store file consulted (so a `build.rs` can emit
/// `cargo::rerun-if-changed=` directives).
///
/// Returns `Ok(None)` when neither [`BUILD_ENV`], a project `[php] build` pin,
/// nor a global `selection.toml` is configured.
///
/// # Errors
///
/// Returns an `io::Error` if any path environment variable is relative,
/// [`STORE_ENV`] doesn't name an existing directory, a config or build-store file
/// is unreadable or malformed, `[php] build` is `"builtin"`, or the requested
/// build is not installed.
pub fn managed_php_prefix(
    home: Option<&Path>,
    env: impl Fn(&str) -> Option<OsString>,
    mut watch: impl FnMut(&Path),
) -> io::Result<Option<ManagedPhpPrefix>> {
    let project = env(PROJECT_ENV)
        .map(|value| absolute_path(PROJECT_ENV, value.into()))
        .transpose()?;
    let config = match &project {
        Some(path) => read_document(path, None, &mut watch)?,
        None => None,
    };
    let from_env = env(BUILD_ENV);
    let build = match (from_env.as_deref(), &config) {
        (Some(value), _) => Some(
            value
                .to_str()
                .ok_or_else(|| invalid("RIPHT_PHP_BUILD must be UTF-8"))?,
        ),
        (None, Some(config)) => project_setting(config, "php", "build")
            .map_err(|error| at_path(project.as_deref().expect("project file"), error))?,
        (None, None) => None,
    };
    if build == Some("builtin") {
        let error = invalid("The PHP choice 'builtin' is only available when running Ripht.");
        return Err(match &project {
            Some(path) if from_env.is_none() => at_path(path, error),
            _ => error,
        });
    }
    let store = store_path(project.as_deref(), config.as_ref(), home, &env)?;
    let Some(store) = store else {
        return if build.is_none() {
            Ok(None)
        } else {
            Err(invalid(
                "Ripht cannot find your home directory. Set RIPHT_HOME to an absolute directory.",
            ))
        };
    };

    let (generation, source) = if let Some(build) = build {
        let generation = if let Ok(id) = BuildId::parse(build) {
            id
        } else {
            let lookup = installed_build(&store, build, &mut watch);
            match &project {
                Some(path) if from_env.is_none() => lookup.map_err(|error| at_path(path, error))?,
                _ => lookup?,
            }
        };
        let source = if from_env.is_some() {
            CargoPhpSource::Environment
        } else {
            CargoPhpSource::Project(project.expect("a pin has a project file"))
        };
        (generation, source)
    } else {
        let path = store.join(SELECTION_FILE);
        let Some(doc) = read_document(&path, Some(RECORD_BYTE_LIMIT), &mut watch)? else {
            return Ok(None);
        };
        let selection = parse_build_selection(&doc).map_err(|error| at_path(&path, error))?;
        (selection.build_id, CargoPhpSource::Default)
    };
    let prefix = store
        .join(crate::builds_by_id(&store))
        .join(generation.as_str())
        .join("prefix");
    if let CargoPhpSource::Project(path) = &source {
        match prefix.try_exists() {
            Ok(true) => {}
            Ok(false) => {
                return Err(at_path(
                    path,
                    invalid(format!(
                        "PHP build '{}' is not installed.",
                        build.expect("a pin names a build")
                    )),
                ));
            }
            Err(error) => return Err(at_path(path, error)),
        }
    }
    Ok(Some(ManagedPhpPrefix {
        prefix,
        build_id: generation,
        source,
    }))
}

fn installed_build(
    store: &Path,
    build: &str,
    watch: &mut impl FnMut(&Path),
) -> io::Result<BuildId> {
    let name = BuildName::parse(build)
        .map_err(|error| invalid(format!("Invalid PHP build name '{build}': {error}")))?;
    let path = store.join(NAMES_FILE);
    let names = read_document(&path, Some(RECORD_BYTE_LIMIT), watch)?
        .as_ref()
        .map(parse_build_names)
        .transpose()
        .map_err(|error| at_path(&path, error))?
        .unwrap_or_default();
    resolve_build_name(&names, &name)
        .map(|(_, id)| id.clone())
        .ok_or_else(|| {
            invalid(format!(
                "PHP build '{name}' is not installed in {}.",
                store.display()
            ))
        })
}

fn store_path(
    project: Option<&Path>,
    config: Option<&DocumentMut>,
    home: Option<&Path>,
    env: impl Fn(&str) -> Option<OsString>,
) -> io::Result<Option<PathBuf>> {
    if let Some(value) = env(STORE_ENV) {
        let store = absolute_path(STORE_ENV, value.into())?;

        return existing_store(STORE_ENV, store).map(Some);
    }
    if let Some(config) = config {
        let path = project.expect("project configuration has a path");
        if let Some(value) =
            project_setting(config, "build", "store").map_err(|error| at_path(path, error))?
        {
            let parent = path.parent().expect("project configuration has a parent");
            return existing_store("[build] store", parent.join(value))
                .map(Some)
                .map_err(|error| at_path(path, error));
        }
    }
    let root = env(HOME_ENV)
        .filter(|value| !value.is_empty())
        .map(|value| absolute_path(HOME_ENV, value.into()))
        .or_else(|| home.map(|path| absolute_path("HOME", path.join(".ripht"))))
        .transpose()?;
    Ok(root.map(|root| root.join("builds")))
}

fn existing_store(setting: &str, store: PathBuf) -> io::Result<PathBuf> {
    match store.metadata() {
        Ok(entry) if entry.is_dir() => Ok(store),
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(at_path(&store, error)),
        _ => Err(invalid(format!(
            "{setting} must name an existing directory: {}",
            store.display()
        ))),
    }
}

/// Validates that `path`, supplied via environment variable `variable`, is an
/// absolute path before using it to locate PHP builds or project config.
///
/// # Errors
///
/// Returns an `io::Error` (`InvalidInput`) if `path` is relative.
pub fn absolute_path(variable: &str, path: PathBuf) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{variable} must be an absolute path."),
        ))
    }
}

fn project_setting<'a>(
    config: &'a DocumentMut,
    section: &str,
    key: &str,
) -> io::Result<Option<&'a str>> {
    let Some(section_item) = config.get(section) else {
        return Ok(None);
    };
    let table = section_item
        .as_table()
        .ok_or_else(|| invalid(format!("[{section}] must be a table")))?;
    table
        .get(key)
        .map(|item: &Item| {
            item.as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| invalid(format!("[{section}] {key} must be a nonempty string")))
        })
        .transpose()
}

fn read_document(
    path: &Path,
    limit: Option<u64>,
    watch: &mut impl FnMut(&Path),
) -> io::Result<Option<DocumentMut>> {
    watch(path);

    let result = (|| {
        match path.metadata() {
            Ok(metadata) if !metadata.is_file() => {
                return Err(invalid("expected a regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        let mut contents = String::new();
        let mut file = File::open(path)?;
        if let Some(limit) = limit {
            file.take(limit + 1).read_to_string(&mut contents)?;
            if contents.len() as u64 > limit {
                return Err(invalid("PHP selection file exceeds the size limit"));
            }
        } else {
            file.read_to_string(&mut contents)?;
        }
        Ok(Some(contents.parse().map_err(invalid)?))
    })();
    result.map_err(|error| at_path(path, error))
}

fn at_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn invalid(error: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
