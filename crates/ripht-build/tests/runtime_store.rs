#![cfg(unix)]

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use ripht_build::{
    BuildEntry, BuildId, BuildName, BuildPublicationStore, BuildSelection, BuildSelector,
    BuildSelectorError, BuildState, BuildStore, BuildStoreError, BuildVerification, CurrentBuild,
    RuntimeActivationMode, RuntimeGcKeepReason, RuntimeGcLeftoverOutcome, RuntimeGcOptions,
    RuntimePublicationDisposition, RuntimePublicationStoreError, RuntimeSelectDisposition,
    RuntimeVerification, TreeIdentityError, UnsupportedKind,
};
use sha2::{Digest, Sha256};

mod support;

use support::{TestDirectory, make_tree_writable};

type Validator = fn(&Path) -> io::Result<()>;
type Store = BuildStore<Validator>;
type StoreError = BuildStoreError<io::Error>;

fn make_tree_read_only(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_read_only(&entry?.path())?;
        }
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() & !0o222);
    fs::set_permissions(path, permissions)
}

/// The structural check a runtime consumer would supply: a PHP archive and a worker.
fn validate_runtime(path: &Path) -> io::Result<()> {
    match fs::metadata(path.join("prefix/lib/libphp.a")) {
        Ok(metadata) if metadata.len() > 0 => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "libphp.a is missing or empty",
            ));
        }
    }

    fs::metadata(path.join("worker"))
        .map(|_| ())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "worker is missing"))
}

fn store(root: &Path) -> Store {
    let validator: Validator = validate_runtime;

    BuildStore::open(root, validator).unwrap()
}

/// Writes a runtime tree whose content, and so digest, depends on `label`.
fn write_runtime(path: &Path, label: &str) {
    fs::create_dir_all(path.join("prefix/lib")).unwrap();
    fs::write(path.join("prefix/lib/libphp.a"), label).unwrap();
    fs::write(path.join("worker"), format!("worker-{label}")).unwrap();
    fs::set_permissions(path.join("worker"), fs::Permissions::from_mode(0o755)).unwrap();
}

fn source(parent: &TestDirectory, label: &str) -> PathBuf {
    let path = parent.path().join(format!("source-{label}"));

    write_runtime(&path, label);

    path
}

fn selector(generation: &BuildId) -> BuildSelector {
    BuildSelector::from(generation)
}

fn id(text: &str) -> BuildId {
    BuildId::parse(text.to_owned()).unwrap()
}

fn install_current(store: &Store, source: &Path) -> BuildId {
    store
        .install(source, Some(RuntimeActivationMode::ReplaceCurrent))
        .unwrap()
        .build_id
}

fn install_unselected(store: &Store, source: &Path) -> BuildId {
    store.install(source, None).unwrap().build_id
}

#[test]
fn competing_named_installs_publish_only_the_winning_build() {
    let fixture = TestDirectory::new("named-install");
    let root = fixture.path().join("builds");
    let one = source(&fixture, "cedar");
    let two = source(&fixture, "pine");
    let store = store(&root);
    let other = self::store(&root);
    let name = BuildName::parse("custom").unwrap();
    let other_name = name.clone();
    let barrier = std::sync::Barrier::new(2);
    let outcomes = thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            store.install_named(&one, &name)
        });
        let second = scope.spawn(|| {
            barrier.wait();
            other.install_named(&two, &other_name)
        });
        [first.join().unwrap(), second.join().unwrap()]
    });
    let installed = outcomes
        .iter()
        .find_map(|result| result.as_ref().ok())
        .unwrap();
    assert!(
        outcomes.iter().any(
            |result| matches!(result, Err(StoreError::BuildNameTaken { name: found }) if found == &name)
        ),
        "{outcomes:?}"
    );
    assert_eq!(
        store.named_builds().unwrap().get(&name),
        Some(&installed.build_id)
    );
    assert_eq!(
        store
            .list(RuntimeVerification::Structural)
            .unwrap()
            .builds
            .len(),
        1
    );
    assert!(store.default_build().unwrap().is_none());
}

#[test]
fn collection_preserves_the_generations_recorded_in_names_and_selection() {
    let fixture = TestDirectory::new("named-build-gc");
    let store = store(&fixture.path().join("builds"));
    let named = install_unselected(&store, &source(&fixture, "named"));
    let selected = install_unselected(&store, &source(&fixture, "selected"));
    let unused = install_unselected(&store, &source(&fixture, "unused"));
    fs::write(
        store.root().join("names.toml"),
        format!("development = \"{named}\"\n"),
    )
    .unwrap();
    fs::write(
        store.root().join("selection.toml"),
        format!("name = \"stable\"\ngeneration = \"{selected}\"\n"),
    )
    .unwrap();

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert_eq!(report.retired, [unused]);
    assert!(
        store
            .root()
            .join("generations")
            .join(named.as_str())
            .is_dir()
    );
    assert!(
        store
            .root()
            .join("generations")
            .join(selected.as_str())
            .is_dir()
    );
}

#[test]
fn a_php_branch_resolves_by_release_and_refuses_a_stale_probe() {
    let fixture = TestDirectory::new("branch-builds");
    let store = store(&fixture.path().join("builds"));
    let install_php = |version: &str| {
        let tree = source(&fixture, version);
        let headers = tree.join("prefix/include/php");
        for header in ripht_runtime_manifest::REQUIRED_PHP_HEADERS {
            let path = headers.join(header);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"fixture").unwrap();
        }
        fs::write(
            headers.join("main/php_version.h"),
            format!("#define PHP_VERSION \"{version}\"\n"),
        )
        .unwrap();
        install_unselected(&store, &tree)
    };
    let older = install_php("8.5.9");
    let newer = install_php("8.5.14");
    let latest = install_php("8.5.15");
    let older_name = BuildName::parse("8.5.9").unwrap();
    let newer_name = BuildName::parse("8.5.14").unwrap();
    let latest_name = BuildName::parse("8.5.15").unwrap();
    let branch = BuildName::parse("8.5").unwrap();
    assert!(matches!(
        store.name_build(&newer_name, &older),
        Err(StoreError::BuildNameVersionMismatch { name, .. }) if name == newer_name
    ));
    store.name_build(&older_name, &older).unwrap();
    store.name_build(&newer_name, &newer).unwrap();
    assert!(matches!(
        store.name_build(&branch, &older),
        Err(StoreError::BuildNameReserved { name }) if name == branch
    ));

    let probe = store.acquire_named(&branch).unwrap();
    assert_eq!(probe.build_id(), &newer);
    store.name_build(&latest_name, &latest).unwrap();

    assert!(matches!(
        store.select_named(&branch, probe.build_id()),
        Err(StoreError::BuildChanged { name }) if name == branch
    ));
    assert_eq!(store.default_build().unwrap(), None);

    let probe = store.acquire_named(&branch).unwrap();
    assert_eq!(probe.build_id(), &latest);
    assert!(
        store
            .select_named_if_unset(&branch, probe.build_id())
            .unwrap()
    );
    assert!(!store.select_named_if_unset(&older_name, &older).unwrap());
    assert_eq!(
        store.default_build().unwrap(),
        Some(BuildSelection {
            name: latest_name,
            build_id: latest,
        })
    );
}

