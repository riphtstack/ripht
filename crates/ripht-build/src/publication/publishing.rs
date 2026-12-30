//! Installing and activating PHP builds through [`BuildStore`](super::store::BuildStore).
//!
//! Wraps [`BuildPublisher`](super::BuildPublisher) with the store's validator:
//! first the caller's structural check, then the canonical `tree_sha256` hash
//! that becomes the generation's [`BuildId`](super::BuildId).
//!
//! Activating installs validate the outgoing `current` generation; non-activating
//! installs and `select` skip outgoing validation so a damaged `current` link
//! can be repaired.

use std::fmt;
use std::path::Path;

use crate::tree_identity::{TreeIdentityError, copy_tree, tree_sha256};

use super::store::{
    BuildName, BuildSelectDisposition, BuildSelectOutcome, BuildSelector, BuildState,
    BuildStoreError, IDENTITY_LIMITS,
};
use super::{
    Acquisition, BuildActivationMode, BuildId, BuildIdError, BuildPublicationError,
    BuildPublicationOutcome, BuildPublicationStore, LockWait, SelectionFailure, builds_by_id,
    open_child_directory, unsafe_path,
};
use super::{named, reader};

/// Why the store's validator refused a tree.
pub(super) enum StoreValidation<E> {
    /// The caller's structural validator refused it.
    Structure(E),

    /// The tree could not be scanned or hashed.
    Identity(TreeIdentityError),

    /// The digest was not a generation id.
    Digest(BuildIdError),
}

/// The publisher validator for a store: structure, then canonical digest.
pub(super) fn identity_validator<V, E>(
    validator: &V,
) -> impl FnMut(&Path) -> Result<BuildId, StoreValidation<E>> + '_
where
    V: Fn(&Path) -> Result<(), E>,
{
    move |path| {
        validator(path).map_err(StoreValidation::Structure)?;

        let digest = tree_sha256(path, &IDENTITY_LIMITS).map_err(StoreValidation::Identity)?;

        BuildId::parse(digest).map_err(StoreValidation::Digest)
    }
}

/// Restores the caller's error type from a publisher failure.
pub(super) fn publication_error<E>(
    error: BuildPublicationError<StoreValidation<E>>,
) -> BuildStoreError<E> {
    match error {
        BuildPublicationError::Store(error) => BuildStoreError::Storage(error),
        BuildPublicationError::Validation { path, source } => match source {
            StoreValidation::Structure(source) => BuildStoreError::Validation { path, source },
            StoreValidation::Identity(source) => BuildStoreError::Identity { path, source },
            StoreValidation::Digest(error) => BuildStoreError::Digest(error),
        },
    }
}

pub(super) fn recovery_error<E: fmt::Display>(
    error: BuildPublicationError<StoreValidation<E>>,
) -> BuildStoreError<E> {
    match error {
        BuildPublicationError::Validation {
            path,
            source: StoreValidation::Structure(reason),
        } => unsafe_path(&path, reason.to_string()).into(),
        error => publication_error(error),
    }
}

/// Publishes the tree at `source`, activating it according to `activation`.
pub(super) fn install<V, E>(
    root: &Path,
    validator: &V,
    source: &Path,
    activation: Option<BuildActivationMode>,
) -> Result<BuildPublicationOutcome, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    install_with_name(root, validator, source, activation, None, false)
}

pub(super) fn install_with_name<V, E>(
    root: &Path,
    validator: &V,
    source: &Path,
    activation: Option<BuildActivationMode>,
    name: Option<&BuildName>,
    repair: bool,
) -> Result<BuildPublicationOutcome, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    if let Some(name) = name {
        named::ensure_concrete_name(name)?;
    }
    let store = BuildPublicationStore::open(root)?;
    let acquisition = match activation {
        Some(_) => Acquisition::Strict,
        None => Acquisition::Lenient,
    };
    let mut publisher = store
        .try_publisher(
            identity_validator(validator),
            acquisition,
            LockWait::UntilFree,
        )
        .map_err(recovery_error)?;
    let mut names = if let Some(name) = name {
        let names = named::read_names(&publisher.root, &publisher.directory)?;
        if names.contains_key(name) {
            return Err(BuildStoreError::BuildNameTaken { name: name.clone() });
        }
        Some(names)
    } else {
        None
    };
    let stage = publisher.create_stage()?;

    copy_tree(source, stage.path(), &IDENTITY_LIMITS).map_err(|error| {
        BuildStoreError::Identity {
            path: source.to_path_buf(),
            source: error,
        }
    })?;
    if let Some(name) = name {
        named::ensure_name_matches_version(name, &stage.path().join("prefix"))?;
    }
    let staged = stage.path().to_path_buf();

    let outcome = match activation {
        Some(mode) => publisher.publish(stage, mode),
        None => publisher.publish_without_activation(stage, repair),
    }
    .map_err(|error| match error {
        // The build being installed is fine; one already in the store is damaged.
        BuildPublicationError::Validation {
            path,
            source: StoreValidation::Structure(source),
        } if path != staged => unsafe_path(&path, source.to_string()).into(),
        error => publication_error(error),
    })?;
    if let (Some(name), Some(names)) = (name, &mut names) {
        names.insert(name.clone(), outcome.build_id.clone());
        named::write_under_publisher(&publisher, names)?;
    }
    Ok(outcome)
}

/// Activates the generation `selector` names.
pub(super) fn select<V, E>(
    root: &Path,
    validator: &V,
    selector: &BuildSelector,
) -> Result<BuildSelectOutcome, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    let not_found = || BuildStoreError::NotFound {
        selector: selector.to_string(),
    };
    let Some(root_dir) = reader::open_root(root)? else {
        return Err(not_found());
    };
    let generation = reader::resolve(&reader::generation_ids(&root_dir, root)?, selector)?;
    let store = BuildPublicationStore::open(root)?;
    let mut publisher = store
        .try_publisher(
            identity_validator(validator),
            Acquisition::Lenient,
            LockWait::UntilFree,
        )
        .map_err(publication_error)?;
    let generations_path = root.join(builds_by_id(root));
    let generations =
        open_child_directory(&root_dir, builds_by_id(root).as_ref(), &generations_path)?;

    match reader::classify_generation(
        &generations,
        generation.as_str().as_ref(),
        &generations_path.join(generation.as_str()),
    )? {
        None => {
            return Err(BuildStoreError::BuildMissing {
                build_id: generation,
            });
        }
        Some(BuildState::Ready) => {}
        Some(state) => {
            return Err(BuildStoreError::BuildNotReady {
                build_id: generation,
                state,
            });
        }
    }

    match publisher.select_existing(&generation) {
        Ok(selection) => Ok(BuildSelectOutcome {
            build_id: generation,
            previous: reader::textual_pointer_view(&selection.previous),
            disposition: if selection.switched {
                BuildSelectDisposition::Switched
            } else {
                BuildSelectDisposition::AlreadyCurrent
            },
        }),
        Err(SelectionFailure::Publication(error)) => Err(publication_error(error)),
        Err(SelectionFailure::IdentityMismatch { actual }) => {
            Err(BuildStoreError::IdentityMismatch {
                build_id: generation,
                actual,
            })
        }
    }
}
