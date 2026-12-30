//! Cleanup of unused PHP builds: retire, thaw, delete.
//!
//! Because frozen generations are read-only, collection takes an exclusive lock
//! on each unused generation, renames it to `by-id/.retired-<id>-<n>`,
//! makes its tree writable top-down, and deletes its entries bottom-up.
//!
//! Holding the exclusive lock until deletion completes prevents any worker from
//! acquiring a lease mid-removal. If a crash interrupts collection, the next
//! `clean` run finishes cleaning up the leftover entry:
//!
//! | Crash point | Leftover state |
//! |---|---|
//! | Before rename | `by-id/<id>` with a writable root |
//! | After rename | `by-id/.retired-<id>-<n>` with a writable root |
//! | After thaw | writable `by-id/.retired-<id>-<n>` |
//! | During delete | partially emptied `by-id/.retired-<id>-<n>` |

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use cap_std::fs::Dir;

use crate::directory_sync;

#[cfg(windows)]
use super::lease::{ExclusiveLock, is_in_use, lock_exclusive};
use super::lease::{ensure_local_filesystem, is_not_found};
use super::named::{read_names, read_selection};
use super::publishing::{identity_validator, recovery_error};
use super::reader::{
    RETIRED_PREFIX, classify_generation, managed_directory, open_optional_child, open_root,
    parse_generation_name, read_pointer_view,
};
use super::store::{
    BuildCleanMode, BuildCleanReport, BuildKeepReason, BuildState, BuildStoreError, CleanLeftover,
    CleanLeftoverOutcome, CurrentBuild, KeptBuild,
};
use super::{
    Acquisition, BuildId, BuildPublicationStore, BuildPublicationStoreError, CurrentPointer,
    LockWait, TRANSACTION_PREFIX, TRANSACTIONS_DIRECTORY, builds_by_id, io_error, managed_entries,
    open_child_directory, read_directory_names, sync_cap_directory, unsafe_path,
    verify_opened_directory,
};
#[cfg(unix)]
use super::{PHP_LINKS_DIRECTORY, cap_path_exists};

/// The deepest directory nesting collection will thaw and delete.
const COLLECTION_DEPTH_LIMIT: usize = 512;

/// A point in a collection where a test can interrupt it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GcStep {
    /// The candidate's root is writable and the original name still exists.
    BeforeRename,

    /// The candidate is renamed and its children are still frozen.
    AfterRename,

    /// The candidate's directories are writable.
    AfterThaw,

    /// One entry of the candidate was deleted.
    Deleting,
}

type Interrupt<'a> = &'a mut dyn FnMut(GcStep) -> io::Result<()>;

/// Collects the store at `root`.
pub(super) fn collect<V, E>(
    root: &Path,
    validator: &V,
    options: BuildCleanMode,
) -> Result<BuildCleanReport, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: std::fmt::Display,
{
    collect_with(root, validator, options, &mut |_| Ok(()))
}