#[test]
fn replacing_a_name_moves_it_and_the_default_that_selected_it() {
    let fixture = TestDirectory::new("replaced-names");
    let store = store(&fixture.path().join("builds"));
    let older = install_unselected(&store, &source(&fixture, "older"));
    let newer = install_unselected(&store, &source(&fixture, "newer"));
    let stable = BuildName::parse("stable").unwrap();
    let spare = BuildName::parse("spare").unwrap();
    store.name_build(&stable, &older).unwrap();
    store.name_build(&spare, &older).unwrap();
    store.select_named(&stable, &older).unwrap();

    assert!(matches!(
        store.replace_name(&stable, &newer, &older),
        Err(StoreError::BuildChanged { name }) if name == stable
    ));
    let staged_names = store.root().join(".names.toml.tmp");
    fs::create_dir(&staged_names).unwrap();
    assert!(store.replace_name(&stable, &older, &newer).is_err());
    assert_eq!(store.named_builds().unwrap().get(&stable), Some(&older));
    assert_eq!(
        store.default_build().unwrap(),
        Some(BuildSelection {
            name: stable.clone(),
            build_id: newer.clone(),
        })
    );
    fs::remove_dir(&staged_names).unwrap();
    assert!(store.replace_name(&stable, &older, &newer).unwrap());
    assert!(!store.replace_name(&spare, &older, &newer).unwrap());

    assert_eq!(store.named_builds().unwrap().get(&stable), Some(&newer));
    assert_eq!(store.named_builds().unwrap().get(&spare), Some(&newer));
    let default = store.default_build().unwrap().unwrap();
    assert_eq!((default.name, default.build_id), (stable, newer));
}

#[test]
fn removing_a_name_and_collecting_respect_live_leases_and_the_default() {
    let fixture = TestDirectory::new("named-build-leases");
    let store = store(&fixture.path().join("builds"));
    let stable = install_unselected(&store, &source(&fixture, "stable"));
    let development = install_unselected(&store, &source(&fixture, "development"));
    let stable_name = BuildName::parse("stable").unwrap();
    let development_name = BuildName::parse("development").unwrap();
    store.name_build(&stable_name, &stable).unwrap();
    store.name_build(&development_name, &development).unwrap();
    store.select_named(&stable_name, &stable).unwrap();

    let lease = store.acquire_named(&development_name).unwrap();
    assert_eq!(lease.build_id(), &development);

    assert!(matches!(
        store.remove_name(&development_name),
        Err(StoreError::LeaseContended)
    ));
    assert!(matches!(
        store.remove_name(&stable_name),
        Err(StoreError::BuildIsDefault { name }) if name == stable_name
    ));
    assert!(
        store
            .gc(RuntimeGcOptions::default())
            .unwrap()
            .retired
            .is_empty()
    );

    drop(lease);
    assert_eq!(store.remove_name(&development_name).unwrap(), development);
    assert_eq!(store.named_builds().unwrap().len(), 1);

    let lease = store.acquire_build(&development).unwrap();
    assert!(
        store
            .gc(RuntimeGcOptions::default())
            .unwrap()
            .retired
            .is_empty()
    );
    drop(lease);

    assert_eq!(
        store.gc(RuntimeGcOptions::default()).unwrap().retired,
        [development]
    );
}

#[test]
fn naming_selection_and_collection_use_the_publication_lock() {
    let fixture = TestDirectory::new("named-build-publication-lock");
    let store = store(&fixture.path().join("builds"));
    let id = install_unselected(&store, &source(&fixture, "stable"));
    let name = BuildName::parse("stable").unwrap();
    let lock = File::open(store.root().join(".publication.lock")).unwrap();
    lock.try_lock().unwrap();

    let busy = |error| {
        matches!(
            error,
            StoreError::Storage(RuntimePublicationStoreError::PublisherBusy { .. })
        )
    };
    assert!(busy(store.name_build(&name, &id).unwrap_err()));
    assert!(busy(store.select_named(&name, &id).unwrap_err()));
    assert!(busy(store.remove_name(&name).unwrap_err()));
    assert!(busy(store.gc(RuntimeGcOptions::default()).unwrap_err()));

    drop(lock);
    store.name_build(&name, &id).unwrap();
    store.select_named(&name, &id).unwrap();
    let selection_file = store.root().join("selection.toml");
    let inode = fs::metadata(&selection_file).unwrap().ino();
    store.select_named(&name, &id).unwrap();
    assert_eq!(fs::metadata(selection_file).unwrap().ino(), inode);
}

#[test]
fn a_damaged_name_registry_prevents_collection() {
    let fixture = TestDirectory::new("damaged-name-registry");
    let store = store(&fixture.path().join("builds"));
    let named = install_unselected(&store, &source(&fixture, "named"));
    fs::write(store.root().join("names.toml"), "development = false").unwrap();

    let result = store.gc(RuntimeGcOptions::default());

    assert!(result.is_err());
    assert!(
        store
            .root()
            .join("generations")
            .join(named.as_str())
            .is_dir()
    );
}

/// The canonical tree digest, computed from its specification independently of the
/// implementation under test.
fn canonical_digest(root: &Path) -> String {
    let mut entries = Vec::new();

    collect_entries(root, "", &mut entries);
    entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));

    let mut hasher = Sha256::new();

    hasher.update(13_u64.to_be_bytes());
    hasher.update(b"ripht.tree.v1");

    for (path, kind, executable, content) in entries {
        hasher.update([kind]);
        hasher.update((path.len() as u64).to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update([u8::from(executable)]);
        hasher.update((content.len() as u64).to_be_bytes());
        hasher.update(&content);
    }

    format!("{:x}", hasher.finalize())
}

fn collect_entries(root: &Path, prefix: &str, out: &mut Vec<(String, u8, bool, Vec<u8>)>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let metadata = fs::symlink_metadata(entry.path()).unwrap();

        if metadata.is_dir() {
            out.push((path.clone(), b'd', false, Vec::new()));
            collect_entries(&entry.path(), &path, out);
        } else {
            let executable = metadata.permissions().mode() & 0o111 != 0;

            out.push((path, b'f', executable, fs::read(entry.path()).unwrap()));
        }
    }
}

/// A frozen `generations/<name>` directory holding a valid runtime tree.
fn fabricate(root: &Path, name: &str, label: &str) -> PathBuf {
    let path = root.join("generations").join(name);

    write_runtime(&path, label);
    make_tree_read_only(&path).unwrap();

    path
}

fn tamper(generation: &Path, relative: &str, content: &str) {
    make_tree_writable(generation).unwrap();
    fs::write(generation.join(relative), content).unwrap();
    make_tree_read_only(generation).unwrap();
}

fn write_transaction(root: &Path, name: &str, intent: serde_json::Value) -> PathBuf {
    let transaction = root.join("transactions").join(name);

    fs::create_dir_all(&transaction).unwrap();
    fs::write(
        transaction.join("intent.json"),
        serde_json::to_vec_pretty(&intent).unwrap(),
    )
    .unwrap();

    transaction
}

fn current_target(root: &Path) -> PathBuf {
    fs::read_link(root.join("current")).unwrap()
}

fn listing_ids(store: &Store) -> Vec<String> {
    store
        .list(RuntimeVerification::Structural)
        .unwrap()
        .builds
        .iter()
        .map(|entry| entry.id.as_str().to_owned())
        .collect()
}

fn directory_names(path: &Path) -> Vec<String> {
    let mut names = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();

    names.sort();

    names
}

/// Every path under `root` with its mode or link target, for before/after comparison.
fn snapshot(root: &Path) -> Vec<String> {
    let mut lines = Vec::new();

    snapshot_into(root, root, &mut lines);
    lines.sort();

    lines
}

