#![cfg(unix)]

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use ripht_build::{
    BuildActivationMode, BuildCleanMode, BuildEntry, BuildId, BuildKeepReason, BuildName,
    BuildPublicationDisposition, BuildPublicationStoreError, BuildSelectDisposition,
    BuildSelection, BuildSelector, BuildSelectorError, BuildState, BuildStore, BuildStoreError,
    BuildVerification, BuildVerificationMode, CleanLeftoverOutcome, CurrentBuild,
    TreeIdentityError, UnsupportedKind,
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
fn ensure_valid_build(path: &Path) -> io::Result<()> {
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
    let validator: Validator = ensure_valid_build;

    BuildStore::open(root, validator).unwrap()
}

/// Writes a runtime tree whose content, and so digest, depends on `label`.
fn write_build(path: &Path, label: &str) {
    fs::create_dir_all(path.join("prefix/lib")).unwrap();
    fs::write(path.join("prefix/lib/libphp.a"), label).unwrap();
    fs::write(path.join("worker"), format!("worker-{label}")).unwrap();
    fs::set_permissions(path.join("worker"), fs::Permissions::from_mode(0o755)).unwrap();
}

fn source(parent: &TestDirectory, label: &str) -> PathBuf {
    let path = parent.path().join(format!("source-{label}"));

    write_build(&path, label);

    path
}

fn selector(generation: &BuildId) -> BuildSelector {
    BuildSelector::from(generation)
}

fn id(text: &str) -> BuildId {
    BuildId::parse(text.to_owned()).unwrap()
}

/// What the listing says about build `id`.
fn entry(store: &Store, id: &BuildId, verification: BuildVerificationMode) -> BuildEntry {
    store
        .list(verification)
        .unwrap()
        .builds
        .into_iter()
        .find(|entry| &entry.id == id)
        .unwrap()
}

fn install_current(store: &Store, source: &Path) -> BuildId {
    store
        .install_and_activate(source, BuildActivationMode::ReplaceCurrent)
        .unwrap()
        .build_id
}

fn install_unselected(store: &Store, source: &Path) -> BuildId {
    store.install(source).unwrap().build_id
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
            .list(BuildVerificationMode::Structural)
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
        format!("name = \"stable\"\nbuild_id = \"{selected}\"\n"),
    )
    .unwrap();

    let report = store.clean(BuildCleanMode::default()).unwrap();

    assert_eq!(report.removed, [unused]);
    assert!(store.root().join("by-id").join(named.as_str()).is_dir());
    assert!(store.root().join("by-id").join(selected.as_str()).is_dir());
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

    let probe = store.lease_named(&branch).unwrap();
    assert_eq!(probe.build_id(), &newer);
    store.name_build(&latest_name, &latest).unwrap();

    assert!(matches!(
        store.select_named(&branch, probe.build_id()),
        Err(StoreError::BuildChanged { name }) if name == branch
    ));
    assert_eq!(store.default_build().unwrap(), None);

    let probe = store.lease_named(&branch).unwrap();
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
    let error = store.replace_name(&stable, &older, &newer).unwrap_err();
    assert!(error.to_string().contains(".names.toml.tmp"), "{error}");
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

    let lease = store.lease_named(&development_name).unwrap();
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
            .clean(BuildCleanMode::default())
            .unwrap()
            .removed
            .is_empty()
    );

    drop(lease);
    assert_eq!(store.remove_name(&development_name).unwrap(), development);
    assert_eq!(store.named_builds().unwrap().len(), 1);

    let lease = store.lease_build(&development).unwrap();
    assert!(
        store
            .clean(BuildCleanMode::default())
            .unwrap()
            .removed
            .is_empty()
    );
    drop(lease);

    assert_eq!(
        store.clean(BuildCleanMode::default()).unwrap().removed,
        [development]
    );
}

