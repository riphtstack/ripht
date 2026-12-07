//! Static PHP CLI buildroot materialization.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use ar_archive_writer::{
    ArchiveKind, DEFAULT_OBJECT_READER, NewArchiveMember, write_archive_to_stream,
};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::OpenOptionsExt as CapOpenOptionsExt;
use cap_std::fs::{
    Dir, Metadata as CapMetadata, MetadataExt as CapMetadataExt, OpenOptions as CapOpenOptions,
};
use object::read::archive::ArchiveFile;
use processkit::{Command, JobRunner, OutputBufferPolicy, ProcessRunner};
use ripht_runtime_manifest::{
    LINK_PLAN, PHP_CONFIG, inspect_link_plan_from_bytes, validate_static_runtime_contract,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::rename_noreplace::rename_directory_noreplace;
use crate::{
    RuntimeBuildLock, RuntimeBuildLockJsonError, RuntimeBuildLockRecipeError, RuntimeRecipe,
    directory_sync,
};

const STATIC_PHP_CLI_PREFIX_IDENTITY_SCHEMA_VERSION: u32 = 1;
const MAX_PREFIX_TREE_DEPTH: usize = 256;
const MAX_PREFIX_TREE_ENTRIES: usize = 250_000;
const MAX_PREFIX_METADATA_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_RUNTIME_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_RUNTIME_PROBE_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const DEFAULT_RUNTIME_PROBE_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;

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
/// [`StaticPhpCliPrefixError::UnexpectedRuntimeExtension`] until the set is
/// measured for that version.
pub(crate) fn core_loaded_extensions(php_version: &str) -> Vec<&'static str> {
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

const PATCHED_PHP_SOURCES: [&str; 12] = [
    "configure.ac",
    "build/php.m4",
    "main/main.c",
    "TSRM/TSRM.h",
    "ext/ffi/ffi.c",
    "ext/opcache/ZendAccelerator.c",
    "ext/standard/php_fopen_wrapper.c",
    "ext/standard/proc_open.c",
    "ext/standard/info.c",
    "ext/sqlite3/sqlite3.c",
    "ext/pdo_sqlite/pdo_sqlite.c",
    "ext/readline/readline_cli.c",
];

/// Toolchain inputs that cannot be inferred from an SPC buildroot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StaticPhpCliPlatformInputs {
    /// macOS compiler, SDK, and compiler-rt identities.
    MacOs {
        /// Exact compiler identity digest.
        compiler_sha256: String,
        /// Exact SDK identity digest.
        sdk_sha256: String,
        /// Compiler-rt archive selected by the reviewed compiler.
        compiler_rt: PathBuf,
        /// Exact compiler-rt archive content digest.
        compiler_rt_sha256: String,
    },
    /// Linux compiler identity. An SDK identity is not applicable.
    Linux {
        /// Exact compiler identity digest.
        compiler_sha256: String,
    },
}

/// Deadline, cleanup, and output bounds for the staged PHP runtime probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StaticPhpCliProbeExecution {
    timeout: Duration,
    shutdown_grace: Duration,
    output_limit_bytes: usize,
}

impl StaticPhpCliProbeExecution {
    /// Creates a bounded runtime-probe policy.
    pub fn new(
        timeout: Duration,
        shutdown_grace: Duration,
        output_limit_bytes: usize,
    ) -> Result<Self, StaticPhpCliPrefixError> {
        if timeout.is_zero()
            || timeout > Duration::from_secs(i64::MAX as u64)
            || shutdown_grace.is_zero()
            || shutdown_grace > Duration::from_secs(i64::MAX as u64)
            || output_limit_bytes == 0
        {
            return Err(StaticPhpCliPrefixError::InvalidProbeExecution {
                timeout,
                shutdown_grace,
                output_limit_bytes,
            });
        }

        Ok(Self {
            timeout,
            shutdown_grace,
            output_limit_bytes,
        })
    }

    /// Returns the runtime-probe deadline.
    pub fn timeout(self) -> Duration {
        self.timeout
    }

    /// Returns the TERM-to-KILL grace period.
    pub fn shutdown_grace(self) -> Duration {
        self.shutdown_grace
    }

    /// Returns the maximum retained stdout and stderr bytes.
    pub fn output_limit_bytes(self) -> usize {
        self.output_limit_bytes
    }
}

impl Default for StaticPhpCliProbeExecution {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_RUNTIME_PROBE_TIMEOUT,
            shutdown_grace: DEFAULT_RUNTIME_PROBE_SHUTDOWN_GRACE,
            output_limit_bytes: DEFAULT_RUNTIME_PROBE_OUTPUT_LIMIT_BYTES,
        }
    }
}

/// Identity of a materialized and validated static PHP prefix.
#[derive(Debug, Eq, PartialEq)]
pub struct StaticPhpCliPrefix {
    path: PathBuf,
    identity: PrefixDirectoryIdentity,
    recipe_sha256: String,
    build_lock_sha256: String,
    tree_sha256: String,
    php_sha256: String,
    link_plan_sha256: String,
    directives_sha256: String,
    patched_files_sha256: String,
    loaded_extensions: BTreeSet<String>,
}