fn snapshot_into(root: &Path, path: &Path, lines: &mut Vec<String>) {
    let metadata = fs::symlink_metadata(path).unwrap();
    let relative = path.strip_prefix(root).unwrap().display().to_string();

    if metadata.file_type().is_symlink() {
        lines.push(format!(
            "{relative} -> {}",
            fs::read_link(path).unwrap().display()
        ));
    } else {
        lines.push(format!("{relative} {:o}", metadata.permissions().mode()));
    }

    if metadata.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            snapshot_into(root, &entry.unwrap().path(), lines);
        }
    }
}

fn hold_publisher(
    root: &Path,
) -> ripht_build::BuildPublisher<impl FnMut(&Path) -> io::Result<BuildId>> {
    BuildPublicationStore::open(root)
        .unwrap()
        .try_publisher(|path: &Path| {
            BuildId::parse(canonical_digest(path))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })
        .unwrap()
}

fn retry_busy<T>(mut operation: impl FnMut() -> Result<T, StoreError>) -> Result<T, StoreError> {
    for _ in 0..5000 {
        match operation() {
            Err(BuildStoreError::Storage(RuntimePublicationStoreError::PublisherBusy {
                ..
            })) => thread::sleep(Duration::from_millis(1)),
            other => return other,
        }
    }

    panic!("the publisher lock stayed busy");
}

#[test]
fn the_store_computes_the_canonical_digest_and_uses_it_as_the_generation_id() {
    let scratch = TestDirectory::new("digest");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = source(&scratch, "one");
    let outcome = store
        .install(&first, Some(RuntimeActivationMode::Initialize))
        .unwrap();

    assert_eq!(outcome.build_id.as_str(), canonical_digest(&first));
    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(outcome.previous, None);
    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(outcome.build_id.as_str())
    );

    let executable = root
        .join("generations")
        .join(outcome.build_id.as_str())
        .join("worker");

    assert_eq!(
        fs::metadata(&executable).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(fs::read_to_string(executable).unwrap(), "worker-one");
}

#[test]
fn installing_identical_content_reuses_the_generation() {
    let scratch = TestDirectory::new("reuse");
    let store = store(&scratch.path().join("store"));
    let tree = source(&scratch, "same");
    let first = store.install(&tree, None).unwrap();
    let second = store.install(&tree, None).unwrap();
    let third = store
        .install(&tree, Some(RuntimeActivationMode::Initialize))
        .unwrap();

    assert_eq!(first.disposition, RuntimePublicationDisposition::Published);
    assert_eq!(second.disposition, RuntimePublicationDisposition::Reused);
    assert_eq!(second.build_id, first.build_id);
    assert_eq!(third.build_id, first.build_id);
    assert_eq!(listing_ids(&store), [first.build_id.as_str()]);
}

#[test]
fn initialize_refuses_a_different_current_and_replace_switches_it() {
    let scratch = TestDirectory::new("modes");
    let store = store(&scratch.path().join("store"));
    let first = install_current(&store, &source(&scratch, "first"));
    let error = store
        .install(
            &source(&scratch, "second"),
            Some(RuntimeActivationMode::Initialize),
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            BuildStoreError::Storage(RuntimePublicationStoreError::CurrentBuildExists { .. })
        ),
        "{error:?}"
    );

    let replaced = store
        .install(
            &source(&scratch, "second"),
            Some(RuntimeActivationMode::ReplaceCurrent),
        )
        .unwrap();

    assert_eq!(replaced.previous, Some(first));
}

#[test]
fn install_without_activation_leaves_current_alone_until_select() {
    let scratch = TestDirectory::new("install-then-select");
    let root = scratch.path().join("store");
    let store = store(&root);
    let installed = install_unselected(&store, &source(&scratch, "later"));

    assert!(!root.join("current").exists());

    let listing = store.list(RuntimeVerification::Structural).unwrap();

    assert_eq!(listing.current, CurrentBuild::Absent);
    assert_eq!(listing.builds.len(), 1);
    assert!(!listing.builds[0].selected);
    assert_eq!(listing.builds[0].state, BuildState::Ready);

    let prefix = BuildSelector::parse(&installed.as_str()[..12]).unwrap();
    let outcome = store.select(&prefix).unwrap();

    assert_eq!(outcome.build_id, installed);
    assert_eq!(outcome.previous, CurrentBuild::Absent);
    assert_eq!(outcome.disposition, RuntimeSelectDisposition::Switched);
    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(installed.as_str())
    );
    assert_eq!(
        store.select(&selector(&installed)).unwrap().disposition,
        RuntimeSelectDisposition::AlreadyCurrent
    );
}

#[test]
fn list_show_and_lease_work_while_a_publisher_holds_the_lock() {
    let scratch = TestDirectory::new("read-while-locked");
    let root = scratch.path().join("store");
    let store = store(&root);
    let current = install_current(&store, &source(&scratch, "held"));
    let other = install_unselected(&store, &source(&scratch, "other"));
    let publisher = hold_publisher(&root);

    let listing = store.list(RuntimeVerification::Full).unwrap();

    assert_eq!(listing.builds.len(), 2);
    assert!(
        listing
            .builds
            .iter()
            .all(|entry| entry.verification == Some(BuildVerification::Verified))
    );
    assert_eq!(listing.current, CurrentBuild::Selected(current.clone()));

    let shown = store
        .show(&selector(&other), RuntimeVerification::Structural)
        .unwrap();

    assert_eq!(shown.id, other);
    assert!(!shown.selected);
    assert_eq!(store.acquire_lease().unwrap().build_id(), &current);

    let dry_run = store.gc(RuntimeGcOptions { dry_run: true }).unwrap();

    assert_eq!(dry_run.retired, [other]);

    for error in [
        store
            .install(&source(&scratch, "blocked"), None)
            .unwrap_err(),
        store.select(&selector(&current)).unwrap_err(),
        store.gc(RuntimeGcOptions::default()).unwrap_err(),
    ] {
        assert!(
            matches!(
                error,
                BuildStoreError::Storage(RuntimePublicationStoreError::PublisherBusy { .. })
            ),
            "{error:?}"
        );
    }

    drop(publisher);
    store.select(&selector(&current)).unwrap();
}

#[test]
fn reading_never_creates_recovers_or_deletes_anything() {
    let scratch = TestDirectory::new("read-only");
    let root = scratch.path().join("absent");
    let store = store(&root);
    let listing = store.list(RuntimeVerification::Full).unwrap();

    assert!(listing.builds.is_empty());
    assert_eq!(listing.current, CurrentBuild::Absent);
    assert!(!root.exists());
    assert!(matches!(
        store
            .show(
                &BuildSelector::parse("a".repeat(12)).unwrap(),
                RuntimeVerification::Structural,
            )
            .unwrap_err(),
        BuildStoreError::NotFound { .. }
    ));
    assert!(matches!(
        store.select(&BuildSelector::parse("a".repeat(12)).unwrap()),
        Err(BuildStoreError::NotFound { .. })
    ));
    assert!(store.acquire_lease().is_err());
    assert!(
        store
            .gc(RuntimeGcOptions::default())
            .unwrap()
            .retired
            .is_empty()
    );
    assert!(!root.exists());

    let live = scratch.path().join("live");
    let live_store = self::store(&live);
    install_current(&live_store, &source(&scratch, "live"));

    let orphan_stage = {
        let publisher = hold_publisher(&live);
        let stage = publisher.create_stage().unwrap();
        let path = stage.path().to_path_buf();

        fs::write(path.join("partial"), b"partial").unwrap();
        std::mem::forget(stage);

        path
    };
    let transaction = write_transaction(
        &live,
        ".txn-unfinished",
        serde_json::json!({
            "schema_version": 2,
            "generation": "a".repeat(64),
            "previous": null,
            "replace_current": false,
            "activate": false,
        }),
    );

    let listing = live_store.list(RuntimeVerification::Structural).unwrap();

    assert_eq!(listing.pending_transactions, 1);
    assert!(orphan_stage.join("partial").is_file());
    assert!(transaction.join("intent.json").is_file());
}

