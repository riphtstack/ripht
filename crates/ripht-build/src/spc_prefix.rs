//! Static PHP CLI buildroot materialization.

use std::collections::BTreeSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::OpenOptionsExt as CapOpenOptionsExt;
use cap_std::fs::{
    Dir, Metadata as CapMetadata, MetadataExt as CapMetadataExt, OpenOptions as CapOpenOptions,
};
use ripht_runtime_manifest::{
    LINK_PLAN, inspect_link_plan_from_bytes, validate_static_runtime_contract,
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    RuntimeBuildLock, RuntimeBuildLockJsonError, RuntimeBuildLockRecipeError, RuntimeRecipe,
    directory_sync::open_syncable_directory,
};

static PREFIX_PATH_SEQUENCE: AtomicU64 = AtomicU64::new(1);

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
    },
    /// Linux compiler identity. An SDK identity is not applicable.
    Linux {
        /// Exact compiler identity digest, or an empty string when unavailable.
        compiler_sha256: String,
    },
}

/// Identity of a materialized and validated static PHP prefix.
#[derive(Debug, Eq, PartialEq)]
pub struct StaticPhpCliPrefix {
    path: PathBuf,
    identity: PrefixDirectoryIdentity,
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
    modified_seconds: i64,
    modified_nanoseconds: i64,
}

struct ResolvedSourceFile {
    bytes: Vec<u8>,
    mode: u32,
}

impl StaticPhpCliPrefix {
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
    recipe.validate()?;
    build_lock.validate_recipe(recipe)?;
    validate_target(recipe, platform)?;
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
    copy_tree(&buildroot.join("include/php"), &prefix.join("include/php"))?;
    copy_archives(&buildroot.join("lib"), &prefix.join("lib"))?;
    copy_optional_pkgconfig(&buildroot, prefix)?;

    if let StaticPhpCliPlatformInputs::MacOs { compiler_rt, .. } = platform {
        copy_regular(
            compiler_rt,
            &prefix.join("lib/libclang_rt.osx.a"),
            Some(0o644),
        )?;
    }

    let php_config_source = buildroot.join("bin/php-config");
    let php_config = read_verified(&php_config_source)?;
    let php_config = String::from_utf8(php_config).map_err(|source| {
        StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: source.to_string(),
        }
    })?;
    let libs = php_config_libs(&php_config)?;
    let rewritten = relocatable_php_config(&php_config, &buildroot)?;
    write_new(&prefix.join("bin/php-config"), rewritten.as_bytes(), 0o755)?;

    let patched_files_sha256 = patched_files_sha256(&source_root)?;
    let php_version = installed_php_version(prefix)?;
    if php_version != recipe.php_version() {
        return Err(StaticPhpCliPrefixError::PhpVersionMismatch {
            expected: recipe.php_version().to_string(),
            found: php_version,
        });
    }
    validate_runtime_executable(recipe, prefix)?;
    validate_configuration_layout(recipe, prefix)?;

    let php_source = build_lock
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "php-src")
        .ok_or(StaticPhpCliPrefixError::MissingPhpSource)?;
    let directives = link_directives(recipe, prefix, &buildroot, &libs)?;
    let directives_sha256 = digest_lines(&directives);
    let archives = link_plan_archives(prefix)?;
    let build_lock_sha256 = build_lock.sha256()?;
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
    validate_static_runtime_contract(prefix)
        .map_err(StaticPhpCliPrefixError::InvalidRuntimeContract)?;
    let php_sha256 = sha256_file(&prefix.join("bin/php"))?;
    let link_plan_sha256 = inspected.sha256().to_string();

    sync_tree(prefix)?;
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
        tree_sha256,
        php_sha256,
        link_plan_sha256,
        directives_sha256,
        patched_files_sha256,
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
        self.parent
            .remove_dir_all(&retired_name)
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
    activate_static_php_cli_prefix_with(prefix, destination.as_ref(), || Ok(()), || Ok(()))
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
    digest_cap_tree(directory, path, &mut digest)?;

    Ok(format!("{:x}", digest.finalize()))
}

