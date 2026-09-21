#![cfg(unix)]

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ripht_build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeActivationMode,
    RuntimeBuildLock, RuntimeGenerationId, RuntimeGenerationPublisher, RuntimeGenerationStore,
    RuntimePublicationDisposition, RuntimePublicationError, RuntimePublicationInputsError,
    RuntimePublicationStoreError, RuntimeRecipe, validate_runtime_publication_inputs,
};
use ripht_runtime_manifest::{
    BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests, RuntimeArtifacts,
    RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfileMetadata, RuntimeProvenance,
    RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};

const ALPHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BETA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

static TEST_DIRECTORY_COUNTER: AtomicU64 = AtomicU64::new(0);

type TestPublisher = RuntimeGenerationPublisher<fn(&Path) -> io::Result<RuntimeGenerationId>>;

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let sequence = TEST_DIRECTORY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ripht-runtime-publication-{label}-{}-{sequence}",
            std::process::id(),
        ));

        fs::create_dir(&path).unwrap();

        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = make_tree_writable(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(path, permissions)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_writable(&entry?.path())?;
        }
    }

    Ok(())
}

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

fn publisher(root: &Path) -> TestPublisher {
    let validator: fn(&Path) -> io::Result<RuntimeGenerationId> = validate_generation;

    RuntimeGenerationStore::open(root)
        .unwrap()
        .try_publisher(validator)
        .unwrap()
}

fn validate_generation(path: &Path) -> io::Result<RuntimeGenerationId> {
    let identity = fs::read_to_string(path.join("identity"))?;

    RuntimeGenerationId::parse(identity.trim().to_owned())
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
            "schema_version": 1,
            "generation": generation,
            "previous": previous,
            "replace_current": replace_current,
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
    let root = TestDirectory::new("clean");
    let mut publisher = publisher(root.path());
    let stage = publisher.create_stage().unwrap();

    write_generation(stage.path(), ALPHA);

    let outcome = publisher
        .publish(stage, RuntimeActivationMode::Initialize)
        .unwrap();

    assert_eq!(outcome.generation.as_str(), ALPHA);
    assert_eq!(outcome.previous, None);
    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(
        current_target(root.path()),
        PathBuf::from("generations").join(ALPHA),
    );
    assert!(root.path().join("generations").join(ALPHA).is_dir());
    assert_eq!(publisher.current().unwrap().unwrap().as_str(), ALPHA);
}