/// Like [`collect`], calling `interrupt` at each [`GcStep`]; an error from it
/// abandons the collection where it stands.
pub(super) fn collect_with<V, E>(
    root: &Path,
    validator: &V,
    options: BuildCleanMode,
    interrupt: Interrupt<'_>,
) -> Result<BuildCleanReport, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: std::fmt::Display,
{
    let dry_run = options.is_dry_run();
    let Some(root_dir) = open_root(root)? else {
        return Ok(BuildCleanReport {
            mode: options,
            current: CurrentBuild::Absent,
            removed: Vec::new(),
            kept: Vec::new(),
            leftovers: Vec::new(),
            pending_transactions: 0,
        });
    };
    let generations_path = root.join(builds_by_id(root));
    let publisher = if dry_run {
        None
    } else {
        let store = BuildPublicationStore::open(root)?;

        Some(
            store
                .try_publisher(
                    identity_validator(validator),
                    Acquisition::Lenient,
                    LockWait::Refuse,
                )
                .map_err(recovery_error)?,
        )
    };
    let pending_transactions = if dry_run {
        managed_directory(&root_dir, root, TRANSACTIONS_DIRECTORY, TRANSACTION_PREFIX)?
            .created
            .len()
    } else {
        0
    };
    let (pointer, current) = read_pointer_view(&root_dir, root)?;
    let protected = match &pointer {
        CurrentPointer::Unusable(reason) => {
            return Err(BuildStoreError::CurrentUnusable {
                reason: reason.clone(),
            });
        }
        CurrentPointer::Names(generation) => Some(generation.clone()),
        CurrentPointer::Absent => None,
    };
    let default = read_selection(root, &root_dir)?.map(|selection| selection.build_id);
    let registered = read_names(root, &root_dir)?;
    let named_ids: BTreeSet<_> = registered.values().collect();
    let mut report = BuildCleanReport {
        mode: options,
        current,
        removed: Vec::new(),
        kept: Vec::new(),
        leftovers: Vec::new(),
        pending_transactions,
    };
    let Some(generations) = open_optional_child(&root_dir, builds_by_id(root), &generations_path)?
    else {
        return Ok(report);
    };

    ensure_local_filesystem(
        &directory_sync::readable_directory(&generations)
            .map_err(|source| io_error("open by-id directory", &generations_path, source))?,
        &generations_path,
    )?;

    #[cfg(unix)]
    let php_links = open_optional_child(
        &root_dir,
        PHP_LINKS_DIRECTORY,
        &root.join(PHP_LINKS_DIRECTORY),
    )?;
    let names = managed_entries(&generations, &generations_path, RETIRED_PREFIX)?;

    for name in &names.created {
        let outcome = finish_leftover(&generations, &generations_path, name, dry_run, interrupt)?;

        if let Some(outcome) = outcome {
            report.leftovers.push(CleanLeftover {
                name: name.to_string_lossy().into_owned(),
                outcome,
            });
        }
    }

    for id in names
        .others
        .iter()
        .filter_map(|name| parse_generation_name(name))
    {
        let reason = if protected.as_ref() == Some(&id) || default.as_ref() == Some(&id) {
            Some(BuildKeepReason::Current)
        } else if named_ids.contains(&id) {
            Some(BuildKeepReason::Named)
        } else {
            None
        };
        if let Some(reason) = reason {
            report.kept.push(KeptBuild {
                build_id: id,
                reason,
            });
            continue;
        }

        match collect_generation(&generations, &generations_path, &id, dry_run, interrupt)? {
            Collection::Retired => report.removed.push(id),
            #[cfg(windows)]
            Collection::RetiredInUse(retired) => {
                report.removed.push(id);
                report.leftovers.push(CleanLeftover {
                    name: retired.to_string_lossy().into_owned(),
                    outcome: CleanLeftoverOutcome::Leased,
                });
            }
            Collection::Kept(reason) => report.kept.push(KeptBuild {
                build_id: id,
                reason,
            }),
            Collection::Vanished | Collection::InFlight => {}
        }
    }

    #[cfg(unix)]
    if !dry_run && let Some(links) = php_links {
        report.leftovers.extend(remove_unused_php_links(
            &links,
            root,
            &generations,
            &generations_path,
        )?);
    }

    drop(publisher);

    Ok(report)
}

/// Removes `php/<id>` for every generation that is gone, and returns the ones
/// that stay because the operating system refused. A process that uses the link
/// leases its generation, so the generation is still there.
#[cfg(unix)]
fn remove_unused_php_links(
    links: &Dir,
    root: &Path,
    generations: &Dir,
    generations_path: &Path,
) -> Result<Vec<CleanLeftover>, BuildPublicationStoreError> {
    let mut leftovers = Vec::new();

    for name in read_directory_names(links, &root.join(PHP_LINKS_DIRECTORY))? {
        if parse_generation_name(&name).is_some()
            && links
                .symlink_metadata(&name)
                .is_ok_and(|entry| entry.is_dir())
            && !cap_path_exists(generations, &name, &generations_path.join(&name))?
            && let Err(error) = links.remove_dir_all(&name)
        {
            leftovers.push(CleanLeftover {
                name: format!("{PHP_LINKS_DIRECTORY}/{}", name.to_string_lossy()),
                outcome: CleanLeftoverOutcome::NotRemoved {
                    reason: error.to_string(),
                },
            });
        }
    }

    Ok(leftovers)
}

enum Collection {
    Retired,

    /// Retired, with a file in the retired directory still in use.
    #[cfg(windows)]
    RetiredInUse(OsString),

    Kept(BuildKeepReason),
    Vanished,

    /// Not reported: a dry run found the generation unfrozen.
    InFlight,
}