/// Portable content identity of a validated static PHP prefix.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StaticPhpCliPrefixIdentity {
    schema_version: u32,
    recipe_sha256: String,
    build_lock_sha256: String,
    tree_sha256: String,
    php_sha256: String,
    link_plan_sha256: String,
    directives_sha256: String,
    patched_files_sha256: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PrefixDirectoryIdentity {
    device: u64,
    inode: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SourceSnapshot {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    mode: u32,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

impl StaticPhpCliPrefix {
    /// Reopens and fully validates an existing static PHP prefix.
    pub fn open(
        recipe: &RuntimeRecipe,
        build_lock: &RuntimeBuildLock,
        path: impl AsRef<Path>,
        expected: &StaticPhpCliPrefixIdentity,
    ) -> Result<Self, StaticPhpCliPrefixError> {
        Self::open_with_execution(
            recipe,
            build_lock,
            path,
            expected,
            &StaticPhpCliProbeExecution::default(),
        )
    }

    /// Reopens and validates a prefix with caller-supplied runtime-probe bounds.
    pub fn open_with_execution(
        recipe: &RuntimeRecipe,
        build_lock: &RuntimeBuildLock,
        path: impl AsRef<Path>,
        expected: &StaticPhpCliPrefixIdentity,
        execution: &StaticPhpCliProbeExecution,
    ) -> Result<Self, StaticPhpCliPrefixError> {
        open_static_php_cli_prefix(recipe, build_lock, path.as_ref(), expected, execution)
    }

    /// Returns the new prefix path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the installed PHP executable digest.
    pub fn php_sha256(&self) -> &str {
        &self.php_sha256
    }

    /// Returns the complete schema-5 link-plan digest.
    pub fn link_plan_sha256(&self) -> &str {
        &self.link_plan_sha256
    }

    /// Returns the digest of the ordered linker directives.
    pub fn directives_sha256(&self) -> &str {
        &self.directives_sha256
    }

    /// Returns the digest of the PHP files targeted by provider patches.
    pub fn patched_files_sha256(&self) -> &str {
        &self.patched_files_sha256
    }

    /// Returns the extension names the staged `bin/php` reported when probed.
    ///
    /// Names are lowercase with any `Zend ` prefix removed. The probe requires
    /// this set to equal the build lock's static closure plus the core
    /// extensions PHP itself registers.
    pub fn loaded_extensions(&self) -> &BTreeSet<String> {
        &self.loaded_extensions
    }

    /// Returns the portable identity needed to reopen this exact prefix.
    pub fn identity(&self) -> StaticPhpCliPrefixIdentity {
        StaticPhpCliPrefixIdentity {
            schema_version: STATIC_PHP_CLI_PREFIX_IDENTITY_SCHEMA_VERSION,
            recipe_sha256: self.recipe_sha256.clone(),
            build_lock_sha256: self.build_lock_sha256.clone(),
            tree_sha256: self.tree_sha256.clone(),
            php_sha256: self.php_sha256.clone(),
            link_plan_sha256: self.link_plan_sha256.clone(),
            directives_sha256: self.directives_sha256.clone(),
            patched_files_sha256: self.patched_files_sha256.clone(),
        }
    }
}

impl StaticPhpCliPrefixIdentity {
    /// Returns the portable identity schema version.
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// Returns the canonical runtime recipe digest.
    pub fn recipe_sha256(&self) -> &str {
        &self.recipe_sha256
    }

    /// Returns the canonical resolved build-lock digest.
    pub fn build_lock_sha256(&self) -> &str {
        &self.build_lock_sha256
    }

    /// Returns the complete prefix-tree digest.
    pub fn tree_sha256(&self) -> &str {
        &self.tree_sha256
    }

    /// Returns the installed PHP executable digest.
    pub fn php_sha256(&self) -> &str {
        &self.php_sha256
    }

    /// Returns the complete schema-5 link-plan digest.
    pub fn link_plan_sha256(&self) -> &str {
        &self.link_plan_sha256
    }

    /// Returns the digest of the ordered linker directives.
    pub fn directives_sha256(&self) -> &str {
        &self.directives_sha256
    }

    /// Returns the digest of the PHP files targeted by provider patches.
    pub fn patched_files_sha256(&self) -> &str {
        &self.patched_files_sha256
    }
}

fn open_static_php_cli_prefix(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    path: &Path,
    expected: &StaticPhpCliPrefixIdentity,
    execution: &StaticPhpCliProbeExecution,
) -> Result<StaticPhpCliPrefix, StaticPhpCliPrefixError> {
    recipe.validate()?;
    build_lock.validate_recipe(recipe)?;

    let recipe_sha256 = recipe.sha256()?;
    let build_lock_sha256 = build_lock.sha256()?;
    if expected.schema_version != STATIC_PHP_CLI_PREFIX_IDENTITY_SCHEMA_VERSION
        || expected.recipe_sha256 != recipe_sha256
        || expected.build_lock_sha256 != build_lock_sha256
    {
        return Err(StaticPhpCliPrefixError::IdentityMismatch {
            path: path.to_path_buf(),
        });
    }

    let (identity, tree_sha256) = capture_prefix_tree(path)
        .map_err(|error| StaticPhpCliPrefixError::InvalidActivationIdentity(error.to_string()))?;
    if tree_sha256 != expected.tree_sha256 {
        return Err(StaticPhpCliPrefixError::IdentityMismatch {
            path: path.to_path_buf(),
        });
    }

    let plan_path = path.join("lib").join(LINK_PLAN);
    let plan = read_verified(&plan_path)?;
    let inspected = inspect_link_plan_from_bytes(
        recipe.target().os().unwrap_or_default(),
        recipe.target().arch(),
        recipe.target().environment().unwrap_or_default(),
        path,
        &plan,
        "selected static PHP prefix",
    )
    .map_err(StaticPhpCliPrefixError::InvalidLinkPlan)?;
    let source = inspected.source_inputs().ok_or_else(|| {
        StaticPhpCliPrefixError::InvalidLinkPlan(
            "selected static PHP prefix omitted source identity".to_string(),
        )
    })?;
    if source.php_version() != recipe.php_version()
        || source.build_lock_sha256() != Some(build_lock_sha256.as_str())
        || source.staticphp_builder_sha256() != Some(build_lock.provider().executable_sha256())
    {
        return Err(StaticPhpCliPrefixError::IdentityMismatch {
            path: path.to_path_buf(),
        });
    }

    let php_sha256 = sha256_file(&path.join("bin/php"))?;
    let link_plan_sha256 = inspected.sha256().to_string();
    let directives_sha256 = inspected.directives_sha256().to_string();
    let patched_files_sha256 = source.patched_files_sha256().to_string();
    if php_sha256 != expected.php_sha256
        || link_plan_sha256 != expected.link_plan_sha256
        || directives_sha256 != expected.directives_sha256
        || patched_files_sha256 != expected.patched_files_sha256
    {
        return Err(StaticPhpCliPrefixError::IdentityMismatch {
            path: path.to_path_buf(),
        });
    }

    validate_static_runtime_contract(path, recipe_requires_swoole(recipe))
        .map_err(StaticPhpCliPrefixError::InvalidRuntimeContract)?;
    let php_version = installed_php_version(path)?;
    if php_version != recipe.php_version() {
        return Err(StaticPhpCliPrefixError::PhpVersionMismatch {
            expected: recipe.php_version().to_string(),
            found: php_version,
        });
    }
    let loaded_extensions =
        validate_runtime_executable(recipe, build_lock, path, Some(&php_sha256), execution)?;
    validate_configuration_layout(recipe, path)?;

    let (final_identity, final_tree_sha256) = capture_prefix_tree(path)
        .map_err(|error| StaticPhpCliPrefixError::InvalidActivationIdentity(error.to_string()))?;
    if final_identity != identity || final_tree_sha256 != tree_sha256 {
        return Err(StaticPhpCliPrefixError::IdentityMismatch {
            path: path.to_path_buf(),
        });
    }

    Ok(StaticPhpCliPrefix {
        path: path.to_path_buf(),
        identity,
        recipe_sha256,
        build_lock_sha256,
        tree_sha256,
        php_sha256,
        link_plan_sha256,
        directives_sha256,
        patched_files_sha256,
        loaded_extensions,
    })
}

/// Materializes an SPC buildroot into a new validated static PHP prefix.
///
/// `destination` must not exist. Post-publication failures restore the exact
/// materialized directory to its stage path. Concurrent replacement is retained
/// and reported rather than deleted.
pub fn materialize_static_php_cli_prefix(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    workspace: &Path,
    destination: &Path,
    platform: &StaticPhpCliPlatformInputs,
) -> Result<StaticPhpCliPrefix, StaticPhpCliPrefixError> {
    materialize_static_php_cli_prefix_with_execution(
        recipe,
        build_lock,
        workspace,
        destination,
        platform,
        &StaticPhpCliProbeExecution::default(),
    )
}

/// Materializes an SPC buildroot with caller-supplied runtime-probe bounds.
pub fn materialize_static_php_cli_prefix_with_execution(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    workspace: &Path,
    destination: &Path,
    platform: &StaticPhpCliPlatformInputs,
    execution: &StaticPhpCliProbeExecution,
) -> Result<StaticPhpCliPrefix, StaticPhpCliPrefixError> {
    recipe.validate()?;
    build_lock.validate_recipe(recipe)?;
    validate_target(recipe, platform)?;
    let workspace = &absolute_path(workspace)?;
    let destination = &absolute_path(destination)?;
    let parent =
        destination
            .parent()
            .ok_or_else(|| StaticPhpCliPrefixError::InvalidDestination {
                path: destination.to_path_buf(),
            })?;
    require_directory(parent)?;
    let _publication_lock = acquire_materialization_lock(destination)?;
    require_absent(destination)?;
    require_directory(workspace)?;

    let buildroot = workspace.join("buildroot");
    let source_root = workspace.join("source/php-src");
    require_directory(&buildroot)?;
    require_directory(&source_root)?;

    let stage = tempfile::Builder::new()
        .prefix(".ripht-prefix-")
        .tempdir_in(parent)
        .map_err(|source| StaticPhpCliPrefixError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    let prefix = stage.path();

    fs::create_dir(prefix.join("bin"))?;
    fs::create_dir(prefix.join("include"))?;
    fs::create_dir(prefix.join("lib"))?;

    copy_regular(
        &buildroot.join("bin/php"),
        &prefix.join("bin/php"),
        Some(0o755),
    )?;
    copy_tree(
        &buildroot.join("include/php"),
        &prefix.join("include/php"),
        PrefixCopyMode::ProviderOutput,
    )?;
    copy_archives(&buildroot.join("lib"), &prefix.join("lib"))?;
    copy_optional_pkgconfig(&buildroot, prefix)?;

    if let StaticPhpCliPlatformInputs::MacOs {
        compiler_rt,
        compiler_rt_sha256,
        ..
    } = platform
    {
        copy_regular_with_digest(
            compiler_rt,
            &prefix.join("lib/libclang_rt.osx.a"),
            0o644,
            compiler_rt_sha256,
        )?;
    }

    let php_config = php_config_script(&buildroot)?;
    let libs = php_config_libs(&php_config)?;
    let rewritten = relocatable_php_config(&php_config, &buildroot)?;
    write_new(&prefix.join(PHP_CONFIG), rewritten.as_bytes(), 0o755)?;

    let patched_files_sha256 = patched_files_sha256(&source_root)?;
    let php_version = installed_php_version(prefix)?;
    if php_version != recipe.php_version() {
        return Err(StaticPhpCliPrefixError::PhpVersionMismatch {
            expected: recipe.php_version().to_string(),
            found: php_version,
        });
    }
    let loaded_extensions =
        validate_runtime_executable(recipe, build_lock, prefix, None, execution)?;
    validate_configuration_layout(recipe, prefix)?;

    let php_source = build_lock
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "php-src")
        .ok_or(StaticPhpCliPrefixError::MissingPhpSource)?;
    let (directives, dependencies) = link_directives(recipe, prefix, &buildroot, &libs)?;
    if !dependencies.is_empty() {
        merge_archives(prefix, &dependencies)?;
    }
    let directives_sha256 = digest_lines(&directives);
    let archives = link_plan_archives(prefix)?;
    let build_lock_sha256 = build_lock.sha256()?;
    let recipe_sha256 = recipe.sha256()?;
    let swoole_coroutine_context = swoole_coroutine_context(recipe, prefix)?;
    let (compiler_sha256, sdk_sha256) = platform_identity(platform);
    let plan = serde_json::to_vec_pretty(&json!({
        "schema_version": 5,
        "target": {
            "os": recipe.target().os().unwrap_or_default(),
            "arch": recipe.target().arch(),
            "env": recipe.target().environment().unwrap_or_default(),
        },
        "archives": archives,
        "directives": directives,
        "directives_sha256": directives_sha256,
        "platform_inputs": {
            "compiler_sha256": compiler_sha256,
            "sdk_sha256": sdk_sha256,
        },
        "source_inputs": {
            "php_version": recipe.php_version(),
            "php_tarball": php_source.location(),
            "php_tarball_hash": php_source.sha256(),
            "patched_files_sha256": patched_files_sha256,
            "build_lock_sha256": build_lock_sha256,
            "staticphp_builder_sha256": build_lock.provider().executable_sha256(),
            "swoole_coroutine_context": swoole_coroutine_context,
        },
    }))?;
    let plan_path = prefix.join("lib").join(LINK_PLAN);
    write_new(&plan_path, &plan, 0o644)?;

    let inspected = inspect_link_plan_from_bytes(
        recipe.target().os().unwrap_or_default(),
        recipe.target().arch(),
        recipe.target().environment().unwrap_or_default(),
        prefix,
        &plan,
        "new static PHP prefix",
    )
    .map_err(StaticPhpCliPrefixError::InvalidLinkPlan)?;
    let source = inspected.source_inputs().ok_or_else(|| {
        StaticPhpCliPrefixError::InvalidLinkPlan(
            "new static PHP prefix omitted source identity".to_string(),
        )
    })?;
    if source.build_lock_sha256() != Some(build_lock_sha256.as_str())
        || source.staticphp_builder_sha256() != Some(build_lock.provider().executable_sha256())
    {
        return Err(StaticPhpCliPrefixError::InvalidLinkPlan(
            "new static PHP prefix provenance does not match its build lock".to_string(),
        ));
    }
    validate_static_runtime_contract(prefix, recipe_requires_swoole(recipe))
        .map_err(StaticPhpCliPrefixError::InvalidRuntimeContract)?;
    let php_sha256 = sha256_file(&prefix.join("bin/php"))?;
    let link_plan_sha256 = inspected.sha256().to_string();

    directory_sync::sync_tree(prefix).map_err(directory_sync_error)?;
    let (identity, tree_sha256) = capture_prefix_tree(prefix)
        .map_err(|error| StaticPhpCliPrefixError::InvalidActivationIdentity(error.to_string()))?;
    publish_materialized_prefix(
        stage.path(),
        destination,
        parent,
        identity,
        &tree_sha256,
        finalize_materialized_prefix,
    )?;

    Ok(StaticPhpCliPrefix {
        path: destination.to_path_buf(),
        identity,
        recipe_sha256,
        build_lock_sha256,
        tree_sha256,
        php_sha256,
        link_plan_sha256,
        directives_sha256,
        patched_files_sha256,
        loaded_extensions,
    })
}

/// Result of atomically selecting a materialized static PHP prefix.
///
/// Dropping an uncommitted activation attempts to restore the prior selection and
/// return the new prefix to its stage path. Call [`Self::abort`] when rollback
/// failures must be reported to the caller.
#[must_use = "the activation must be committed or explicitly aborted"]
#[derive(Debug)]
pub struct StaticPhpCliPrefixActivation {
    prefix: Option<StaticPhpCliPrefix>,
    previous: Option<StaticPhpCliPrefixBackup>,
    rollback: Option<StaticPhpCliPrefixRollback>,
}

impl StaticPhpCliPrefixActivation {
    /// Returns the newly selected prefix.
    pub fn prefix(&self) -> &StaticPhpCliPrefix {
        self.prefix
            .as_ref()
            .expect("a live activation retains its prefix")
    }

    /// Returns the previous prefix retained for explicit retirement.
    pub fn previous(&self) -> Option<&StaticPhpCliPrefixBackup> {
        self.previous.as_ref()
    }

    /// Revalidates the selected path, complete tree, PHP executable, and link plan.
    pub fn validate_selected(&self) -> Result<(), StaticPhpCliPrefixActivationError> {
        let prefix = self
            .prefix
            .as_ref()
            .expect("a live activation retains its prefix");
        let rollback = self
            .rollback
            .as_ref()
            .expect("a live activation retains its rollback capability");

        verify_cap_directory_binding(
            &rollback.destination_parent,
            &rollback.destination_name,
            &rollback.destination_path,
            &rollback.directory,
            rollback.identity,
        )?;
        let tree_sha256 = sync_cap_tree(&rollback.directory, &rollback.destination_path)?;
        if tree_sha256 != prefix.tree_sha256 {
            return Err(activation_unsafe(
                &rollback.destination_path,
                "selected prefix tree changed after activation",
            ));
        }
        verify_prefix_content(prefix)
    }

    /// Commits the activation and retires the previous prefix.
    ///
    /// Call this only after post-activation validation succeeds.
    pub fn retire_previous(
        mut self,
    ) -> Result<StaticPhpCliPrefix, StaticPhpCliPrefixActivationError> {
        self.rollback = None;
        if let Some(previous) = self.previous.take() {
            previous.retire()?;
        }

        Ok(self
            .prefix
            .take()
            .expect("a live activation retains its prefix"))
    }

    /// Restores the prior selection and returns the materialized prefix to its stage path.
    pub fn abort(mut self) -> Result<StaticPhpCliPrefix, StaticPhpCliPrefixActivationError> {
        let rollback = self
            .rollback
            .take()
            .expect("an uncommitted activation has rollback state");
        restore_published_prefix(&rollback, self.previous.as_ref())?;
        self.previous = None;
        self.prefix
            .as_mut()
            .expect("a live activation retains its prefix")
            .path = rollback.stage_path;

        Ok(self
            .prefix
            .take()
            .expect("a live activation retains its prefix"))
    }
}

impl Drop for StaticPhpCliPrefixActivation {
    fn drop(&mut self) {
        if let Some(rollback) = self.rollback.take() {
            let _ = restore_published_prefix(&rollback, self.previous.as_ref());
        }
    }
}

struct StaticPhpCliPrefixRollback {
    stage_parent: Dir,
    stage_name: OsString,
    stage_path: PathBuf,
    destination_parent: Dir,
    destination_name: OsString,
    destination_path: PathBuf,
    directory: Dir,
    identity: PrefixDirectoryIdentity,
}

impl std::fmt::Debug for StaticPhpCliPrefixRollback {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StaticPhpCliPrefixRollback")
            .field("stage_path", &self.stage_path)
            .field("destination_path", &self.destination_path)
            .finish_non_exhaustive()
    }
}

/// Previous selected prefix held under a unique sibling path.
pub struct StaticPhpCliPrefixBackup {
    parent: Dir,
    directory: Dir,
    name: OsString,
    path: PathBuf,
    identity: PrefixDirectoryIdentity,
}

impl std::fmt::Debug for StaticPhpCliPrefixBackup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StaticPhpCliPrefixBackup")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl StaticPhpCliPrefixBackup {
    /// Returns the retained previous-prefix path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Deletes this exact retained prefix without following a replacement path.
    pub fn retire(self) -> Result<(), StaticPhpCliPrefixActivationError> {
        verify_cap_directory_binding(
            &self.parent,
            &self.name,
            &self.path,
            &self.directory,
            self.identity,
        )?;

        let retired_name = unique_sibling_name(&self.parent, &self.name, "retiring", &self.path)?;
        let retired_path = self.path.with_file_name(&retired_name);
        self.parent
            .rename(&self.name, &self.parent, &retired_name)
            .map_err(|source| activation_io("isolate previous prefix", &self.path, source))?;
        sync_cap_directory(
            &self.parent,
            self.path.parent().expect("backup has a parent"),
        )?;
        verify_cap_directory_binding(
            &self.parent,
            &retired_name,
            &retired_path,
            &self.directory,
            self.identity,
        )?;
        self.directory
            .remove_open_dir_all()
            .map_err(|source| activation_io("retire previous prefix", &retired_path, source))?;
        sync_cap_directory(
            &self.parent,
            self.path.parent().expect("backup has a parent"),
        )
    }
}

/// Atomically selects a fully materialized static PHP prefix.
///
/// The prefix is consumed so its validated directory identity cannot be reused.
/// When a selected prefix already exists, it remains available through the returned
/// activation until the caller explicitly retires it.
pub fn activate_static_php_cli_prefix(
    prefix: StaticPhpCliPrefix,
    destination: impl AsRef<Path>,
) -> Result<StaticPhpCliPrefixActivation, StaticPhpCliPrefixActivationError> {
    let destination = destination.as_ref();
    let destination = std::path::absolute(destination)
        .map_err(|source| activation_io("resolve prefix destination", destination, source))?;
    activate_static_php_cli_prefix_with(prefix, &destination, || Ok(()), || Ok(()))
}

fn activate_static_php_cli_prefix_with<F, G>(
    mut prefix: StaticPhpCliPrefix,
    destination: &Path,
    after_backup: F,
    after_publish: G,
) -> Result<StaticPhpCliPrefixActivation, StaticPhpCliPrefixActivationError>
where
    F: FnOnce() -> io::Result<()>,
    G: FnOnce() -> io::Result<()>,
{
    let stage_path = prefix.path.clone();
    let (stage_parent, stage_name, stage_parent_path) = open_prefix_parent(prefix.path())?;
    let stage_directory = open_bound_directory(
        &stage_parent,
        &stage_name,
        prefix.path(),
        Some(prefix.identity),
    )?;
    let tree_sha256 = sync_cap_tree(&stage_directory, prefix.path())?;
    if tree_sha256 != prefix.tree_sha256 {
        return Err(activation_unsafe(
            prefix.path(),
            "prefix tree changed after materialization",
        ));
    }
    verify_prefix_content(&prefix)?;
    sync_cap_directory(&stage_parent, &stage_parent_path)?;

    let (destination_parent, destination_name, destination_parent_path) =
        open_prefix_parent(destination)?;
    let previous = match destination_parent.symlink_metadata(&destination_name) {
        Ok(_) => {
            let directory =
                open_bound_directory(&destination_parent, &destination_name, destination, None)?;
            let identity = cap_directory_identity(&directory, destination)?;
            let backup_parent = destination_parent.try_clone().map_err(|source| {
                activation_io(
                    "clone selected-prefix parent",
                    &destination_parent_path,
                    source,
                )
            })?;
            let backup_name = unique_sibling_name(
                &destination_parent,
                &destination_name,
                "previous",
                destination,
            )?;
            let backup_path = destination.with_file_name(&backup_name);
            destination_parent
                .rename(&destination_name, &destination_parent, &backup_name)
                .map_err(|source| activation_io("retain selected prefix", destination, source))?;
            let previous = StaticPhpCliPrefixBackup {
                parent: backup_parent,
                directory,
                name: backup_name,
                path: backup_path,
                identity,
            };
            if let Err(error) = sync_cap_directory(&destination_parent, &destination_parent_path)
                .and_then(|()| {
                    verify_cap_directory_binding(
                        &previous.parent,
                        &previous.name,
                        &previous.path,
                        &previous.directory,
                        previous.identity,
                    )
                })
            {
                return rollback_prefix_activation(
                    Some(previous),
                    &destination_parent,
                    &destination_name,
                    destination,
                    &destination_parent_path,
                    io::Error::other(error),
                );
            }

            Some(previous)
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(activation_io(
                "inspect selected prefix",
                destination,
                source,
            ));
        }
    };

    let publish = after_backup().and_then(|()| {
        verify_cap_directory_binding(
            &stage_parent,
            &stage_name,
            prefix.path(),
            &stage_directory,
            prefix.identity,
        )
        .map_err(io::Error::other)?;
        let tree_sha256 =
            sync_cap_tree(&stage_directory, prefix.path()).map_err(io::Error::other)?;
        if tree_sha256 != prefix.tree_sha256 {
            return Err(io::Error::other("prefix tree changed before activation"));
        }
        stage_parent.rename(&stage_name, &destination_parent, &destination_name)
    });

    if let Err(source) = publish {
        return rollback_prefix_activation(
            previous,
            &destination_parent,
            &destination_name,
            destination,
            &destination_parent_path,
            source,
        );
    }

    if let Err(source) = after_publish() {
        return rollback_published_prefix(
            &stage_parent,
            &stage_name,
            prefix.path(),
            &destination_parent,
            &destination_name,
            destination,
            &stage_directory,
            prefix.identity,
            previous,
            source,
        );
    }

    if let Err(error) = sync_cap_directory(&destination_parent, &destination_parent_path)
        .and_then(|()| {
            verify_cap_directory_binding(
                &destination_parent,
                &destination_name,
                destination,
                &stage_directory,
                prefix.identity,
            )
        })
        .and_then(|()| {
            let tree_sha256 = sync_cap_tree(&stage_directory, destination)?;
            if tree_sha256 == prefix.tree_sha256 {
                Ok(())
            } else {
                Err(activation_unsafe(
                    destination,
                    "selected prefix tree changed during activation",
                ))
            }
        })
    {
        return rollback_published_prefix(
            &stage_parent,
            &stage_name,
            prefix.path(),
            &destination_parent,
            &destination_name,
            destination,
            &stage_directory,
            prefix.identity,
            previous,
            io::Error::other(error),
        );
    }
    prefix.path = destination.to_path_buf();
    let identity = prefix.identity;

    Ok(StaticPhpCliPrefixActivation {
        prefix: Some(prefix),
        previous,
        rollback: Some(StaticPhpCliPrefixRollback {
            stage_parent,
            stage_name,
            stage_path,
            destination_parent,
            destination_name,
            destination_path: destination.to_path_buf(),
            directory: stage_directory,
            identity,
        }),
    })
}

