//! Lock-free read operations (`list` and `show`) for [`BuildStore`](super::store::BuildStore).
//!
//! Read operations never acquire the publisher lock, recover transactions, or
//! create directories, so they succeed while another process is installing a
//! build. Entries removed concurrently during a scan are skipped cleanly.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use cap_std::fs::Dir;

use crate::tree_identity::tree_sha256;

use super::lease::{SharedLock, is_not_found, lock_shared};
use super::store::{
    BuildEntry, BuildSelector, BuildState, BuildStoreError, BuildStoreListing, BuildVerification,
    BuildVerificationMode, CurrentBuild, IDENTITY_LIMITS,
};
use super::{
    BuildId, BuildPublicationStoreError, CurrentPointer, GENERATIONS_DIRECTORY, ManagedEntries,
    STAGE_PREFIX, STAGING_DIRECTORY, TRANSACTION_PREFIX, TRANSACTIONS_DIRECTORY, io_error,
    managed_entries, open_ambient_directory, open_child_directory, read_current_pointer,
    read_directory_names, validate_tree_frozen, validate_tree_shape,
};

/// The prefix of a generation directory that a collection has retired.
pub(super) const RETIRED_PREFIX: &str = ".retired-";

/// Opens the store root, or returns `None` when it does not exist.
pub(super) fn open_root(root: &Path) -> Result<Option<Dir>, BuildPublicationStoreError> {
    match fs::symlink_metadata(root) {
        Ok(_) => open_ambient_directory(root).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error("inspect", root, source)),
    }
}

/// Opens a managed child directory, or returns `None` when it does not exist.
pub(super) fn open_optional_child(
    parent: &Dir,
    name: &str,
    path: &Path,
) -> Result<Option<Dir>, BuildPublicationStoreError> {
    match parent.symlink_metadata(name) {
        Ok(_) => open_child_directory(parent, name.as_ref(), path).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error("inspect", path, source)),
    }
}

/// The name of every `generations/` entry that is a generation id.
pub(super) fn generation_ids(
    root_dir: &Dir,
    root: &Path,
) -> Result<Vec<BuildId>, BuildPublicationStoreError> {
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let Some(generations) =
        open_optional_child(root_dir, GENERATIONS_DIRECTORY, &generations_path)?
    else {
        return Ok(Vec::new());
    };
    let names = read_directory_names(&generations, &generations_path)?;

    Ok(names
        .iter()
        .filter_map(|name| parse_generation_name(name))
        .collect())
}

/// Classifies one `generations/` entry from its metadata, without hashing.
///
/// Returns `None` when the entry no longer exists.
pub(super) fn classify_generation(
    generations: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<Option<BuildState>, BuildPublicationStoreError> {
    match generations.symlink_metadata(name) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Ok(Some(BuildState::Damaged {
                reason: "generation must be a non-symlink directory".to_owned(),
            }));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("inspect generation directory", path, source)),
    }

    match validate_tree_shape(path) {
        Ok(()) => {}
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => {
            return Ok(Some(BuildState::Damaged {
                reason: error.to_string(),
            }));
        }
    }

    match validate_tree_frozen(path) {
        Ok(()) => Ok(Some(BuildState::Ready)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(_) => Ok(Some(BuildState::Publishing)),
    }
}

/// Reads `current`, and classifies the generation it names.
pub(super) fn read_pointer_view(
    root_dir: &Dir,
    root: &Path,
) -> Result<(CurrentPointer, CurrentBuild), BuildPublicationStoreError> {
    let pointer = read_current_pointer(root_dir, root)?;
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let state = match &pointer {
        CurrentPointer::Names(generation) => {
            match open_optional_child(root_dir, GENERATIONS_DIRECTORY, &generations_path)? {
                Some(generations) => classify_generation(
                    &generations,
                    generation.as_str().as_ref(),
                    &generations_path.join(generation.as_str()),
                )?,
                None => None,
            }
        }
        CurrentPointer::Absent | CurrentPointer::Unusable(_) => None,
    };
    let view = pointer_view(&pointer, state.as_ref());

    Ok((pointer, view))
}