fn digest_cap_tree(
    directory: &Dir,
    path: &Path,
    digest: &mut Sha256,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    let mut entries = directory
        .entries()
        .map_err(|source| activation_io("read prefix directory", path, source))?
        .map(|entry| {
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
            let child = open_bound_directory(directory, &name, &entry_path, None)?;
            digest_cap_tree(&child, &entry_path, digest)?;
            verify_cap_directory_binding(
                directory,
                &name,
                &entry_path,
                &child,
                cap_directory_identity(&child, &entry_path)?,
            )?;
        } else if metadata.is_file() && metadata.nlink() == 1 {
            digest.update(b"f");
            digest.update(metadata.len().to_be_bytes());
            let mut options = CapOpenOptions::new();
            options.read(true).follow(FollowSymlinks::No);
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
                || std_file_identity(&opened) != cap_file_identity(&current)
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
        } else {
            return Err(activation_unsafe(
                &entry_path,
                "prefix entries must be uniquely linked regular files or directories",
            ));
        }
    }

    digest.update(b"e");
    sync_cap_directory(directory, path)
}

fn capture_prefix_tree(
    path: &Path,
) -> Result<(PrefixDirectoryIdentity, String), StaticPhpCliPrefixActivationError> {
    let (parent, name, _) = open_prefix_parent(path)?;
    let directory = open_bound_directory(&parent, &name, path, None)?;
    let identity = cap_directory_identity(&directory, path)?;
    let digest = sync_cap_tree(&directory, path)?;

    Ok((identity, digest))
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

fn rename_directory_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains NUL"))?;
    let destination = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "destination path contains NUL")
    })?;

    #[cfg(target_os = "linux")]
    let result = {
        // SAFETY: Both pointers refer to live NUL-terminated path buffers for this call.
        unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
    };
    #[cfg(target_os = "macos")]
    let result = {
        // SAFETY: Both pointers refer to live NUL-terminated path buffers for this call.
        unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let result = -1;

    if result == 0 {
        Ok(())
    } else {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace directory publication requires Linux or macOS",
        ));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Err(io::Error::last_os_error())
    }
}

fn unique_sibling_name(
    parent: &Dir,
    name: &OsStr,
    label: &str,
    path: &Path,
) -> Result<OsString, StaticPhpCliPrefixActivationError> {
    let stem = name.to_string_lossy();

    for _ in 0..128 {
        let sequence = PREFIX_PATH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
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

fn std_file_identity(metadata: &Metadata) -> PrefixDirectoryIdentity {
    std_directory_identity(metadata)
}

fn cap_file_identity(metadata: &CapMetadata) -> PrefixDirectoryIdentity {
    cap_directory_identity_from_metadata(metadata)
}

fn sync_cap_directory(
    directory: &Dir,
    path: &Path,
) -> Result<(), StaticPhpCliPrefixActivationError> {
    let expected = cap_directory_identity(directory, path)?;
    let opened = open_syncable_directory(path)
        .map_err(|source| activation_io("open prefix directory for sync", path, source))?;
    let opened_identity = opened
        .metadata()
        .map(|metadata| std_directory_identity(&metadata))
        .map_err(|source| activation_io("inspect prefix directory for sync", path, source))?;
    if opened_identity != expected {
        return Err(activation_unsafe(
            path,
            "prefix directory changed before sync",
        ));
    }
    opened
        .sync_all()
        .map_err(|source| activation_io("sync prefix directory", path, source))?;

    let current = open_syncable_directory(path)
        .and_then(|directory| directory.metadata())
        .map(|metadata| std_directory_identity(&metadata))
        .map_err(|source| activation_io("revalidate prefix directory after sync", path, source))?;
    if current != expected {
        return Err(activation_unsafe(
            path,
            "prefix directory changed after sync",
        ));
    }
    Ok(())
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
            Some("musl"),
            StaticPhpCliPlatformInputs::Linux { .. }
        )
    );
    if !valid {
        return Err(StaticPhpCliPrefixError::TargetMismatch {
            target: recipe.target().triple().to_string(),
        });
    }

    let (compiler, sdk) = platform_identity(platform);
    validate_optional_sha256("compiler_sha256", compiler)?;
    validate_optional_sha256("sdk_sha256", sdk)?;
    if matches!(platform, StaticPhpCliPlatformInputs::MacOs { .. })
        && (compiler.is_empty() || sdk.is_empty())
    {
        return Err(StaticPhpCliPrefixError::MissingPlatformIdentity);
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
    let entries = read_cap_names(&source_directory, source)?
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
        let resolved =
            read_resolved_source_file(&source_directory, source, &relative, &mut BTreeSet::new())?;
        write_new(&destination.join(name), &resolved.bytes, 0o644)?;
        verify_ambient_source_directory(source, &source_directory, &source_snapshot)?;
    }
    verify_ambient_source_directory(source, &source_directory, &source_snapshot)?;
    Ok(())
}

