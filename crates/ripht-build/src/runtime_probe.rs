//! Verifying a built PHP binary against its [`RuntimeRecipe`] and [`RuntimeBuildLock`].
//!
//! Runs a one-line PHP script (`-n -r ...`, ignoring any local `php.ini`) that
//! prints `PHP_VERSION`, `PHP_SAPI`, `PHP_ZTS`, and `get_loaded_extensions()`
//! as JSON, then checks that the PHP binary is non-thread-safe, matches the
//! recipe version, and loads the exact set of extensions recorded in the build
//! lock plus PHP's built-in core modules.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use thiserror::Error;

use crate::{RuntimeBuildLock, RuntimeRecipe};

/// The PHP the probe runs: the version, SAPI and thread safety, the loaded
/// extensions, and each function that marks an extension built into another.
const RUNTIME_PROBE: &str = "echo json_encode(['php_version' => PHP_VERSION, 'sapi' => PHP_SAPI, 'zts' => PHP_ZTS, 'extensions' => get_loaded_extensions(), 'zend_extensions' => get_loaded_extensions(true), 'functions' => ['mb_ereg' => function_exists('mb_ereg')]], JSON_THROW_ON_ERROR);";

/// Extensions a provider builds into another module instead of a module of
/// their own: each with the module that carries it and a function only it
/// defines.
const BUILD_OPTION_EXTENSIONS: [(&str, &str, &str); 1] = [("mbregex", "mbstring", "mb_ereg")];

/// The executable a probe runs.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ProbeKind {
    /// A prefix's own `bin/php`.
    #[cfg_attr(
        windows,
        expect(dead_code, reason = "a Windows prefix has no bin/php to probe")
    )]
    StockPhp,
    /// A Ripht worker, which runs PHP through `ripht run` and loads its own
    /// `ripht` module.
    RiphtWorker,
}