#[test]
fn reuse_is_idempotent_and_replacement_requires_explicit_authority() {
    let root = TestDirectory::new("reuse");
    let mut publisher = publisher(root.path());
    let first = publisher.create_stage().unwrap();

    write_generation(first.path(), ALPHA);
    publisher
        .publish(first, RuntimeActivationMode::Initialize)
        .unwrap();

    let duplicate = publisher.create_stage().unwrap();
    write_generation(duplicate.path(), ALPHA);
    let reused = publisher
        .publish(duplicate, RuntimeActivationMode::Initialize)
        .unwrap();
    assert_eq!(reused.disposition, RuntimePublicationDisposition::Reused);

    let refused = publisher.create_stage().unwrap();
    write_generation(refused.path(), BETA);
    assert!(matches!(
        publisher
            .publish(refused, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(
            RuntimePublicationStoreError::CurrentGenerationExists { .. }
        )
    ));

    let replacement = publisher.create_stage().unwrap();
    write_generation(replacement.path(), BETA);
    let published = publisher
        .publish(replacement, RuntimeActivationMode::ReplaceCurrent)
        .unwrap();

    assert_eq!(published.generation.as_str(), BETA);
    assert_eq!(published.previous.unwrap().as_str(), ALPHA);
    assert!(root.path().join("generations").join(ALPHA).is_dir());
    assert_eq!(
        current_target(root.path()),
        PathBuf::from("generations").join(BETA),
    );
}

#[test]
fn competing_publisher_is_refused() {
    let root = TestDirectory::new("lock");
    let _first = publisher(root.path());
    let validator: fn(&Path) -> io::Result<RuntimeGenerationId> = validate_generation;
    let error = RuntimeGenerationStore::open(root.path())
        .unwrap()
        .try_publisher(validator)
        .unwrap_err();

    assert!(matches!(
        error,
        RuntimePublicationError::Store(RuntimePublicationStoreError::PublisherBusy { .. })
    ));
}

#[test]
fn stage_drop_does_not_delete_a_replacement_directory() {
    let root = TestDirectory::new("stage-drop-replacement");
    let publisher = publisher(root.path());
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
    let root = TestDirectory::new("stage-owner");
    let first = publisher(root.path());
    let stage = first.create_stage().unwrap();
    let stage_path = stage.path().to_path_buf();

    write_generation(stage.path(), ALPHA);
    drop(first);

    let mut second = publisher(root.path());
    write_generation(&stage_path, ALPHA);

    assert!(matches!(
        second
            .publish(stage, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path().join("current").exists());
}

#[test]
fn invalid_or_symlinked_staging_never_reaches_a_generation() {
    let root = TestDirectory::new("invalid-stage");
    let mut publisher = publisher(root.path());
    let invalid = publisher.create_stage().unwrap();

    fs::write(invalid.path().join("identity"), "invalid").unwrap();
    assert!(matches!(
        publisher
            .publish(invalid, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Validation { .. }
    ));

    let outside = root.path().join("outside");
    fs::write(&outside, ALPHA).unwrap();
    let symlinked = publisher.create_stage().unwrap();
    std::os::unix::fs::symlink(&outside, symlinked.path().join("identity")).unwrap();
    assert!(matches!(
        publisher
            .publish(symlinked, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));

    let hard_linked = publisher.create_stage().unwrap();
    fs::hard_link(&outside, hard_linked.path().join("identity")).unwrap();
    assert!(matches!(
        publisher
            .publish(hard_linked, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));

    assert!(!root.path().join("current").exists());
    assert!(
        fs::read_dir(root.path().join("generations"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn recovery_publishes_a_valid_transaction_stage() {
    let root = TestDirectory::new("recover-stage");
    drop(publisher(root.path()));
    let transaction = root.path().join("transactions/.txn-interrupted");

    write_intent(&transaction, ALPHA, None, false);
    write_generation(&transaction.join("stage"), ALPHA);

    let mut recovered = publisher(root.path());

    assert_eq!(recovered.current().unwrap().unwrap().as_str(), ALPHA);
    assert!(!transaction.exists());
    assert!(root.path().join("generations").join(ALPHA).is_dir());
}

#[test]
fn recovery_activates_a_generation_renamed_before_interruption() {
    let root = TestDirectory::new("recover-generation");
    drop(publisher(root.path()));
    let transaction = root.path().join("transactions/.txn-interrupted");

    write_intent(&transaction, ALPHA, None, false);
    write_generation(&root.path().join("generations").join(ALPHA), ALPHA);

    let mut recovered = publisher(root.path());

    assert_eq!(recovered.current().unwrap().unwrap().as_str(), ALPHA);
    assert!(!transaction.exists());
}

#[test]
fn recovery_completes_an_authorized_current_switch() {
    let root = TestDirectory::new("recover-switch");
    let mut first_publisher = publisher(root.path());
    let first = first_publisher.create_stage().unwrap();
    write_generation(first.path(), ALPHA);
    first_publisher
        .publish(first, RuntimeActivationMode::Initialize)
        .unwrap();
    drop(first_publisher);

    let transaction = root.path().join("transactions/.txn-interrupted");
    write_intent(&transaction, BETA, Some(ALPHA), true);
    write_generation(&root.path().join("generations").join(BETA), BETA);

    let mut recovered = publisher(root.path());

    assert_eq!(recovered.current().unwrap().unwrap().as_str(), BETA);
    assert!(!transaction.exists());
}

#[test]
fn tampered_recovery_transaction_is_retained_without_activation() {
    let root = TestDirectory::new("recover-tamper");
    drop(publisher(root.path()));
    let transaction = root.path().join("transactions/.txn-tampered");

    write_intent(&transaction, ALPHA, None, false);
    write_generation(&transaction.join("stage"), BETA);

    let validator: fn(&Path) -> io::Result<RuntimeGenerationId> = validate_generation;
    let error = RuntimeGenerationStore::open(root.path())
        .unwrap()
        .try_publisher(validator)
        .unwrap_err();

    assert!(matches!(
        error,
        RuntimePublicationError::Store(RuntimePublicationStoreError::TransactionRetained { .. })
    ));
    assert!(transaction.is_dir());
    assert!(!root.path().join("current").exists());
}

#[test]
fn symlinked_store_and_managed_paths_are_refused() {
    let parent = TestDirectory::new("symlink-paths");
    let target = parent.path().join("target");
    let linked = parent.path().join("linked");

    fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &linked).unwrap();
    assert!(matches!(
        RuntimeGenerationStore::open(&linked).unwrap_err(),
        RuntimePublicationStoreError::UnsafePath { .. }
    ));

    let root = parent.path().join("store");
    let store = RuntimeGenerationStore::open(&root).unwrap();
    fs::create_dir(root.join("outside-generations")).unwrap();
    std::os::unix::fs::symlink(root.join("outside-generations"), root.join("generations")).unwrap();
    let validator: fn(&Path) -> io::Result<RuntimeGenerationId> = validate_generation;
    assert!(matches!(
        store.try_publisher(validator).unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
}

#[test]
fn current_pointer_cannot_escape_the_generation_store() {
    let root = TestDirectory::new("current-escape");
    drop(publisher(root.path()));
    std::os::unix::fs::symlink(root.path(), root.path().join("current")).unwrap();
    let validator: fn(&Path) -> io::Result<RuntimeGenerationId> = validate_generation;

    let error = RuntimeGenerationStore::open(root.path())
        .unwrap()
        .try_publisher(validator)
        .unwrap_err();

    assert!(
        matches!(
            error,
            RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn current_generation_cannot_gain_a_symlink_after_publication() {
    let root = TestDirectory::new("current-symlink");
    let mut first = publisher(root.path());
    let stage = first.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);
    first
        .publish(stage, RuntimeActivationMode::Initialize)
        .unwrap();
    drop(first);

    let library = root
        .path()
        .join("generations")
        .join(ALPHA)
        .join("prefix/lib/libphp.a");
    fs::set_permissions(library.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&library, fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(&library).unwrap();
    std::os::unix::fs::symlink(root.path().join(".publication.lock"), &library).unwrap();
    let validator: fn(&Path) -> io::Result<RuntimeGenerationId> = validate_generation;

    let error = RuntimeGenerationStore::open(root.path())
        .unwrap()
        .try_publisher(validator)
        .unwrap_err();

    assert!(
        matches!(
            error,
            RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn current_pointer_replacement_during_validation_is_refused() {
    let root = TestDirectory::new("current-pointer-replacement");
    let mut initial = publisher(root.path());
    let stage = initial.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);
    initial
        .publish(stage, RuntimeActivationMode::Initialize)
        .unwrap();
    drop(initial);

    let current = root.path().join("current");
    let replace_current = current.clone();
    let validator = move |path: &Path| {
        let target = fs::read_link(&replace_current)?;
        fs::remove_file(&replace_current)?;
        std::os::unix::fs::symlink(target, &replace_current)?;

        validate_generation(path)
    };
    let error = RuntimeGenerationStore::open(root.path())
        .unwrap()
        .try_publisher(validator)
        .unwrap_err();

    assert!(matches!(
        error,
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
}

#[test]
fn current_generation_directory_replacement_during_validation_is_refused() {
    let root = TestDirectory::new("current-generation-replacement");
    let mut initial = publisher(root.path());
    let stage = initial.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);
    initial
        .publish(stage, RuntimeActivationMode::Initialize)
        .unwrap();
    drop(initial);

    let generations = root.path().join("generations");
    let generation = generations.join(ALPHA);
    let displaced = generations.join("displaced-generation");
    let replacement = generations.join("replacement-generation");
    write_generation(&replacement, ALPHA);
    make_tree_read_only(&replacement).unwrap();

    let replace_generation = generation.clone();
    let move_original_to = displaced.clone();
    let move_replacement_from = replacement.clone();
    let validator = move |path: &Path| {
        fs::rename(&replace_generation, &move_original_to)?;
        fs::rename(&move_replacement_from, &replace_generation)?;

        validate_generation(path)
    };
    let error = RuntimeGenerationStore::open(root.path())
        .unwrap()
        .try_publisher(validator)
        .unwrap_err();

    assert!(
        matches!(
            error,
            RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn runtime_tree_beyond_depth_limit_is_refused() {
    let root = TestDirectory::new("tree-depth-limit");
    let mut publisher = publisher(root.path());
    let stage = publisher.create_stage().unwrap();
    let mut directory = stage.path().to_path_buf();

    fs::write(stage.path().join("identity"), ALPHA).unwrap();

    for _ in 0..129 {
        directory.push("n");
        fs::create_dir(&directory).unwrap();
    }

    assert!(matches!(
        publisher
            .publish(stage, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path().join("current").exists());
}

#[test]
fn runtime_tree_beyond_entry_limit_is_refused() {
    let root = TestDirectory::new("tree-entry-limit");
    let mut publisher = publisher(root.path());
    let stage = publisher.create_stage().unwrap();
    let directory = stage.path().join("wide");

    fs::write(stage.path().join("identity"), ALPHA).unwrap();
    fs::create_dir(&directory).unwrap();

    for index in 0..16_384 {
        File::create(directory.join(index.to_string())).unwrap();
    }

    assert!(matches!(
        publisher
            .publish(stage, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path().join("current").exists());
}

#[test]
fn publication_freezes_and_revalidates_complete_generation() {
    let root = TestDirectory::new("freeze-revalidate");
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let store = RuntimeGenerationStore::open(root.path()).unwrap();
    let mut publisher = store
        .try_publisher(move |path: &Path| {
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

            RuntimeGenerationId::parse(identity.trim().to_owned())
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
        .publish(stage, RuntimeActivationMode::Initialize)
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn replaced_lock_and_intent_paths_are_refused() {
    let lock_root = TestDirectory::new("replaced-lock");
    drop(publisher(lock_root.path()));
    let lock = lock_root.path().join(".publication.lock");
    let outside = lock_root.path().join("outside-lock");
    fs::write(&outside, b"outside").unwrap();
    fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink(&outside, &lock).unwrap();
    let validator: fn(&Path) -> io::Result<RuntimeGenerationId> = validate_generation;

    assert!(matches!(
        RuntimeGenerationStore::open(lock_root.path())
            .unwrap()
            .try_publisher(validator)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));

    let hard_link_root = TestDirectory::new("hard-linked-lock");
    drop(publisher(hard_link_root.path()));
    let hard_link_lock = hard_link_root.path().join(".publication.lock");
    let hard_link_outside = hard_link_root.path().join("outside-lock");
    fs::write(&hard_link_outside, b"outside").unwrap();
    fs::remove_file(&hard_link_lock).unwrap();
    fs::hard_link(&hard_link_outside, &hard_link_lock).unwrap();

    assert!(matches!(
        RuntimeGenerationStore::open(hard_link_root.path())
            .unwrap()
            .try_publisher(validator)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));

    let intent_root = TestDirectory::new("replaced-intent");
    drop(publisher(intent_root.path()));
    let transaction = intent_root.path().join("transactions/.txn-replaced");
    fs::create_dir(&transaction).unwrap();
    let outside_intent = intent_root.path().join("outside-intent.json");
    fs::write(
        &outside_intent,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "generation": ALPHA,
            "previous": null,
            "replace_current": false,
        }))
        .unwrap(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside_intent, transaction.join("intent.json")).unwrap();
    write_generation(&transaction.join("stage"), ALPHA);

    assert!(matches!(
        RuntimeGenerationStore::open(intent_root.path())
            .unwrap()
            .try_publisher(validator)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::TransactionRetained { .. })
    ));
    assert!(!intent_root.path().join("current").exists());
}

#[test]
fn active_lock_and_intent_replacement_is_refused() {
    let lock_root = TestDirectory::new("active-lock-replacement");
    let lock_path = lock_root.path().join(".publication.lock");
    let outside_lock = lock_root.path().join("outside-lock");
    fs::write(&outside_lock, b"outside").unwrap();
    let replace_lock = lock_path.clone();
    let lock_target = outside_lock.clone();
    let mut lock_publisher = RuntimeGenerationStore::open(lock_root.path())
        .unwrap()
        .try_publisher(move |path: &Path| {
            fs::remove_file(&replace_lock)?;
            std::os::unix::fs::symlink(&lock_target, &replace_lock)?;

            validate_generation(path)
        })
        .unwrap();
    let stage = lock_publisher.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);

    assert!(matches!(
        lock_publisher
            .publish(stage, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
    assert!(!lock_root.path().join("current").exists());

    let intent_root = TestDirectory::new("active-intent-replacement");
    let outside_intent = intent_root.path().join("outside-intent.json");
    fs::write(&outside_intent, b"outside").unwrap();
    let intent_store = intent_root.path().to_path_buf();
    let intent_target = outside_intent.clone();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let mut intent_publisher = RuntimeGenerationStore::open(intent_root.path())
        .unwrap()
        .try_publisher(move |path: &Path| {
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

            validate_generation(path)
        })
        .unwrap();
    let stage = intent_publisher.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);

    assert!(matches!(
        intent_publisher
            .publish(stage, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(!intent_root.path().join("current").exists());
}

#[test]
fn oversized_publication_intent_is_refused_without_activation() {
    let root = TestDirectory::new("oversized-intent");
    let store = root.path().to_path_buf();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let mut publisher = RuntimeGenerationStore::open(root.path())
        .unwrap()
        .try_publisher(move |path: &Path| {
            let call = observed.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 3 {
                let transaction = fs::read_dir(store.join("transactions"))?
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "transaction"))??
                    .path();
                fs::write(transaction.join("intent.json"), vec![b'x'; 65 * 1024])?;
            }
            validate_generation(path)
        })
        .unwrap();
    let stage = publisher.create_stage().unwrap();
    write_generation(stage.path(), ALPHA);

    assert!(matches!(
        publisher
            .publish(stage, RuntimeActivationMode::Initialize)
            .unwrap_err(),
        RuntimePublicationError::Store(RuntimePublicationStoreError::UnsafePath { .. })
    ));
    assert!(!root.path().join("current").exists());
}

#[test]
fn orphan_stage_is_removed_and_never_activated() {
    let root = TestDirectory::new("orphan-stage");
    drop(publisher(root.path()));
    let orphan = root.path().join("staging/.stage-abandoned");
    write_generation(&orphan, ALPHA);

    let mut recovered = publisher(root.path());

    assert!(!orphan.exists());
    assert_eq!(recovered.current().unwrap(), None);
    assert!(!root.path().join("generations").join(ALPHA).exists());
}

fn recipe() -> RuntimeRecipe {
    RuntimeRecipe::builder(
        "8.5.10",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .build()
    .unwrap()
}

fn provider(digest: char) -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        "3.0.0-alpha.1+ripht.1",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        digest.to_string().repeat(64),
    )
    .unwrap()
}

fn artifact(name: &str, digest: char) -> ResolvedArtifact {
    ResolvedArtifact::new(
        name,
        ResolvedArtifactKind::Source,
        format!("https://example.com/{name}.tar.gz"),
        digest.to_string().repeat(64),
    )
    .unwrap()
}

fn profile() -> RuntimeProfileMetadata {
    RuntimeProfileMetadata::new(
        "sha256:runtime",
        "4".repeat(64),
        "8.5.10",
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        BuiltExtensions::default(),
        RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        RuntimeArtifactDigests::new("5".repeat(64), "6".repeat(64)).unwrap(),
        RuntimeProvenance::new("static-php-cli")
            .unwrap()
            .with_provider_version("3.0.0-alpha.1+ripht.1")
            .unwrap(),
    )
    .unwrap()
}

fn license_entry(name: &str, digest: char) -> RuntimeLicenseEntry {
    RuntimeLicenseEntry::new(
        name,
        "MIT",
        format!("{name}_LICENSE.txt"),
        digest.to_string().repeat(64),
    )
    .unwrap()
}

#[test]
fn publication_inputs_require_exact_provider_and_artifact_identity() {
    let recipe = recipe();
    let build_lock = RuntimeBuildLock::new(
        &recipe,
        provider('1'),
        vec![artifact("php", '2'), artifact("zlib", '3')],
    )
    .unwrap();
    let valid = RuntimeLicenseManifest::new(
        &profile(),
        provider('1'),
        vec![license_entry("php", '7'), license_entry("zlib", '8')],
    )
    .unwrap();

    validate_runtime_publication_inputs(&build_lock, &valid).unwrap();

    let missing =
        RuntimeLicenseManifest::new(&profile(), provider('1'), vec![license_entry("php", '7')])
            .unwrap();
    assert!(matches!(
        validate_runtime_publication_inputs(&build_lock, &missing).unwrap_err(),
        RuntimePublicationInputsError::MissingLicenseArtifact { artifact }
            if artifact == "zlib"
    ));

    let extra = RuntimeLicenseManifest::new(
        &profile(),
        provider('1'),
        vec![
            license_entry("curl", '9'),
            license_entry("php", '7'),
            license_entry("zlib", '8'),
        ],
    )
    .unwrap();
    assert!(matches!(
        validate_runtime_publication_inputs(&build_lock, &extra).unwrap_err(),
        RuntimePublicationInputsError::UnexpectedLicenseArtifact { artifact }
            if artifact == "curl"
    ));

    let foreign_provider = RuntimeLicenseManifest::new(
        &profile(),
        provider('f'),
        vec![license_entry("php", '7'), license_entry("zlib", '8')],
    )
    .unwrap();
    assert!(matches!(
        validate_runtime_publication_inputs(&build_lock, &foreign_provider).unwrap_err(),
        RuntimePublicationInputsError::ProviderMismatch
    ));
}
