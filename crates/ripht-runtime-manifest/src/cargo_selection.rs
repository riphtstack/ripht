//! PHP selection shared by Cargo and the CLI.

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

/// Selects a PHP build.
pub const BUILD_ENV: &str = "RIPHT_PHP_BUILD";
/// Names the project settings Cargo reads.
pub const PROJECT_ENV: &str = "RIPHT_PHP_PROJECT";
/// Selects the directory containing installed PHP builds.
pub const STORE_ENV: &str = "RIPHT_RUNTIME_STORE";
/// Selects Ripht's home directory.
pub const HOME_ENV: &str = "RIPHT_HOME";

/// The settings that chose the managed PHP build.
pub enum CargoPhpSource {
    /// An explicit environment choice.
    Environment,
    /// The project settings supplied the pin.
    Project(PathBuf),
    /// The user's default supplied the build.
    Default,
}

/// The managed PHP build used by Cargo.
pub struct ManagedPhpPrefix {
    /// The PHP installation Cargo links.
    pub prefix: PathBuf,
    /// The immutable build id.
    pub build_id: BuildId,
    /// The origin of this choice.
    pub source: CargoPhpSource,
}

/// Origin of the native PHP prefix checked by Cargo.
#[derive(Clone, Copy)]
pub enum CargoPrefixOrigin {
    /// A prefix provided directly in the environment.
    Explicit,
    /// An installed PHP build in a managed store.
    Managed,
    /// A legacy PHP version selector or the system fallback paths.
    Fallback,
}

/// Explains a native PHP prefix rejection and gives the next step for Cargo users.
pub fn prefix_diagnostic(
    error: &PrefixSelectionError,
    origin: CargoPrefixOrigin,
    target_os: &str,
    requested_version: Option<&str>,
) -> String {
    let managed_branch = match (origin, error) {
        (CargoPrefixOrigin::Managed, PrefixSelectionError::ExplicitInvalid { prefix, .. }) => {
            php_version(prefix)
                .and_then(|version| PhpRelease::parse(&version))
                .map(|release| release.branch())
        }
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
    let recovery = match (origin, target_os) {
        (CargoPrefixOrigin::Managed, _) if below_security_floor(error) => format!(
            "Update Ripht, then run `ripht use {branch}` in this project: each Ripht release installs its own PHP builds."
        ),
        (_, "windows") => format!(
            "Run `ripht use {branch}` in this project to install and select a Windows PHP build, or set {PHP_PREFIX_ENV} to a staged Windows PHP prefix for the x86_64-pc-windows-msvc target, then retry Cargo."
        ),
        (CargoPrefixOrigin::Explicit, _) => format!(
            "Correct {PHP_PREFIX_ENV} to point to a supported static PHP prefix, or remove that override to use a build installed by Ripht. Run `ripht doctor --cargo` to check the effective Cargo configuration."
        ),
        (CargoPrefixOrigin::Managed, _) => format!(
            "Run `ripht builds --verify` to check installed builds. Run `ripht use {branch}` to select a supported build for this project. If {BUILD_ENV} selects a build, update that setting as well."
        ),
        (CargoPrefixOrigin::Fallback, _) => format!(
            "Install Ripht from https://github.com/riphtstack/ripht/releases, then retry Cargo. With Ripht installed, run `ripht use {branch} --global` to select PHP and `ripht doctor --cargo` to check it. Clear {PHP_VERSION_ENV} if it still names a legacy prefix."
        ),
    };
    format!("{detail}\n{recovery}")
}

fn below_security_floor(error: &PrefixSelectionError) -> bool {
    matches!(
        error,
        PrefixSelectionError::ExplicitInvalid {
            cause: PrefixValidationError::PhpRelease(PrefixReleaseError::Release(
                PhpReleaseError::BelowSecurityFloor { .. }
            )),
            ..
        }
    )
}

/// Explains why Cargo couldn't read a managed PHP selection.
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

/// Reads the managed PHP choice and reports each file it consults.
///
/// # Errors
/// Returns an error if the settings are invalid or the requested build is missing.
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
                "Cannot find your PHP builds. Set RIPHT_HOME to an absolute directory.",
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
        .join("generations")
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
        return absolute_path(STORE_ENV, value.into()).map(Some);
    }
    if let Some(config) = config {
        let path = project.expect("project configuration has a path");
        if let Some(value) =
            project_setting(config, "runtime", "store").map_err(|error| at_path(path, error))?
        {
            let parent = path.parent().expect("project configuration has a parent");
            return Ok(Some(parent.join(value)));
        }
    }
    let root = env(HOME_ENV)
        .filter(|value| !value.is_empty())
        .map(|value| absolute_path(HOME_ENV, value.into()))
        .transpose()?
        .or_else(|| home.map(|path| path.join(".ripht")));
    Ok(root.map(|root| root.join("builds")))
}

/// Checks an environment-supplied path before resolving PHP builds.
///
/// # Errors
/// Returns an error if the path is relative.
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