impl ProbeKind {
    /// The command line that runs the probe.
    pub(crate) fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::StockPhp => &["-n", "-r", RUNTIME_PROBE],
            Self::RiphtWorker => &["run", "-n", "-r", RUNTIME_PROBE],
        }
    }

    /// The environment the probe runs with.
    pub(crate) fn environment(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::StockPhp => &[],
            Self::RiphtWorker => &[(
                ripht_runtime_manifest::cargo_selection::BUILD_ENV,
                "builtin",
            )],
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeProbe {
    php_version: String,
    sapi: String,
    zts: bool,
    extensions: Vec<String>,
    #[serde(default)]
    zend_extensions: Vec<String>,
    #[serde(default)]
    functions: BTreeMap<String, bool>,
}

/// Errors returned when a built PHP binary fails its runtime probe.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeProbeError {
    /// The probe process could not be started.
    #[cfg(windows)]
    #[error("failed to execute staged PHP runtime probe: {0}")]
    Start(#[source] std::io::Error),
    /// The process runner failed to finish running the probe.
    #[cfg(windows)]
    #[error("staged PHP runtime probe failed: {0}")]
    Execution(#[source] processkit::Error),
    /// The probe printed more output than the configured byte limit.
    #[cfg(windows)]
    #[error("staged PHP runtime probe exceeded the {limit}-byte output limit")]
    OutputTooLarge {
        /// Maximum captured output bytes.
        limit: usize,
    },
    /// The probe exited with an error or reported the wrong PHP version, SAPI,
    /// or thread-safety setting.
    #[error("invalid staged PHP runtime: {detail}")]
    Invalid {
        /// Explanation of what failed or differed.
        detail: String,
    },
    /// The probed PHP binary did not load a required extension from the build
    /// lock or PHP's built-in core set.
    #[error("staged PHP runtime omitted required extension {extension:?}")]
    MissingExtension {
        /// Canonical name of the missing extension.
        extension: String,
    },
    /// The probed PHP binary loaded an extension that is neither in the build
    /// lock nor in PHP's built-in core set.
    #[error("staged PHP runtime reported unexpected extension {extension:?}")]
    UnexpectedExtension {
        /// Canonical name of the unexpected extension.
        extension: String,
    },
}

/// Checks the probe's `output` against `recipe` and `build_lock`, returning the
/// canonical names of the loaded extensions.
pub(crate) fn validate_probe_output(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    output: &[u8],
    kind: ProbeKind,
) -> Result<BTreeSet<String>, RuntimeProbeError> {
    let probe: RuntimeProbe =
        serde_json::from_slice(output).map_err(|source| RuntimeProbeError::Invalid {
            detail: source.to_string(),
        })?;
    if probe.php_version != recipe.php_version() || probe.sapi != "cli" || probe.zts {
        return Err(RuntimeProbeError::Invalid {
            detail: format!(
                "expected PHP {} CLI NTS, found PHP {} {} zts={}",
                recipe.php_version(),
                probe.php_version,
                probe.sapi,
                probe.zts
            ),
        });
    }
    let mut extensions = probe.extensions;
    if kind == ProbeKind::RiphtWorker {
        extensions.extend(probe.zend_extensions);
    }
    let loaded = extensions
        .into_iter()
        .map(|extension| {
            extension
                .strip_prefix("Zend ")
                .unwrap_or(&extension)
                .to_ascii_lowercase()
        })
        .collect::<BTreeSet<_>>();
    let mut expected = build_lock
        .resolved_extensions()
        .iter()
        .map(|extension| extension.name().as_str())
        .chain(core_loaded_extensions(recipe.php_version()))
        .collect::<BTreeSet<_>>();
    if kind == ProbeKind::RiphtWorker {
        expected.insert("ripht");
    }

    for (option, module, function) in BUILD_OPTION_EXTENSIONS {
        if expected.remove(option) {
            if probe.functions.get(function) != Some(&true) {
                return Err(RuntimeProbeError::MissingExtension {
                    extension: option.to_string(),
                });
            }
            expected.insert(module);
        }
    }
    if let Some(missing) = expected.iter().find(|name| !loaded.contains(**name)) {
        return Err(RuntimeProbeError::MissingExtension {
            extension: (*missing).to_string(),
        });
    }
    if let Some(unexpected) = loaded.iter().find(|name| !expected.contains(name.as_str())) {
        return Err(RuntimeProbeError::UnexpectedExtension {
            extension: unexpected.clone(),
        });
    }
    Ok(loaded)
}

/// How long the Windows worker probe may run, and the grace before it is ended.
#[cfg(windows)]
const WORKER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
#[cfg(windows)]
const WORKER_PROBE_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(windows)]
const WORKER_PROBE_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;

/// Runs the Windows Ripht `worker` and checks what it reports against `recipe`
/// and `build_lock`.
///
/// The worker runs with only the probe's environment and `SystemRoot`, without
/// which PHP's curl module refuses to start.
#[cfg(windows)]
pub(crate) fn probe_ripht_worker(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    worker: &std::path::Path,
) -> Result<(), RuntimeProbeError> {
    use processkit::{Command, JobRunner, OutputBufferPolicy, ProcessRunner as _};

    let kind = ProbeKind::RiphtWorker;
    let mut command = Command::new(worker)
        .inherit_env(["SystemRoot"])
        .envs(kind.environment().iter().copied())
        .args(kind.arguments())
        .timeout(WORKER_PROBE_TIMEOUT)
        .timeout_grace(WORKER_PROBE_SHUTDOWN_GRACE)
        .output_buffer(
            OutputBufferPolicy::unbounded().with_max_bytes(WORKER_PROBE_OUTPUT_LIMIT_BYTES),
        );
    if let Some(directory) = worker.parent() {
        command = command.current_dir(directory);
    }
    let result = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(RuntimeProbeError::Start)?
                    .block_on(JobRunner::new().output_bytes(&command))
                    .map_err(RuntimeProbeError::Execution)
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })?;
    if result.truncated() {
        return Err(RuntimeProbeError::OutputTooLarge {
            limit: WORKER_PROBE_OUTPUT_LIMIT_BYTES,
        });
    }
    if !result.is_success() {
        return Err(RuntimeProbeError::Invalid {
            detail: format!("PHP runtime probe ended with {}", result.outcome().name()),
        });
    }

    validate_probe_output(recipe, build_lock, result.stdout(), kind).map(|_| ())
}