fn rollback_prefix_activation(
    previous: Option<StaticPhpCliPrefixBackup>,
    destination_parent: &Dir,
    destination_name: &OsStr,
    destination: &Path,
    destination_parent_path: &Path,
    publish: io::Error,
) -> Result<StaticPhpCliPrefixActivation, StaticPhpCliPrefixActivationError> {
    let Some(previous) = previous else {
        return Err(StaticPhpCliPrefixActivationError::Publish { source: publish });
    };

    if let Ok(metadata) = destination_parent.symlink_metadata(destination_name) {
        let reason = if metadata.file_type().is_symlink() {
            "selected path became a symbolic link"
        } else {
            "selected path became occupied"
        };

        return Err(StaticPhpCliPrefixActivationError::RollbackFailed {
            backup: previous.path,
            publish,
            rollback: reason.to_string(),
        });
    }

    if let Err(error) = verify_cap_directory_binding(
        &previous.parent,
        &previous.name,
        &previous.path,
        &previous.directory,
        previous.identity,
    ) {
        return Err(StaticPhpCliPrefixActivationError::RollbackFailed {
            backup: previous.path,
            publish,
            rollback: error.to_string(),
        });
    }

    if let Err(source) =
        previous
            .parent
            .rename(&previous.name, destination_parent, destination_name)
    {
        return Err(StaticPhpCliPrefixActivationError::RollbackFailed {
            backup: previous.path,
            publish,
            rollback: source.to_string(),
        });
    }

    if let Err(error) = sync_cap_directory(destination_parent, destination_parent_path) {
        return Err(StaticPhpCliPrefixActivationError::RollbackFailed {
            backup: destination.to_path_buf(),
            publish,
            rollback: error.to_string(),
        });
    }

    Err(StaticPhpCliPrefixActivationError::PublishRolledBack { source: publish })
}

#[allow(clippy::too_many_arguments)]
fn rollback_published_prefix(
    stage_parent: &Dir,
    stage_name: &OsStr,
    stage_path: &Path,
    destination_parent: &Dir,
    destination_name: &OsStr,
    destination_path: &Path,
    directory: &Dir,
    identity: PrefixDirectoryIdentity,
    previous: Option<StaticPhpCliPrefixBackup>,
    publish: io::Error,
) -> Result<StaticPhpCliPrefixActivation, StaticPhpCliPrefixActivationError> {
    if let Err(error) = restore_published_parts(
        stage_parent,
        stage_name,
        stage_path,
        destination_parent,
        destination_name,
        destination_path,
        directory,
        identity,
        previous.as_ref(),
    ) {
        return Err(StaticPhpCliPrefixActivationError::RollbackFailed {
            backup: previous
                .map(|previous| previous.path)
                .unwrap_or_else(|| stage_path.to_path_buf()),
            publish,
            rollback: error.to_string(),
        });
    }

    Err(StaticPhpCliPrefixActivationError::PublishRolledBack { source: publish })
}

fn restore_published_prefix(
    rollback: &StaticPhpCliPrefixRollback,
    previous: Option<&StaticPhpCliPrefixBackup>,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    restore_published_parts(
        &rollback.stage_parent,
        &rollback.stage_name,
        &rollback.stage_path,
        &rollback.destination_parent,
        &rollback.destination_name,
        &rollback.destination_path,
        &rollback.directory,
        rollback.identity,
        previous,
    )
}

#[allow(clippy::too_many_arguments)]
fn restore_published_parts(
    stage_parent: &Dir,
    stage_name: &OsStr,
    stage_path: &Path,
    destination_parent: &Dir,
    destination_name: &OsStr,
    destination_path: &Path,
    directory: &Dir,
    identity: PrefixDirectoryIdentity,
    previous: Option<&StaticPhpCliPrefixBackup>,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    if let Some(previous) = previous {
        verify_cap_directory_binding(
            &previous.parent,
            &previous.name,
            &previous.path,
            &previous.directory,
            previous.identity,
        )?;
    }

    verify_cap_directory_binding(
        destination_parent,
        destination_name,
        destination_path,
        directory,
        identity,
    )?;

    match stage_parent.symlink_metadata(stage_name) {
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(activation_unsafe(
                stage_path,
                "stage path became occupied before rollback",
            ));
        }
        Err(source) => {
            return Err(activation_io("inspect rollback stage", stage_path, source));
        }
    }

    destination_parent
        .rename(destination_name, stage_parent, stage_name)
        .map_err(|source| {
            activation_io("return selected prefix to stage", destination_path, source)
        })?;
    sync_cap_directory(
        destination_parent,
        destination_path.parent().expect("prefix has parent"),
    )?;
    sync_cap_directory(stage_parent, stage_path.parent().expect("stage has parent"))?;
    verify_cap_directory_binding(stage_parent, stage_name, stage_path, directory, identity)?;

    if let Some(previous) = previous {
        previous
            .parent
            .rename(&previous.name, destination_parent, destination_name)
            .map_err(|source| activation_io("restore previous prefix", &previous.path, source))?;
        sync_cap_directory(
            destination_parent,
            destination_path.parent().expect("prefix has parent"),
        )?;
        verify_cap_directory_binding(
            destination_parent,
            destination_name,
            destination_path,
            &previous.directory,
            previous.identity,
        )?;
    }

    Ok(())
}

/// A relative path's parent can be empty, which no directory open accepts.
fn absolute_path(path: &Path) -> Result<PathBuf, StaticPhpCliPrefixError> {
    std::path::absolute(path).map_err(|source| StaticPhpCliPrefixError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn open_prefix_parent(
    path: &Path,
) -> Result<(Dir, OsString, PathBuf), StaticPhpCliPrefixActivationError> {
    let name = match path.components().next_back() {
        Some(Component::Normal(name)) => name.to_os_string(),
        _ => {
            return Err(activation_unsafe(
                path,
                "prefix path must end with one normal component",
            ));
        }
    };
    let parent_path = path
        .parent()
        .ok_or_else(|| activation_unsafe(path, "prefix path must have a parent directory"))?;
    let before = fs::symlink_metadata(parent_path)
        .map_err(|source| activation_io("inspect prefix parent", parent_path, source))?;

    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(activation_unsafe(
            parent_path,
            "prefix parent must be a non-symlink directory",
        ));
    }

    let directory = Dir::open_ambient_dir(parent_path, ambient_authority())
        .map_err(|source| activation_io("open prefix parent", parent_path, source))?;
    let opened = directory
        .dir_metadata()
        .map_err(|source| activation_io("inspect opened prefix parent", parent_path, source))?;
    let after = fs::symlink_metadata(parent_path)
        .map_err(|source| activation_io("inspect prefix parent", parent_path, source))?;

    if after.file_type().is_symlink()
        || !after.is_dir()
        || std_directory_identity(&before) != cap_directory_identity_from_metadata(&opened)
        || cap_directory_identity_from_metadata(&opened) != std_directory_identity(&after)
    {
        return Err(activation_unsafe(
            parent_path,
            "prefix parent changed while opening",
        ));
    }

    Ok((directory, name, parent_path.to_path_buf()))
}

fn open_bound_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    expected: Option<PrefixDirectoryIdentity>,
) -> Result<Dir, StaticPhpCliPrefixActivationError> {
    let metadata = parent
        .symlink_metadata(name)
        .map_err(|source| activation_io("inspect prefix directory", path, source))?;

    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(activation_unsafe(
            path,
            "prefix must be a non-symlink directory",
        ));
    }

    let directory = parent
        .open_dir_nofollow(name)
        .map_err(|source| activation_io("open prefix directory", path, source))?;
    let identity = cap_directory_identity(&directory, path)?;
    if expected.is_some_and(|expected| identity != expected) {
        return Err(activation_unsafe(
            path,
            "materialized prefix directory was replaced",
        ));
    }
    verify_cap_directory_binding(parent, name, path, &directory, identity)?;

    Ok(directory)
}

fn verify_cap_directory_binding(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    directory: &Dir,
    expected: PrefixDirectoryIdentity,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    let opened = cap_directory_identity(directory, path)?;
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| activation_io("inspect prefix binding", path, source))?;

    if current.file_type().is_symlink()
        || !current.is_dir()
        || opened != expected
        || cap_directory_identity_from_metadata(&current) != expected
    {
        return Err(activation_unsafe(path, "prefix directory binding changed"));
    }

    Ok(())
}

fn sync_cap_tree(
    directory: &Dir,
    path: &Path,
) -> Result<String, StaticPhpCliPrefixActivationError> {
    let mut digest = Sha256::new();
    let root = directory
        .dir_metadata()
        .map_err(|source| activation_io("inspect prefix root", path, source))?;
    digest.update(b"d");
    digest.update(root.mode().to_be_bytes());
    let mut budget = PrefixTraversalBudget::new();
    digest_cap_tree(directory, path, &mut digest, 0, &mut budget)?;

    Ok(format!("{:x}", digest.finalize()))
}

fn digest_cap_tree(
    directory: &Dir,
    path: &Path,
    digest: &mut Sha256,
    depth: usize,
    budget: &mut PrefixTraversalBudget,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    if depth > MAX_PREFIX_TREE_DEPTH {
        return Err(activation_unsafe(
            path,
            "prefix tree exceeds the depth limit",
        ));
    }
    let directory_before = directory
        .dir_metadata()
        .map(|metadata| cap_source_snapshot(&metadata))
        .map_err(|source| activation_io("inspect prefix directory", path, source))?;
    let mut entries = directory
        .entries()
        .map_err(|source| activation_io("read prefix directory", path, source))?
        .map(|entry| {
            budget.take_activation(path)?;
            entry
                .map(|entry| entry.file_name())
                .map_err(|source| activation_io("read prefix directory entry", path, source))
        })
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();

    for name in entries {
        let entry_path = path.join(&name);
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| activation_io("inspect prefix entry", &entry_path, source))?;

        if metadata.file_type().is_symlink() {
            return Err(activation_unsafe(
                &entry_path,
                "prefix tree must not contain symbolic links",
            ));
        }

        let name_bytes = name.as_bytes();
        digest.update((name_bytes.len() as u64).to_be_bytes());
        digest.update(name_bytes);
        digest.update(metadata.mode().to_be_bytes());

        if metadata.is_dir() {
            digest.update(b"d");
            let expected = cap_source_snapshot(&metadata);
            let child = open_bound_directory(directory, &name, &entry_path, None)?;
            verify_cap_directory_snapshot(directory, &name, &entry_path, &child, expected)?;
            digest_cap_tree(&child, &entry_path, digest, depth + 1, budget)?;
            verify_cap_directory_snapshot(directory, &name, &entry_path, &child, expected)?;
        } else if metadata.is_file() && metadata.nlink() == 1 {
            digest.update(b"f");
            digest.update(metadata.len().to_be_bytes());
            let expected = cap_source_snapshot(&metadata);
            let mut options = CapOpenOptions::new();
            options
                .read(true)
                .follow(FollowSymlinks::No)
                .custom_flags(libc::O_NONBLOCK);
            let file = directory
                .open_with(&name, &options)
                .map(cap_std::fs::File::into_std)
                .map_err(|source| activation_io("open prefix file", &entry_path, source))?;
            let opened = file.metadata().map_err(|source| {
                activation_io("inspect opened prefix file", &entry_path, source)
            })?;
            let current = directory
                .symlink_metadata(&name)
                .map_err(|source| activation_io("inspect prefix file", &entry_path, source))?;
            if !opened.is_file()
                || current.file_type().is_symlink()
                || !current.is_file()
                || current.nlink() != 1
                || source_snapshot(&opened) != expected
                || cap_source_snapshot(&current) != expected
            {
                return Err(activation_unsafe(
                    &entry_path,
                    "prefix file changed while opening",
                ));
            }
            let mut file = file;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let read = file
                    .read(&mut buffer)
                    .map_err(|source| activation_io("read prefix file", &entry_path, source))?;
                if read == 0 {
                    break;
                }
                digest.update(&buffer[..read]);
            }
            file.sync_all()
                .map_err(|source| activation_io("sync prefix file", &entry_path, source))?;
            let opened = file.metadata().map_err(|source| {
                activation_io("reinspect opened prefix file", &entry_path, source)
            })?;
            let current = directory
                .symlink_metadata(&name)
                .map_err(|source| activation_io("reinspect prefix file", &entry_path, source))?;
            if current.file_type().is_symlink()
                || !current.is_file()
                || current.nlink() != 1
                || source_snapshot(&opened) != expected
                || cap_source_snapshot(&current) != expected
            {
                return Err(activation_unsafe(
                    &entry_path,
                    "prefix file changed while reading",
                ));
            }
        } else {
            return Err(activation_unsafe(
                &entry_path,
                "prefix entries must be uniquely linked regular files or directories",
            ));
        }
    }

    digest.update(b"e");
    let directory_after = directory
        .dir_metadata()
        .map(|metadata| cap_source_snapshot(&metadata))
        .map_err(|source| activation_io("reinspect prefix directory", path, source))?;
    if directory_after != directory_before {
        return Err(activation_unsafe(
            path,
            "prefix directory changed while reading",
        ));
    }
    sync_cap_directory(directory, path)
}

fn capture_prefix_tree(
    path: &Path,
) -> Result<(PrefixDirectoryIdentity, String), StaticPhpCliPrefixActivationError> {
    let (parent, name, _) = open_prefix_parent(path)?;
    let directory = open_bound_directory(&parent, &name, path, None)?;
    let identity = cap_directory_identity(&directory, path)?;
    let digest = sync_cap_tree(&directory, path)?;
    verify_cap_directory_binding(&parent, &name, path, &directory, identity)?;

    Ok((identity, digest))
}

fn verify_cap_directory_snapshot(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    directory: &Dir,
    expected: SourceSnapshot,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    let opened = directory
        .dir_metadata()
        .map_err(|source| activation_io("inspect opened prefix directory", path, source))?;
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| activation_io("inspect prefix directory", path, source))?;
    if current.file_type().is_symlink()
        || !current.is_dir()
        || cap_source_snapshot(&opened) != expected
        || cap_source_snapshot(&current) != expected
    {
        return Err(activation_unsafe(
            path,
            "prefix directory changed while reading",
        ));
    }

    Ok(())
}