#[test]
fn prefixes_resolve_uniquely_and_report_ambiguity() {
    let scratch = TestDirectory::new("selectors");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = format!("aaaaaaaaaaaa{}", "0".repeat(52));
    let second = format!("aaaaaaaaaaaa{}", "1".repeat(52));
    let third = format!("bbbbbbbbbbbb{}", "2".repeat(52));

    for (name, label) in [(&first, "one"), (&second, "two"), (&third, "three")] {
        fabricate(&root, name, label);
    }

    let show = |text: &str| {
        store.show(
            &BuildSelector::parse(text).unwrap(),
            RuntimeVerification::Structural,
        )
    };

    let ambiguous = show("aaaaaaaaaaaa").unwrap_err();

    assert_eq!(
        ambiguous.to_string(),
        format!("`aaaaaaaaaaaa` matches 2 runtime generations: {first}, {second}")
    );

    match ambiguous {
        BuildStoreError::Ambiguous {
            selector,
            candidates,
        } => {
            assert_eq!(selector, "aaaaaaaaaaaa");
            assert_eq!(candidates, [id(&first), id(&second)]);
        }
        other => panic!("{other:?}"),
    }

    assert_eq!(show("aaaaaaaaaaaa0").unwrap().id.as_str(), first);
    assert_eq!(show("bbbbbbbbbbbb").unwrap().id.as_str(), third);
    assert_eq!(show(&second).unwrap().id.as_str(), second);
    assert!(matches!(
        show("cccccccccccc").unwrap_err(),
        BuildStoreError::NotFound { .. }
    ));
}

#[test]
fn malformed_selectors_are_typed_errors() {
    assert_eq!(
        BuildSelector::parse("a".repeat(11)).unwrap_err(),
        BuildSelectorError::Length { length: 11 }
    );
    assert_eq!(
        BuildSelector::parse("a".repeat(65)).unwrap_err(),
        BuildSelectorError::Length { length: 65 }
    );
    assert!(matches!(
        BuildSelector::parse("AAAAAAAAAAAA").unwrap_err(),
        BuildSelectorError::NotLowercaseHex { .. }
    ));
    assert!(matches!(
        BuildSelector::parse("ghijklmnopqr").unwrap_err(),
        BuildSelectorError::NotLowercaseHex { .. }
    ));
    assert_eq!(BuildSelector::MINIMUM_LENGTH, 12);
    assert!(BuildSelector::parse("a".repeat(12)).is_ok());
    assert!(BuildSelector::parse("a".repeat(64)).is_ok());
}

#[test]
fn a_select_only_transaction_resumes_after_a_crash() {
    let scratch = TestDirectory::new("select-resume");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = install_current(&store, &source(&scratch, "first"));
    let second = install_unselected(&store, &source(&scratch, "second"));
    let transaction = write_transaction(
        &root,
        ".txn-select",
        serde_json::json!({
            "schema_version": 2,
            "generation": second.as_str(),
            "previous": first.as_str(),
            "replace_current": true,
            "activate": true,
        }),
    );

    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(first.as_str())
    );

    let outcome = store.select(&selector(&second)).unwrap();

    assert_eq!(
        outcome.disposition,
        RuntimeSelectDisposition::AlreadyCurrent
    );
    assert_eq!(outcome.previous, CurrentBuild::Selected(second.clone()));
    assert!(!transaction.exists());
    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(second.as_str())
    );
}

#[test]
fn a_non_activating_transaction_publishes_without_touching_current() {
    let scratch = TestDirectory::new("install-resume");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = install_current(&store, &source(&scratch, "first"));
    let staged = scratch.path().join("staged");

    write_runtime(&staged, "interrupted");

    let interrupted = id(&canonical_digest(&staged));
    let transaction = write_transaction(
        &root,
        ".txn-install",
        serde_json::json!({
            "schema_version": 2,
            "generation": interrupted.as_str(),
            "previous": null,
            "replace_current": false,
            "activate": false,
        }),
    );

    fs::rename(&staged, transaction.join("stage")).unwrap();
    install_unselected(&store, &source(&scratch, "trigger"));

    assert!(!transaction.exists());
    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(first.as_str())
    );
    assert!(listing_ids(&store).contains(&interrupted.as_str().to_owned()));
    assert_eq!(
        store
            .show(&selector(&interrupted), RuntimeVerification::Full)
            .unwrap()
            .verification,
        Some(BuildVerification::Verified)
    );
}

#[test]
fn a_non_activating_transaction_that_declares_a_switch_is_retained() {
    let scratch = TestDirectory::new("install-inconsistent");
    let root = scratch.path().join("store");
    let store = store(&root);
    let staged = scratch.path().join("staged");

    write_runtime(&staged, "inconsistent");

    let generation = id(&canonical_digest(&staged));
    let transaction = write_transaction(
        &root,
        ".txn-inconsistent",
        serde_json::json!({
            "schema_version": 2,
            "generation": generation.as_str(),
            "previous": null,
            "replace_current": true,
            "activate": false,
        }),
    );

    fs::rename(&staged, transaction.join("stage")).unwrap();

    let error = store.install(&source(&scratch, "other"), None).unwrap_err();

    assert!(
        matches!(
            error,
            BuildStoreError::Storage(RuntimePublicationStoreError::TransactionRetained { .. })
        ),
        "{error:?}"
    );
    assert!(transaction.is_dir());
}

#[test]
fn a_transaction_that_recorded_nothing_is_discarded_and_blocks_no_command() {
    // The writer creates `transactions/.txn-*`, then `intent.json`, then writes
    // it. A kill between those steps leaves an empty directory or an empty file.
    for (label, intent) in [
        ("empty-directory", None),
        ("empty-intent", Some(Vec::new())),
    ] {
        let scratch = TestDirectory::new(label);
        let root = scratch.path().join("store");
        let store = store(&root);
        let current = install_current(&store, &source(&scratch, "kept"));
        let interrupted = |name: &str| {
            let transaction = root.join("transactions").join(name);

            fs::create_dir(&transaction).unwrap();

            if let Some(bytes) = &intent {
                fs::write(transaction.join("intent.json"), bytes).unwrap();
            }

            transaction
        };

        let transaction = interrupted(".txn-1-1");

        assert_eq!(
            store
                .list(RuntimeVerification::Structural)
                .unwrap()
                .pending_transactions,
            1,
            "{label}"
        );

        store.gc(RuntimeGcOptions::default()).unwrap();

        assert!(!transaction.exists(), "{label}: gc left the transaction");

        let transaction = interrupted(".txn-1-2");
        let outcome = store.select(&selector(&current)).unwrap();

        assert_eq!(
            outcome.disposition,
            RuntimeSelectDisposition::AlreadyCurrent,
            "{label}"
        );
        assert!(!transaction.exists(), "{label}: use left the transaction");

        let transaction = interrupted(".txn-1-3");
        let installed = install_unselected(&store, &source(&scratch, "second"));

        assert_ne!(installed, current, "{label}");
        assert!(
            !transaction.exists(),
            "{label}: install left the transaction"
        );
        assert_eq!(
            store
                .list(RuntimeVerification::Structural)
                .unwrap()
                .pending_transactions,
            0,
            "{label}"
        );
    }
}