/// The public view of `pointer`, given the state of the generation it names.
pub(super) fn pointer_view(pointer: &CurrentPointer, state: Option<&BuildState>) -> CurrentBuild {
    match (pointer, state) {
        (CurrentPointer::Absent, _) => CurrentBuild::Absent,
        (CurrentPointer::Unusable(reason), _) => CurrentBuild::Damaged {
            target: None,
            reason: reason.clone(),
        },
        (CurrentPointer::Names(generation), Some(BuildState::Ready)) => {
            CurrentBuild::Selected(generation.clone())
        }
        (CurrentPointer::Names(generation), Some(state)) => CurrentBuild::Damaged {
            target: Some(generation.clone()),
            reason: format!("current generation is {state}"),
        },
        (CurrentPointer::Names(generation), None) => CurrentBuild::Damaged {
            target: Some(generation.clone()),
            reason: "current generation directory is missing".to_owned(),
        },
    }
}

/// The public view of `pointer` read as text only.
pub(super) fn textual_pointer_view(pointer: &CurrentPointer) -> CurrentBuild {
    match pointer {
        CurrentPointer::Absent => CurrentBuild::Absent,
        CurrentPointer::Names(generation) => CurrentBuild::Selected(generation.clone()),
        CurrentPointer::Unusable(reason) => CurrentBuild::Damaged {
            target: None,
            reason: reason.clone(),
        },
    }
}

/// Resolves a selector against generation ids.
pub(super) fn resolve<E>(
    ids: &[BuildId],
    selector: &BuildSelector,
) -> Result<BuildId, BuildStoreError<E>> {
    let mut matching = ids.iter().filter(|id| selector.matches(id));

    match (matching.next(), matching.next()) {
        (None, _) => Err(BuildStoreError::NotFound {
            selector: selector.to_string(),
        }),
        (Some(id), None) => Ok(id.clone()),
        (Some(_), Some(_)) => Err(BuildStoreError::Ambiguous {
            selector: selector.to_string(),
            candidates: ids
                .iter()
                .filter(|id| selector.matches(id))
                .cloned()
                .collect(),
        }),
    }
}

/// Lists every generation without changing the store.
pub(super) fn list<V, E>(
    root: &Path,
    validator: &V,
    verification: BuildVerificationMode,
) -> Result<BuildStoreListing, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let Some(root_dir) = open_root(root)? else {
        return Ok(BuildStoreListing {
            current: CurrentBuild::Absent,
            builds: Vec::new(),
            unrecognized: Vec::new(),
            pending_transactions: 0,
        });
    };
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let generations = open_optional_child(&root_dir, GENERATIONS_DIRECTORY, &generations_path)?;
    let pointer = read_current_pointer(&root_dir, root)?;
    let mut entries = Vec::new();
    let mut unrecognized = Vec::new();
    let mut current_state = None;

    if let Some(generations) = &generations {
        let names = managed_entries(generations, &generations_path, RETIRED_PREFIX)?;

        for name in names.others {
            let Some(id) = parse_generation_name(&name) else {
                unrecognized.push(store_relative(GENERATIONS_DIRECTORY, &name));

                continue;
            };
            let path = generations_path.join(id.as_str());
            let Some(state) = classify_generation(generations, &name, &path)? else {
                continue;
            };

            if pointer.names(&id) {
                current_state = Some(state.clone());
            }

            let verification = match (&state, verification) {
                (BuildState::Ready, BuildVerificationMode::Full) => {
                    Some(verify(generations, &id, &path, validator)?)
                }
                _ => None,
            };

            entries.push(BuildEntry {
                selected: pointer.names(&id),
                id,
                path,
                state,
                verification,
            });
        }
    }

    let stages = managed_folder(&root_dir, root, STAGING_DIRECTORY, STAGE_PREFIX)?;
    let transactions = managed_folder(&root_dir, root, TRANSACTIONS_DIRECTORY, TRANSACTION_PREFIX)?;

    for (folder, others) in [
        (STAGING_DIRECTORY, &stages.others),
        (TRANSACTIONS_DIRECTORY, &transactions.others),
    ] {
        unrecognized.extend(others.iter().map(|name| store_relative(folder, name)));
    }

    Ok(BuildStoreListing {
        current: pointer_view(&pointer, current_state.as_ref()),
        builds: entries,
        unrecognized,
        pending_transactions: transactions.created.len(),
    })
}