fn acquire_materialization_lock(destination: &Path) -> Result<File, StaticPhpCliPrefixError> {
    let (parent, destination_name, parent_path) = open_prefix_parent(destination)
        .map_err(|error| StaticPhpCliPrefixError::InvalidActivationIdentity(error.to_string()))?;
    let mut lock_name = Vec::with_capacity(destination_name.as_bytes().len() + 20);
    lock_name.extend_from_slice(b".");
    lock_name.extend_from_slice(destination_name.as_bytes());
    lock_name.extend_from_slice(b".materialize.lock");
    let lock_name = OsString::from_vec(lock_name);
    let lock_path = parent_path.join(&lock_name);

    let mut create = CapOpenOptions::new();
    create
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .follow(FollowSymlinks::No);
    let file = match parent.open_with(&lock_name, &create) {
        Ok(file) => {
            let file = file.into_std();
            file.sync_all()
                .map_err(|source| StaticPhpCliPrefixError::Io {
                    path: lock_path.clone(),
                    source,
                })?;
            sync_cap_directory(&parent, &parent_path).map_err(|error| {
                StaticPhpCliPrefixError::InvalidActivationIdentity(error.to_string())
            })?;
            file
        }
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = parent.symlink_metadata(&lock_name).map_err(|source| {
                StaticPhpCliPrefixError::Io {
                    path: lock_path.clone(),
                    source,
                }
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.nlink() != 1 {
                return Err(StaticPhpCliPrefixError::UnsafeMaterializationLock { path: lock_path });
            }
            let mut open = CapOpenOptions::new();
            open.read(true).write(true).follow(FollowSymlinks::No);
            parent
                .open_with(&lock_name, &open)
                .map(cap_std::fs::File::into_std)
                .map_err(|source| StaticPhpCliPrefixError::Io {
                    path: lock_path.clone(),
                    source,
                })?
        }
        Err(source) => {
            return Err(StaticPhpCliPrefixError::Io {
                path: lock_path,
                source,
            });
        }
    };

    let opened = file
        .metadata()
        .map_err(|source| StaticPhpCliPrefixError::Io {
            path: lock_path.clone(),
            source,
        })?;
    let current =
        parent
            .symlink_metadata(&lock_name)
            .map_err(|source| StaticPhpCliPrefixError::Io {
                path: lock_path.clone(),
                source,
            })?;
    if !opened.is_file()
        || opened.nlink() != 1
        || current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || opened.dev() != current.dev()
        || opened.ino() != current.ino()
    {
        return Err(StaticPhpCliPrefixError::UnsafeMaterializationLock { path: lock_path });
    }

    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(StaticPhpCliPrefixError::MaterializationBusy {
            destination: destination.to_path_buf(),
        }),
        Err(fs::TryLockError::Error(source)) => Err(StaticPhpCliPrefixError::Io {
            path: lock_path,
            source,
        }),
    }
}

fn publish_materialized_prefix<F>(
    stage: &Path,
    destination: &Path,
    parent: &Path,
    expected_identity: PrefixDirectoryIdentity,
    expected_tree_sha256: &str,
    finalize: F,
) -> Result<(), StaticPhpCliPrefixError>
where
    F: FnOnce(&Path, &Path, PrefixDirectoryIdentity, &str) -> Result<(), StaticPhpCliPrefixError>,
{
    if let Err(source) = rename_directory_noreplace(stage, destination) {
        if matches!(
            source.kind(),
            io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
        ) {
            return Err(StaticPhpCliPrefixError::DestinationExists {
                path: destination.to_path_buf(),
            });
        }
        return Err(StaticPhpCliPrefixError::Io {
            path: destination.to_path_buf(),
            source,
        });
    }

    if let Err(cause) = finalize(destination, parent, expected_identity, expected_tree_sha256) {
        return match restore_failed_materialization(stage, destination, expected_identity) {
            Ok(()) => Err(cause),
            Err(rollback) => Err(StaticPhpCliPrefixError::MaterializationRollbackFailed {
                destination: destination.to_path_buf(),
                cause: Box::new(cause),
                rollback: rollback.to_string(),
            }),
        };
    }

    Ok(())
}

fn finalize_materialized_prefix(
    destination: &Path,
    parent: &Path,
    expected_identity: PrefixDirectoryIdentity,
    expected_tree_sha256: &str,
) -> Result<(), StaticPhpCliPrefixError> {
    sync_directory(parent)?;
    let (identity, tree_sha256) = capture_prefix_tree(destination)
        .map_err(|error| StaticPhpCliPrefixError::InvalidActivationIdentity(error.to_string()))?;
    if identity != expected_identity || tree_sha256 != expected_tree_sha256 {
        return Err(StaticPhpCliPrefixError::InvalidActivationIdentity(
            "materialized prefix changed during publication".to_string(),
        ));
    }
    Ok(())
}

fn restore_failed_materialization(
    stage: &Path,
    destination: &Path,
    expected_identity: PrefixDirectoryIdentity,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    let (stage_parent, stage_name, stage_parent_path) = open_prefix_parent(stage)?;
    let (destination_parent, destination_name, destination_parent_path) =
        open_prefix_parent(destination)?;
    let directory = open_bound_directory(
        &destination_parent,
        &destination_name,
        destination,
        Some(expected_identity),
    )?;
    match stage_parent.symlink_metadata(&stage_name) {
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(activation_unsafe(
                stage,
                "materialization stage became occupied before rollback",
            ));
        }
        Err(source) => {
            return Err(activation_io(
                "inspect materialization stage",
                stage,
                source,
            ));
        }
    }
    destination_parent
        .rename(&destination_name, &stage_parent, &stage_name)
        .map_err(|source| activation_io("restore materialization stage", destination, source))?;
    sync_cap_directory(&destination_parent, &destination_parent_path)?;
    if stage_parent_path != destination_parent_path {
        sync_cap_directory(&stage_parent, &stage_parent_path)?;
    }
    verify_cap_directory_binding(
        &stage_parent,
        &stage_name,
        stage,
        &directory,
        expected_identity,
    )
}

fn unique_sibling_name(
    parent: &Dir,
    name: &OsStr,
    label: &str,
    path: &Path,
) -> Result<OsString, StaticPhpCliPrefixActivationError> {
    let stem = name.to_string_lossy();

    for sequence in 1..=128 {
        let candidate =
            OsString::from(format!(".{stem}.{label}-{}-{sequence}", std::process::id()));
        match parent.symlink_metadata(&candidate) {
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(source) => {
                return Err(activation_io("inspect sibling prefix path", path, source));
            }
        }
    }

    Err(activation_unsafe(
        path,
        "could not allocate a unique sibling prefix path",
    ))
}

fn verify_prefix_content(
    prefix: &StaticPhpCliPrefix,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    let php = prefix.path.join("bin/php");
    let php_sha256 = sha256_file(&php)
        .map_err(|error| activation_unsafe(&php, format!("cannot verify PHP identity: {error}")))?;
    if php_sha256 != prefix.php_sha256 {
        return Err(activation_unsafe(
            &php,
            "PHP executable content changed after materialization",
        ));
    }

    let link_plan = prefix.path.join("lib").join(LINK_PLAN);
    let link_plan_sha256 = sha256_file(&link_plan).map_err(|error| {
        activation_unsafe(
            &link_plan,
            format!("cannot verify link-plan identity: {error}"),
        )
    })?;
    if link_plan_sha256 != prefix.link_plan_sha256 {
        return Err(activation_unsafe(
            &link_plan,
            "link-plan content changed after materialization",
        ));
    }

    Ok(())
}

fn cap_directory_identity(
    directory: &Dir,
    path: &Path,
) -> Result<PrefixDirectoryIdentity, StaticPhpCliPrefixActivationError> {
    directory
        .dir_metadata()
        .map(|metadata| cap_directory_identity_from_metadata(&metadata))
        .map_err(|source| activation_io("inspect opened prefix directory", path, source))
}

fn std_directory_identity(metadata: &Metadata) -> PrefixDirectoryIdentity {
    PrefixDirectoryIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn cap_directory_identity_from_metadata(metadata: &CapMetadata) -> PrefixDirectoryIdentity {
    PrefixDirectoryIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn sync_cap_directory(
    directory: &Dir,
    path: &Path,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    directory_sync::sync_directory(directory, path).map_err(|error| match error {
        directory_sync::DirectorySyncError::Unsafe { path, reason } => {
            activation_unsafe(&path, reason)
        }
        directory_sync::DirectorySyncError::Io {
            operation,
            path,
            source,
        } => activation_io(operation, &path, source),
    })
}

fn activation_unsafe(path: &Path, reason: impl Into<String>) -> StaticPhpCliPrefixActivationError {
    StaticPhpCliPrefixActivationError::UnsafePath {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

fn activation_io(
    operation: &'static str,
    path: &Path,
    source: io::Error,
) -> StaticPhpCliPrefixActivationError {
    StaticPhpCliPrefixActivationError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

fn validate_target(
    recipe: &RuntimeRecipe,
    platform: &StaticPhpCliPlatformInputs,
) -> Result<(), StaticPhpCliPrefixError> {
    let valid = matches!(
        (
            recipe.target().os(),
            recipe.target().environment(),
            platform
        ),
        (
            Some("macos"),
            None,
            StaticPhpCliPlatformInputs::MacOs { .. }
        ) | (
            Some("linux"),
            Some("gnu" | "musl"),
            StaticPhpCliPlatformInputs::Linux { .. }
        )
    );
    if !valid {
        return Err(StaticPhpCliPrefixError::TargetMismatch {
            target: recipe.target().triple().to_string(),
        });
    }

    match platform {
        StaticPhpCliPlatformInputs::MacOs {
            compiler_sha256,
            sdk_sha256,
            compiler_rt_sha256,
            ..
        } => {
            if compiler_sha256.is_empty() || sdk_sha256.is_empty() || compiler_rt_sha256.is_empty()
            {
                return Err(StaticPhpCliPrefixError::MissingPlatformIdentity);
            }
            validate_sha256("compiler_sha256", compiler_sha256)?;
            validate_sha256("sdk_sha256", sdk_sha256)?;
            validate_sha256("compiler_rt_sha256", compiler_rt_sha256)?;
        }
        StaticPhpCliPlatformInputs::Linux { compiler_sha256 } => {
            if compiler_sha256.is_empty() {
                return Err(StaticPhpCliPrefixError::MissingPlatformIdentity);
            }
            validate_sha256("compiler_sha256", compiler_sha256)?;
        }
    }
    Ok(())
}

fn platform_identity(platform: &StaticPhpCliPlatformInputs) -> (&str, &str) {
    match platform {
        StaticPhpCliPlatformInputs::MacOs {
            compiler_sha256,
            sdk_sha256,
            ..
        } => (compiler_sha256, sdk_sha256),
        StaticPhpCliPlatformInputs::Linux { compiler_sha256 } => (compiler_sha256, ""),
    }
}

fn require_absent(path: &Path) -> Result<(), StaticPhpCliPrefixError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(StaticPhpCliPrefixError::DestinationExists {
            path: path.to_path_buf(),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(StaticPhpCliPrefixError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn require_directory(path: &Path) -> Result<(), StaticPhpCliPrefixError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| StaticPhpCliPrefixError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn copy_archives(source: &Path, destination: &Path) -> Result<(), StaticPhpCliPrefixError> {
    let (source_directory, source_snapshot) = open_source_directory(source)?;
    let mut budget = PrefixTraversalBudget::new();
    let entries = read_cap_names(&source_directory, source, 0, &mut budget)?
        .into_iter()
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "a")
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return Err(StaticPhpCliPrefixError::MissingArchives);
    }

    for name in entries {
        let relative = PathBuf::from(&name);
        copy_resolved_source_file(
            &source_directory,
            source,
            &relative,
            &destination.join(name),
            Some(0o644),
            &mut BTreeSet::new(),
        )?;
        verify_ambient_source_directory(source, &source_directory, &source_snapshot)?;
    }
    verify_ambient_source_directory(source, &source_directory, &source_snapshot)?;
    Ok(())
}

fn copy_optional_pkgconfig(buildroot: &Path, prefix: &Path) -> Result<(), StaticPhpCliPrefixError> {
    let source = buildroot.join("lib/pkgconfig");
    match fs::symlink_metadata(&source) {
        Ok(_) => copy_tree(
            &source,
            &prefix.join("lib/pkgconfig"),
            PrefixCopyMode::ProviderOutput,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&source, error)),
    }
}

/// Copies a staged prefix into private scratch while retaining its mode digest.
pub(crate) fn copy_staged_prefix(
    source: &Path,
    destination: &Path,
) -> Result<(), StaticPhpCliPrefixError> {
    copy_tree(source, destination, PrefixCopyMode::Staged)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PrefixCopyMode {
    ProviderOutput,
    Staged,
}

struct PrefixTreeCopy<'a> {
    root_directory: &'a Dir,
    root: &'a Path,
    mode: PrefixCopyMode,
}

fn copy_tree(
    source: &Path,
    destination: &Path,
    mode: PrefixCopyMode,
) -> Result<(), StaticPhpCliPrefixError> {
    let (source_directory, source_snapshot) = open_source_directory(source)?;
    fs::create_dir(destination).map_err(|error| io_error(destination, error))?;
    let copy = PrefixTreeCopy {
        root_directory: &source_directory,
        root: source,
        mode,
    };
    copy.copy_children(
        &source_directory,
        Path::new(""),
        destination,
        0,
        &mut PrefixTraversalBudget::new(),
    )?;
    verify_ambient_source_directory(source, &source_directory, &source_snapshot)?;
    copy.restore_directory_mode(source, destination, source_snapshot.mode)
}

impl PrefixTreeCopy<'_> {
    fn copy_children(
        &self,
        directory: &Dir,
        relative: &Path,
        destination: &Path,
        depth: usize,
        budget: &mut PrefixTraversalBudget,
    ) -> Result<(), StaticPhpCliPrefixError> {
        let path = self.root.join(relative);
        if depth > MAX_PREFIX_TREE_DEPTH {
            return Err(StaticPhpCliPrefixError::UnsafeInput { path });
        }

        for name in read_cap_names(directory, &path, depth, budget)? {
            let child_relative = relative.join(&name);
            let child = path.join(&name);
            let target = destination.join(&name);
            let metadata = directory
                .symlink_metadata(&name)
                .map_err(|source| io_error(&child, source))?;

            if metadata.is_dir() {
                let (child_directory, child_snapshot) =
                    open_source_child_directory(directory, &name, &child)?;

                fs::create_dir(&target).map_err(|source| io_error(&target, source))?;
                self.copy_children(
                    &child_directory,
                    &child_relative,
                    &target,
                    depth + 1,
                    budget,
                )?;
                verify_source_child_directory(
                    directory,
                    &name,
                    &child,
                    &child_directory,
                    &child_snapshot,
                )?;
                self.restore_directory_mode(&child, &target, child_snapshot.mode)?;
            } else if metadata.is_file() {
                copy_source_regular_file(directory, &name, &child, &target, None, self.mode)?;
            } else if metadata.file_type().is_symlink()
                && self.mode == PrefixCopyMode::ProviderOutput
            {
                copy_resolved_source_file(
                    self.root_directory,
                    self.root,
                    &child_relative,
                    &target,
                    None,
                    &mut BTreeSet::new(),
                )?;
            } else {
                return Err(StaticPhpCliPrefixError::UnsafeInput { path: child });
            }
        }

        Ok(())
    }

    fn restore_directory_mode(
        &self,
        source: &Path,
        destination: &Path,
        mode: u32,
    ) -> Result<(), StaticPhpCliPrefixError> {
        if self.mode == PrefixCopyMode::Staged {
            if mode & 0o700 != 0o700 {
                return Err(StaticPhpCliPrefixError::UnsafeInput {
                    path: source.to_path_buf(),
                });
            }

            fs::set_permissions(destination, fs::Permissions::from_mode(mode & 0o777))
                .map_err(|source| io_error(destination, source))?;
        }

        Ok(())
    }
}

fn copy_resolved_source_file(
    root_directory: &Dir,
    root: &Path,
    relative: &Path,
    destination: &Path,
    mode: Option<u32>,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<(), StaticPhpCliPrefixError> {
    let context = ResolvedSourceCopy {
        root_directory,
        root,
        destination,
        mode,
    };
    let mut components = relative.components();
    copy_resolved_source_components(
        &context,
        root_directory,
        Path::new(""),
        &mut components,
        resolving,
    )
}

struct ResolvedSourceCopy<'a> {
    root_directory: &'a Dir,
    root: &'a Path,
    destination: &'a Path,
    mode: Option<u32>,
}

fn copy_resolved_source_components<'a>(
    context: &ResolvedSourceCopy<'_>,
    directory: &Dir,
    directory_relative: &Path,
    components: &mut impl Iterator<Item = Component<'a>>,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<(), StaticPhpCliPrefixError> {
    let Some(Component::Normal(name)) = components.next() else {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: context.root.join(directory_relative),
        });
    };
    let remaining = components.collect::<Vec<_>>();
    let child_relative = directory_relative.join(name);
    let child = context.root.join(&child_relative);
    let metadata = directory
        .symlink_metadata(name)
        .map_err(|source| io_error(&child, source))?;

    if remaining.is_empty() {
        if metadata.is_file() && !metadata.file_type().is_symlink() {
            return copy_source_regular_file(
                directory,
                name,
                &child,
                context.destination,
                context.mode,
                PrefixCopyMode::ProviderOutput,
            );
        }
        if metadata.file_type().is_symlink() {
            return copy_resolved_source_symlink(
                context,
                directory,
                directory_relative,
                name,
                &child_relative,
                resolving,
            );
        }
        return Err(StaticPhpCliPrefixError::UnsafeInput { path: child });
    }
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(StaticPhpCliPrefixError::UnsafeInput { path: child });
    }

    let (child_directory, child_snapshot) = open_source_child_directory(directory, name, &child)?;
    let mut remaining = remaining.into_iter();
    copy_resolved_source_components(
        context,
        &child_directory,
        &child_relative,
        &mut remaining,
        resolving,
    )?;
    verify_source_child_directory(directory, name, &child, &child_directory, &child_snapshot)?;
    Ok(())
}

