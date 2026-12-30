//! Tests of the publisher that installs and selections run through: activation,
//! crash recovery, locking, and refusal of paths replaced while it works.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Scratch, rename_build};
use crate::publication::{
    Acquisition, BuildActivationMode, BuildId, BuildPublicationDisposition, BuildPublicationError,
    BuildPublicationStore, BuildPublicationStoreError, BuildPublisher, LockWait,
};

const ALPHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BETA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn make_tree_read_only(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_read_only(&entry?.path())?;
        }
    }

    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() & !0o222);
    fs::set_permissions(path, permissions)
}

fn acquire<V>(
    root: &Path,
    validator: V,
) -> Result<BuildPublisher<V>, BuildPublicationError<io::Error>>
where
    V: FnMut(&Path) -> io::Result<BuildId>,
{
    BuildPublicationStore::open(root).unwrap().try_publisher(
        validator,
        Acquisition::Strict,
        LockWait::Refuse,
    )
}

fn publisher(root: &Path) -> BuildPublisher<impl FnMut(&Path) -> io::Result<BuildId>> {
    acquire(root, read_build_id).unwrap()
}

fn read_build_id(path: &Path) -> io::Result<BuildId> {
    let identity = fs::read_to_string(path.join("identity"))?;

    BuildId::parse(identity.trim().to_owned())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_generation(path: &Path, identity: &str) {
    fs::create_dir_all(path.join("prefix/lib")).unwrap();
    fs::write(path.join("identity"), identity).unwrap();
    fs::write(path.join("prefix/lib/libphp.a"), b"runtime").unwrap();
}

fn write_intent(
    transaction: &Path,
    generation: &str,
    previous: Option<&str>,
    replace_current: bool,
) {
    fs::create_dir(transaction).unwrap();
    fs::write(
        transaction.join("intent.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 3,
            "build_id": generation,
            "previous": previous,
            "replace_current": replace_current,
            "activate": true,
        }))
        .unwrap(),
    )
    .unwrap();
}

fn current_target(root: &Path) -> PathBuf {
    fs::read_link(root.join("current")).unwrap()
}

#[test]
fn clean_publication_activates_one_content_addressed_generation() {
    let root = Scratch::new("clean");
    let mut publisher = publisher(&root.path);
    let stage = publisher.create_stage().unwrap();

    write_generation(stage.path(), ALPHA);

    let outcome = publisher
        .publish(stage, BuildActivationMode::Initialize)
        .unwrap();

    assert_eq!(outcome.build_id.as_str(), ALPHA);
    assert_eq!(outcome.previous, None);
    assert_eq!(outcome.disposition, BuildPublicationDisposition::Published);
    assert_eq!(
        current_target(&root.path),
        PathBuf::from("by-id").join(ALPHA),
    );
    assert!(root.path.join("by-id").join(ALPHA).is_dir());
    assert_eq!(
        publisher.current_generation().unwrap().unwrap().as_str(),
        ALPHA
    );
}

#[test]
fn a_writable_file_prevents_reusing_the_current_build() {
    let root = Scratch::new("writable-file");
    let mut publisher = publisher(&root.path);
    let stage = publisher.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);
    publisher
        .publish(stage, BuildActivationMode::Initialize)
        .unwrap();
    let archive = root.path.join("current/prefix/lib/libphp.a");
    fs::set_permissions(&archive, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(publisher.current_generation().is_err());
}

#[test]
fn reuse_is_idempotent_and_replacement_requires_explicit_authority() {
    let root = Scratch::new("reuse");
    let mut publisher = publisher(&root.path);
    let first = publisher.create_stage().unwrap();

    write_generation(first.path(), ALPHA);
    publisher
        .publish(first, BuildActivationMode::Initialize)
        .unwrap();

    let duplicate = publisher.create_stage().unwrap();
    write_generation(duplicate.path(), ALPHA);
    let reused = publisher
        .publish(duplicate, BuildActivationMode::Initialize)
        .unwrap();
    assert_eq!(reused.disposition, BuildPublicationDisposition::Reused);

    let refused = publisher.create_stage().unwrap();
    write_generation(refused.path(), BETA);
    assert!(matches!(
        publisher
            .publish(refused, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::CurrentBuildExists { .. })
    ));

    let replacement = publisher.create_stage().unwrap();
    write_generation(replacement.path(), BETA);
    let published = publisher
        .publish(replacement, BuildActivationMode::ReplaceCurrent)
        .unwrap();

    assert_eq!(published.build_id.as_str(), BETA);
    assert_eq!(published.previous.unwrap().as_str(), ALPHA);
    assert!(root.path.join("by-id").join(ALPHA).is_dir());
    assert_eq!(
        current_target(&root.path),
        PathBuf::from("by-id").join(BETA),
    );
}