/// Extensions the staged `bin/php` reports beyond the static closure, for every
/// PHP version.
///
/// The runtime probe requires the loaded set to equal the build lock's static
/// closure plus [`core_loaded_extensions`], each name lowercased with any `Zend `
/// prefix removed. These are the fixed core set of the PHP source tree, present
/// whatever the provider selects. Observed on PHP 8.5.10 with
/// `bin/php -n -r 'echo json_encode(get_loaded_extensions());'`: 53 loaded
/// names, which are these 9, plus [`PHP_8_5_CORE_LOADED_EXTENSIONS`], plus a
/// 41-name provider closure.
///
/// - `core`: the Zend engine module, reported as `Core`.
/// - `date`, `hash`, `json`, `pcre`, `random`, `spl`, `standard`: extensions
///   reported under these names by every observed build.
/// - `reflection`: reported as `Reflection`.
///
/// The embed SAPI's own `ripht` module (`ripht_module.c`) is not listed: the
/// embed engine registers it, and this probe executes the CLI binary, which
/// never reports it.
const CORE_LOADED_EXTENSIONS: [&str; 9] = [
    "core",
    "date",
    "hash",
    "json",
    "pcre",
    "random",
    "reflection",
    "spl",
    "standard",
];

/// Extensions PHP 8.5 reports in addition to [`CORE_LOADED_EXTENSIONS`]: the
/// Lexbor library extension, the URI extension, and OPcache, which 8.5 builds
/// into every PHP. Before 8.5 a recipe lists `opcache` like any extension.
const PHP_8_5_CORE_LOADED_EXTENSIONS: [&str; 3] = ["lexbor", "opcache", "uri"];

/// The extensions a `bin/php` of `php_version` reports beyond the static closure.
///
/// Measured on PHP 8.5.10 and on 8.6.0beta3, which report the same set. Versions
/// before 8.5 get the shared core set, which is that measurement minus the three
/// names 8.5 added; it was not measured on any 8.4 build. Later versions get the
/// same set, unmeasured, so a build that reports another name fails with
/// [`RuntimeProbeError::UnexpectedExtension`] until the set is
/// measured for that version.
fn core_loaded_extensions(php_version: &str) -> Vec<&'static str> {
    let mut names = CORE_LOADED_EXTENSIONS.to_vec();

    if php_version_is_at_least(php_version, (8, 5)) {
        names.extend(PHP_8_5_CORE_LOADED_EXTENSIONS);
    }

    names
}

/// Whether the `major.minor.patch` version `php_version` is `minimum` or later.
///
/// A version that does not start with two numbers is older than every minimum;
/// recipe validation refuses such a version before any probe runs.
fn php_version_is_at_least(php_version: &str, minimum: (u32, u32)) -> bool {
    let mut components = php_version.split('.').map(str::parse::<u32>);

    matches!(
        (components.next(), components.next()),
        (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= minimum
    )
}

#[cfg(test)]
mod core_extension_tests {
    use super::*;

    #[test]
    fn php_8_5_and_later_add_lexbor_and_uri_to_the_core_set() {
        for version in ["8.5.0", "8.5.10", "8.6.0", "8.6.0beta3", "9.0.0", "10.0.1"] {
            let names = core_loaded_extensions(version);

            assert_eq!(names.len(), 12, "{version}");
            assert!(names.contains(&"lexbor"), "{version}");
            assert!(names.contains(&"uri"), "{version}");
        }
    }

    /// What a PHP 8.6.0beta3 CLI reports with no extension beyond the core, measured
    /// 2026-09-24 and filtered to the names outside a static closure.
    #[test]
    fn php_8_6_reports_the_measured_core_set() {
        let mut names = core_loaded_extensions("8.6.0beta3");
        names.sort_unstable();

        assert_eq!(
            names,
            [
                "core",
                "date",
                "hash",
                "json",
                "lexbor",
                "opcache",
                "pcre",
                "random",
                "reflection",
                "spl",
                "standard",
                "uri"
            ],
        );
    }

    #[test]
    fn php_before_8_5_has_neither_lexbor_nor_uri_nor_builtin_opcache() {
        for version in ["8.4.1", "8.4.99", "8.0.0", "7.4.33"] {
            let names = core_loaded_extensions(version);

            assert_eq!(names.len(), 9, "{version}");
            assert!(!names.contains(&"lexbor"), "{version}");
            assert!(!names.contains(&"uri"), "{version}");
            assert!(!names.contains(&"opcache"), "{version}");
        }
    }

    #[test]
    fn a_version_that_is_not_numeric_gets_the_older_set() {
        for version in ["", "8", "eight.five.0", "8.x.0"] {
            assert_eq!(core_loaded_extensions(version).len(), 9, "{version:?}");
        }
    }
}