/// Shows the generation `selector` names without changing the store.
pub(super) fn show<V, E>(
    root: &Path,
    validator: &V,
    selector: &BuildSelector,
    verification: BuildVerificationMode,
) -> Result<BuildEntry, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let not_found = || BuildStoreError::NotFound {
        selector: selector.to_string(),
    };
    let Some(root_dir) = open_root(root)? else {
        return Err(not_found());
    };
    let id = resolve(&generation_ids(&root_dir, root)?, selector)?;
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let path = generations_path.join(id.as_str());
    let generations =
        open_child_directory(&root_dir, GENERATIONS_DIRECTORY.as_ref(), &generations_path)?;
    let Some(state) = classify_generation(&generations, id.as_str().as_ref(), &path)? else {
        return Err(not_found());
    };
    let verification = match (&state, verification) {
        (BuildState::Ready, BuildVerificationMode::Full) => {
            Some(verify(&generations, &id, &path, validator)?)
        }
        _ => None,
    };

    Ok(BuildEntry {
        selected: read_current_pointer(&root_dir, root)?.names(&id),
        id,
        path,
        state,
        verification,
    })
}

/// Runs the validator and re-hashes one ready generation under a shared lock.
///
/// The lock keeps a collection from deleting the tree while it is read.
pub(super) fn verify<V, E>(
    generations: &Dir,
    id: &BuildId,
    path: &Path,
    validator: &V,
) -> Result<BuildVerification, BuildPublicationStoreError>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let invalid = |reason: &str| BuildVerification::Invalid {
        reason: reason.to_owned(),
    };
    let _lock = match lock_shared(generations, id.as_str().as_ref(), path)? {
        SharedLock::Held(lock) => lock,
        SharedLock::Contended => return Ok(invalid("generation is being retired")),
        SharedLock::Vanished => return Ok(invalid("generation no longer exists")),
    };

    if let Err(source) = validator(path) {
        return Ok(invalid(&source.to_string()));
    }

    let digest = match tree_sha256(path, &IDENTITY_LIMITS) {
        Ok(digest) => digest,
        Err(source) => return Ok(invalid(&source.to_string())),
    };

    Ok(match BuildId::parse(digest) {
        Ok(actual) if &actual == id => BuildVerification::Verified,
        Ok(actual) => BuildVerification::IdentityMismatch { actual },
        Err(source) => invalid(&source.to_string()),
    })
}

/// The entries of `<root>/<folder>`, none when the folder does not exist.
pub(super) fn managed_folder(
    root_dir: &Dir,
    root: &Path,
    folder: &str,
    prefix: &str,
) -> Result<ManagedEntries, BuildPublicationStoreError> {
    let path = root.join(folder);

    match open_optional_child(root_dir, folder, &path)? {
        Some(directory) => managed_entries(&directory, &path, prefix),
        None => Ok(ManagedEntries::default()),
    }
}

/// The generation id `name` spells, if it is one.
pub(super) fn parse_generation_name(name: &OsStr) -> Option<BuildId> {
    BuildId::parse(name.to_str()?.to_owned()).ok()
}

fn store_relative(folder: &str, name: &OsStr) -> String {
    format!("{folder}/{}", name.to_string_lossy())
}