#[cfg(unix)]
fn collect_generation(
    generations: &Dir,
    generations_path: &Path,
    id: &BuildId,
    dry_run: bool,
    interrupt: Interrupt<'_>,
) -> Result<Collection, BuildPublicationStoreError> {
    let name: &OsStr = id.as_str().as_ref();
    let path = generations_path.join(id.as_str());
    let directory = match open_child_directory(generations, name, &path) {
        Ok(directory) => directory,
        Err(error) if is_not_found(&error) => return Ok(Collection::Vanished),
        Err(BuildPublicationStoreError::UnsafePath { reason, .. }) => {
            return Ok(Collection::Kept(BuildKeepReason::Unsafe { reason }));
        }
        Err(error) => return Err(error),
    };

    // A dry run holds no publisher lock, so an unfrozen generation may be one a
    // publisher is finishing right now. A real collection holds the lock, and no
    // publisher can be mid-publication, so it does not skip these.
    if dry_run
        && matches!(
            classify_generation(generations, name, &path)?,
            Some(BuildState::Publishing)
        )
    {
        return Ok(Collection::InFlight);
    }

    let lock = directory_sync::readable_directory(&directory)
        .map_err(|source| io_error("open generation directory", &path, source))?;

    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Ok(Collection::Kept(BuildKeepReason::Leased));
        }
        Err(fs::TryLockError::Error(source)) => {
            return Err(io_error("lock generation directory", &path, source));
        }
    }

    if dry_run {
        return Ok(Collection::Retired);
    }

    let retired_name = next_retired_name(generations, generations_path, id)?;
    let retired_path = generations_path.join(&retired_name);
    verify_opened_directory(generations, name, &path, &directory, "generation directory")?;

    let permissions = lock
        .metadata()
        .map_err(|source| io_error("inspect generation directory", &path, source))?
        .permissions();
    lock.set_permissions(fs::Permissions::from_mode(permissions.mode() | 0o200))
        .map_err(|source| io_error("thaw generation root", &path, source))?;
    step(interrupt, GcStep::BeforeRename, &path)?;

    if let Err(source) = generations.rename(name, generations, &retired_name) {
        lock.set_permissions(permissions)
            .map_err(|source| io_error("restore generation permissions", &path, source))?;
        return Err(io_error("retire generation", &path, source));
    }
    sync_cap_directory(generations, generations_path)?;
    step(interrupt, GcStep::AfterRename, &retired_path)?;

    remove_retired(
        generations,
        generations_path,
        &retired_name,
        &directory,
        interrupt,
    )?;

    // The exclusive lock is held to here, so no lease was taken during the delete.
    drop(lock);

    Ok(Collection::Retired)
}

/// Finishes a `.retired-*` entry that an interrupted collection left behind.
///
/// Returns `None` when the entry vanished.
#[cfg(unix)]
fn finish_leftover(
    generations: &Dir,
    generations_path: &Path,
    name: &OsStr,
    dry_run: bool,
    interrupt: Interrupt<'_>,
) -> Result<Option<CleanLeftoverOutcome>, BuildPublicationStoreError> {
    let path = generations_path.join(name);
    let directory = match open_child_directory(generations, name, &path) {
        Ok(directory) => directory,
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let lock = directory_sync::readable_directory(&directory)
        .map_err(|source| io_error("open retired generation", &path, source))?;

    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(Some(CleanLeftoverOutcome::Leased)),
        Err(fs::TryLockError::Error(source)) => {
            return Err(io_error("lock retired generation", &path, source));
        }
    }

    if dry_run {
        return Ok(Some(CleanLeftoverOutcome::WouldRemove));
    }

    remove_retired(generations, generations_path, name, &directory, interrupt)?;
    drop(lock);

    Ok(Some(CleanLeftoverOutcome::Removed))
}

/// Thaws and deletes the retired directory `name`, then removes its entry.
fn remove_retired(
    generations: &Dir,
    generations_path: &Path,
    name: &OsStr,
    directory: &Dir,
    interrupt: Interrupt<'_>,
) -> Result<(), BuildPublicationStoreError> {
    let path = generations_path.join(name);

    thaw_tree(directory, &path, 0)?;
    step(interrupt, GcStep::AfterThaw, &path)?;
    remove_contents(directory, &path, 0, interrupt)?;
    generations
        .remove_dir(name)
        .map_err(|source| io_error("remove retired generation", &path, source))?;

    sync_cap_directory(generations, generations_path)
}

/// Makes every directory in the tree owner-writable, parent before children.
#[cfg(unix)]
fn thaw_tree(directory: &Dir, path: &Path, depth: usize) -> Result<(), BuildPublicationStoreError> {
    if depth > COLLECTION_DEPTH_LIMIT {
        return Err(unsafe_path(path, "retired generation is nested too deeply"));
    }

    let file = directory_sync::readable_directory(directory)
        .map_err(|source| io_error("open retired directory", path, source))?;
    let mode = file
        .metadata()
        .map_err(|source| io_error("inspect retired directory", path, source))?
        .permissions()
        .mode();

    file.set_permissions(fs::Permissions::from_mode(mode | 0o700))
        .map_err(|source| io_error("thaw retired directory", path, source))?;

    for name in read_directory_names(directory, path)? {
        let child_path = path.join(&name);
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect retired entry", &child_path, source))?;

        if metadata.file_type().is_dir() {
            let child = open_child_directory(directory, &name, &child_path)?;

            thaw_tree(&child, &child_path, depth + 1)?;
        }
    }

    Ok(())
}