#[test]
fn selecting_the_default_again_leaves_its_record_alone() {
    let fixture = TestDirectory::new("selected-again");
    let store = store(&fixture.path().join("builds"));
    let id = install_unselected(&store, &source(&fixture, "stable"));
    let name = BuildName::parse("stable").unwrap();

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

    let result = store.clean(BuildCleanMode::default());

    let error = result.unwrap_err();
    assert!(error.to_string().contains("names.toml"), "{error}");
    assert!(store.root().join("by-id").join(named.as_str()).is_dir());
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

/// A frozen `by-id/<name>` directory holding a valid runtime tree.
fn fabricate(root: &Path, name: &str, label: &str) -> PathBuf {
    let path = root.join("by-id").join(name);

    write_build(&path, label);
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
        .list(BuildVerificationMode::Structural)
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

/// Takes the store's publication lock, as a running install does.
fn hold_publication_lock(root: &Path) -> File {
    fs::create_dir_all(root).unwrap();
    let lock = File::options()
        .append(true)
        .create(true)
        .open(root.join(".publication.lock"))
        .unwrap();
    lock.try_lock().unwrap();

    lock
}

#[test]
fn the_store_computes_the_canonical_digest_and_uses_it_as_the_generation_id() {
    let scratch = TestDirectory::new("digest");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = source(&scratch, "one");
    let outcome = store
        .install_and_activate(&first, BuildActivationMode::Initialize)
        .unwrap();

    assert_eq!(outcome.build_id.as_str(), canonical_digest(&first));
    assert_eq!(outcome.disposition, BuildPublicationDisposition::Published);
    assert_eq!(outcome.previous, None);
    assert_eq!(
        current_target(&root),
        PathBuf::from("by-id").join(outcome.build_id.as_str())
    );

    let executable = root
        .join("by-id")
        .join(outcome.build_id.as_str())
        .join("worker");

    assert_eq!(
        fs::metadata(&executable).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(fs::read_to_string(executable).unwrap(), "worker-one");
}

#[test]
fn installing_a_build_again_makes_its_writable_directory_read_only() {
    let scratch = TestDirectory::new("writable");
    let store = store(&scratch.path().join("store"));
    let build = source(&scratch, "cedar");
    let id = install_unselected(&store, &build);
    let state = || {
        store
            .list(BuildVerificationMode::Full)
            .unwrap()
            .builds
            .remove(0)
            .state
    };
    make_tree_writable(&store.build_path(&id)).unwrap();
    assert_eq!(state(), BuildState::Publishing);

    let outcome = store.install(&build).unwrap();

    assert_eq!(outcome.disposition, BuildPublicationDisposition::Reused);
    assert_eq!(state(), BuildState::Ready);
}

#[test]
fn a_writable_directory_with_other_content_is_not_reused() {
    let scratch = TestDirectory::new("writable-tampered");
    let store = store(&scratch.path().join("store"));
    let build = source(&scratch, "cedar");
    let path = store.build_path(&install_unselected(&store, &build));
    make_tree_writable(&path).unwrap();
    fs::write(path.join("prefix/lib/libphp.a"), "tampered").unwrap();

    assert!(matches!(
        store.install(&build).unwrap_err(),
        BuildStoreError::Storage(BuildPublicationStoreError::UnsafePath { path: refused, reason })
            if refused.ends_with(path.file_name().unwrap()) && reason.contains("content")
    ));
}

#[test]
fn installing_a_release_repairs_only_its_own_damaged_copy() {
    let scratch = TestDirectory::new("release-repair");
    let store = store(&scratch.path().join("store"));
    let source = source(&scratch, "cedar");
    let installed = install_unselected(&store, &source);
    let path = store.build_path(&installed);
    make_tree_writable(&path).unwrap();
    fs::remove_file(path.join("worker")).unwrap();
    assert!(store.install(&source).is_err());
    let restored = store.install_release(&source, None).unwrap();
    assert_eq!(restored.build_id, installed);
    assert_eq!(
        fs::read(path.join("worker")).unwrap(),
        fs::read(source.join("worker")).unwrap()
    );
}

#[test]
fn a_store_with_a_generation_record_keeps_its_default_and_custom_build() {
    let scratch = TestDirectory::new("custom-selection");
    let root = scratch.path().join("store");
    let builds = store(&root);
    let id = install_unselected(&builds, &source(&scratch, "cedar"));
    fs::rename(root.join("by-id"), root.join("generations")).unwrap();
    fs::write(
        root.join("selection.toml"),
        format!("name = \"cedar\"\ngeneration = \"{id}\"\n"),
    )
    .unwrap();

    let upgraded = store(&root);
    assert_eq!(upgraded.default_build().unwrap().unwrap().build_id, id);
    assert_eq!(upgraded.lease_default().unwrap().unwrap().build_id(), &id);
    install_unselected(&upgraded, &source(&scratch, "pine"));
    assert!(upgraded.build_path(&id).is_dir());
    assert!(!root.join("by-id").exists());
}

#[test]
fn installing_identical_content_reuses_the_generation() {
    let scratch = TestDirectory::new("reuse");
    let store = store(&scratch.path().join("store"));
    let tree = source(&scratch, "same");
    let first = store.install(&tree).unwrap();
    let second = store.install(&tree).unwrap();
    let third = store
        .install_and_activate(&tree, BuildActivationMode::Initialize)
        .unwrap();

    assert_eq!(first.disposition, BuildPublicationDisposition::Published);
    assert_eq!(second.disposition, BuildPublicationDisposition::Reused);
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
        .install_and_activate(&source(&scratch, "second"), BuildActivationMode::Initialize)
        .unwrap_err();

    assert!(
        matches!(
            error,
            BuildStoreError::Storage(BuildPublicationStoreError::CurrentBuildExists { .. })
        ),
        "{error:?}"
    );

    let replaced = store
        .install_and_activate(
            &source(&scratch, "second"),
            BuildActivationMode::ReplaceCurrent,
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

    let listing = store.list(BuildVerificationMode::Structural).unwrap();

    assert_eq!(listing.current, CurrentBuild::Absent);
    assert_eq!(listing.builds.len(), 1);
    assert!(!listing.builds[0].selected);
    assert_eq!(listing.builds[0].state, BuildState::Ready);

    let prefix = BuildSelector::parse(&installed.as_str()[..12]).unwrap();
    let outcome = store.select(&prefix).unwrap();

    assert_eq!(outcome.build_id, installed);
    assert_eq!(outcome.previous, CurrentBuild::Absent);
    assert_eq!(outcome.disposition, BuildSelectDisposition::Switched);
    assert_eq!(
        current_target(&root),
        PathBuf::from("by-id").join(installed.as_str())
    );
    assert_eq!(
        store.select(&selector(&installed)).unwrap().disposition,
        BuildSelectDisposition::AlreadyCurrent
    );
}

/// A lookup in another process refuses a build whose files change while it reads.
#[test]
fn activating_a_finished_build_changes_none_of_its_files() {
    let scratch = TestDirectory::new("activate-finished");
    let store = store(&scratch.path().join("store"));
    let installed = install_unselected(&store, &source(&scratch, "cedar"));
    let build = store.build_path(&installed);
    let changed = || {
        ["", "worker", "prefix", "prefix/lib", "prefix/lib/libphp.a"].map(|path| {
            let metadata = fs::symlink_metadata(build.join(path)).unwrap();

            (path, metadata.ctime(), metadata.ctime_nsec())
        })
    };
    let finished = changed();

    store.select(&selector(&installed)).unwrap();

    assert_eq!(changed(), finished);
}

#[test]
fn a_stray_file_that_appears_during_an_activation_is_ignored() {
    let scratch = TestDirectory::new("stray-during-activation");
    let root = scratch.path().join("store");
    let current = install_current(&store(&root), &source(&scratch, "cedar"));
    let store = BuildStore::open(&root, |path: &Path| {
        if path.ends_with(current.as_str()) {
            fs::write(root.join("by-id/.DS_Store"), "stray")?;
        }
        ensure_valid_build(path)
    })
    .unwrap();

    let replaced = store
        .install_and_activate(
            &source(&scratch, "pine"),
            BuildActivationMode::ReplaceCurrent,
        )
        .unwrap();

    assert_eq!(replaced.previous.as_ref(), Some(&current));
}

#[test]
fn a_names_file_that_links_to_another_file_in_the_store_is_refused() {
    let scratch = TestDirectory::new("linked-names");
    let root = scratch.path().join("store");
    let store = store(&root);
    store
        .install_named(
            &source(&scratch, "cedar"),
            &BuildName::parse("custom-cedar").unwrap(),
        )
        .unwrap();
    fs::rename(root.join("names.toml"), root.join("other.toml")).unwrap();
    std::os::unix::fs::symlink("other.toml", root.join("names.toml")).unwrap();

    let error = store.named_builds().unwrap_err();

    assert_eq!(error.code(), "store_failed");
}

#[test]
fn listing_and_leasing_work_while_a_publisher_holds_the_lock() {
    let scratch = TestDirectory::new("read-while-locked");
    let root = scratch.path().join("store");
    let store = store(&root);
    let current = install_current(&store, &source(&scratch, "held"));
    let other = install_unselected(&store, &source(&scratch, "other"));
    let _lock = hold_publication_lock(&root);

    let listing = store.list(BuildVerificationMode::Full).unwrap();

    assert_eq!(listing.builds.len(), 2);
    assert!(
        listing
            .builds
            .iter()
            .all(|entry| entry.verification == Some(BuildVerification::Verified))
    );
    assert_eq!(listing.current, CurrentBuild::Selected(current.clone()));

    assert_eq!(store.lease_current().unwrap().build_id(), &current);

    let dry_run = store.clean(BuildCleanMode::DryRun).unwrap();

    assert_eq!(dry_run.removed, [other]);
}

#[test]
fn reading_never_creates_recovers_or_deletes_anything() {
    let scratch = TestDirectory::new("read-only");
    let root = scratch.path().join("absent");
    let store = store(&root);
    let listing = store.list(BuildVerificationMode::Full).unwrap();

    assert!(listing.builds.is_empty());
    assert_eq!(listing.current, CurrentBuild::Absent);
    assert!(!root.exists());
    assert!(matches!(
        store.select(&BuildSelector::parse("a".repeat(12)).unwrap()),
        Err(BuildStoreError::NotFound { .. })
    ));
    let error = store.lease_current().unwrap_err();
    assert!(
        error.to_string().contains("no current generation"),
        "{error}"
    );
    assert!(
        store
            .clean(BuildCleanMode::default())
            .unwrap()
            .removed
            .is_empty()
    );
    assert!(!root.exists());

    let live = scratch.path().join("live");
    let live_store = self::store(&live);
    install_current(&live_store, &source(&scratch, "live"));

    let orphan_stage = live.join("staging/.stage-abandoned");
    fs::create_dir(&orphan_stage).unwrap();
    fs::write(orphan_stage.join("partial"), b"partial").unwrap();
    let transaction = write_transaction(
        &live,
        ".txn-unfinished",
        serde_json::json!({
            "schema_version": 3,
            "build_id": "a".repeat(64),
            "previous": null,
            "replace_current": false,
            "activate": false,
        }),
    );

    let listing = live_store.list(BuildVerificationMode::Structural).unwrap();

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

    // The fabricated names are not digests, so the refusal names the build that was found.
    let find = |text: &str| match store.select(&BuildSelector::parse(text).unwrap()) {
        Err(BuildStoreError::IdentityMismatch { build_id, .. }) => Ok(build_id),
        Err(error) => Err(error),
        Ok(outcome) => panic!("{outcome:?}"),
    };

    let ambiguous = find("aaaaaaaaaaaa").unwrap_err();

    assert_eq!(
        ambiguous.to_string(),
        format!("`aaaaaaaaaaaa` matches 2 PHP builds: {first}, {second}")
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

    assert_eq!(find("aaaaaaaaaaaa0").unwrap().as_str(), first);
    assert_eq!(find("bbbbbbbbbbbb").unwrap().as_str(), third);
    assert_eq!(find(&second).unwrap().as_str(), second);
    assert!(matches!(
        find("cccccccccccc").unwrap_err(),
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
            "schema_version": 3,
            "build_id": second.as_str(),
            "previous": first.as_str(),
            "replace_current": true,
            "activate": true,
        }),
    );

    assert_eq!(
        current_target(&root),
        PathBuf::from("by-id").join(first.as_str())
    );

    let outcome = store.select(&selector(&second)).unwrap();

    assert_eq!(outcome.disposition, BuildSelectDisposition::AlreadyCurrent);
    assert_eq!(outcome.previous, CurrentBuild::Selected(second.clone()));
    assert!(!transaction.exists());
    assert_eq!(
        current_target(&root),
        PathBuf::from("by-id").join(second.as_str())
    );
}

#[test]
fn a_non_activating_transaction_publishes_without_touching_current() {
    let scratch = TestDirectory::new("install-resume");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = install_current(&store, &source(&scratch, "first"));
    let staged = scratch.path().join("staged");

    write_build(&staged, "interrupted");

    let interrupted = id(&canonical_digest(&staged));
    let transaction = write_transaction(
        &root,
        ".txn-install",
        serde_json::json!({
            "schema_version": 3,
            "build_id": interrupted.as_str(),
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
        PathBuf::from("by-id").join(first.as_str())
    );
    assert!(listing_ids(&store).contains(&interrupted.as_str().to_owned()));
    assert_eq!(
        entry(&store, &interrupted, BuildVerificationMode::Full).verification,
        Some(BuildVerification::Verified)
    );
}

#[test]
fn a_non_activating_transaction_that_declares_a_switch_is_retained() {
    let scratch = TestDirectory::new("install-inconsistent");
    let root = scratch.path().join("store");
    let store = store(&root);
    let staged = scratch.path().join("staged");

    write_build(&staged, "inconsistent");

    let generation = id(&canonical_digest(&staged));
    let transaction = write_transaction(
        &root,
        ".txn-inconsistent",
        serde_json::json!({
            "schema_version": 3,
            "build_id": generation.as_str(),
            "previous": null,
            "replace_current": true,
            "activate": false,
        }),
    );

    fs::rename(&staged, transaction.join("stage")).unwrap();

    let error = store.install(&source(&scratch, "other")).unwrap_err();

    assert!(
        matches!(
            error,
            BuildStoreError::Storage(BuildPublicationStoreError::TransactionRetained { .. })
        ),
        "{error:?}"
    );
    assert!(transaction.is_dir());
}

#[test]
fn a_transaction_that_recorded_nothing_is_discarded_and_blocks_no_command() {
    // The writer creates `transactions/.txn-*`, writes `.intent.json.tmp` and
    // renames it to `intent.json`. A kill or a power loss before the rename
    // leaves an empty directory or a temporary file with any part of the text.
    for (label, staged_intent) in [
        ("empty-directory", None),
        ("empty-staged-intent", Some("")),
        ("torn-staged-intent", Some("{\"schema_ver")),
    ] {
        let scratch = TestDirectory::new(label);
        let root = scratch.path().join("store");
        let store = store(&root);
        let current = install_current(&store, &source(&scratch, "kept"));
        let interrupted = |name: &str| {
            let transaction = root.join("transactions").join(name);

            fs::create_dir(&transaction).unwrap();

            if let Some(text) = staged_intent {
                fs::write(transaction.join(".intent.json.tmp"), text).unwrap();
            }

            transaction
        };

        let transaction = interrupted(".txn-1-1");

        assert_eq!(
            store
                .list(BuildVerificationMode::Structural)
                .unwrap()
                .pending_transactions,
            1,
            "{label}"
        );

        store.clean(BuildCleanMode::default()).unwrap();

        assert!(!transaction.exists(), "{label}: gc left the transaction");

        let transaction = interrupted(".txn-1-2");
        let outcome = store.select(&selector(&current)).unwrap();

        assert_eq!(
            outcome.disposition,
            BuildSelectDisposition::AlreadyCurrent,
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
                .list(BuildVerificationMode::Structural)
                .unwrap()
                .pending_transactions,
            0,
            "{label}"
        );
    }
}

#[test]
fn an_entry_the_store_did_not_create_is_skipped_and_named() {
    let scratch = TestDirectory::new("strays");
    let root = scratch.path().join("store");
    let store = store(&root);
    let current = install_current(&store, &source(&scratch, "current"));
    let mut strays = Vec::new();
    for (directory, prefix) in [
        ("by-id", ".retired-"),
        ("staging", ".stage-"),
        ("transactions", ".txn-"),
    ] {
        let path = root.join(directory);
        let file = format!("{prefix}file");
        let link = format!("{prefix}link");
        fs::write(path.join(".DS_Store"), b"finder").unwrap();
        fs::write(path.join(&file), b"file").unwrap();
        fs::create_dir(path.join("notes")).unwrap();
        std::os::unix::fs::symlink(scratch.path(), path.join(&link)).unwrap();
        strays
            .extend([".DS_Store", &file, &link, "notes"].map(|name| format!("{directory}/{name}")));
    }

    install_unselected(&store, &source(&scratch, "second"));
    store.select(&selector(&current)).unwrap();
    store.clean(BuildCleanMode::default()).unwrap();

    let listing = store.list(BuildVerificationMode::Structural).unwrap();
    assert_eq!(listing.unrecognized, strays);
    assert_eq!(listing.pending_transactions, 0);
    for stray in strays {
        assert!(root.join(&stray).symlink_metadata().is_ok(), "{stray}");
    }
}

#[test]
fn collection_keeps_a_generation_name_that_is_not_a_directory_and_says_what_it_is() {
    let scratch = TestDirectory::new("not-a-directory");
    let store = store(&scratch.path().join("store"));
    install_current(&store, &source(&scratch, "current"));
    let file = id(&"1".repeat(64));
    let link = id(&"2".repeat(64));
    fs::write(store.build_path(&file), b"file").unwrap();
    std::os::unix::fs::symlink(scratch.path(), store.build_path(&link)).unwrap();

    let kept = store.clean(BuildCleanMode::default()).unwrap().kept;

    for (build, reason) in [
        (file, "is not a directory"),
        (link, "is a symbolic link, not a directory"),
    ] {
        assert!(
            kept.iter()
                .any(|kept| kept.build_id == build && kept.reason.reason() == Some(reason)),
            "{kept:?}"
        );
    }
}

#[test]
fn a_transaction_with_a_torn_intent_or_extra_content_is_still_retained() {
    for (label, intent, extra) in [
        ("torn-intent", Some(&b"{\"schema_ver"[..]), None),
        ("empty-intent", Some(&b""[..]), None),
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

        let error = store.clean(BuildCleanMode::default()).unwrap_err();

        assert!(
            matches!(
                error,
                BuildStoreError::Storage(BuildPublicationStoreError::TransactionRetained { .. })
            ),
            "{label}: {error:?}"
        );
        assert!(transaction.is_dir(), "{label}");
    }
}

#[test]
fn a_stale_or_inconsistent_intent_is_refused_without_bricking_the_read_path() {
    for (label, intent) in [
        (
            "unknown-schema",
            serde_json::json!({
                "schema_version": 4,
                "build_id": "a".repeat(64),
                "previous": null,
                "replace_current": false,
                "activate": true,
            }),
        ),
        (
            "without-activate",
            serde_json::json!({
                "schema_version": 3,
                "build_id": "a".repeat(64),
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
            store.install(&source(&scratch, "new")).unwrap_err(),
            store.select(&selector(&current)).unwrap_err(),
            store.clean(BuildCleanMode::default()).unwrap_err(),
        ] {
            assert!(
                matches!(
                    error,
                    BuildStoreError::Storage(
                        BuildPublicationStoreError::TransactionRetained { .. }
                    )
                ),
                "{label}: {error:?}"
            );
        }

        let listing = store.list(BuildVerificationMode::Full).unwrap();

        assert_eq!(listing.pending_transactions, 1, "{label}");
        assert_eq!(listing.builds.len(), 1, "{label}");
        assert!(store.lease_current().is_ok(), "{label}");
        assert!(transaction.is_dir(), "{label}");

        fs::remove_dir_all(&transaction).unwrap();
        store.clean(BuildCleanMode::default()).unwrap();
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
        &root.join("by-id").join(bad.as_str()),
        "prefix/lib/libphp.a",
        "swapped bytes",
    );

    let cheap = entry(&store, &bad, BuildVerificationMode::Structural);

    assert_eq!(cheap.state, BuildState::Ready);
    assert_eq!(cheap.verification, None);

    match entry(&store, &bad, BuildVerificationMode::Full).verification {
        Some(BuildVerification::IdentityMismatch { actual }) => {
            assert_eq!(
                actual.as_str(),
                canonical_digest(&root.join("by-id").join(bad.as_str()))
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
        PathBuf::from("by-id").join(good.as_str())
    );
}

#[test]
fn a_generation_whose_name_is_not_its_digest_is_never_selectable() {
    let scratch = TestDirectory::new("foreign-id");
    let root = scratch.path().join("store");
    let store = store(&root);
    let foreign = "d".repeat(64);

    fabricate(&root, &foreign, "foreign");

    assert!(matches!(
        entry(&store, &id(&foreign), BuildVerificationMode::Full).verification,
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
    let path = root.join("by-id").join(&name);

    fs::create_dir_all(path.join("prefix")).unwrap();
    fs::write(path.join("prefix/other"), b"no archive").unwrap();
    make_tree_read_only(&path).unwrap();

    match entry(&store, &id(&name), BuildVerificationMode::Full).verification {
        Some(BuildVerification::Invalid { reason }) => {
            assert!(reason.contains("libphp.a"), "{reason}");
        }
        other => panic!("{other:?}"),
    }

    assert!(matches!(
        store
            .install(&scratch.path().join("no-such-source"))
            .unwrap_err(),
        BuildStoreError::Identity { .. }
    ));

    let unstructured = scratch.path().join("unstructured");

    fs::create_dir_all(&unstructured).unwrap();
    fs::write(unstructured.join("readme"), b"nothing runnable").unwrap();

    assert!(matches!(
        store.install(&unstructured).unwrap_err(),
        BuildStoreError::Validation { .. }
    ));
    assert!(listing_ids(&store).iter().all(|listed| listed == &name));
}

#[test]
fn a_generation_whose_name_already_exists_is_never_overwritten() {
    let scratch = TestDirectory::new("no-replace");
    let source = source(&scratch, "spruce");
    let probe = store(&scratch.path().join("probe"));
    let id = probe.install(&source).unwrap().build_id;
    let store = store(&scratch.path().join("builds"));
    let occupied = store.build_path(&id);
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join("squatter.txt"), "squatter").unwrap();

    let error = store.install(&source).unwrap_err();

    assert_eq!(error.code(), "store_failed", "{error}");
    let message = error.to_string();
    assert!(message.contains(occupied.to_str().unwrap()), "{message}");
    assert!(message.contains("libphp.a"), "{message}");
    assert_eq!(directory_names(&occupied), ["squatter.txt"]);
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

    let preview = store.clean(BuildCleanMode::DryRun).unwrap();

    assert_eq!(preview.removed, std::slice::from_ref(&stale));
    assert!(
        preview
            .kept
            .iter()
            .all(|kept| kept.build_id.as_str() != unfrozen)
    );
    assert!(unfrozen_path.is_dir());

    let report = store.clean(BuildCleanMode::default()).unwrap();
    let mut retired = report
        .removed
        .iter()
        .map(|generation| generation.as_str().to_owned())
        .collect::<Vec<_>>();

    retired.sort();

    let mut expected = vec![stale.as_str().to_owned(), unfrozen];

    expected.sort();

    assert_eq!(retired, expected);
    assert!(root.join("by-id").join(current.as_str()).is_dir());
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
    fs::create_dir(root.join("by-id/.retired-ffff-0")).unwrap();
    fs::create_dir(root.join("by-id/not-an-id")).unwrap();

    let listing = store.list(BuildVerificationMode::Structural).unwrap();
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
    assert_eq!(listing.unrecognized, ["by-id/not-an-id"]);
    assert_eq!(listing.builds.len(), 3);

    for name in [&publishing, &damaged] {
        let error = store.select(&selector(&id(name))).unwrap_err();

        assert!(
            matches!(error, BuildStoreError::BuildNotReady { .. }),
            "{error:?}"
        );
    }
}

#[test]
fn a_tampered_current_is_recovered_through_lenient_select() {
    let scratch = TestDirectory::new("lenient-select");
    let root = scratch.path().join("store");
    let store = store(&root);
    let broken = install_current(&store, &source(&scratch, "broken"));
    let healthy = install_unselected(&store, &source(&scratch, "healthy"));

    tamper(
        &root.join("by-id").join(broken.as_str()),
        "prefix/lib/libphp.a",
        "tampered",
    );

    let strict = store
        .install_and_activate(
            &source(&scratch, "third"),
            BuildActivationMode::ReplaceCurrent,
        )
        .unwrap_err();
    let unactivated = install_unselected(&store, &source(&scratch, "unactivated"));

    assert_ne!(unactivated, healthy);

    assert!(
        matches!(
            strict,
            BuildStoreError::Storage(BuildPublicationStoreError::UnsafePath { .. })
        ),
        "{strict:?}"
    );

    let outcome = store.select(&selector(&healthy)).unwrap();

    assert_eq!(outcome.disposition, BuildSelectDisposition::Switched);
    assert_eq!(outcome.previous, CurrentBuild::Selected(broken));
    assert_eq!(
        current_target(&root),
        PathBuf::from("by-id").join(healthy.as_str())
    );
    store
        .install_and_activate(
            &source(&scratch, "third"),
            BuildActivationMode::ReplaceCurrent,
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
                std::os::unix::fs::symlink(format!("by-id/{healthy}/prefix"), root.join("current"))
                    .unwrap();
            }
        }

        let error = store.clean(BuildCleanMode::default()).unwrap_err();

        assert!(
            matches!(error, BuildStoreError::CurrentUnusable { .. }),
            "{label}: {error:?}"
        );
        assert_eq!(listing_ids(&store), [healthy.as_str()], "{label}");
        assert!(matches!(
            store
                .list(BuildVerificationMode::Structural)
                .unwrap()
                .current,
            CurrentBuild::Damaged { target: None, .. }
        ));
        assert!(matches!(
            store.lease_current().unwrap_err(),
            BuildStoreError::CurrentUnusable { .. }
        ));

        let outcome = store.select(&selector(&healthy)).unwrap();

        assert_eq!(
            outcome.disposition,
            BuildSelectDisposition::Switched,
            "{label}"
        );
        assert!(matches!(
            outcome.previous,
            CurrentBuild::Damaged { target: None, .. }
        ));
        assert_eq!(
            current_target(&root),
            PathBuf::from("by-id").join(healthy.as_str()),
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
    let broken_path = root.join("by-id").join(broken.as_str());

    make_tree_writable(&broken_path).unwrap();
    fs::remove_file(broken_path.join("prefix/lib/libphp.a")).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", broken_path.join("prefix/lib/libphp.a")).unwrap();
    make_tree_read_only(&broken_path).unwrap();

    let report = store.clean(BuildCleanMode::default()).unwrap();

    assert_eq!(report.removed, [spare]);
    assert!(matches!(
        report.current,
        CurrentBuild::Damaged { target: Some(ref target), .. } if target == &broken
    ));
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].build_id, broken);
    assert_eq!(report.kept[0].reason, BuildKeepReason::Current);
    assert!(broken_path.is_dir());
}

#[test]
fn a_lease_blocks_collection_of_a_formerly_current_generation_until_it_drops() {
    let scratch = TestDirectory::new("lease-gc");
    let root = scratch.path().join("store");
    let store = store(&root);
    let first = install_current(&store, &source(&scratch, "first"));
    let lease = store.lease_current().unwrap();

    assert_eq!(lease.build_id(), &first);
    assert_eq!(lease.path(), root.join("by-id").join(first.as_str()));

    let second = install_current(&store, &source(&scratch, "second"));
    let report = store.clean(BuildCleanMode::default()).unwrap();

    assert!(report.removed.is_empty());
    assert_eq!(report.kept.len(), 2);
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == first && kept.reason == BuildKeepReason::Leased)
    );
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == second && kept.reason == BuildKeepReason::Current)
    );
    assert!(lease.path().is_dir());

    drop(lease);

    let report = store.clean(BuildCleanMode::default()).unwrap();

    assert_eq!(report.removed, std::slice::from_ref(&first));
    assert_eq!(listing_ids(&store), [second.as_str()]);
    assert!(!root.join("by-id").join(first.as_str()).exists());
}

#[test]
fn a_second_open_of_a_leased_directory_conflicts_with_an_exclusive_lock() {
    let scratch = TestDirectory::new("lease-conflict");
    let root = scratch.path().join("store");
    let store = store(&root);

    install_current(&store, &source(&scratch, "leased"));

    let lease = store.lease_current().unwrap();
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
    fs::set_permissions(root.join("by-id"), fs::Permissions::from_mode(0o555)).unwrap();

    let lease = store.lease_current().unwrap();
    let listing = store.list(BuildVerificationMode::Full).unwrap();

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
    let lease = store.lease_current().unwrap();
    let current = install_current(&store, &source(&scratch, "current"));

    let before = snapshot(&root);
    let preview = store.clean(BuildCleanMode::DryRun).unwrap();

    assert!(preview.is_dry_run());
    assert_eq!(preview.removed, std::slice::from_ref(&stale));
    assert_eq!(preview.kept.len(), 2);
    assert_eq!(snapshot(&root), before);

    let report = store.clean(BuildCleanMode::default()).unwrap();

    assert!(!report.is_dry_run());
    assert_eq!(report.removed, std::slice::from_ref(&stale));
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == leased && kept.reason == BuildKeepReason::Leased)
    );
    assert!(
        report
            .kept
            .iter()
            .any(|kept| kept.build_id == current && kept.reason == BuildKeepReason::Current)
    );

    let mut remaining = vec![leased.as_str().to_owned(), current.as_str().to_owned()];

    remaining.sort();

    assert_eq!(directory_names(&root.join("by-id")), remaining);
    assert_eq!(
        current_target(&root),
        PathBuf::from("by-id").join(current.as_str())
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
            "schema_version": 3,
            "build_id": "9".repeat(64),
            "previous": null,
            "replace_current": true,
            "activate": true,
        }),
    );

    write_build(
        &transaction.join("stage"),
        "content that is not the declared digest",
    );

    let error = store.clean(BuildCleanMode::default()).unwrap_err();

    assert!(
        matches!(
            error,
            BuildStoreError::Storage(BuildPublicationStoreError::TransactionRetained { .. })
        ),
        "{error:?}"
    );

    let mut expected = vec![current.as_str().to_owned(), spare.as_str().to_owned()];

    expected.sort();

    assert_eq!(directory_names(&root.join("by-id")), expected);
}

/// Sets up a store whose first generation was current, then replaced.
fn store_with_one_stale_build(label: &str) -> (TestDirectory, PathBuf, Store, BuildId, BuildId) {
    let scratch = TestDirectory::new(label);
    let root = scratch.path().join("store");
    let store = store(&root);
    let stale = install_current(&store, &source(&scratch, "stale"));
    let current = install_current(&store, &source(&scratch, "current"));

    (scratch, root, store, stale, current)
}

#[test]
fn collection_removes_the_php_link_with_its_build() {
    let (scratch, root, store, stale, current) = store_with_one_stale_build("php-links");
    let leased = install_unselected(&store, &source(&scratch, "leased"));
    let lease = store.lease_build_worker(&leased).unwrap();
    let link = |id: &BuildId| store.lease_build_worker(id).unwrap().php_entry().unwrap();
    let links = [&stale, &current, &leased].map(link);
    fs::write(root.join("php").join(stale.as_str()).join(".DS_Store"), "").unwrap();
    let stray = "0".repeat(64);
    fs::write(root.join("php").join(&stray), "kept").unwrap();

    store.clean(BuildCleanMode::DryRun).unwrap();
    assert!(links.iter().all(|link| link.exists()));

    store.clean(BuildCleanMode::default()).unwrap();
    let mut kept = vec![current.as_str(), leased.as_str(), stray.as_str()];
    kept.sort_unstable();
    assert_eq!(directory_names(&root.join("php")), kept);
    assert!(links[1].exists() && links[2].exists());
    drop(lease);
}

#[test]
fn collection_records_a_php_link_it_cannot_remove_and_goes_on() {
    let (_scratch, root, store, stale, current) = store_with_one_stale_build("locked-php-link");
    for id in [&stale, &current] {
        store.lease_build_worker(id).unwrap().php_entry().unwrap();
    }
    let link = root.join("php").join(stale.as_str());
    fs::set_permissions(&link, fs::Permissions::from_mode(0o555)).unwrap();

    let report = store.clean(BuildCleanMode::Apply).unwrap();
    let again = store.clean(BuildCleanMode::Apply).unwrap();

    assert_eq!(report.removed, std::slice::from_ref(&stale));
    assert_eq!(report.leftovers.len(), 1);
    assert_eq!(report.leftovers[0].name, format!("php/{stale}"));
    assert!(matches!(
        &report.leftovers[0].outcome,
        CleanLeftoverOutcome::NotRemoved { reason } if reason.contains("Permission denied")
    ));
    assert_eq!(again.leftovers, report.leftovers);

    fs::set_permissions(&link, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        store
            .clean(BuildCleanMode::Apply)
            .unwrap()
            .leftovers
            .is_empty()
    );
    assert_eq!(directory_names(&root.join("php")), [current.as_str()]);
}

#[test]
fn a_php_directory_that_cannot_be_read_stops_a_collection_before_it_removes_builds() {
    let (_scratch, root, store, stale, _) = store_with_one_stale_build("php-is-a-file");
    fs::write(root.join("php"), "stray").unwrap();

    let refused = store.clean(BuildCleanMode::Apply).unwrap_err();

    assert!(
        refused.to_string().contains("is not a directory"),
        "{refused}"
    );
    assert!(store.build_path(&stale).is_dir());
}

/// Renames a build as `clean` does, which first makes its directory writable:
/// macOS 15 renames no other directory.
fn retire(build: &Path, retired: &Path) {
    fs::set_permissions(build, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(build, retired).unwrap();
}

#[test]
fn an_interrupted_retirement_is_finished_by_the_next_collection() {
    for state in ["renamed", "thawed", "partly-deleted"] {
        let (scratch, root, store, stale, current) = store_with_one_stale_build(state);
        let generations = root.join("by-id");
        let retired = generations.join(format!(".retired-{stale}-0"));

        retire(&store.build_path(&stale), &retired);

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
                .list(BuildVerificationMode::Full)
                .unwrap()
                .unrecognized
                .is_empty()
        );
        assert!(matches!(
            store.select(&selector(&stale)),
            Err(BuildStoreError::NotFound { .. })
        ));

        store
            .install(&source(&scratch, "installed-while-retired"))
            .unwrap();

        let preview = store.clean(BuildCleanMode::DryRun).unwrap();

        assert_eq!(preview.leftovers.len(), 1, "{state}");
        assert_eq!(
            preview.leftovers[0].outcome,
            CleanLeftoverOutcome::WouldRemove,
            "{state}"
        );
        assert!(retired.exists());

        let report = store.clean(BuildCleanMode::default()).unwrap();

        assert_eq!(report.leftovers.len(), 1, "{state}");
        assert_eq!(
            report.leftovers[0].outcome,
            CleanLeftoverOutcome::Removed,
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
    let (_scratch, root, store, stale, current) = store_with_one_stale_build("leftover-leased");
    let generations = root.join("by-id");
    let retired = generations.join(format!(".retired-{current}-0"));
    let lease = store.lease_current().unwrap();

    retire(&store.build_path(&current), &retired);

    let report = store.clean(BuildCleanMode::default()).unwrap();

    assert_eq!(report.removed, [stale]);
    assert_eq!(report.leftovers.len(), 1);
    assert_eq!(report.leftovers[0].outcome, CleanLeftoverOutcome::Leased);
    assert!(retired.is_dir());
    assert!(lease.path().parent().is_some());

    drop(lease);

    let report = store.clean(BuildCleanMode::default()).unwrap();

    assert_eq!(report.leftovers[0].outcome, CleanLeftoverOutcome::Removed);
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
        store.clean(BuildCleanMode::default()).unwrap().removed,
        std::slice::from_ref(&stale)
    );

    let outcome = store.install(&tree).unwrap();

    assert_eq!(outcome.build_id, stale);
    assert_eq!(outcome.disposition, BuildPublicationDisposition::Published);
    assert_eq!(
        entry(&store, &stale, BuildVerificationMode::Full).verification,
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

    let error = store.install(&tree).unwrap_err();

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
        store.install(&tree).unwrap_err(),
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
        store.clean(BuildCleanMode::DryRun).unwrap();
        store.list(BuildVerificationMode::Structural).unwrap();
        drop(hold_publication_lock(&root));
    }

    write_build(&building, "finished");
    store
        .install_and_activate(&building, BuildActivationMode::ReplaceCurrent)
        .unwrap();
    drop(hold_publication_lock(&root));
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
                let installed = install_current(&store, tree);

                match store.select(&selector(&installed)) {
                    Ok(_)
                    | Err(BuildStoreError::NotFound { .. })
                    | Err(BuildStoreError::BuildMissing { .. }) => {}
                    Err(other) => panic!("select: {other:?}"),
                }
            }
        });
        scope.spawn(|| {
            let mut collections = 0;

            while collections < 30 {
                match store.clean(BuildCleanMode::default()) {
                    Err(BuildStoreError::Storage(BuildPublicationStoreError::PublisherBusy {
                        ..
                    })) => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Ok(report) => assert!(
                        report
                            .kept
                            .iter()
                            .any(|kept| kept.reason == BuildKeepReason::Current)
                            || report.current == CurrentBuild::Absent
                    ),
                    Err(other) => panic!("gc: {other:?}"),
                }
                collections += 1;
            }
        });
        scope.spawn(|| {
            for _ in 0..40 {
                match store.lease_current() {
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

    let listing = store.list(BuildVerificationMode::Full).unwrap();

    assert!(matches!(listing.current, CurrentBuild::Selected(_)));
    assert!(listing.builds.iter().all(|entry: &BuildEntry| {
        entry.state == BuildState::Ready && entry.verification == Some(BuildVerification::Verified)
    }));
    assert_eq!(listing.pending_transactions, 0);
    assert!(
        directory_names(&root.join("by-id"))
            .iter()
            .all(|name| !name.starts_with(".retired-"))
    );
    assert!(directory_names(&root.join("staging")).is_empty());
}