fn copy_optional_pkgconfig(buildroot: &Path, prefix: &Path) -> Result<(), StaticPhpCliPrefixError> {
    let source = buildroot.join("lib/pkgconfig");
    match fs::symlink_metadata(&source) {
        Ok(_) => copy_tree(&source, &prefix.join("lib/pkgconfig")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&source, error)),
    }
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), StaticPhpCliPrefixError> {
    let (source_directory, source_snapshot) = open_source_directory(source)?;
    fs::create_dir(destination)?;
    copy_cap_tree(
        &source_directory,
        &source_directory,
        source,
        Path::new(""),
        destination,
    )?;
    verify_ambient_source_directory(source, &source_directory, &source_snapshot)?;
    Ok(())
}

fn copy_cap_tree(
    root_directory: &Dir,
    directory: &Dir,
    root: &Path,
    relative: &Path,
    destination: &Path,
) -> Result<(), StaticPhpCliPrefixError> {
    for name in read_cap_names(directory, &root.join(relative))? {
        let child_relative = relative.join(&name);
        let child = root.join(&child_relative);
        let target = destination.join(&name);
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error(&child, source))?;

        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            let (child_directory, child_snapshot) =
                open_source_child_directory(directory, &name, &child)?;
            fs::create_dir(&target).map_err(|source| io_error(&target, source))?;
            copy_cap_tree(
                root_directory,
                &child_directory,
                root,
                &child_relative,
                &target,
            )?;
            verify_source_child_directory(
                directory,
                &name,
                &child,
                &child_directory,
                &child_snapshot,
            )?;
        } else if metadata.is_file() || metadata.file_type().is_symlink() {
            let resolved = read_resolved_source_file(
                root_directory,
                root,
                &child_relative,
                &mut BTreeSet::new(),
            )?;
            write_new(&target, &resolved.bytes, resolved.mode)?;
        } else {
            return Err(StaticPhpCliPrefixError::UnsafeInput { path: child });
        }
    }
    Ok(())
}

fn read_resolved_source_file(
    root_directory: &Dir,
    root: &Path,
    relative: &Path,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<ResolvedSourceFile, StaticPhpCliPrefixError> {
    let mut components = relative.components();
    read_resolved_source_components(
        root_directory,
        root_directory,
        root,
        Path::new(""),
        &mut components,
        resolving,
    )
}

fn read_resolved_source_components<'a>(
    root_directory: &Dir,
    directory: &Dir,
    root: &Path,
    directory_relative: &Path,
    components: &mut impl Iterator<Item = Component<'a>>,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<ResolvedSourceFile, StaticPhpCliPrefixError> {
    let Some(Component::Normal(name)) = components.next() else {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: root.join(directory_relative),
        });
    };
    let remaining = components.collect::<Vec<_>>();
    let child_relative = directory_relative.join(name);
    let child = root.join(&child_relative);
    let metadata = directory
        .symlink_metadata(name)
        .map_err(|source| io_error(&child, source))?;

    if remaining.is_empty() {
        if metadata.is_file() && !metadata.file_type().is_symlink() {
            return read_source_regular_file(directory, name, &child);
        }
        if metadata.file_type().is_symlink() {
            return read_resolved_source_symlink(
                root_directory,
                directory,
                root,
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
    let resolved = read_resolved_source_components(
        root_directory,
        &child_directory,
        root,
        &child_relative,
        &mut remaining,
        resolving,
    )?;
    verify_source_child_directory(directory, name, &child, &child_directory, &child_snapshot)?;
    Ok(resolved)
}

fn read_resolved_source_symlink(
    root_directory: &Dir,
    directory: &Dir,
    root: &Path,
    directory_relative: &Path,
    name: &OsStr,
    link_relative: &Path,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<ResolvedSourceFile, StaticPhpCliPrefixError> {
    let link = root.join(link_relative);
    if !resolving.insert(link_relative.to_path_buf()) {
        return Err(StaticPhpCliPrefixError::UnsafeInput { path: link });
    }
    let (target, snapshot) = read_verified_source_link(directory, name, &link)?;
    let resolved = normalize_source_link_target(directory_relative, &target)
        .ok_or_else(|| StaticPhpCliPrefixError::UnsafeInput { path: link.clone() })
        .and_then(|target| read_resolved_source_file(root_directory, root, &target, resolving));
    verify_source_link_unchanged(directory, name, &link, &snapshot)?;
    resolving.remove(link_relative);
    resolved
}

fn read_source_regular_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<ResolvedSourceFile, StaticPhpCliPrefixError> {
    read_source_regular_file_with(directory, name, path, || {})
}

fn read_source_regular_file_with(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    after_read: impl FnOnce(),
) -> Result<ResolvedSourceFile, StaticPhpCliPrefixError> {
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
    options.read(true).follow(FollowSymlinks::No);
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
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| io_error(path, source))?;
    after_read();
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

    Ok(ResolvedSourceFile {
        bytes,
        mode: opened.mode() & 0o777,
    })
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

fn read_cap_names(directory: &Dir, path: &Path) -> Result<Vec<OsString>, StaticPhpCliPrefixError> {
    let mut names = directory
        .entries()
        .map_err(|source| io_error(path, source))?
        .map(|entry| {
            entry
                .map(|entry| entry.file_name())
                .map_err(|source| io_error(path, source))
        })
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    Ok(names)
}

fn source_snapshot(metadata: &Metadata) -> SourceSnapshot {
    SourceSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
    }
}

fn cap_source_snapshot(metadata: &CapMetadata) -> SourceSnapshot {
    SourceSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
    }
}

fn copy_regular(
    source: &Path,
    destination: &Path,
    mode: Option<u32>,
) -> Result<(), StaticPhpCliPrefixError> {
    let (bytes, metadata) = read_verified_with_metadata(source)?;
    if metadata.nlink() != 1 {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: source.to_path_buf(),
        });
    }
    write_new(destination, &bytes, mode.unwrap_or(0o644))
}