/// Deletes every entry under `directory`, children before parents.
///
/// A symbolic link is unlinked and never followed.
fn remove_contents(
    directory: &Dir,
    path: &Path,
    depth: usize,
    interrupt: Interrupt<'_>,
) -> Result<(), BuildPublicationStoreError> {
    if depth > COLLECTION_DEPTH_LIMIT {
        return Err(unsafe_path(path, "retired generation is nested too deeply"));
    }

    for name in read_directory_names(directory, path)? {
        let child_path = path.join(&name);
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect retired entry", &child_path, source))?;

        if metadata.file_type().is_dir() {
            let child = open_child_directory(directory, &name, &child_path)?;

            remove_contents(&child, &child_path, depth + 1, interrupt)?;
            directory
                .remove_dir(&name)
                .map_err(|source| io_error("remove retired directory", &child_path, source))?;
        } else {
            directory
                .remove_file(&name)
                .map_err(|source| io_error("remove retired file", &child_path, source))?;
        }

        step(interrupt, GcStep::Deleting, &child_path)?;
    }

    Ok(())
}

/// Retires `by-id/<id>` under a delete-access handle, which Windows
/// refuses while a lease or another program holds the directory.
///
/// A rename refused because a file inside is open keeps the generation in use,
/// and a delete refused because a file is still in use, such as a running
/// `worker.exe`, leaves the retired directory for a later collection.
#[cfg(windows)]
fn collect_generation(
    generations: &Dir,
    generations_path: &Path,
    id: &BuildId,
    dry_run: bool,
    interrupt: Interrupt<'_>,
) -> Result<Collection, BuildPublicationStoreError> {
    let name: &OsStr = id.as_str().as_ref();
    let path = generations_path.join(id.as_str());
    let directory = match open_child_directory(generations, name, &path) {
        Ok(directory) => directory,
        Err(error) if is_not_found(&error) => return Ok(Collection::Vanished),
        Err(BuildPublicationStoreError::UnsafePath { reason, .. }) => {
            return Ok(Collection::Kept(BuildKeepReason::Unsafe { reason }));
        }
        Err(error) => return Err(error),
    };

    if dry_run
        && matches!(
            classify_generation(generations, name, &path)?,
            Some(BuildState::Publishing)
        )
    {
        return Ok(Collection::InFlight);
    }

    let lock = match lock_exclusive(generations, name, &path)? {
        ExclusiveLock::Held(lock) => lock,
        ExclusiveLock::InUse => return Ok(Collection::Kept(BuildKeepReason::Leased)),
        ExclusiveLock::Vanished => return Ok(Collection::Vanished),
    };

    if dry_run {
        return Ok(Collection::Retired);
    }

    let retired_name = next_retired_name(generations, generations_path, id)?;
    let retired_path = generations_path.join(&retired_name);
    verify_opened_directory(generations, name, &path, &directory, "generation directory")?;

    if !crate::windows_file::names_opened(generations, name, &lock)
        .map_err(|source| io_error("inspect generation directory", &path, source))?
    {
        return Err(unsafe_path(
            &path,
            "generation directory changed while opening",
        ));
    }

    step(interrupt, GcStep::BeforeRename, &path)?;

    match generations.rename(name, generations, &retired_name) {
        Ok(()) => {}
        Err(source) if crate::windows_file::is_held(&source) => {
            return Ok(Collection::Kept(BuildKeepReason::Leased));
        }
        Err(source) => return Err(io_error("retire generation", &path, source)),
    }
    step(interrupt, GcStep::AfterRename, &retired_path)?;

    let removal = remove_retired(
        generations,
        generations_path,
        &retired_name,
        &directory,
        interrupt,
    );

    drop(lock);

    match removal {
        Ok(()) => Ok(Collection::Retired),
        Err(error) if is_in_use(&error) => Ok(Collection::RetiredInUse(retired_name)),
        Err(error) => Err(error),
    }
}

