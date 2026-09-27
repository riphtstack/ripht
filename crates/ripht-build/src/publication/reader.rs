//! The non-mutating read path of [`RuntimeStore`](super::store::RuntimeStore).
//!
//! Nothing here takes the publisher lock, recovers a transaction, deletes an
//! orphan, or creates a directory, so every function works while a publisher
//! holds the lock. A generation can be renamed or deleted between listing a
//! directory and inspecting an entry; an entry that vanishes is left out.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use cap_std::fs::Dir;

use crate::tree_identity::tree_sha256;

use super::lease::{SharedLock, is_not_found, lock_shared};
use super::store::{
    IDENTITY_LIMITS, RuntimeCurrentPointer, RuntimeGenerationEntry, RuntimeGenerationSelector,
    RuntimeGenerationState, RuntimeGenerationVerification, RuntimeStoreError, RuntimeStoreListing,
    RuntimeVerification,
};
use super::{
    CurrentPointer, GENERATIONS_DIRECTORY, RuntimeGenerationId, RuntimePublicationStoreError,
    TRANSACTIONS_DIRECTORY, io_error, open_ambient_directory, open_child_directory,
    read_current_pointer, read_directory_names, validate_tree_frozen, validate_tree_shape,
};

/// The prefix of a generation directory that a collection has retired.
pub(super) const RETIRED_PREFIX: &str = ".retired-";

/// Opens the store root, or returns `None` when it does not exist.
pub(super) fn open_root(root: &Path) -> Result<Option<Dir>, RuntimePublicationStoreError> {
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
) -> Result<Option<Dir>, RuntimePublicationStoreError> {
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
) -> Result<Vec<RuntimeGenerationId>, RuntimePublicationStoreError> {
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let Some(generations) =
        open_optional_child(root_dir, GENERATIONS_DIRECTORY, &generations_path)?
    else {
        return Ok(Vec::new());
    };
    let mut names = read_directory_names(&generations, &generations_path)?;

    names.sort();

    Ok(names
        .iter()
        .filter_map(|name| name.to_str())
        .filter_map(|name| RuntimeGenerationId::parse(name.to_owned()).ok())
        .collect())
}