fn read_verified(path: &Path) -> Result<Vec<u8>, StaticPhpCliPrefixError> {
    read_verified_with_metadata(path).map(|(bytes, _)| bytes)
}

fn read_verified_with_metadata(
    path: &Path,
) -> Result<(Vec<u8>, Metadata), StaticPhpCliPrefixError> {
    let before = fs::symlink_metadata(path).map_err(|error| io_error(path, error))?;
    if !before.is_file() || before.file_type().is_symlink() || before.nlink() != 1 {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let mut file = File::open(path).map_err(|error| io_error(path, error))?;
    let opened = file.metadata().map_err(|error| io_error(path, error))?;
    if before.dev() != opened.dev() || before.ino() != opened.ino() {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| io_error(path, error))?;
    let after = fs::symlink_metadata(path).map_err(|error| io_error(path, error))?;
    if opened.dev() != after.dev()
        || opened.ino() != after.ino()
        || opened.len() != after.len()
        || opened.modified().ok() != after.modified().ok()
    {
        return Err(StaticPhpCliPrefixError::UnsafeInput {
            path: path.to_path_buf(),
        });
    }
    Ok((bytes, opened))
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
    let mut paths = fs::read_dir(root)
        .map_err(|error| io_error(root, error))?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .map_err(|error| io_error(root, error))
        })
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    Ok(paths)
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
}