#[test]
fn competing_publisher_is_refused() {
    let root = Scratch::new("lock");
    let _first = publisher(&root.path);
    let error = acquire(&root.path, read_build_id).unwrap_err();

    assert!(matches!(
        error,
        BuildPublicationError::Store(BuildPublicationStoreError::PublisherBusy { .. })
    ));
}

/// A child process holds a copy of every descriptor until it replaces its image.
#[test]
fn the_lock_is_free_once_its_publisher_ends_although_a_copy_is_open() {
    let root = Scratch::new("lock-copy");
    let first = publisher(&root.path);
    let _copy = first.lock.file.try_clone().unwrap();

    drop(first);

    acquire(&root.path, read_build_id).unwrap();
}

#[test]
fn stage_drop_does_not_delete_a_replacement_directory() {
    let root = Scratch::new("stage-drop-replacement");
    let publisher = publisher(&root.path);
    let stage = publisher.create_stage().unwrap();
    let stage_path = stage.path().to_path_buf();
    let displaced = stage_path.with_extension("displaced");

    fs::rename(&stage_path, &displaced).unwrap();
    fs::create_dir(&stage_path).unwrap();
    fs::write(stage_path.join("replacement"), b"preserve").unwrap();

    drop(stage);

    assert_eq!(
        fs::read(stage_path.join("replacement")).unwrap(),
        b"preserve"
    );
    assert!(!displaced.exists());
}