/// Finishes a `.retired-*` entry that an earlier collection left behind, or
/// leaves it while a file in it is still in use.
///
/// Returns `None` when the entry vanished.
#[cfg(windows)]
fn finish_leftover(
    generations: &Dir,
    generations_path: &Path,
    name: &OsStr,
    dry_run: bool,
    interrupt: Interrupt<'_>,
) -> Result<Option<CleanLeftoverOutcome>, BuildPublicationStoreError> {
    let path = generations_path.join(name);
    let directory = match open_child_directory(generations, name, &path) {
        Ok(directory) => directory,
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let lock = match lock_exclusive(generations, name, &path)? {
        ExclusiveLock::Held(lock) => lock,
        ExclusiveLock::InUse => return Ok(Some(CleanLeftoverOutcome::Leased)),
        ExclusiveLock::Vanished => return Ok(None),
    };

    if dry_run {
        return Ok(Some(CleanLeftoverOutcome::WouldRemove));
    }

    let removal = remove_retired(generations, generations_path, name, &directory, interrupt);

    drop(lock);

    match removal {
        Ok(()) => Ok(Some(CleanLeftoverOutcome::Removed)),
        Err(error) if is_in_use(&error) => Ok(Some(CleanLeftoverOutcome::Leased)),
        Err(error) => Err(error),
    }
}

/// Clears `FILE_ATTRIBUTE_READONLY` from every file in the tree, which
/// `DeleteFileW` otherwise refuses with `ERROR_ACCESS_DENIED`.
#[cfg(windows)]
fn thaw_tree(directory: &Dir, path: &Path, depth: usize) -> Result<(), BuildPublicationStoreError> {
    if depth > COLLECTION_DEPTH_LIMIT {
        return Err(unsafe_path(path, "retired generation is nested too deeply"));
    }

    for name in read_directory_names(directory, path)? {
        let child_path = path.join(&name);
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect retired entry", &child_path, source))?;

        if metadata.file_type().is_dir() {
            let child = open_child_directory(directory, &name, &child_path)?;

            thaw_tree(&child, &child_path, depth + 1)?;
        } else if metadata.is_file() && metadata.permissions().readonly() {
            let mut permissions = metadata.permissions();

            permissions.set_readonly(false);
            directory
                .set_permissions(&name, permissions)
                .map_err(|source| io_error("thaw retired file", &child_path, source))?;
        }
    }

    Ok(())
}

fn step(
    interrupt: Interrupt<'_>,
    step: GcStep,
    path: &Path,
) -> Result<(), BuildPublicationStoreError> {
    interrupt(step).map_err(|source| io_error("continue collection", path, source))
}

/// Leaves a damaged copy for collection once its last lease ends. The
/// publisher holds the store lock until its replacement is installed.
pub(super) fn retire_damaged_build(
    root: &Path,
    directory: &Dir,
    id: &BuildId,
) -> Result<(), BuildPublicationStoreError> {
    let folder = builds_by_id(root);
    let path = root.join(folder);
    let builds = open_child_directory(directory, folder.as_ref(), &path)?;
    let retired = next_retired_name(&builds, &path, id)?;
    let build = path.join(id.as_str());
    let name = OsStr::new(id.as_str());
    let metadata = builds
        .symlink_metadata(name)
        .map_err(|error| io_error("inspect damaged build", &build, error))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        let entry = open_child_directory(&builds, name, &build)?;
        // macOS requires write access to rename a directory.
        #[cfg(unix)]
        {
            let file = directory_sync::readable_directory(&entry)
                .map_err(|error| io_error("open damaged build", &build, error))?;
            let permissions = file
                .metadata()
                .map_err(|error| io_error("inspect damaged build", &build, error))?
                .permissions();
            let _ = file.set_permissions(fs::Permissions::from_mode(permissions.mode() | 0o200));
        }
        verify_opened_directory(&builds, name, &build, &entry, "damaged build")?;
    }
    builds
        .rename(name, &builds, &retired)
        .map_err(|error| io_error("set aside damaged build", &build, error))?;
    sync_cap_directory(&builds, &path)
}

/// The first `.retired-<id>-<n>` name that is free in `by-id/`.
fn next_retired_name(
    generations: &Dir,
    generations_path: &Path,
    id: &BuildId,
) -> Result<OsString, BuildPublicationStoreError> {
    for sequence in 0_u32..1024 {
        let name = OsString::from(format!("{RETIRED_PREFIX}{id}-{sequence}"));

        match generations.symlink_metadata(&name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(name),
            Ok(_) => {}
            Err(source) => {
                return Err(io_error(
                    "inspect retired name",
                    &generations_path.join(&name),
                    source,
                ));
            }
        }
    }

    Err(unsafe_path(
        generations_path,
        "could not allocate a retired generation name",
    ))
}