fn validate_runtime_executable(
    recipe: &RuntimeRecipe,
    prefix: &Path,
) -> Result<(), StaticPhpCliPrefixError> {
    let output = Command::new(prefix.join("bin/php"))
        .env_clear()
        .args([
            "-n",
            "-r",
            "echo json_encode(['php_version' => PHP_VERSION, 'sapi' => PHP_SAPI, 'zts' => PHP_ZTS, 'extensions' => get_loaded_extensions()], JSON_THROW_ON_ERROR);",
        ])
        .output()
        .map_err(|source| StaticPhpCliPrefixError::RuntimeProbeIo { source })?;
    if !output.status.success() {
        return Err(StaticPhpCliPrefixError::InvalidRuntimeProbe {
            detail: format!("PHP runtime probe exited with {}", output.status),
        });
    }
    let probe: RuntimeProbe = serde_json::from_slice(&output.stdout).map_err(|source| {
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
    let loaded = probe
        .extensions
        .into_iter()
        .map(|extension| {
            extension
                .strip_prefix("Zend ")
                .unwrap_or(&extension)
                .to_ascii_lowercase()
        })
        .collect::<BTreeSet<_>>();
    if let Some(missing) = recipe
        .extensions()
        .iter()
        .map(|extension| extension.name())
        .find(|extension| !loaded.contains(*extension))
    {
        return Err(StaticPhpCliPrefixError::MissingRuntimeExtension {
            extension: missing.to_string(),
        });
    }
    Ok(())
}

fn validate_configuration_layout(
    recipe: &RuntimeRecipe,
    prefix: &Path,
) -> Result<(), StaticPhpCliPrefixError> {
    let output = Command::new(prefix.join("bin/php-config"))
        .env_clear()
        .arg("--configure-options")
        .output()
        .map_err(|source| StaticPhpCliPrefixError::RuntimeProbeIo { source })?;
    if !output.status.success() {
        return Err(StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: format!(
                "php-config --configure-options exited with {}",
                output.status
            ),
        });
    }
    let options = std::str::from_utf8(&output.stdout).map_err(|source| {
        StaticPhpCliPrefixError::InvalidPhpConfig {
            detail: source.to_string(),
        }
    })?;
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

fn swoole_coroutine_context(
    recipe: &RuntimeRecipe,
    prefix: &Path,
) -> Result<Option<&'static str>, StaticPhpCliPrefixError> {
    let has_swoole = recipe
        .extensions()
        .iter()
        .any(|extension| extension.name() == "swoole");
    if !has_swoole {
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

fn link_directives(
    recipe: &RuntimeRecipe,
    prefix: &Path,
    buildroot: &Path,
    libs: &str,
) -> Result<Vec<String>, StaticPhpCliPrefixError> {
    let os = recipe.target().os().unwrap_or_default();
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];
    if os == "macos" {
        directives.push("rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string());
    } else {
        directives.extend([
            "rustc-link-arg=-Wl,--whole-archive".to_string(),
            "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
            "rustc-link-arg=-Wl,--no-whole-archive".to_string(),
            "rustc-link-arg=-Wl,--start-group".to_string(),
        ]);
    }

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
                directives.push(format!("rustc-link-arg={{prefix}}/lib/lib{library}.a"));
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
        directives.push("rustc-link-arg=-Wl,--end-group".to_string());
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
    Ok(directives)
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
    Ok(format!("{:x}", Sha256::digest(read_verified(path)?)))
}

fn digest_lines(lines: &[String]) -> String {
    let mut digest = Sha256::new();
    for line in lines {
        digest.update(line);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

fn validate_optional_sha256(
    field: &'static str,
    value: &str,
) -> Result<(), StaticPhpCliPrefixError> {
    if value.is_empty()
        || (value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    {
        Ok(())
    } else {
        Err(StaticPhpCliPrefixError::InvalidDigest { field })
    }
}

fn sync_tree(root: &Path) -> Result<(), StaticPhpCliPrefixError> {
    for path in read_sorted(root)? {
        if path.is_dir() {
            sync_tree(&path)?;
        }
    }
    sync_directory(root)
}

fn sync_directory(path: &Path) -> Result<(), StaticPhpCliPrefixError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| io_error(path, error))
}

fn io_error(path: &Path, source: io::Error) -> StaticPhpCliPrefixError {
    StaticPhpCliPrefixError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Failure to atomically select or retire a static PHP prefix.
#[derive(Debug, Error)]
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
    /// macOS inputs omit the compiler or SDK identity.
    #[error("macOS static PHP prefixes require compiler and SDK digests")]
    MissingPlatformIdentity,
    /// A toolchain digest is malformed.
    #[error("{field} must be empty or a lowercase SHA-256 digest")]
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
    /// The staged PHP executable could not be invoked for structural proof.
    #[error("failed to execute staged PHP runtime probe: {source}")]
    RuntimeProbeIo {
        /// Process-spawn or output-read failure.
        #[source]
        source: io::Error,
    },
    /// The staged PHP executable reported a mismatched runtime identity.
    #[error("invalid staged PHP runtime: {detail}")]
    InvalidRuntimeProbe {
        /// Rejected runtime detail.
        detail: String,
    },
    /// The staged PHP executable omitted one extension required by the recipe.
    #[error("staged PHP runtime omitted required extension {extension:?}")]
    MissingRuntimeExtension {
        /// Missing canonical extension name.
        extension: String,
    },
    /// The materialized tree cannot be bound to an activation identity.
    #[error("cannot bind materialized prefix activation identity: {0}")]
    InvalidActivationIdentity(String),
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
    use std::os::unix::fs::symlink;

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
            tree_sha256,
            php_sha256: sha256_file(&path.join("bin/php")).unwrap(),
            link_plan_sha256: sha256_file(&path.join("lib").join(LINK_PLAN)).unwrap(),
            directives_sha256: String::new(),
            patched_files_sha256: String::new(),
        }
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
    fn source_target_change_after_read_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::write(&target, b"first").unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        let result =
            read_source_regular_file_with(&directory, OsStr::new("target"), &target, || {
                fs::write(&target, b"replacement").unwrap()
            });

        assert!(matches!(
            result,
            Err(StaticPhpCliPrefixError::UnsafeInput { .. })
        ));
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