fn copy_resolved_source_symlink(
    context: &ResolvedSourceCopy<'_>,
    directory: &Dir,
    directory_relative: &Path,
    name: &OsStr,
    link_relative: &Path,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<(), StaticPhpCliPrefixError> {
    let link = context.root.join(link_relative);
    if resolving.len() >= MAX_PREFIX_TREE_DEPTH {
        return Err(StaticPhpCliPrefixError::UnsafeInput { path: link });
    }
    if !resolving.insert(link_relative.to_path_buf()) {
        return Err(StaticPhpCliPrefixError::UnsafeInput { path: link });
    }
    let (target, snapshot) = read_verified_source_link(directory, name, &link)?;
    let resolved = normalize_source_link_target(directory_relative, &target)
        .ok_or_else(|| StaticPhpCliPrefixError::UnsafeInput { path: link.clone() })
        .and_then(|target| {
            copy_resolved_source_file(
                context.root_directory,
                context.root,
                &target,
                context.destination,
                context.mode,
                resolving,
            )
        });
    verify_source_link_unchanged(directory, name, &link, &snapshot)?;
    resolving.remove(link_relative);
    resolved
}

fn copy_source_regular_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    destination: &Path,
    mode: Option<u32>,
    copy_mode: PrefixCopyMode,
) -> Result<(), StaticPhpCliPrefixError> {
    copy_source_regular_file_with(directory, name, path, destination, mode, copy_mode, || {})
}

fn copy_source_regular_file_with(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    destination: &Path,
    mode: Option<u32>,
    copy_mode: PrefixCopyMode,
    after_copy: impl FnOnce(),
) -> Result<(), StaticPhpCliPrefixError> {
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error(path, source))?;
    if before.file_type().is_symlink() || !before.is_file() || before.nlink() != 1 {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let snapshot = cap_source_snapshot(&before);
    let mut options = CapOpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(libc::O_NONBLOCK);
    let mut file = directory
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|source| io_error(path, source))?;
    let opened = file.metadata().map_err(|source| io_error(path, source))?;
    if source_snapshot(&opened) != snapshot {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    stream_to_new_file(
        &mut file,
        destination,
        mode.unwrap_or(opened.mode() & 0o777),
        copy_mode,
    )?;
    after_copy();
    let current = directory
        .symlink_metadata(name)
        .map_err(|source| io_error(path, source))?;
    if current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || cap_source_snapshot(&current) != snapshot
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }

    Ok(())
}

fn read_verified_source_link(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(PathBuf, SourceSnapshot), StaticPhpCliPrefixError> {
    read_verified_source_link_with(directory, name, path, || {})
}

fn read_verified_source_link_with(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    after_read: impl FnOnce(),
) -> Result<(PathBuf, SourceSnapshot), StaticPhpCliPrefixError> {
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error(path, source))?;
    if !before.file_type().is_symlink() || before.nlink() != 1 {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let snapshot = cap_source_snapshot(&before);
    let target = directory
        .read_link_contents(name)
        .map_err(|source| io_error(path, source))?;
    after_read();
    verify_source_link_unchanged(directory, name, path, &snapshot)?;
    Ok((target, snapshot))
}

fn verify_source_link_unchanged(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    expected: &SourceSnapshot,
) -> Result<(), StaticPhpCliPrefixError> {
    let current = directory
        .symlink_metadata(name)
        .map_err(|source| io_error(path, source))?;
    if !current.file_type().is_symlink()
        || current.nlink() != 1
        || cap_source_snapshot(&current) != *expected
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn normalize_source_link_target(parent: &Path, target: &Path) -> Option<PathBuf> {
    if target.is_absolute() {
        return None;
    }

    let mut normalized = parent.to_path_buf();
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(component) => normalized.push(component),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    (!normalized.as_os_str().is_empty()).then_some(normalized)
}

fn open_source_directory(path: &Path) -> Result<(Dir, SourceSnapshot), StaticPhpCliPrefixError> {
    let before = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let expected = source_snapshot(&before);
    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| io_error(path, source))?;
    verify_ambient_source_directory(path, &directory, &expected)?;
    Ok((directory, expected))
}

fn verify_ambient_source_directory(
    path: &Path,
    directory: &Dir,
    expected: &SourceSnapshot,
) -> Result<(), StaticPhpCliPrefixError> {
    let opened = directory
        .dir_metadata()
        .map_err(|source| io_error(path, source))?;
    let current = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if current.file_type().is_symlink()
        || !current.is_dir()
        || cap_source_snapshot(&opened) != *expected
        || source_snapshot(&current) != *expected
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn open_source_child_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(Dir, SourceSnapshot), StaticPhpCliPrefixError> {
    let before = parent
        .symlink_metadata(name)
        .map_err(|source| io_error(path, source))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let expected = cap_source_snapshot(&before);
    let directory = parent
        .open_dir_nofollow(name)
        .map_err(|source| io_error(path, source))?;
    verify_source_child_directory(parent, name, path, &directory, &expected)?;
    Ok((directory, expected))
}

fn verify_source_child_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    directory: &Dir,
    expected: &SourceSnapshot,
) -> Result<(), StaticPhpCliPrefixError> {
    let opened = directory
        .dir_metadata()
        .map_err(|source| io_error(path, source))?;
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| io_error(path, source))?;
    if current.file_type().is_symlink()
        || !current.is_dir()
        || cap_source_snapshot(&opened) != *expected
        || cap_source_snapshot(&current) != *expected
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn read_cap_names(
    directory: &Dir,
    path: &Path,
    depth: usize,
    budget: &mut PrefixTraversalBudget,
) -> Result<Vec<OsString>, StaticPhpCliPrefixError> {
    if depth > MAX_PREFIX_TREE_DEPTH {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let mut names = directory
        .entries()
        .map_err(|source| io_error(path, source))?
        .map(|entry| {
            budget.take_prefix(path)?;
            entry
                .map(|entry| entry.file_name())
                .map_err(|source| io_error(path, source))
        })
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    Ok(names)
}

struct PrefixTraversalBudget {
    remaining_entries: usize,
}

impl PrefixTraversalBudget {
    fn new() -> Self {
        Self {
            remaining_entries: MAX_PREFIX_TREE_ENTRIES,
        }
    }

    fn take_prefix(&mut self, path: &Path) -> Result<(), StaticPhpCliPrefixError> {
        if self.remaining_entries == 0 {
            return Err(StaticPhpCliPrefixError::UnsafeInput {
                path: path.to_path_buf(),
            });
        }
        self.remaining_entries -= 1;
        Ok(())
    }

    fn take_activation(&mut self, path: &Path) -> Result<(), StaticPhpCliPrefixActivationError> {
        if self.remaining_entries == 0 {
            return Err(activation_unsafe(
                path,
                "prefix tree exceeds the entry limit",
            ));
        }
        self.remaining_entries -= 1;
        Ok(())
    }
}

fn source_snapshot(metadata: &Metadata) -> SourceSnapshot {
    SourceSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        mode: metadata.mode(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

fn cap_source_snapshot(metadata: &CapMetadata) -> SourceSnapshot {
    SourceSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        mode: metadata.mode(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

fn copy_regular(
    source: &Path,
    destination: &Path,
    mode: Option<u32>,
) -> Result<(), StaticPhpCliPrefixError> {
    let (parent, name, mut file, _, expected) = open_verified_regular_file(source)?;
    stream_to_new_file(
        &mut file,
        destination,
        mode.unwrap_or(0o644),
        PrefixCopyMode::ProviderOutput,
    )?;
    verify_regular_file_unchanged(&parent, &name, source, &file, &expected)
}

fn copy_regular_with_digest(
    source: &Path,
    destination: &Path,
    mode: u32,
    expected_sha256: &str,
) -> Result<(), StaticPhpCliPrefixError> {
    let (parent, name, mut file, _, expected) = open_verified_regular_file(source)?;
    let digest = digest_open_file(&mut file, source)?;
    if digest != expected_sha256 {
        return Err(StaticPhpCliPrefixError::PlatformInputMismatch {
            path: source.to_path_buf(),
        });
    }
    file.rewind().map_err(|error| io_error(source, error))?;
    stream_to_new_file(&mut file, destination, mode, PrefixCopyMode::ProviderOutput)?;
    verify_regular_file_unchanged(&parent, &name, source, &file, &expected)?;

    Ok(())
}

pub(crate) fn read_verified(path: &Path) -> Result<Vec<u8>, StaticPhpCliPrefixError> {
    read_verified_with_limit(path, MAX_PREFIX_METADATA_BYTES)
}

fn read_verified_with_limit(
    path: &Path,
    byte_limit: u64,
) -> Result<Vec<u8>, StaticPhpCliPrefixError> {
    let (parent, name, mut file, metadata, expected) = open_verified_regular_file(path)?;
    if metadata.len() > byte_limit {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(byte_limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(path, error))?;
    if bytes.len() as u64 > byte_limit {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    verify_regular_file_unchanged(&parent, &name, path, &file, &expected)?;
    Ok(bytes)
}

fn open_verified_regular_file(
    path: &Path,
) -> Result<(Dir, OsString, File, Metadata, SourceSnapshot), StaticPhpCliPrefixError> {
    let name = path
        .file_name()
        .ok_or_else(|| StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        })?
        .to_os_string();
    let parent_path = path
        .parent()
        .ok_or_else(|| StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        })?;
    let parent = open_bound_root(parent_path)?;
    let before = parent
        .symlink_metadata(&name)
        .map_err(|error| io_error(path, error))?;
    if !before.is_file() || before.file_type().is_symlink() || before.nlink() != 1 {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let expected = cap_source_snapshot(&before);
    let mut options = CapOpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(libc::O_NONBLOCK);
    let file = parent
        .open_with(&name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|error| io_error(path, error))?;
    let opened = file.metadata().map_err(|error| io_error(path, error))?;
    if source_snapshot(&opened) != expected {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    Ok((parent, name, file, opened, expected))
}

fn verify_regular_file_unchanged(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    file: &File,
    expected: &SourceSnapshot,
) -> Result<(), StaticPhpCliPrefixError> {
    let after = parent
        .symlink_metadata(name)
        .map_err(|error| io_error(path, error))?;
    let opened_after = file.metadata().map_err(|error| io_error(path, error))?;
    if after.file_type().is_symlink()
        || !after.is_file()
        || after.nlink() != 1
        || source_snapshot(&opened_after) != *expected
        || cap_source_snapshot(&after) != *expected
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn stream_to_new_file(
    source: &mut File,
    destination: &Path,
    mode: u32,
    copy_mode: PrefixCopyMode,
) -> Result<(), StaticPhpCliPrefixError> {
    let mut destination_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(destination)
        .map_err(|error| io_error(destination, error))?;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = source
            .read(&mut buffer)
            .map_err(|error| io_error(destination, error))?;
        if count == 0 {
            break;
        }
        destination_file
            .write_all(&buffer[..count])
            .map_err(|error| io_error(destination, error))?;
    }
    if copy_mode == PrefixCopyMode::Staged {
        destination_file
            .set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|error| io_error(destination, error))?;
    }

    destination_file
        .sync_all()
        .map_err(|error| io_error(destination, error))
}

fn digest_open_file(file: &mut File, path: &Path) -> Result<String, StaticPhpCliPrefixError> {
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| io_error(path, error))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<(), StaticPhpCliPrefixError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|error| io_error(path, error))?;
    file.write_all(bytes)
        .map_err(|error| io_error(path, error))?;
    file.sync_all().map_err(|error| io_error(path, error))
}

fn read_sorted(root: &Path) -> Result<Vec<PathBuf>, StaticPhpCliPrefixError> {
    let directory = open_bound_root(root)?;
    let mut paths = Vec::new();
    for entry in directory.entries().map_err(|error| io_error(root, error))? {
        if paths.len() == MAX_PREFIX_TREE_ENTRIES {
            return Err(StaticPhpCliPrefixError::UnsafeInput {
                path: root.to_path_buf(),
            });
        }
        paths.push(
            entry
                .map(|entry| root.join(entry.file_name()))
                .map_err(|error| io_error(root, error))?,
        );
    }
    paths.sort();
    Ok(paths)
}

/// The `php-config` script under `prefix`, as text.
fn php_config_script(prefix: &Path) -> Result<String, StaticPhpCliPrefixError> {
    String::from_utf8(read_verified(&prefix.join(PHP_CONFIG))?).map_err(|source| {
        StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: source.to_string(),
        }
    })
}

fn php_config_libs(script: &str) -> Result<String, StaticPhpCliPrefixError> {
    let values = script
        .lines()
        .filter_map(|line| line.strip_prefix("libs=\"")?.strip_suffix('"'))
        .collect::<Vec<_>>();
    if values.len() != 1 || values[0].is_empty() {
        return Err(StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: "expected one nonempty literal libs assignment".to_string(),
        });
    }
    if values[0]
        .bytes()
        .any(|byte| matches!(byte, b'$' | b'`' | b'\\' | b'\0'))
    {
        return Err(StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: "libs assignment contains shell expansion".to_string(),
        });
    }
    Ok(values[0].to_string())
}

fn relocatable_php_config(
    script: &str,
    buildroot: &Path,
) -> Result<String, StaticPhpCliPrefixError> {
    let buildroot =
        buildroot
            .to_str()
            .ok_or_else(|| StaticPhpCliPrefixError::InvalidPhpConfig {
                detail: "buildroot path is not UTF-8".to_string(),
            })?;
    let mut prefix_lines = 0;
    let rewritten = script
        .lines()
        .map(|line| {
            if line.starts_with("prefix=") {
                prefix_lines += 1;
                "prefix=\"$(CDPATH= cd -- \"$(dirname -- \"$0\")/..\" && pwd)\"".to_string()
            } else {
                line.replace(buildroot, "${prefix}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if prefix_lines != 1 || rewritten.contains(buildroot) {
        return Err(StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: "php-config does not declare one relocatable prefix".to_string(),
        });
    }
    Ok(format!("{rewritten}\n"))
}

fn installed_php_version(prefix: &Path) -> Result<String, StaticPhpCliPrefixError> {
    let path = prefix.join("include/php/main/php_version.h");
    let text = String::from_utf8(read_verified(&path)?).map_err(|error| {
        StaticPhpCliPrefixError::InvalidPhpVersion {
            path: path.clone(),
            detail: error.to_string(),
        }
    })?;
    text.lines()
        .find_map(|line| {
            line.strip_prefix("#define PHP_VERSION \"")?
                .strip_suffix('"')
        })
        .map(str::to_string)
        .ok_or(StaticPhpCliPrefixError::InvalidPhpVersion {
            path,
            detail: "missing PHP_VERSION definition".to_string(),
        })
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

/// Extensions a provider builds into another module instead of a module of
/// their own: each with the module that carries it and a function only it
/// defines.
const BUILD_OPTION_EXTENSIONS: [(&str, &str, &str); 1] = [("mbregex", "mbstring", "mb_ereg")];

const RUNTIME_PROBE: &str = "echo json_encode(['php_version' => PHP_VERSION, 'sapi' => PHP_SAPI, 'zts' => PHP_ZTS, 'extensions' => get_loaded_extensions(), 'zend_extensions' => get_loaded_extensions(true), 'functions' => ['mb_ereg' => function_exists('mb_ereg')]], JSON_THROW_ON_ERROR);";

#[derive(Clone, Copy, Eq, PartialEq)]
enum ProbeKind {
    StockPhp,
    RiphtWorker,
}

fn validate_runtime_executable(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    prefix: &Path,
    expected_sha256: Option<&str>,
    execution: &StaticPhpCliProbeExecution,
) -> Result<BTreeSet<String>, StaticPhpCliPrefixError> {
    let php = PrivateExecutable::capture(&prefix.join("bin/php"), expected_sha256)?;

    validate_runtime_probe(recipe, build_lock, &php, ProbeKind::StockPhp, execution)
}

pub(crate) fn validate_ripht_worker(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    worker: &Path,
) -> Result<(), StaticPhpCliPrefixError> {
    // Ripht selects php-cli argument parsing when its executable name is php.
    let worker = PrivateExecutable::capture_as(worker, None, "ripht")?;
    let execution = StaticPhpCliProbeExecution::default();

    validate_runtime_probe(
        recipe,
        build_lock,
        &worker,
        ProbeKind::RiphtWorker,
        &execution,
    )?;

    Ok(())
}

fn validate_runtime_probe(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    executable: &PrivateExecutable,
    kind: ProbeKind,
    execution: &StaticPhpCliProbeExecution,
) -> Result<BTreeSet<String>, StaticPhpCliPrefixError> {
    let arguments: &[&str] = match kind {
        ProbeKind::StockPhp => &["-n", "-r", RUNTIME_PROBE],
        ProbeKind::RiphtWorker => &["run", "-n", "-r", RUNTIME_PROBE],
    };
    let output = run_private_executable(executable, arguments, execution)?;
    let probe: RuntimeProbe = serde_json::from_slice(&output).map_err(|source| {
        StaticPhpCliPrefixError::InvalidRuntimeProbe {
            detail: source.to_string(),
        }
    })?;
    if probe.php_version != recipe.php_version() || probe.sapi != "cli" || probe.zts {
        return Err(StaticPhpCliPrefixError::InvalidRuntimeProbe {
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
                return Err(StaticPhpCliPrefixError::MissingRuntimeExtension {
                    extension: option.to_string(),
                });
            }
            expected.insert(module);
        }
    }
    if let Some(missing) = expected.iter().find(|name| !loaded.contains(**name)) {
        return Err(StaticPhpCliPrefixError::MissingRuntimeExtension {
            extension: (*missing).to_string(),
        });
    }
    if let Some(unexpected) = loaded.iter().find(|name| !expected.contains(name.as_str())) {
        return Err(StaticPhpCliPrefixError::UnexpectedRuntimeExtension {
            extension: unexpected.clone(),
        });
    }
    Ok(loaded)
}

fn run_private_executable(
    executable: &PrivateExecutable,
    arguments: &[&str],
    execution: &StaticPhpCliProbeExecution,
) -> Result<Vec<u8>, StaticPhpCliPrefixError> {
    executable.validate()?;
    let result = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|source| StaticPhpCliPrefixError::RuntimeProbeIo { source })?;
                runtime.block_on(async {
                    let command = Command::new(executable.execution_path()?)
                        .env_clear()
                        .args(arguments)
                        .timeout(execution.timeout)
                        .timeout_grace(execution.shutdown_grace)
                        .output_buffer(
                            OutputBufferPolicy::unbounded()
                                .with_max_bytes(execution.output_limit_bytes),
                        );
                    JobRunner::new()
                        .output_bytes(&command)
                        .await
                        .map_err(StaticPhpCliPrefixError::RuntimeProbeExecution)
                })
            })
            .join()
    })
    .map_err(|_| StaticPhpCliPrefixError::RuntimeProbeThreadPanicked)??;
    executable.validate()?;
    if result.truncated() {
        return Err(StaticPhpCliPrefixError::RuntimeProbeOutputTooLarge {
            limit: execution.output_limit_bytes,
        });
    }
    if !result.is_success() {
        return Err(StaticPhpCliPrefixError::InvalidRuntimeProbe {
            detail: format!("PHP runtime probe ended with {}", result.outcome().name()),
        });
    }
    Ok(result.stdout().clone())
}