#[test]
fn a_transaction_with_a_torn_intent_or_extra_content_is_still_retained() {
    for (label, intent, extra) in [
        ("torn-intent", Some(&b"{\"schema_ver"[..]), None),
        ("one-byte-intent", Some(&b"{"[..]), None),
        ("empty-intent-with-stage", Some(&b""[..]), Some("stage")),
        ("stage-without-intent", None, Some("stage")),
    ] {
        let scratch = TestDirectory::new(label);
        let root = scratch.path().join("store");
        let store = store(&root);

        install_current(&store, &source(&scratch, "kept"));

        let transaction = root.join("transactions/.txn-1-1");

        fs::create_dir(&transaction).unwrap();

        if let Some(bytes) = intent {
            fs::write(transaction.join("intent.json"), bytes).unwrap();
        }

        if let Some(name) = extra {
            fs::create_dir(transaction.join(name)).unwrap();
        }

        let error = store.gc(RuntimeGcOptions::default()).unwrap_err();

        assert!(
            matches!(
                error,
                BuildStoreError::Storage(RuntimePublicationStoreError::TransactionRetained { .. })
            ),
            "{label}: {error:?}"
        );
        assert!(transaction.is_dir(), "{label}");
    }
}

#[test]
fn schema_one_intents_are_recovered_as_activating() {
    let scratch = TestDirectory::new("schema-one");
    let root = scratch.path().join("store");

    fs::create_dir_all(&root).unwrap();

    let staged = scratch.path().join("staged");

    write_runtime(&staged, "schema-one");

    let generation = id(&canonical_digest(&staged));
    let transaction = write_transaction(
        &root,
        ".txn-schema-one",
        serde_json::json!({
            "schema_version": 1,
            "generation": generation.as_str(),
            "previous": null,
            "replace_current": false,
        }),
    );

    fs::rename(&staged, transaction.join("stage")).unwrap();

    let mut publisher = hold_publisher(&root);

    assert_eq!(publisher.current().unwrap(), Some(generation));
    assert!(!transaction.exists());
}

#[test]
fn a_stale_or_inconsistent_intent_is_refused_without_bricking_the_read_path() {
    for (label, intent) in [
        (
            "unknown-schema",
            serde_json::json!({
                "schema_version": 3,
                "generation": "a".repeat(64),
                "previous": null,
                "replace_current": false,
                "activate": true,
            }),
        ),
        (
            "schema-zero",
            serde_json::json!({
                "schema_version": 0,
                "generation": "a".repeat(64),
                "previous": null,
                "replace_current": false,
            }),
        ),
        (
            "schema-one-with-activate",
            serde_json::json!({
                "schema_version": 1,
                "generation": "a".repeat(64),
                "previous": null,
                "replace_current": false,
                "activate": false,
            }),
        ),
        (
            "schema-two-without-activate",
            serde_json::json!({
                "schema_version": 2,
                "generation": "a".repeat(64),
                "previous": null,
                "replace_current": false,
            }),
        ),
    ] {
        let scratch = TestDirectory::new(label);
        let root = scratch.path().join("store");
        let store = store(&root);
        let current = install_current(&store, &source(&scratch, "kept"));
        let transaction = write_transaction(&root, ".txn-stale", intent);

        for error in [
            store.install(&source(&scratch, "new"), None).unwrap_err(),
            store.select(&selector(&current)).unwrap_err(),
            store.gc(RuntimeGcOptions::default()).unwrap_err(),
        ] {
            assert!(
                matches!(
                    error,
                    BuildStoreError::Storage(
                        RuntimePublicationStoreError::TransactionRetained { .. }
                    )
                ),
                "{label}: {error:?}"
            );
        }

        let listing = store.list(RuntimeVerification::Full).unwrap();

        assert_eq!(listing.pending_transactions, 1, "{label}");
        assert_eq!(listing.builds.len(), 1, "{label}");
        assert!(store.acquire_lease().is_ok(), "{label}");
        assert!(transaction.is_dir(), "{label}");

        fs::remove_dir_all(&transaction).unwrap();
        store.gc(RuntimeGcOptions::default()).unwrap();
        install_unselected(&store, &source(&scratch, "after"));
    }
}

#[test]
fn a_tampered_generation_is_reported_and_refused() {
    let scratch = TestDirectory::new("tamper");
    let root = scratch.path().join("store");
    let store = store(&root);
    let good = install_current(&store, &source(&scratch, "good"));
    let bad = install_unselected(&store, &source(&scratch, "bad"));

    tamper(
        &root.join("generations").join(bad.as_str()),
        "prefix/lib/libphp.a",
        "swapped bytes",
    );

    let cheap = store
        .show(&selector(&bad), RuntimeVerification::Structural)
        .unwrap();

    assert_eq!(cheap.state, BuildState::Ready);
    assert_eq!(cheap.verification, None);

    match store
        .show(&selector(&bad), RuntimeVerification::Full)
        .unwrap()
        .verification
    {
        Some(BuildVerification::IdentityMismatch { actual }) => {
            assert_eq!(
                actual.as_str(),
                canonical_digest(&root.join("generations").join(bad.as_str()))
            );
        }
        other => panic!("{other:?}"),
    }

    let error = store.select(&selector(&bad)).unwrap_err();

    assert!(
        matches!(error, BuildStoreError::IdentityMismatch { ref build_id, .. } if build_id == &bad),
        "{error:?}"
    );
    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(good.as_str())
    );
}

#[test]
fn a_generation_whose_name_is_not_its_digest_is_never_selectable() {
    let scratch = TestDirectory::new("foreign-id");
    let root = scratch.path().join("store");
    let store = store(&root);
    let foreign = "d".repeat(64);

    fabricate(&root, &foreign, "foreign");

    let shown = store
        .show(&selector(&id(&foreign)), RuntimeVerification::Full)
        .unwrap();

    assert!(matches!(
        shown.verification,
        Some(BuildVerification::IdentityMismatch { .. })
    ));
    assert!(matches!(
        store.select(&selector(&id(&foreign))).unwrap_err(),
        BuildStoreError::IdentityMismatch { .. }
    ));
    assert!(!root.join("current").exists());
}

#[test]
fn the_validator_rejects_structure_and_the_listing_reports_it() {
    let scratch = TestDirectory::new("structure");
    let root = scratch.path().join("store");
    let store = store(&root);
    let name = "e".repeat(64);
    let path = root.join("generations").join(&name);

    fs::create_dir_all(path.join("prefix")).unwrap();
    fs::write(path.join("prefix/other"), b"no archive").unwrap();
    make_tree_read_only(&path).unwrap();

    match store
        .show(&selector(&id(&name)), RuntimeVerification::Full)
        .unwrap()
        .verification
    {
        Some(BuildVerification::Invalid { reason }) => {
            assert!(reason.contains("libphp.a"), "{reason}");
        }
        other => panic!("{other:?}"),
    }

    assert!(matches!(
        store
            .install(&scratch.path().join("no-such-source"), None)
            .unwrap_err(),
        BuildStoreError::Identity { .. }
    ));

    let unstructured = scratch.path().join("unstructured");

    fs::create_dir_all(&unstructured).unwrap();
    fs::write(unstructured.join("readme"), b"nothing runnable").unwrap();

    assert!(matches!(
        store.install(&unstructured, None).unwrap_err(),
        BuildStoreError::Validation { .. }
    ));
    assert!(listing_ids(&store).iter().all(|listed| listed == &name));
}