/// Classifies one `generations/` entry from its metadata, without hashing.
///
/// Returns `None` when the entry no longer exists.
pub(super) fn classify_generation(
    generations: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<Option<RuntimeGenerationState>, RuntimePublicationStoreError> {
    match generations.symlink_metadata(name) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Ok(Some(RuntimeGenerationState::Damaged {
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
            return Ok(Some(RuntimeGenerationState::Damaged {
                reason: error.to_string(),
            }));
        }
    }

    match validate_tree_frozen(path) {
        Ok(()) => Ok(Some(RuntimeGenerationState::Ready)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(_) => Ok(Some(RuntimeGenerationState::Publishing)),
    }
}

/// Reads `current`, and classifies the generation it names.
pub(super) fn read_pointer_view(
    root_dir: &Dir,
    root: &Path,
) -> Result<(CurrentPointer, RuntimeCurrentPointer), RuntimePublicationStoreError> {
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
pub(super) fn pointer_view(
    pointer: &CurrentPointer,
    state: Option<&RuntimeGenerationState>,
) -> RuntimeCurrentPointer {
    match (pointer, state) {
        (CurrentPointer::Absent, _) => RuntimeCurrentPointer::Absent,
        (CurrentPointer::Unusable(reason), _) => RuntimeCurrentPointer::Damaged {
            target: None,
            reason: reason.clone(),
        },
        (CurrentPointer::Names(generation), Some(RuntimeGenerationState::Ready)) => {
            RuntimeCurrentPointer::Selected(generation.clone())
        }
        (CurrentPointer::Names(generation), Some(state)) => RuntimeCurrentPointer::Damaged {
            target: Some(generation.clone()),
            reason: format!("current generation is {state}"),
        },
        (CurrentPointer::Names(generation), None) => RuntimeCurrentPointer::Damaged {
            target: Some(generation.clone()),
            reason: "current generation directory is missing".to_owned(),
        },
    }
}

/// The public view of `pointer` read as text only.
pub(super) fn textual_pointer_view(pointer: &CurrentPointer) -> RuntimeCurrentPointer {
    match pointer {
        CurrentPointer::Absent => RuntimeCurrentPointer::Absent,
        CurrentPointer::Names(generation) => RuntimeCurrentPointer::Selected(generation.clone()),
        CurrentPointer::Unusable(reason) => RuntimeCurrentPointer::Damaged {
            target: None,
            reason: reason.clone(),
        },
    }
}

/// Resolves a selector against generation ids.
pub(super) fn resolve<E>(
    ids: &[RuntimeGenerationId],
    selector: &RuntimeGenerationSelector,
) -> Result<RuntimeGenerationId, RuntimeStoreError<E>> {
    let mut matching = ids.iter().filter(|id| selector.matches(id));

    match (matching.next(), matching.next()) {
        (None, _) => Err(RuntimeStoreError::NotFound {
            selector: selector.to_string(),
        }),
        (Some(id), None) => Ok(id.clone()),
        (Some(_), Some(_)) => Err(RuntimeStoreError::Ambiguous {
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
    verification: RuntimeVerification,
) -> Result<RuntimeStoreListing, RuntimeStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let Some(root_dir) = open_root(root)? else {
        return Ok(RuntimeStoreListing {
            current: RuntimeCurrentPointer::Absent,
            generations: Vec::new(),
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
        let mut names = read_directory_names(generations, &generations_path)?;

        names.sort();

        for name in names {
            let Some(text) = name.to_str() else {
                unrecognized.push(name.to_string_lossy().into_owned());

                continue;
            };

            if text.starts_with(RETIRED_PREFIX) {
                continue;
            }

            let Ok(id) = RuntimeGenerationId::parse(text.to_owned()) else {
                unrecognized.push(text.to_owned());

                continue;
            };
            let path = generations_path.join(text);
            let Some(state) = classify_generation(generations, &name, &path)? else {
                continue;
            };

            if pointer.names(&id) {
                current_state = Some(state.clone());
            }

            let verification = match (&state, verification) {
                (RuntimeGenerationState::Ready, RuntimeVerification::Full) => {
                    Some(verify(generations, &id, &path, validator)?)
                }
                _ => None,
            };

            entries.push(RuntimeGenerationEntry {
                selected: pointer.names(&id),
                id,
                path,
                state,
                verification,
            });
        }
    }

    Ok(RuntimeStoreListing {
        current: pointer_view(&pointer, current_state.as_ref()),
        generations: entries,
        unrecognized,
        pending_transactions: count_transactions(&root_dir, root)?,
    })
}

/// Shows the generation `selector` names without changing the store.
pub(super) fn show<V, E>(
    root: &Path,
    validator: &V,
    selector: &RuntimeGenerationSelector,
    verification: RuntimeVerification,
) -> Result<RuntimeGenerationEntry, RuntimeStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let not_found = || RuntimeStoreError::NotFound {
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
        (RuntimeGenerationState::Ready, RuntimeVerification::Full) => {
            Some(verify(&generations, &id, &path, validator)?)
        }
        _ => None,
    };

    Ok(RuntimeGenerationEntry {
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
    id: &RuntimeGenerationId,
    path: &Path,
    validator: &V,
) -> Result<RuntimeGenerationVerification, RuntimePublicationStoreError>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let invalid = |reason: &str| RuntimeGenerationVerification::Invalid {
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

    Ok(match RuntimeGenerationId::parse(digest) {
        Ok(actual) if &actual == id => RuntimeGenerationVerification::Verified,
        Ok(actual) => RuntimeGenerationVerification::IdentityMismatch { actual },
        Err(source) => invalid(&source.to_string()),
    })
}

/// Counts the entries in `transactions/`.
pub(super) fn count_transactions(
    root_dir: &Dir,
    root: &Path,
) -> Result<usize, RuntimePublicationStoreError> {
    let path = root.join(TRANSACTIONS_DIRECTORY);

    match open_optional_child(root_dir, TRANSACTIONS_DIRECTORY, &path)? {
        Some(transactions) => Ok(read_directory_names(&transactions, &path)?.len()),
        None => Ok(0),
    }
}