fn validate_configuration_layout(
    recipe: &RuntimeRecipe,
    prefix: &Path,
) -> Result<(), StaticPhpCliPrefixError> {
    let script = php_config_script(prefix)?;
    let options = php_config_literal(&script, "configure_options")?;
    for (flag, expected) in [
        (
            "--with-config-file-path=",
            recipe.php_configuration().file_path(),
        ),
        (
            "--with-config-file-scan-dir=",
            recipe.php_configuration().scan_directory(),
        ),
    ] {
        if let Some(expected) = expected {
            let selection = format!("{flag}{expected}");
            if !options.contains(&selection) {
                return Err(StaticPhpCliPrefixError::InvalidPhpConfig {
                    detail: format!("provider output omitted {selection:?}"),
                });
            }
        }
    }
    Ok(())
}

fn php_config_literal<'a>(
    script: &'a str,
    variable: &str,
) -> Result<&'a str, StaticPhpCliPrefixError> {
    let prefix = format!("{variable}=\"");
    let values = script
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix)?.strip_suffix('"'))
        .collect::<Vec<_>>();
    if values.len() != 1 {
        return Err(StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: format!("expected one literal {variable} assignment"),
        });
    }

    Ok(values[0])
}

struct PrivateExecutable {
    directory: Option<tempfile::TempDir>,
    directory_identity: PrefixDirectoryIdentity,
    path: PathBuf,
    file: File,
    snapshot: SourceSnapshot,
    sha256: String,
}

impl PrivateExecutable {
    fn capture(
        source: &Path,
        expected_sha256: Option<&str>,
    ) -> Result<Self, StaticPhpCliPrefixError> {
        Self::capture_as(source, expected_sha256, "php")
    }

    fn capture_as(
        source: &Path,
        expected_sha256: Option<&str>,
        file_name: &str,
    ) -> Result<Self, StaticPhpCliPrefixError> {
        let directory = tempfile::Builder::new()
            .prefix("ripht-php-probe-")
            .tempdir()
            .map_err(|source| StaticPhpCliPrefixError::RuntimeProbeIo { source })?;
        let path = directory.path().join(file_name);
        let sha256 = copy_verified_executable(source, &path)?;
        if expected_sha256.is_some_and(|expected| expected != sha256) {
            return Err(StaticPhpCliPrefixError::IdentityMismatch {
                path: source.to_path_buf(),
            });
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).map_err(|source| {
            StaticPhpCliPrefixError::Io {
                path: path.clone(),
                source,
            }
        })?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|source| StaticPhpCliPrefixError::Io {
                path: path.clone(),
                source,
            })?;
        crate::exec_descriptor::inherit_across_exec(&file).map_err(|source| {
            StaticPhpCliPrefixError::Io {
                path: path.clone(),
                source,
            }
        })?;
        let snapshot =
            source_snapshot(
                &file
                    .metadata()
                    .map_err(|source| StaticPhpCliPrefixError::Io {
                        path: path.clone(),
                        source,
                    })?,
            );
        if sha256_file(&path)? != sha256 {
            return Err(StaticPhpCliPrefixError::IdentityMismatch { path });
        }
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o500)).map_err(
            |source| StaticPhpCliPrefixError::Io {
                path: directory.path().to_path_buf(),
                source,
            },
        )?;
        let directory_metadata = fs::symlink_metadata(directory.path()).map_err(|source| {
            StaticPhpCliPrefixError::Io {
                path: directory.path().to_path_buf(),
                source,
            }
        })?;
        let directory_identity = std_directory_identity(&directory_metadata);

        Ok(Self {
            directory: Some(directory),
            directory_identity,
            path,
            file,
            snapshot,
            sha256,
        })
    }

    #[cfg(test)]
    fn path(&self) -> &Path {
        &self.path
    }

    fn directory_path(&self) -> &Path {
        self.directory
            .as_ref()
            .expect("private executable directory remains present")
            .path()
    }

    fn execution_path(&self) -> Result<PathBuf, StaticPhpCliPrefixError> {
        self.validate()?;

        #[cfg(target_os = "linux")]
        {
            Ok(PathBuf::from(format!(
                "/proc/self/fd/{}",
                self.file.as_raw_fd()
            )))
        }

        #[cfg(not(target_os = "linux"))]
        {
            Ok(self.path.clone())
        }
    }

    fn validate(&self) -> Result<(), StaticPhpCliPrefixError> {
        let directory_metadata = fs::symlink_metadata(self.directory_path()).map_err(|source| {
            StaticPhpCliPrefixError::Io {
                path: self.directory_path().to_path_buf(),
                source,
            }
        })?;
        if directory_metadata.file_type().is_symlink()
            || !directory_metadata.is_dir()
            || std_directory_identity(&directory_metadata) != self.directory_identity
            || directory_metadata.mode() & 0o777 != 0o500
        {
            return Err(StaticPhpCliPrefixError::IdentityMismatch {
                path: self.directory_path().to_path_buf(),
            });
        }
        let path_metadata =
            fs::symlink_metadata(&self.path).map_err(|source| StaticPhpCliPrefixError::Io {
                path: self.path.clone(),
                source,
            })?;
        let open_metadata = self
            .file
            .metadata()
            .map_err(|source| StaticPhpCliPrefixError::Io {
                path: self.path.clone(),
                source,
            })?;
        if path_metadata.file_type().is_symlink()
            || source_snapshot(&path_metadata) != self.snapshot
            || source_snapshot(&open_metadata) != self.snapshot
        {
            return Err(StaticPhpCliPrefixError::IdentityMismatch {
                path: self.path.clone(),
            });
        }
        let mut file = self
            .file
            .try_clone()
            .map_err(|source| StaticPhpCliPrefixError::Io {
                path: self.path.clone(),
                source,
            })?;
        file.rewind()
            .map_err(|source| StaticPhpCliPrefixError::Io {
                path: self.path.clone(),
                source,
            })?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = file
                .read(&mut buffer)
                .map_err(|source| StaticPhpCliPrefixError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        if format!("{:x}", hasher.finalize()) != self.sha256 {
            return Err(StaticPhpCliPrefixError::IdentityMismatch {
                path: self.path.clone(),
            });
        }

        Ok(())
    }
}

impl Drop for PrivateExecutable {
    fn drop(&mut self) {
        let Some(directory) = self.directory.take() else {
            return;
        };
        let unchanged = fs::symlink_metadata(directory.path()).is_ok_and(|metadata| {
            !metadata.file_type().is_symlink()
                && metadata.is_dir()
                && std_directory_identity(&metadata) == self.directory_identity
        });
        if unchanged {
            let _ = fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700));
            drop(directory);
        } else {
            let _ = directory.keep();
        }
    }
}

fn copy_verified_executable(
    source: &Path,
    destination: &Path,
) -> Result<String, StaticPhpCliPrefixError> {
    let name = source
        .file_name()
        .ok_or_else(|| StaticPhpCliPrefixError::UnsafeInput {
            path: source.to_path_buf(),
        })?;
    let parent_path = source
        .parent()
        .ok_or_else(|| StaticPhpCliPrefixError::UnsafeInput {
            path: source.to_path_buf(),
        })?;
    let parent = open_bound_root(parent_path)?;
    let before = parent
        .symlink_metadata(name)
        .map_err(|error| io_error(source, error))?;
    if before.file_type().is_symlink() || !before.is_file() || before.nlink() != 1 {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: source.to_path_buf(),
        });
    }
    let expected = cap_source_snapshot(&before);
    let mut options = CapOpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(libc::O_NONBLOCK);
    let mut input = parent
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|error| io_error(source, error))?;
    if source_snapshot(&input.metadata().map_err(|error| io_error(source, error))?) != expected {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: source.to_path_buf(),
        });
    }

    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o500)
        .open(destination)
        .map_err(|error| io_error(destination, error))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|error| io_error(source, error))?;
        if read == 0 {
            break;
        }
        output
            .write_all(&buffer[..read])
            .map_err(|error| io_error(destination, error))?;
        digest.update(&buffer[..read]);
    }
    output
        .sync_all()
        .map_err(|error| io_error(destination, error))?;

    let current = parent
        .symlink_metadata(name)
        .map_err(|error| io_error(source, error))?;
    let opened = input.metadata().map_err(|error| io_error(source, error))?;
    if current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || cap_source_snapshot(&current) != expected
        || source_snapshot(&opened) != expected
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: source.to_path_buf(),
        });
    }

    Ok(format!("{:x}", digest.finalize()))
}

/// Whether a build's own resolved extension set includes Swoole.
///
/// The static-runtime contract (`zend_jit.o` / `HAVE_JIT`)
/// is a product-runtime concern, so a build enforces it only when it is
/// actually building Swoole in. A recipe that declares `swoole` keeps the
/// contract; a lean recipe that omits it is validated Swoole-free.
fn recipe_requires_swoole(recipe: &RuntimeRecipe) -> bool {
    recipe
        .extensions()
        .iter()
        .any(|extension| extension.name() == "swoole")
}