#[test]
fn a_dry_run_leaves_out_an_unfrozen_generation_a_publisher_may_be_finishing() {
    let scratch = TestDirectory::new("dry-run-unfrozen");
    let root = scratch.path().join("store");
    let store = store(&root);
    let current = install_current(&store, &source(&scratch, "current"));
    let stale = install_unselected(&store, &source(&scratch, "stale"));
    let unfrozen = "1".repeat(64);
    let unfrozen_path = fabricate(&root, &unfrozen, "unfrozen");

    fs::set_permissions(&unfrozen_path, fs::Permissions::from_mode(0o755)).unwrap();

    let preview = store.gc(RuntimeGcOptions { dry_run: true }).unwrap();

    assert_eq!(preview.retired, std::slice::from_ref(&stale));
    assert!(
        preview
            .kept
            .iter()
            .all(|kept| kept.build_id.as_str() != unfrozen)
    );
    assert!(unfrozen_path.is_dir());

    let report = store.gc(RuntimeGcOptions::default()).unwrap();
    let mut retired = report
        .retired
        .iter()
        .map(|generation| generation.as_str().to_owned())
        .collect::<Vec<_>>();

    retired.sort();

    let mut expected = vec![stale.as_str().to_owned(), unfrozen];

    expected.sort();

    assert_eq!(retired, expected);
    assert!(root.join("generations").join(current.as_str()).is_dir());
}

#[test]
fn unfrozen_and_damaged_entries_are_classified_and_never_selectable() {
    let scratch = TestDirectory::new("classify");
    let root = scratch.path().join("store");
    let store = store(&root);
    let publishing = "1".repeat(64);
    let damaged = "2".repeat(64);
    let ready = "3".repeat(64);

    let publishing_path = fabricate(&root, &publishing, "publishing");
    fs::set_permissions(&publishing_path, fs::Permissions::from_mode(0o755)).unwrap();

    let damaged_path = fabricate(&root, &damaged, "damaged");
    make_tree_writable(&damaged_path).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", damaged_path.join("link")).unwrap();

    fabricate(&root, &ready, "ready");
    fs::create_dir(root.join("generations/.retired-ffff-0")).unwrap();
    fs::create_dir(root.join("generations/not-an-id")).unwrap();

    let listing = store.list(RuntimeVerification::Structural).unwrap();
    let state_of = |name: &str| {
        listing
            .builds
            .iter()
            .find(|entry| entry.id.as_str() == name)
            .map(|entry| entry.state.clone())
    };

    assert_eq!(state_of(&publishing), Some(BuildState::Publishing));
    assert!(matches!(
        state_of(&damaged),
        Some(BuildState::Damaged { .. })
    ));
    assert_eq!(state_of(&ready), Some(BuildState::Ready));
    assert_eq!(listing.unrecognized, ["not-an-id"]);
    assert_eq!(listing.builds.len(), 3);

    for name in [&publishing, &damaged] {
        let error = store.select(&selector(&id(name))).unwrap_err();

        assert!(
            matches!(error, BuildStoreError::BuildNotReady { .. }),
            "{error:?}"
        );
    }

    assert!(matches!(
        store
            .show(
                &BuildSelector::parse("ffff".repeat(3)).unwrap(),
                RuntimeVerification::Structural
            )
            .unwrap_err(),
        BuildStoreError::NotFound { .. }
    ));
}

#[test]
fn a_tampered_current_is_recovered_through_lenient_select() {
    let scratch = TestDirectory::new("lenient-select");
    let root = scratch.path().join("store");
    let store = store(&root);
    let broken = install_current(&store, &source(&scratch, "broken"));
    let healthy = install_unselected(&store, &source(&scratch, "healthy"));

    tamper(
        &root.join("generations").join(broken.as_str()),
        "prefix/lib/libphp.a",
        "tampered",
    );

    let strict = store
        .install(
            &source(&scratch, "third"),
            Some(RuntimeActivationMode::ReplaceCurrent),
        )
        .unwrap_err();
    let unactivated = install_unselected(&store, &source(&scratch, "unactivated"));

    assert_ne!(unactivated, healthy);

    assert!(
        matches!(
            strict,
            BuildStoreError::Storage(RuntimePublicationStoreError::UnsafePath { .. })
        ),
        "{strict:?}"
    );

    let outcome = store.select(&selector(&healthy)).unwrap();

    assert_eq!(outcome.disposition, RuntimeSelectDisposition::Switched);
    assert_eq!(outcome.previous, CurrentBuild::Selected(broken));
    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(healthy.as_str())
    );
    store
        .install(
            &source(&scratch, "third"),
            Some(RuntimeActivationMode::ReplaceCurrent),
        )
        .unwrap();
}

#[test]
fn an_unusable_current_is_replaced_by_select_and_refuses_gc() {
    for label in [
        "escaping-link",
        "regular-file",
        "relative-link-outside-generations",
        "relative-link-below-a-generation",
    ] {
        let scratch = TestDirectory::new(label);
        let root = scratch.path().join("store");
        let store = store(&root);
        let healthy = install_unselected(&store, &source(&scratch, "healthy"));

        match label {
            "escaping-link" => {
                std::os::unix::fs::symlink(scratch.path(), root.join("current")).unwrap();
            }
            "regular-file" => fs::write(root.join("current"), b"not a link").unwrap(),
            "relative-link-outside-generations" => {
                std::os::unix::fs::symlink(format!("other/{healthy}"), root.join("current"))
                    .unwrap();
            }
            _ => {
                std::os::unix::fs::symlink(
                    format!("generations/{healthy}/prefix"),
                    root.join("current"),
                )
                .unwrap();
            }
        }

        let error = store.gc(RuntimeGcOptions::default()).unwrap_err();

        assert!(
            matches!(error, BuildStoreError::CurrentUnusable { .. }),
            "{label}: {error:?}"
        );
        assert_eq!(listing_ids(&store), [healthy.as_str()], "{label}");
        assert!(matches!(
            store.list(RuntimeVerification::Structural).unwrap().current,
            CurrentBuild::Damaged { target: None, .. }
        ));
        assert!(matches!(
            store.acquire_lease().unwrap_err(),
            BuildStoreError::CurrentUnusable { .. }
        ));

        let outcome = store.select(&selector(&healthy)).unwrap();

        assert_eq!(
            outcome.disposition,
            RuntimeSelectDisposition::Switched,
            "{label}"
        );
        assert!(matches!(
            outcome.previous,
            CurrentBuild::Damaged { target: None, .. }
        ));
        assert_eq!(
            current_target(&root),
            PathBuf::from("generations").join(healthy.as_str()),
            "{label}"
        );
    }
}

#[test]
fn gc_runs_around_a_damaged_current_and_never_removes_it() {
    let scratch = TestDirectory::new("lenient-gc");
    let root = scratch.path().join("store");
    let store = store(&root);
    let broken = install_current(&store, &source(&scratch, "broken"));
    let spare = install_unselected(&store, &source(&scratch, "spare"));
    let broken_path = root.join("generations").join(broken.as_str());

    make_tree_writable(&broken_path).unwrap();
    fs::remove_file(broken_path.join("prefix/lib/libphp.a")).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", broken_path.join("prefix/lib/libphp.a")).unwrap();
    make_tree_read_only(&broken_path).unwrap();

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert_eq!(report.retired, [spare]);
    assert!(matches!(
        report.current,
        CurrentBuild::Damaged { target: Some(ref target), .. } if target == &broken
    ));
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].build_id, broken);
    assert_eq!(report.kept[0].reason, RuntimeGcKeepReason::Current);
    assert!(broken_path.is_dir());
}

