//! The publisher-backed operations of [`RuntimeStore`](super::store::RuntimeStore):
//! installation and selection.
//!
//! Both run the generation publisher and its transaction machinery. The store
//! supplies the validator: the caller's structural check followed by the
//! canonical tree digest, which becomes the generation id.
//!
//! An installation that activates acquires the publisher strictly, which
//! revalidates the current generation, because it replaces it. An installation
//! that does not activate, and every selection, acquire it leniently, so a damaged
//! `current` does not block the operations that repair it.

use std::fmt;
use std::path::Path;

use crate::tree_identity::{TreeIdentityError, copy_tree, tree_sha256};

use super::store::{
    IDENTITY_LIMITS, RuntimeBuildName, RuntimeGenerationSelector, RuntimeGenerationState,
    RuntimeSelectDisposition, RuntimeSelectOutcome, RuntimeStoreError,
};
use super::{
    Acquisition, GENERATIONS_DIRECTORY, LockWait, RuntimeActivationMode, RuntimeGenerationId,
    RuntimeGenerationIdError, RuntimeGenerationStore, RuntimePublicationError,
    RuntimePublicationOutcome, SelectionFailure, open_child_directory,
};
use super::{named, reader};

/// Why the store's validator refused a tree.
pub(super) enum StoreValidation<E> {
    /// The caller's structural validator refused it.
    Structure(E),

    /// The tree could not be scanned or hashed.
    Identity(TreeIdentityError),

    /// The digest was not a generation id.
    Digest(RuntimeGenerationIdError),
}

/// The publisher validator for a store: structure, then canonical digest.
pub(super) fn identity_validator<V, E>(
    validator: &V,
) -> impl FnMut(&Path) -> Result<RuntimeGenerationId, StoreValidation<E>> + '_
where
    V: Fn(&Path) -> Result<(), E>,
{
    move |path| {
        validator(path).map_err(StoreValidation::Structure)?;

        let digest = tree_sha256(path, &IDENTITY_LIMITS).map_err(StoreValidation::Identity)?;

        RuntimeGenerationId::parse(digest).map_err(StoreValidation::Digest)
    }
}

/// Restores the caller's error type from a publisher failure.
pub(super) fn publication_error<E>(
    error: RuntimePublicationError<StoreValidation<E>>,
) -> RuntimeStoreError<E> {
    match error {
        RuntimePublicationError::Store(error) => RuntimeStoreError::Storage(error),
        RuntimePublicationError::Validation { path, source } => match source {
            StoreValidation::Structure(source) => RuntimeStoreError::Validation { path, source },
            StoreValidation::Identity(source) => RuntimeStoreError::Identity { path, source },
            StoreValidation::Digest(error) => RuntimeStoreError::Digest(error),
        },
    }
}

/// Publishes the tree at `source`, activating it according to `activation`.
pub(super) fn install<V, E>(
    root: &Path,
    validator: &V,
    source: &Path,
    activation: Option<RuntimeActivationMode>,
) -> Result<RuntimePublicationOutcome, RuntimeStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
{
    install_with_name(root, validator, source, activation, None)
}

pub(super) fn install_with_name<V, E>(
    root: &Path,
    validator: &V,
    source: &Path,
    activation: Option<RuntimeActivationMode>,
    name: Option<&RuntimeBuildName>,
) -> Result<RuntimePublicationOutcome, RuntimeStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
{
    if let Some(name) = name {
        named::require_concrete_name(name)?;
    }
    let store = RuntimeGenerationStore::open(root)?;
    let acquisition = match activation {
        Some(_) => Acquisition::Strict,
        None => Acquisition::Lenient,
    };
    // Bounded backoff: two callers installing the same content should
    // converge on one `Published` and one `Reused`, not a losing caller
    // failing at once with a busy store.
    let mut publisher = store
        .try_publisher_with(
            identity_validator(validator),
            acquisition,
            LockWait::Bounded,
        )
        .map_err(publication_error)?;
    let mut names = if let Some(name) = name {
        let names = named::read_names(&publisher.root, &publisher.directory)?;
        if names.contains_key(name) {
            return Err(RuntimeStoreError::BuildNameTaken { name: name.clone() });
        }
        Some(names)
    } else {
        None
    };
    let stage = publisher.create_stage()?;

    copy_tree(source, stage.path(), &IDENTITY_LIMITS).map_err(|error| {
        RuntimeStoreError::Identity {
            path: source.to_path_buf(),
            source: error,
        }
    })?;
    if let Some(name) = name {
        named::require_name_version(name, &stage.path().join("prefix"))?;
    }

    let outcome = match activation {
        Some(mode) => publisher.publish(stage, mode),
        None => publisher.publish_without_activation(stage),
    }
    .map_err(publication_error)?;
    if let (Some(name), Some(names)) = (name, &mut names) {
        names.insert(name.clone(), outcome.generation.clone());
        named::write_under_publisher(&publisher, names)?;
    }
    Ok(outcome)
}

/// Activates the generation `selector` names.
pub(super) fn select<V, E>(
    root: &Path,
    validator: &V,
    selector: &RuntimeGenerationSelector,
) -> Result<RuntimeSelectOutcome, RuntimeStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let not_found = || RuntimeStoreError::NotFound {
        selector: selector.to_string(),
    };
    let Some(root_dir) = reader::open_root(root)? else {
        return Err(not_found());
    };
    let generation = reader::resolve(&reader::generation_ids(&root_dir, root)?, selector)?;
    let store = RuntimeGenerationStore::open(root)?;
    // `select` runs the same `try_publisher_with` machinery as `install` and
    // gets the same bounded backoff, for the same reason: two callers racing
    // to activate the same generation should converge on one `Switched` and
    // one `AlreadyCurrent`, not a losing caller failing at once.
    let mut publisher = store
        .try_publisher_with(
            identity_validator(validator),
            Acquisition::Lenient,
            LockWait::Bounded,
        )
        .map_err(publication_error)?;
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let generations =
        open_child_directory(&root_dir, GENERATIONS_DIRECTORY.as_ref(), &generations_path)?;

    match reader::classify_generation(
        &generations,
        generation.as_str().as_ref(),
        &generations_path.join(generation.as_str()),
    )? {
        None => return Err(RuntimeStoreError::GenerationMissing { generation }),
        Some(RuntimeGenerationState::Ready) => {}
        Some(state) => return Err(RuntimeStoreError::GenerationNotReady { generation, state }),
    }

    match publisher.select_existing(&generation) {
        Ok(selection) => Ok(RuntimeSelectOutcome {
            generation,
            previous: reader::textual_pointer_view(&selection.previous),
            disposition: if selection.switched {
                RuntimeSelectDisposition::Switched
            } else {
                RuntimeSelectDisposition::AlreadyCurrent
            },
        }),
        Err(SelectionFailure::Publication(error)) => Err(publication_error(error)),
        Err(SelectionFailure::IdentityMismatch { actual }) => {
            Err(RuntimeStoreError::IdentityMismatch { generation, actual })
        }
    }
}