fn swoole_coroutine_context(
    recipe: &RuntimeRecipe,
    prefix: &Path,
) -> Result<Option<&'static str>, StaticPhpCliPrefixError> {
    if !recipe_requires_swoole(recipe) {
        return Ok(None);
    }
    let config = String::from_utf8(read_verified(
        &prefix.join("include/php/main/php_config.h"),
    )?)
    .map_err(|source| StaticPhpCliPrefixError::InvalidRuntimeContract(source.to_string()))?;
    if !config
        .lines()
        .any(|line| line.trim() == "#define SW_USE_ASM_CONTEXT 1")
    {
        return Err(StaticPhpCliPrefixError::InvalidRuntimeContract(
            "Swoole is not configured with boost asm coroutine context".to_string(),
        ));
    }
    Ok(Some("boost asm"))
}

fn patched_files_sha256(source_root: &Path) -> Result<String, StaticPhpCliPrefixError> {
    let mut digest_input = Vec::new();
    for relative in PATCHED_PHP_SOURCES {
        let path = source_root.join(relative);
        let digest = match fs::symlink_metadata(&path) {
            Ok(_) => sha256_file(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => "ABSENT".to_string(),
            Err(error) => return Err(io_error(&path, error)),
        };
        writeln!(digest_input, "{relative}\t{digest}").expect("writing to Vec cannot fail");
    }
    Ok(format!("{:x}", Sha256::digest(digest_input)))
}

/// The plan's directives, and on Linux the dependency archives that
/// [`LINUX_DEPENDENCY_ARCHIVE`] links in their place, in link order.
fn link_directives(
    recipe: &RuntimeRecipe,
    prefix: &Path,
    buildroot: &Path,
    libs: &str,
) -> Result<(Vec<String>, Vec<String>), StaticPhpCliPrefixError> {
    let os = recipe.target().os().unwrap_or_default();
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];
    let mut dependencies = Vec::new();
    if os == "macos" {
        directives.push("rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string());
    } else {
        directives.extend([
            "rustc-link-arg=-Wl,--whole-archive".to_string(),
            "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
            "rustc-link-arg=-Wl,--no-whole-archive".to_string(),
        ]);
    }
    let dependency_slot = directives.len();

    let tokens = libs.split_whitespace().collect::<Vec<_>>();
    let mut named = BTreeSet::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        if token == "-framework" {
            let framework = tokens.get(index + 1).ok_or_else(|| unsupported(token))?;
            push_once(
                &mut directives,
                format!("rustc-link-lib=framework={framework}"),
            );
            index += 2;
            continue;
        }
        if let Some(path) = token.strip_prefix("-L") {
            if Path::new(path) != buildroot.join("lib") && path != "${prefix}/lib" {
                return Err(unsupported(token));
            }
        } else if token == "-lphp" || Path::new(token) == buildroot.join("lib/libphp.a") {
        } else if token == "-pthread" || token.starts_with("-Wl,") {
            directives.push(format!("rustc-link-arg={token}"));
        } else if let Some(library) = token.strip_prefix("-l") {
            if library.is_empty() {
                return Err(unsupported(token));
            }
            if os == "linux" && !named.insert(library.to_string()) {
                index += 1;
                continue;
            }
            if os == "linux" && library == "stdc++" {
                directives.push("rustc-link-arg=-lstdc++".to_string());
            } else if os == "linux" && prefix.join(format!("lib/lib{library}.a")).is_file() {
                dependencies.push(format!("lib/lib{library}.a"));
            } else if os == "macos" && library == "c++" {
                push_once(&mut directives, "rustc-link-lib=dylib=c++".to_string());
            } else if os == "macos" && library == "stdc++" {
            } else {
                directives.push(format!("rustc-link-lib=dylib={library}"));
            }
        } else {
            return Err(unsupported(token));
        }
        index += 1;
    }

    if os == "linux" {
        if !dependencies.is_empty() {
            directives.insert(
                dependency_slot,
                format!("rustc-link-arg={{prefix}}/{LINUX_DEPENDENCY_ARCHIVE}"),
            );
        }
        push_once(&mut directives, "rustc-link-arg=-lstdc++".to_string());
        push_once(&mut directives, "rustc-link-lib=dylib=c".to_string());
        push_once(&mut directives, "rustc-link-lib=dylib=resolv".to_string());
    } else {
        for directive in [
            "rustc-link-lib=dylib=c++",
            "rustc-link-lib=framework=CoreFoundation",
            "rustc-link-lib=framework=CoreServices",
            "rustc-link-lib=framework=SystemConfiguration",
            "rustc-link-arg={prefix}/lib/libclang_rt.osx.a",
        ] {
            push_once(&mut directives, directive.to_string());
        }
    }
    Ok((directives, dependencies))
}

/// GNU ld searches one archive until nothing new resolves, but a sequence of
/// archives once each, in order; Linux links every dependency from this one.
/// The originals stay for `php-config` and pkg-config.
const LINUX_DEPENDENCY_ARCHIVE: &str = "lib/libripht_php_deps.a";

/// Writes [`LINUX_DEPENDENCY_ARCHIVE`] in `prefix`, holding every member of
/// `archives` in order. The inputs stay in memory because the symbol table that
/// leads the archive indexes every member; the output streams to disk.
fn merge_archives(prefix: &Path, archives: &[String]) -> Result<(), StaticPhpCliPrefixError> {
    let contents = archives
        .iter()
        .map(|archive| {
            let path = prefix.join(archive);
            fs::read(&path)
                .map(|bytes| (path.clone(), bytes))
                .map_err(|source| io_error(&path, source))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut members = Vec::new();
    for (path, bytes) in &contents {
        let invalid = |detail: String| StaticPhpCliPrefixError::InvalidArchive {
            path: path.clone(),
            detail,
        };
        let archive =
            ArchiveFile::parse(bytes.as_slice()).map_err(|error| invalid(error.to_string()))?;
        if archive.is_thin() {
            return Err(invalid("a thin archive holds no member data".to_string()));
        }
        for member in archive.members() {
            let member = member.map_err(|error| invalid(error.to_string()))?;
            let name = std::str::from_utf8(member.name())
                .map_err(|error| invalid(error.to_string()))?
                .to_string();
            let data = member
                .data(bytes.as_slice())
                .map_err(|error| invalid(error.to_string()))?;
            members.push(NewArchiveMember::new(data, &DEFAULT_OBJECT_READER, name));
        }
    }

    let merged = prefix.join(LINUX_DEPENDENCY_ARCHIVE);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&merged)
        .map_err(|source| io_error(&merged, source))?;
    let mut output = io::BufWriter::new(file);
    write_archive_to_stream(&mut output, &members, ArchiveKind::Gnu, false, None)
        .map_err(|source| io_error(&merged, source))?;
    output
        .into_inner()
        .map_err(|error| io_error(&merged, error.into_error()))?
        .sync_all()
        .map_err(|source| io_error(&merged, source))
}

fn unsupported(token: &str) -> StaticPhpCliPrefixError {
    StaticPhpCliPrefixError::UnsupportedPhpConfigToken {
        token: token.to_string(),
    }
}

fn push_once(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn link_plan_archives(prefix: &Path) -> Result<Vec<serde_json::Value>, StaticPhpCliPrefixError> {
    read_sorted(&prefix.join("lib"))?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|extension| extension == "a"))
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| StaticPhpCliPrefixError::UnsafeInput { path: path.clone() })?;
            Ok(json!({
                "path": format!("lib/{name}"),
                "sha256": sha256_file(&path)?,
            }))
        })
        .collect()
}

fn sha256_file(path: &Path) -> Result<String, StaticPhpCliPrefixError> {
    let (parent, name, mut file, _, expected) = open_verified_regular_file(path)?;
    let digest = digest_open_file(&mut file, path)?;
    verify_regular_file_unchanged(&parent, &name, path, &file, &expected)?;
    Ok(digest)
}

fn digest_lines(lines: &[String]) -> String {
    let mut digest = Sha256::new();
    for line in lines {
        digest.update(line);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

fn validate_sha256(field: &'static str, value: &str) -> Result<(), StaticPhpCliPrefixError> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(StaticPhpCliPrefixError::InvalidDigest { field })
    }
}

fn sync_directory(path: &Path) -> Result<(), StaticPhpCliPrefixError> {
    let directory = open_bound_root(path)?;
    directory_sync::sync_directory(&directory, path).map_err(directory_sync_error)
}

fn open_bound_root(path: &Path) -> Result<Dir, StaticPhpCliPrefixError> {
    let before = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }

    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| io_error(path, source))?;
    let opened = directory
        .dir_metadata()
        .map_err(|source| io_error(path, source))?;
    let after = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if after.file_type().is_symlink()
        || !after.is_dir()
        || std_directory_identity(&before) != cap_directory_identity_from_metadata(&opened)
        || std_directory_identity(&after) != cap_directory_identity_from_metadata(&opened)
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }

    Ok(directory)
}

fn directory_sync_error(error: directory_sync::DirectorySyncError) -> StaticPhpCliPrefixError {
    match error {
        directory_sync::DirectorySyncError::Unsafe { path, .. } => {
            StaticPhpCliPrefixError::UnsafeInput { path }
        }
        directory_sync::DirectorySyncError::Io { path, source, .. } => {
            StaticPhpCliPrefixError::Io { path, source }
        }
    }
}

fn io_error(path: &Path, source: io::Error) -> StaticPhpCliPrefixError {
    StaticPhpCliPrefixError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Failure to atomically select or retire a static PHP prefix.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StaticPhpCliPrefixActivationError {
    /// A prefix path or tree violates the activation contract.
    #[error("unsafe static PHP prefix path {}: {reason}", path.display())]
    UnsafePath {
        /// Rejected path.
        path: PathBuf,
        /// Violated invariant.
        reason: String,
    },
    /// A filesystem operation failed.
    #[error("failed to {operation} {}: {source}", path.display())]
    Io {
        /// Attempted operation.
        operation: &'static str,
        /// Affected path.
        path: PathBuf,
        /// Operating-system failure.
        #[source]
        source: io::Error,
    },
    /// Publication failed before a previous prefix needed restoration.
    #[error("failed to publish static PHP prefix: {source}")]
    Publish {
        /// Atomic rename failure.
        #[source]
        source: io::Error,
    },
    /// Publication failed and the previous prefix was restored.
    #[error("failed to publish static PHP prefix; the previous prefix was restored: {source}")]
    PublishRolledBack {
        /// Atomic rename failure.
        #[source]
        source: io::Error,
    },
    /// Publication and restoration both failed; the retained prefix remains at `backup`.
    #[error(
        "failed to publish static PHP prefix ({publish}); failed to restore {}: {rollback}",
        backup.display()
    )]
    RollbackFailed {
        /// Retained previous-prefix path.
        backup: PathBuf,
        /// Atomic publication failure.
        publish: io::Error,
        /// Restoration failure.
        rollback: String,
    },
}