#[test]
fn a_lease_blocks_collection_of_a_formerly_current_generation_until_it_drops() {
    let scratch = TestDirectory::new("lease-gc");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = install_current(&store, &source(&scratch, "first"));
    let lease = store.acquire_lease().unwrap();

    assert_eq!(lease.build_id(), &first);
    assert_eq!(lease.path(), root.join("generations").join(first.as_str()));

    let second = install_current(&store, &source(&scratch, "second"));
    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert!(report.retired.is_empty());
    assert_eq!(report.kept.len(), 2);
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == first && kept.reason == RuntimeGcKeepReason::Leased)
    );
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == second && kept.reason == RuntimeGcKeepReason::Current)
    );
    assert!(lease.path().is_dir());

    drop(lease);

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert_eq!(report.retired, std::slice::from_ref(&first));
    assert_eq!(listing_ids(&store), [second.as_str()]);
    assert!(!root.join("generations").join(first.as_str()).exists());
}

#[test]
fn a_second_open_of_a_leased_directory_conflicts_with_an_exclusive_lock() {
    let scratch = TestDirectory::new("lease-conflict");
    let root = scratch.path().join("store");
    let store = store(&root);

    install_current(&store, &source(&scratch, "leased"));

    let lease = store.acquire_lease().unwrap();
    let second_open = File::open(lease.path()).unwrap();

    assert!(matches!(
        second_open.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    second_open.try_lock_shared().unwrap();

    drop(lease);
    drop(second_open);

    let third_open = File::open(root.join("current")).unwrap();

    third_open.try_lock().unwrap();
}

#[test]
fn a_lease_needs_no_write_access_to_the_generations_directory() {
    let scratch = TestDirectory::new("lease-read-only");
    let root = scratch.path().join("store");
    let store = store(&root);

    install_current(&store, &source(&scratch, "quiet"));
    fs::set_permissions(root.join("generations"), fs::Permissions::from_mode(0o555)).unwrap();

    let lease = store.acquire_lease().unwrap();
    let listing = store.list(RuntimeVerification::Full).unwrap();

    assert_eq!(listing.builds.len(), 1);
    assert_eq!(lease.build_id(), &listing.builds[0].id);
}

#[test]
fn gc_keeps_leased_and_current_generations_and_a_dry_run_changes_nothing() {
    let scratch = TestDirectory::new("gc-dry-run");
    let root = scratch.path().join("store");
    let store = store(&root);
    let stale = install_unselected(&store, &source(&scratch, "stale"));
    let leased = install_current(&store, &source(&scratch, "leased"));
    let lease = store.acquire_lease().unwrap();
    let current = install_current(&store, &source(&scratch, "current"));

    let before = snapshot(&root);
    let preview = store.gc(RuntimeGcOptions { dry_run: true }).unwrap();

    assert!(preview.dry_run);
    assert_eq!(preview.retired, std::slice::from_ref(&stale));
    assert_eq!(preview.kept.len(), 2);
    assert_eq!(snapshot(&root), before);

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert!(!report.dry_run);
    assert_eq!(report.retired, std::slice::from_ref(&stale));
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == leased && kept.reason == RuntimeGcKeepReason::Leased)
    );
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == current && kept.reason == RuntimeGcKeepReason::Current)
    );

    let mut remaining = vec![leased.as_str().to_owned(), current.as_str().to_owned()];

    remaining.sort();

    assert_eq!(directory_names(&root.join("generations")), remaining);
    assert_eq!(
        current_target(&root),
        PathBuf::from("generations").join(current.as_str())
    );
    drop(lease);
}

#[test]
fn a_retained_transaction_blocks_collection() {
    let scratch = TestDirectory::new("gc-retained");
    let root = scratch.path().join("store");
    let store = store(&root);
    let current = install_current(&store, &source(&scratch, "current"));
    let spare = install_unselected(&store, &source(&scratch, "spare"));

    let transaction = write_transaction(
        &root,
        ".txn-retained",
        serde_json::json!({
            "schema_version": 2,
            "generation": "9".repeat(64),
            "previous": null,
            "replace_current": true,
            "activate": true,
        }),
    );

    write_runtime(
        &transaction.join("stage"),
        "content that is not the declared digest",
    );

    let error = store.gc(RuntimeGcOptions::default()).unwrap_err();

    assert!(
        matches!(
            error,
            BuildStoreError::Storage(RuntimePublicationStoreError::TransactionRetained { .. })
        ),
        "{error:?}"
    );

    let mut expected = vec![current.as_str().to_owned(), spare.as_str().to_owned()];

    expected.sort();

    assert_eq!(directory_names(&root.join("generations")), expected);
}

/// Sets up a store whose first generation was current, then replaced.
fn store_with_one_stale_generation(
    label: &str,
) -> (TestDirectory, PathBuf, Store, BuildId, BuildId) {
    let scratch = TestDirectory::new(label);
    let root = scratch.path().join("store");
    let store = store(&root);
    let stale = install_current(&store, &source(&scratch, "stale"));
    let current = install_current(&store, &source(&scratch, "current"));

    (scratch, root, store, stale, current)
}

#[test]
fn an_interrupted_retirement_is_finished_by_the_next_collection() {
    for state in ["renamed", "thawed", "partly-deleted"] {
        let (scratch, root, store, stale, current) = store_with_one_stale_generation(state);
        let generations = root.join("generations");
        let retired = generations.join(format!(".retired-{stale}-0"));

        fs::rename(generations.join(stale.as_str()), &retired).unwrap();

        if state != "renamed" {
            make_tree_writable(&retired).unwrap();
        }

        if state == "partly-deleted" {
            fs::remove_file(retired.join("prefix/lib/libphp.a")).unwrap();
            fs::remove_file(retired.join("worker")).unwrap();
        }

        assert_eq!(listing_ids(&store), [current.as_str()], "{state}");
        assert!(
            store
                .list(RuntimeVerification::Full)
                .unwrap()
                .unrecognized
                .is_empty()
        );
        assert!(matches!(
            store.show(&selector(&stale), RuntimeVerification::Structural),
            Err(BuildStoreError::NotFound { .. })
        ));

        store
            .install(&source(&scratch, "installed-while-retired"), None)
            .unwrap();

        let preview = store.gc(RuntimeGcOptions { dry_run: true }).unwrap();

        assert_eq!(preview.leftovers.len(), 1, "{state}");
        assert_eq!(
            preview.leftovers[0].outcome,
            RuntimeGcLeftoverOutcome::WouldRemove,
            "{state}"
        );
        assert!(retired.exists());

        let report = store.gc(RuntimeGcOptions::default()).unwrap();

        assert_eq!(report.leftovers.len(), 1, "{state}");
        assert_eq!(
            report.leftovers[0].outcome,
            RuntimeGcLeftoverOutcome::Removed,
            "{state}"
        );
        assert_eq!(report.leftovers[0].name, format!(".retired-{stale}-0"));
        assert!(!retired.exists(), "{state}");
        assert_eq!(listing_ids(&store), [current.as_str()], "{state}");
        assert!(directory_names(&root.join("transactions")).is_empty());
    }
}