#[test]
fn stage_authority_cannot_cross_publisher_acquisitions() {
    let root = Scratch::new("stage-owner");
    let first = publisher(&root.path);
    let stage = first.create_stage().unwrap();
    let stage_path = stage.path().to_path_buf();

    write_generation(stage.path(), ALPHA);
    drop(first);

    let mut second = publisher(&root.path);
    write_generation(&stage_path, ALPHA);

    assert!(matches!(
        second
            .publish(stage, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path.join("current").exists());
}

#[test]
fn invalid_or_symlinked_staging_never_reaches_a_generation() {
    let root = Scratch::new("invalid-stage");
    let mut publisher = publisher(&root.path);
    let invalid = publisher.create_stage().unwrap();

    fs::write(invalid.path().join("identity"), "invalid").unwrap();
    assert!(matches!(
        publisher
            .publish(invalid, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Validation { .. }
    ));

    let outside = root.path.join("outside");
    fs::write(&outside, ALPHA).unwrap();
    let symlinked = publisher.create_stage().unwrap();
    std::os::unix::fs::symlink(&outside, symlinked.path().join("identity")).unwrap();
    assert!(matches!(
        publisher
            .publish(symlinked, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));

    let hard_linked = publisher.create_stage().unwrap();
    fs::hard_link(&outside, hard_linked.path().join("identity")).unwrap();
    assert!(matches!(
        publisher
            .publish(hard_linked, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));

    assert!(!root.path.join("current").exists());
    assert!(
        fs::read_dir(root.path.join("by-id"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn recovery_publishes_a_valid_transaction_stage() {
    let root = Scratch::new("recover-stage");
    drop(publisher(&root.path));
    let transaction = root.path.join("transactions/.txn-interrupted");

    write_intent(&transaction, ALPHA, None, false);
    write_generation(&transaction.join("stage"), ALPHA);

    let mut recovered = publisher(&root.path);

    assert_eq!(
        recovered.current_generation().unwrap().unwrap().as_str(),
        ALPHA
    );
    assert!(!transaction.exists());
    assert!(root.path.join("by-id").join(ALPHA).is_dir());
}

#[test]
fn recovery_activates_a_generation_renamed_before_interruption() {
    let root = Scratch::new("recover-generation");
    drop(publisher(&root.path));
    let transaction = root.path.join("transactions/.txn-interrupted");

    write_intent(&transaction, ALPHA, None, false);
    write_generation(&root.path.join("by-id").join(ALPHA), ALPHA);

    let mut recovered = publisher(&root.path);

    assert_eq!(
        recovered.current_generation().unwrap().unwrap().as_str(),
        ALPHA
    );
    assert!(!transaction.exists());
}

#[test]
fn recovery_completes_an_authorized_current_switch() {
    let root = Scratch::new("recover-switch");
    let mut first_publisher = publisher(&root.path);
    let first = first_publisher.create_stage().unwrap();
    write_generation(first.path(), ALPHA);
    first_publisher
        .publish(first, BuildActivationMode::Initialize)
        .unwrap();
    drop(first_publisher);

    let transaction = root.path.join("transactions/.txn-interrupted");
    write_intent(&transaction, BETA, Some(ALPHA), true);
    write_generation(&root.path.join("by-id").join(BETA), BETA);

    let mut recovered = publisher(&root.path);

    assert_eq!(
        recovered.current_generation().unwrap().unwrap().as_str(),
        BETA
    );
    assert!(!transaction.exists());
}

#[test]
fn tampered_recovery_transaction_is_retained_without_activation() {
    let root = Scratch::new("recover-tamper");
    drop(publisher(&root.path));
    let transaction = root.path.join("transactions/.txn-tampered");

    write_intent(&transaction, ALPHA, None, false);
    write_generation(&transaction.join("stage"), BETA);

    let error = acquire(&root.path, read_build_id).unwrap_err();

    assert!(matches!(
        error,
        BuildPublicationError::Store(BuildPublicationStoreError::TransactionRetained { .. })
    ));
    assert!(transaction.is_dir());
    assert!(!root.path.join("current").exists());
}

#[test]
fn symlinked_store_and_managed_paths_are_refused() {
    let parent = Scratch::new("symlink-paths");
    let target = parent.path.join("target");
    let linked = parent.path.join("linked");

    fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &linked).unwrap();
    assert!(matches!(
        BuildPublicationStore::open(&linked).unwrap_err(),
        BuildPublicationStoreError::UnsafePath { .. }
    ));

    let root = parent.path.join("store");
    fs::create_dir_all(root.join("outside-generations")).unwrap();
    std::os::unix::fs::symlink(root.join("outside-generations"), root.join("by-id")).unwrap();
    assert!(matches!(
        acquire(&root, read_build_id).unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
}

#[test]
fn current_pointer_cannot_escape_the_generation_store() {
    let root = Scratch::new("current-escape");
    drop(publisher(&root.path));
    std::os::unix::fs::symlink(&root.path, root.path.join("current")).unwrap();

    let error = acquire(&root.path, read_build_id).unwrap_err();

    assert!(
        matches!(
            error,
            BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn current_generation_cannot_gain_a_symlink_after_publication() {
    let root = Scratch::new("current-symlink");
    let mut first = publisher(&root.path);
    let stage = first.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);
    first
        .publish(stage, BuildActivationMode::Initialize)
        .unwrap();
    drop(first);

    let library = root
        .path
        .join("by-id")
        .join(ALPHA)
        .join("prefix/lib/libphp.a");
    fs::set_permissions(library.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&library, fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(&library).unwrap();
    std::os::unix::fs::symlink(root.path.join(".publication.lock"), &library).unwrap();

    let error = acquire(&root.path, read_build_id).unwrap_err();

    assert!(
        matches!(
            error,
            BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn current_pointer_replacement_during_validation_is_refused() {
    let root = Scratch::new("current-pointer-replacement");
    let mut initial = publisher(&root.path);
    let stage = initial.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);
    initial
        .publish(stage, BuildActivationMode::Initialize)
        .unwrap();
    drop(initial);

    let current = root.path.join("current");
    let replace_current = current.clone();
    let validator = move |path: &Path| {
        let target = fs::read_link(&replace_current)?;
        fs::remove_file(&replace_current)?;
        std::os::unix::fs::symlink(target, &replace_current)?;

        read_build_id(path)
    };
    let error = acquire(&root.path, validator).unwrap_err();

    assert!(matches!(
        error,
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
}

#[test]
fn current_generation_directory_replacement_during_validation_is_refused() {
    let root = Scratch::new("current-generation-replacement");
    let mut initial = publisher(&root.path);
    let stage = initial.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);
    initial
        .publish(stage, BuildActivationMode::Initialize)
        .unwrap();
    drop(initial);

    let generations = root.path.join("by-id");
    let generation = generations.join(ALPHA);
    let displaced = generations.join("displaced-generation");
    let replacement = generations.join("replacement-generation");
    write_generation(&replacement, ALPHA);
    make_tree_read_only(&replacement).unwrap();

    let replace_generation = generation.clone();
    let move_original_to = displaced.clone();
    let move_replacement_from = replacement.clone();
    let validator = move |path: &Path| {
        rename_build(&replace_generation, &move_original_to)?;
        rename_build(&move_replacement_from, &replace_generation)?;

        read_build_id(path)
    };
    let error = acquire(&root.path, validator).unwrap_err();

    assert!(
        matches!(
            error,
            BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn runtime_tree_beyond_depth_limit_is_refused() {
    let root = Scratch::new("tree-depth-limit");
    let mut publisher = publisher(&root.path);
    let stage = publisher.create_stage().unwrap();
    let mut directory = stage.path().to_path_buf();

    fs::write(stage.path().join("identity"), ALPHA).unwrap();

    for _ in 0..129 {
        directory.push("n");
        fs::create_dir(&directory).unwrap();
    }

    assert!(matches!(
        publisher
            .publish(stage, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path.join("current").exists());
}

#[test]
fn runtime_tree_beyond_entry_limit_is_refused() {
    let root = Scratch::new("tree-entry-limit");
    let mut publisher = publisher(&root.path);
    let stage = publisher.create_stage().unwrap();
    let directory = stage.path().join("wide");

    fs::write(stage.path().join("identity"), ALPHA).unwrap();
    fs::create_dir(&directory).unwrap();

    for index in 0..16_384 {
        File::create(directory.join(index.to_string())).unwrap();
    }

    assert!(matches!(
        publisher
            .publish(stage, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path.join("current").exists());
}

#[test]
fn publication_freezes_and_revalidates_complete_generation() {
    let root = Scratch::new("freeze-revalidate");
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let mut publisher = acquire(&root.path, move |path: &Path| {
        let call = observed.fetch_add(1, Ordering::SeqCst) + 1;
        let identity = fs::read_to_string(path.join("identity"))?;
        let manifest = fs::read_to_string(path.join("ripht-licenses.json"))?;
        let notice = fs::read_to_string(path.join("notices/php_LICENSE.txt"))?;

        if manifest != "canonical-license-manifest\n" || notice != "canonical notice\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "runtime license bundle changed",
            ));
        }

        if call == 3 {
            for entry in [
                path.to_path_buf(),
                path.join("identity"),
                path.join("ripht-licenses.json"),
                path.join("notices"),
                path.join("notices/php_LICENSE.txt"),
            ] {
                if fs::metadata(entry)?.permissions().mode() & 0o222 != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "published generation remains writable",
                    ));
                }
            }
        }

        BuildId::parse(identity.trim().to_owned())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    })
    .unwrap();
    let stage = publisher.create_stage().unwrap();

    write_generation(stage.path(), ALPHA);
    fs::create_dir(stage.path().join("notices")).unwrap();
    fs::write(
        stage.path().join("ripht-licenses.json"),
        "canonical-license-manifest\n",
    )
    .unwrap();
    fs::write(
        stage.path().join("notices/php_LICENSE.txt"),
        "canonical notice\n",
    )
    .unwrap();

    publisher
        .publish(stage, BuildActivationMode::Initialize)
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn replaced_lock_and_intent_paths_are_refused() {
    let lock_root = Scratch::new("replaced-lock");
    drop(publisher(&lock_root.path));
    let lock = lock_root.path.join(".publication.lock");
    let outside = lock_root.path.join("outside-lock");
    fs::write(&outside, b"outside").unwrap();
    fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink(&outside, &lock).unwrap();

    assert!(matches!(
        acquire(&lock_root.path, read_build_id).unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));

    let hard_link_root = Scratch::new("hard-linked-lock");
    drop(publisher(&hard_link_root.path));
    let hard_link_lock = hard_link_root.path.join(".publication.lock");
    let hard_link_outside = hard_link_root.path.join("outside-lock");
    fs::write(&hard_link_outside, b"outside").unwrap();
    fs::remove_file(&hard_link_lock).unwrap();
    fs::hard_link(&hard_link_outside, &hard_link_lock).unwrap();

    assert!(matches!(
        acquire(&hard_link_root.path, read_build_id).unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));

    let intent_root = Scratch::new("replaced-intent");
    drop(publisher(&intent_root.path));
    let transaction = intent_root.path.join("transactions/.txn-replaced");
    fs::create_dir(&transaction).unwrap();
    let outside_intent = intent_root.path.join("outside-intent.json");
    fs::write(
        &outside_intent,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 3,
            "build_id": ALPHA,
            "previous": null,
            "replace_current": false,
            "activate": true,
        }))
        .unwrap(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside_intent, transaction.join("intent.json")).unwrap();
    write_generation(&transaction.join("stage"), ALPHA);

    assert!(matches!(
        acquire(&intent_root.path, read_build_id).unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::TransactionRetained { .. })
    ));
    assert!(!intent_root.path.join("current").exists());
}

#[test]
fn active_lock_and_intent_replacement_is_refused() {
    let lock_root = Scratch::new("active-lock-replacement");
    let lock_path = lock_root.path.join(".publication.lock");
    let outside_lock = lock_root.path.join("outside-lock");
    fs::write(&outside_lock, b"outside").unwrap();
    let replace_lock = lock_path.clone();
    let lock_target = outside_lock.clone();
    let mut lock_publisher = acquire(&lock_root.path, move |path: &Path| {
        fs::remove_file(&replace_lock)?;
        std::os::unix::fs::symlink(&lock_target, &replace_lock)?;

        read_build_id(path)
    })
    .unwrap();
    let stage = lock_publisher.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);

    assert!(matches!(
        lock_publisher
            .publish(stage, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
    assert!(!lock_root.path.join("current").exists());

    let intent_root = Scratch::new("active-intent-replacement");
    let outside_intent = intent_root.path.join("outside-intent.json");
    fs::write(&outside_intent, b"outside").unwrap();
    let intent_store = intent_root.path.clone();
    let intent_target = outside_intent.clone();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let mut intent_publisher = acquire(&intent_root.path, move |path: &Path| {
        let call = observed.fetch_add(1, Ordering::SeqCst) + 1;

        if call == 3 {
            let transaction = fs::read_dir(intent_store.join("transactions"))?
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "transaction"))??
                .path();
            let intent = transaction.join("intent.json");
            fs::remove_file(&intent)?;
            fs::hard_link(&intent_target, &intent)?;
        }

        read_build_id(path)
    })
    .unwrap();
    let stage = intent_publisher.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);

    assert!(matches!(
        intent_publisher
            .publish(stage, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(!intent_root.path.join("current").exists());
}

#[test]
fn oversized_publication_intent_is_refused_without_activation() {
    let root = Scratch::new("oversized-intent");
    let store = root.path.clone();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let mut publisher = acquire(&root.path, move |path: &Path| {
        let call = observed.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 3 {
            let transaction = fs::read_dir(store.join("transactions"))?
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "transaction"))??
                .path();
            fs::write(transaction.join("intent.json"), vec![b'x'; 65 * 1024])?;
        }
        read_build_id(path)
    })
    .unwrap();
    let stage = publisher.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);

    assert!(matches!(
        publisher
            .publish(stage, BuildActivationMode::Initialize)
            .unwrap_err(),
        BuildPublicationError::Store(BuildPublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path.join("current").exists());
}

#[test]
fn orphan_stage_is_removed_and_never_activated() {
    let root = Scratch::new("orphan-stage");
    drop(publisher(&root.path));
    let orphan = root.path.join("staging/.stage-abandoned");
    write_generation(&orphan, ALPHA);

    let mut recovered = publisher(&root.path);

    assert!(!orphan.exists());
    assert_eq!(recovered.current_generation().unwrap(), None);
    assert!(!root.path.join("by-id").join(ALPHA).exists());
}