/// Failure to materialize and validate an SPC buildroot.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StaticPhpCliPrefixError {
    /// The runtime recipe is invalid.
    #[error(transparent)]
    Recipe(#[from] crate::RuntimeRecipeError),
    /// The build lock does not belong to the recipe.
    #[error(transparent)]
    BuildLockRecipe(#[from] RuntimeBuildLockRecipeError),
    /// The build-lock identity cannot be serialized.
    #[error(transparent)]
    BuildLockJson(#[from] RuntimeBuildLockJsonError),
    /// The runtime-recipe identity cannot be serialized.
    #[error(transparent)]
    RecipeJson(#[from] crate::RuntimeRecipeJsonError),
    /// JSON serialization failed.
    #[error("serialize static PHP link plan: {0}")]
    Json(#[from] serde_json::Error),
    /// Filesystem access failed.
    #[error("access {}: {source}", path.display())]
    Io {
        /// Affected path.
        path: PathBuf,
        /// Operating-system error.
        #[source]
        source: io::Error,
    },
    /// The destination path already exists.
    #[error("static PHP prefix destination already exists: {}", path.display())]
    DestinationExists {
        /// Existing destination.
        path: PathBuf,
    },
    /// Another process is materializing the same destination.
    #[error("another static PHP prefix materializer holds {}", destination.display())]
    MaterializationBusy {
        /// Destination protected by the held publication lock.
        destination: PathBuf,
    },
    /// The persistent publication lock has an unsafe file shape or identity.
    #[error("unsafe static PHP materialization lock: {}", path.display())]
    UnsafeMaterializationLock {
        /// Rejected lock path.
        path: PathBuf,
    },
    /// The destination has no safe parent directory.
    #[error("invalid static PHP prefix destination: {}", path.display())]
    InvalidDestination {
        /// Rejected destination.
        path: PathBuf,
    },
    /// An input is a symlink, special file, hard link, or unsafe archive alias.
    #[error("unsafe static PHP input: {}", path.display())]
    UnsafeInput {
        /// Rejected path.
        path: PathBuf,
    },
    /// No static archives were produced.
    #[error("Static PHP CLI buildroot contains no static archives")]
    MissingArchives,
    /// Recipe and platform inputs describe different targets.
    #[error("unsupported or mismatched static PHP target: {target}")]
    TargetMismatch {
        /// Rejected target triple.
        target: String,
    },
    /// Platform inputs omit a required content identity.
    #[error("static PHP platform inputs require nonempty content digests")]
    MissingPlatformIdentity,
    /// A platform input no longer matches its captured content identity.
    #[error("static PHP platform input changed: {}", path.display())]
    PlatformInputMismatch {
        /// Rejected input path.
        path: PathBuf,
    },
    /// A toolchain digest is malformed.
    #[error("{field} must be a lowercase SHA-256 digest")]
    InvalidDigest {
        /// Invalid field.
        field: &'static str,
    },
    /// `php-config` is not a safe supported script.
    #[error("invalid php-config: {detail}")]
    InvalidPhpConfig {
        /// Validation detail.
        detail: String,
    },
    /// A static archive cannot be read.
    #[error("invalid static archive {}: {detail}", path.display())]
    InvalidArchive {
        /// The archive.
        path: PathBuf,
        /// Validation detail.
        detail: String,
    },
    /// `php-config --libs` contains an unsupported token.
    #[error("php-config emitted unsupported link token {token:?}")]
    UnsupportedPhpConfigToken {
        /// Rejected token.
        token: String,
    },
    /// The installed PHP version header is malformed.
    #[error("invalid PHP version header {}: {detail}", path.display())]
    InvalidPhpVersion {
        /// Header path.
        path: PathBuf,
        /// Validation detail.
        detail: String,
    },
    /// The installed PHP version differs from the recipe.
    #[error("static PHP version mismatch: expected {expected}, found {found}")]
    PhpVersionMismatch {
        /// Recipe version.
        expected: String,
        /// Installed version.
        found: String,
    },
    /// The lock omits the PHP source artifact.
    #[error("runtime build lock does not contain php-src")]
    MissingPhpSource,
    /// Generated schema-5 plan validation failed.
    #[error("generated static PHP link plan is invalid: {0}")]
    InvalidLinkPlan(String),
    /// The installed runtime violates the static prefix contract.
    #[error("materialized static PHP prefix is invalid: {0}")]
    InvalidRuntimeContract(String),
    /// Runtime-probe bounds are zero or cannot be represented by the process runner.
    #[error(
        "invalid runtime-probe execution policy: timeout={timeout:?}, shutdown_grace={shutdown_grace:?}, output_limit_bytes={output_limit_bytes}"
    )]
    InvalidProbeExecution {
        /// Maximum runtime-probe duration.
        timeout: Duration,
        /// TERM-to-KILL grace period.
        shutdown_grace: Duration,
        /// Maximum retained output bytes.
        output_limit_bytes: usize,
    },
    /// The staged PHP executable could not be invoked for structural proof.
    #[error("failed to execute staged PHP runtime probe: {source}")]
    RuntimeProbeIo {
        /// Process-spawn or output-read failure.
        #[source]
        source: io::Error,
    },
    /// The bounded process runner could not complete the staged PHP probe.
    #[error("staged PHP runtime probe failed: {0}")]
    RuntimeProbeExecution(#[source] processkit::Error),
    /// The runtime-probe worker thread panicked.
    #[error("staged PHP runtime probe worker panicked")]
    RuntimeProbeThreadPanicked,
    /// The runtime probe emitted more bytes than the configured bound.
    #[error("staged PHP runtime probe exceeded the {limit}-byte output limit")]
    RuntimeProbeOutputTooLarge {
        /// Maximum retained output bytes.
        limit: usize,
    },
    /// The staged PHP executable reported a mismatched runtime identity.
    #[error("invalid staged PHP runtime: {detail}")]
    InvalidRuntimeProbe {
        /// Rejected runtime detail.
        detail: String,
    },
    /// The staged PHP executable omitted an extension from the build lock's
    /// static closure or from the core extensions PHP itself registers.
    #[error("staged PHP runtime omitted required extension {extension:?}")]
    MissingRuntimeExtension {
        /// Missing canonical extension name.
        extension: String,
    },
    /// The staged PHP executable reported an extension that is neither in the
    /// build lock's static closure nor a core extension PHP itself registers.
    #[error("staged PHP runtime reported unexpected extension {extension:?}")]
    UnexpectedRuntimeExtension {
        /// Unexpected canonical extension name.
        extension: String,
    },
    /// The materialized tree cannot be bound to an activation identity.
    #[error("cannot bind materialized prefix activation identity: {0}")]
    InvalidActivationIdentity(String),
    /// An existing prefix does not match its recorded identity.
    #[error("static PHP prefix identity does not match {}", path.display())]
    IdentityMismatch {
        /// Rejected prefix path.
        path: PathBuf,
    },
    /// Publication failed and the exact materialized directory could not be restored.
    #[error(
        "static PHP prefix publication failed at {} ({cause}); rollback failed: {rollback}",
        destination.display()
    )]
    MaterializationRollbackFailed {
        /// Destination that may require operator inspection.
        destination: PathBuf,
        /// Original post-publication failure.
        cause: Box<StaticPhpCliPrefixError>,
        /// Exact rollback failure.
        rollback: String,
    },
}

impl From<io::Error> for StaticPhpCliPrefixError {
    fn from(source: io::Error) -> Self {
        Self::Io {
            path: PathBuf::from("static PHP prefix"),
            source,
        }
    }
}

#[cfg(test)]
mod activation_tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn prefix_at(path: &Path) -> StaticPhpCliPrefix {
        fs::create_dir_all(path.join("bin")).unwrap();
        fs::create_dir(path.join("lib")).unwrap();
        fs::write(path.join("bin/php"), b"new").unwrap();
        fs::write(path.join("lib").join(LINK_PLAN), b"plan").unwrap();

        let (identity, tree_sha256) = capture_prefix_tree(path).unwrap();

        StaticPhpCliPrefix {
            path: path.to_path_buf(),
            identity,
            recipe_sha256: String::new(),
            build_lock_sha256: String::new(),
            tree_sha256,
            php_sha256: sha256_file(&path.join("bin/php")).unwrap(),
            link_plan_sha256: sha256_file(&path.join("lib").join(LINK_PLAN)).unwrap(),
            directives_sha256: String::new(),
            patched_files_sha256: String::new(),
            loaded_extensions: BTreeSet::new(),
        }
    }

    /// Runs a captured executable once, outside any deadline: macOS scans each
    /// newly written executable on its first exec, one at a time across the
    /// machine, which takes seconds under load.
    fn first_exec(executable: &PrivateExecutable, argument: &str) {
        std::process::Command::new(executable.path())
            .arg(argument)
            .output()
            .unwrap();
    }

    #[test]
    fn private_probe_executes_captured_bytes_after_source_replacement() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("php");
        fs::write(&source, b"#!/bin/sh\nprintf trusted").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o500)).unwrap();
        let executable = PrivateExecutable::capture(&source, None).unwrap();
        fs::remove_file(&source).unwrap();
        fs::write(&source, b"#!/bin/sh\nprintf foreign").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o500)).unwrap();

        let output = std::process::Command::new(executable.path())
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"trusted");
    }

    #[test]
    fn private_probe_rejects_staged_executable_mutation() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("php");
        fs::write(&source, b"#!/bin/sh\nprintf trusted").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o500)).unwrap();
        let executable = PrivateExecutable::capture(&source, None).unwrap();
        fs::set_permissions(executable.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(executable.path(), b"#!/bin/sh\nprintf foreign").unwrap();

        assert!(matches!(
            executable.validate(),
            Err(StaticPhpCliPrefixError::IdentityMismatch { .. })
        ));
    }

    #[test]
    fn private_probe_rejects_a_replaced_staging_directory_without_deleting_it() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("php");
        fs::write(&source, b"#!/bin/sh\nprintf trusted").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o500)).unwrap();
        let executable = PrivateExecutable::capture(&source, None).unwrap();
        let staged = executable.directory_path().to_path_buf();
        let displaced = root.path().join("displaced");
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&staged, &displaced).unwrap();
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("sentinel"), b"foreign").unwrap();

        assert!(matches!(
            executable.validate(),
            Err(StaticPhpCliPrefixError::IdentityMismatch { .. })
        ));
        drop(executable);
        assert_eq!(fs::read(staged.join("sentinel")).unwrap(), b"foreign");
    }

    #[test]
    fn runtime_probe_policy_rejects_zero_and_unbounded_durations() {
        assert!(matches!(
            StaticPhpCliProbeExecution::new(Duration::ZERO, Duration::from_secs(1), 1),
            Err(StaticPhpCliPrefixError::InvalidProbeExecution { .. })
        ));
        assert!(matches!(
            StaticPhpCliProbeExecution::new(Duration::from_secs(1), Duration::MAX, 1,),
            Err(StaticPhpCliPrefixError::InvalidProbeExecution { .. })
        ));
    }

    #[test]
    fn private_probe_enforces_deadline_and_output_limit() {
        let root = tempfile::tempdir().unwrap();
        let sleeper = root.path().join("sleeper");
        fs::write(&sleeper, b"#!/bin/sh\nsleep \"${1:-10}\"").unwrap();
        fs::set_permissions(&sleeper, fs::Permissions::from_mode(0o500)).unwrap();
        let sleeper = PrivateExecutable::capture(&sleeper, None).unwrap();
        first_exec(&sleeper, "0");
        let bounded = StaticPhpCliProbeExecution::new(
            Duration::from_millis(50),
            Duration::from_millis(50),
            64,
        )
        .unwrap();
        let started = std::time::Instant::now();

        assert!(matches!(
            run_private_executable(&sleeper, &[], &bounded),
            Err(StaticPhpCliPrefixError::InvalidRuntimeProbe { .. })
        ));
        assert!(started.elapsed() < Duration::from_secs(2));

        let noisy = root.path().join("noisy");
        fs::write(
            &noisy,
            b"#!/bin/sh\ni=0; while [ $i -lt 4096 ]; do printf x; i=$((i + 1)); done",
        )
        .unwrap();
        fs::set_permissions(&noisy, fs::Permissions::from_mode(0o500)).unwrap();
        let noisy = PrivateExecutable::capture(&noisy, None).unwrap();
        first_exec(&noisy, "");
        let output_bounded =
            StaticPhpCliProbeExecution::new(Duration::from_secs(2), Duration::from_millis(50), 64)
                .unwrap();

        let result = run_private_executable(&noisy, &[], &output_bounded);
        assert!(
            matches!(
                result,
                Err(StaticPhpCliPrefixError::RuntimeProbeOutputTooLarge { limit: 64 })
            ),
            "unexpected noisy-probe result: {result:?}"
        );
    }

    #[test]
    fn directory_sync_rejects_a_replaced_path() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("prefix");
        fs::create_dir(&path).unwrap();
        let directory = Dir::open_ambient_dir(&path, ambient_authority()).unwrap();
        let displaced = root.path().join("displaced");
        fs::rename(&path, &displaced).unwrap();
        fs::create_dir(&path).unwrap();

        let error = sync_cap_directory(&directory, &path).unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliPrefixActivationError::UnsafePath { .. }
        ));
    }

    #[test]
    fn selected_validation_rejects_an_added_file() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let selected = root.path().join("selected");
        let prefix = prefix_at(&stage);
        let activation = activate_static_php_cli_prefix(prefix, &selected).unwrap();
        fs::write(selected.join("unexpected"), b"replacement").unwrap();

        assert!(matches!(
            activation.validate_selected(),
            Err(StaticPhpCliPrefixActivationError::UnsafePath { .. })
        ));
        activation.abort().unwrap();
    }

    #[test]
    fn source_link_replacement_during_target_read_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("first"), b"first").unwrap();
        fs::write(root.path().join("second"), b"second").unwrap();
        symlink("first", root.path().join("alias")).unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        let result = read_verified_source_link_with(
            &directory,
            OsStr::new("alias"),
            &root.path().join("alias"),
            || {
                fs::remove_file(root.path().join("alias")).unwrap();
                symlink("second", root.path().join("alias")).unwrap();
            },
        );

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixError::UnsafeInput { .. })
        ));
    }

    #[test]
    fn staged_prefix_copy_retains_file_permissions_under_a_restrictive_umask() {
        const CHILD: &str = "RIPHT_TEST_STAGED_COPY_UMASK";

        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", "umask 077; exec \"$@\"", "sh"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "spc_prefix::activation_tests::staged_prefix_copy_retains_file_permissions_under_a_restrictive_umask",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();

            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let staged = temp.path().join("staged");
        let destination = temp.path().join("copy");

        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("php"), b"executable bytes").unwrap();
        fs::set_permissions(staged.join("php"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o700
        );

        copy_staged_prefix(&staged, &destination).unwrap();

        assert_eq!(
            fs::metadata(destination.join("php"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[test]
    fn source_target_change_after_read_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let destination = root.path().join("destination");
        fs::write(&target, b"first").unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        let result = copy_source_regular_file_with(
            &directory,
            OsStr::new("target"),
            &target,
            &destination,
            None,
            PrefixCopyMode::ProviderOutput,
            || fs::write(&target, b"replacement").unwrap(),
        );

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixError::UnsafeInput { .. })
        ));
    }

    #[test]
    fn metadata_reader_rejects_more_bytes_than_the_limit() {
        let root = tempfile::tempdir().unwrap();
        let metadata = root.path().join("metadata.json");
        fs::write(&metadata, b"12345").unwrap();

        assert!(matches!(
            read_verified_with_limit(&metadata, 4),
            Err(StaticPhpCliPrefixError::UnsafeInput { .. })
        ));
    }

    #[test]
    fn large_binary_copy_streams_past_the_metadata_limit() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.a");
        let destination = root.path().join("destination.a");
        File::create(&source)
            .unwrap()
            .set_len(MAX_PREFIX_METADATA_BYTES + 1)
            .unwrap();

        copy_regular(&source, &destination, Some(0o644)).unwrap();

        assert_eq!(
            fs::metadata(&destination).unwrap().len(),
            MAX_PREFIX_METADATA_BYTES + 1
        );
        assert_eq!(
            sha256_file(&source).unwrap(),
            sha256_file(&destination).unwrap()
        );
    }

    #[test]
    fn materialization_post_publish_failure_restores_exact_stage() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let destination = root.path().join("selected");
        let prefix = prefix_at(&stage);

        let result = publish_materialized_prefix(
            &stage,
            &destination,
            root.path(),
            prefix.identity,
            &prefix.tree_sha256,
            |destination, _, _, _| {
                Err(StaticPhpCliPrefixError::InvalidActivationIdentity(format!(
                    "injected failure after publishing {}",
                    destination.display()
                )))
            },
        );

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixError::InvalidActivationIdentity(_))
        ));
        assert!(!destination.exists());
        assert_eq!(fs::read(stage.join("bin/php")).unwrap(), b"new");
    }

    #[test]
    fn materialization_never_replaces_concurrent_destination() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let destination = root.path().join("selected");
        let prefix = prefix_at(&stage);
        fs::create_dir(&destination).unwrap();

        let result = publish_materialized_prefix(
            &stage,
            &destination,
            root.path(),
            prefix.identity,
            &prefix.tree_sha256,
            finalize_materialized_prefix,
        );

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixError::DestinationExists { .. })
        ));
        assert!(destination.is_dir());
        assert_eq!(fs::read(stage.join("bin/php")).unwrap(), b"new");
    }

    #[test]
    fn materialization_lock_refuses_a_second_publisher() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("selected");
        let first = acquire_materialization_lock(&destination).unwrap();

        let second = acquire_materialization_lock(&destination);

        assert!(matches!(
            second,
            Err(StaticPhpCliPrefixError::MaterializationBusy { .. })
        ));
        drop(first);
        acquire_materialization_lock(&destination).unwrap();
    }

    #[test]
    fn publish_interruption_restores_previous_prefix() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let selected = root.path().join("selected");
        fs::create_dir(&selected).unwrap();
        fs::write(selected.join("old"), b"old").unwrap();
        let prefix = prefix_at(&stage);

        let result = activate_static_php_cli_prefix_with(
            prefix,
            &selected,
            || Err(io::Error::other("injected publish interruption")),
            || Ok(()),
        );

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixActivationError::PublishRolledBack { .. })
        ));
        assert_eq!(fs::read(selected.join("old")).unwrap(), b"old");
        assert_eq!(fs::read(stage.join("bin/php")).unwrap(), b"new");
    }

    #[test]
    fn publish_interruption_without_previous_prefix_leaves_stage_available() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let selected = root.path().join("selected");
        let prefix = prefix_at(&stage);

        let result = activate_static_php_cli_prefix_with(
            prefix,
            &selected,
            || Err(io::Error::other("injected publish interruption")),
            || Ok(()),
        );

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixActivationError::Publish { .. })
        ));
        assert!(!selected.exists());
        assert_eq!(fs::read(stage.join("bin/php")).unwrap(), b"new");
    }

    #[test]
    fn post_publish_failure_restores_previous_prefix_and_stage() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let selected = root.path().join("selected");
        fs::create_dir(&selected).unwrap();
        fs::write(selected.join("old"), b"old").unwrap();
        let prefix = prefix_at(&stage);

        let result = activate_static_php_cli_prefix_with(
            prefix,
            &selected,
            || Ok(()),
            || Err(io::Error::other("injected post-publish failure")),
        );

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixActivationError::PublishRolledBack { .. })
        ));
        assert_eq!(fs::read(selected.join("old")).unwrap(), b"old");
        assert_eq!(fs::read(stage.join("bin/php")).unwrap(), b"new");
    }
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