#[test]
fn a_lease_taken_before_a_rename_still_protects_the_renamed_directory() {
    let (_scratch, root, store, stale, current) =
        store_with_one_stale_generation("leftover-leased");
    let generations = root.join("generations");
    let retired = generations.join(format!(".retired-{current}-0"));
    let lease = store.acquire_lease().unwrap();

    fs::rename(generations.join(current.as_str()), &retired).unwrap();

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert_eq!(report.retired, [stale]);
    assert_eq!(report.leftovers.len(), 1);
    assert_eq!(
        report.leftovers[0].outcome,
        RuntimeGcLeftoverOutcome::Leased
    );
    assert!(retired.is_dir());
    assert!(lease.path().parent().is_some());

    drop(lease);

    let report = store.gc(RuntimeGcOptions::default()).unwrap();

    assert_eq!(
        report.leftovers[0].outcome,
        RuntimeGcLeftoverOutcome::Removed
    );
    assert!(!retired.exists());
}

#[test]
fn reinstalling_a_collected_generation_publishes_it_again() {
    let scratch = TestDirectory::new("reinstall");
    let root = scratch.path().join("store");
    let store = store(&root);
    let tree = source(&scratch, "again");
    let stale = install_unselected(&store, &tree);

    install_current(&store, &source(&scratch, "current"));
    assert_eq!(
        store.gc(RuntimeGcOptions::default()).unwrap().retired,
        std::slice::from_ref(&stale)
    );

    let outcome = store.install(&tree, None).unwrap();

    assert_eq!(outcome.build_id, stale);
    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(
        store
            .show(&selector(&stale), RuntimeVerification::Full)
            .unwrap()
            .verification,
        Some(BuildVerification::Verified)
    );
}

#[test]
fn hostile_sources_are_refused_before_anything_is_published() {
    let scratch = TestDirectory::new("hostile");
    let root = scratch.path().join("store");
    let store = store(&root);
    let tree = source(&scratch, "hostile");

    std::os::unix::fs::symlink("/etc/hosts", tree.join("escape")).unwrap();

    let error = store.install(&tree, None).unwrap_err();

    assert!(
        matches!(
            error,
            BuildStoreError::Identity {
                source: TreeIdentityError::UnsupportedEntry {
                    kind: UnsupportedKind::Symlink,
                    ..
                },
                ..
            }
        ),
        "{error:?}"
    );
    assert!(listing_ids(&store).is_empty());
    assert!(directory_names(&root.join("staging")).is_empty());
    assert!(directory_names(&root.join("transactions")).is_empty());

    fs::remove_file(tree.join("escape")).unwrap();
    fs::hard_link(tree.join("worker"), tree.join("worker-again")).unwrap();

    assert!(matches!(
        store.install(&tree, None).unwrap_err(),
        BuildStoreError::Identity {
            source: TreeIdentityError::UnsupportedEntry {
                kind: UnsupportedKind::HardLink,
                ..
            },
            ..
        }
    ));
}

#[test]
fn the_publisher_lock_is_not_held_while_the_source_is_built() {
    let scratch = TestDirectory::new("long-build");
    let root = scratch.path().join("store");
    let store = store(&root);
    let current = install_current(&store, &source(&scratch, "current"));
    let building = scratch.path().join("building");

    fs::create_dir_all(building.join("prefix/lib")).unwrap();

    for step in 0..3 {
        fs::write(
            building.join(format!("prefix/lib/part-{step}")),
            b"partial output",
        )
        .unwrap();

        store.select(&selector(&current)).unwrap();
        store.gc(RuntimeGcOptions { dry_run: true }).unwrap();
        store.list(RuntimeVerification::Structural).unwrap();
        drop(hold_publisher(&root));
    }

    write_runtime(&building, "finished");
    store
        .install(&building, Some(RuntimeActivationMode::ReplaceCurrent))
        .unwrap();
    drop(hold_publisher(&root));
}

#[test]
fn concurrent_select_gc_and_lease_keep_the_store_consistent() {
    let scratch = TestDirectory::new("race");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = source(&scratch, "first");
    let second = source(&scratch, "second");

    install_current(&store, &first);

    thread::scope(|scope| {
        scope.spawn(|| {
            for round in 0..20 {
                let tree = if round % 2 == 0 { &second } else { &first };
                let installed =
                    retry_busy(|| store.install(tree, Some(RuntimeActivationMode::ReplaceCurrent)))
                        .unwrap()
                        .build_id;

                match retry_busy(|| store.select(&selector(&installed))) {
                    Ok(_)
                    | Err(BuildStoreError::NotFound { .. })
                    | Err(BuildStoreError::BuildMissing { .. }) => {}
                    Err(other) => panic!("select: {other:?}"),
                }
            }
        });
        scope.spawn(|| {
            for _ in 0..30 {
                match retry_busy(|| store.gc(RuntimeGcOptions::default())) {
                    Ok(report) => assert!(
                        report
                            .kept
                            .iter()
                            .any(|kept| kept.reason == RuntimeGcKeepReason::Current)
                            || report.current == CurrentBuild::Absent
                    ),
                    Err(other) => panic!("gc: {other:?}"),
                }
            }
        });
        scope.spawn(|| {
            for _ in 0..40 {
                match store.acquire_lease() {
                    Ok(lease) => {
                        thread::sleep(Duration::from_millis(2));

                        let metadata = fs::metadata(lease.path()).unwrap();

                        assert!(metadata.is_dir());
                        assert_eq!(metadata.permissions().mode() & 0o222, 0);
                    }
                    Err(BuildStoreError::LeaseContended) => {}
                    Err(other) => panic!("lease: {other:?}"),
                }
            }
        });
    });

    let listing = store.list(RuntimeVerification::Full).unwrap();

    assert!(matches!(listing.current, CurrentBuild::Selected(_)));
    assert!(listing.builds.iter().all(|entry: &BuildEntry| {
        entry.state == BuildState::Ready && entry.verification == Some(BuildVerification::Verified)
    }));
    assert_eq!(listing.pending_transactions, 0);
    assert!(
        directory_names(&root.join("generations"))
            .iter()
            .all(|name| !name.starts_with(".retired-"))
    );
    assert!(directory_names(&root.join("staging")).is_empty());
}

/// Two installers of the same content converge on one winner instead of a
/// loser failing at once.
///
/// `hold_publisher` takes the store-wide lock before either installer starts,
/// so both `install` calls are guaranteed to find it contended: the bounded
/// backoff `install` retries with is what lets them wait it out instead of
/// racing a lock that might already be free by the time they try it.
#[test]
fn two_installers_of_the_same_generation_both_succeed() {
    let scratch = TestDirectory::new("install-race");
    let root = scratch.path().join("store");
    let store = store(&root);
    let tree = source(&scratch, "race");
    let held = hold_publisher(&root);

    let outcomes = thread::scope(|scope| {
        let first = scope.spawn(|| store.install(&tree, None));
        let second = scope.spawn(|| store.install(&tree, None));

        thread::sleep(Duration::from_millis(20));
        drop(held);

        [first.join().unwrap(), second.join().unwrap()]
    });

    let dispositions = outcomes.map(|outcome| {
        outcome
            .unwrap_or_else(|error| panic!("install: {error:?}"))
            .disposition
    });

    assert_eq!(
        dispositions
            .iter()
            .filter(|disposition| **disposition == RuntimePublicationDisposition::Published)
            .count(),
        1,
        "{dispositions:?}"
    );
    assert_eq!(
        dispositions
            .iter()
            .filter(|disposition| **disposition == RuntimePublicationDisposition::Reused)
            .count(),
        1,
        "{dispositions:?}"
    );
}
