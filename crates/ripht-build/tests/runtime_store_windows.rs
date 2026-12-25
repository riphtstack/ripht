#![cfg(windows)]

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use ripht_build::{
    BuildId, BuildName, BuildSelection, BuildSelector, BuildState, BuildStore, BuildStoreError,
    BuildVerification, CurrentBuild, RuntimeActivationMode, RuntimePublicationDisposition,
    RuntimePublicationStoreError, RuntimeVerification,
};
use sha2::{Digest, Sha256};

type Validator = fn(&Path) -> io::Result<()>;
type Store = BuildStore<Validator>;

/// A temporary directory removed on drop after clearing the read-only attribute
/// a published generation leaves on every file.
struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        let directory = tempfile::Builder::new()
            .prefix(&format!("ripht-build-{label}-"))
            .tempdir()
            .unwrap();

        Self(directory.keep())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        make_tree_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_tree_writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };

    if metadata.file_type().is_symlink() {
        return;
    }

    if metadata.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            make_tree_writable(&entry.unwrap().path());
        }
    } else {
        let mut permissions = metadata.permissions();

        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "the test removes the frozen tree it published"
        )]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions).unwrap();
    }
}

fn validate_runtime(path: &Path) -> io::Result<()> {
    match fs::metadata(path.join("prefix/lib/php8.lib")) {
        Ok(metadata) if metadata.len() > 0 => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "php8.lib is missing or empty",
            ));
        }
    }

    fs::metadata(path.join("worker.exe"))
        .map(|_| ())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "worker.exe is missing"))
}

fn store(root: &Path) -> Store {
    let validator: Validator = validate_runtime;

    BuildStore::open(root, validator).unwrap()
}

fn source(parent: &TestDirectory, label: &str) -> PathBuf {
    let path = parent.path().join(format!("source-{label}"));

    fs::create_dir_all(path.join("prefix/lib")).unwrap();
    fs::write(path.join("prefix/lib/php8.lib"), label).unwrap();
    fs::write(path.join("worker.exe"), format!("worker-{label}")).unwrap();
    fs::write(path.join("README.txt"), format!("notes-{label}")).unwrap();

    path
}

fn name(text: &str) -> BuildName {
    BuildName::parse(text).unwrap()
}

/// The canonical digest with Windows' executable rule: a regular file whose name
/// ends in `.exe`, in any ASCII case.
fn windows_digest(root: &Path) -> String {
    let mut entries = Vec::new();
    collect_entries(root, "", &mut entries);
    entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));

    let mut digest = Sha256::new();
    digest.update(13_u64.to_be_bytes());
    digest.update(b"ripht.tree.v1");

    for (path, kind, executable, content) in entries {
        digest.update([kind]);
        digest.update((path.len() as u64).to_be_bytes());
        digest.update(path.as_bytes());
        digest.update([u8::from(executable)]);
        digest.update((content.len() as u64).to_be_bytes());
        digest.update(&content);
    }

    format!("{:x}", digest.finalize())
}

fn collect_entries(root: &Path, prefix: &str, out: &mut Vec<(String, u8, bool, Vec<u8>)>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };

        if entry.file_type().unwrap().is_dir() {
            out.push((path.clone(), b'd', false, Vec::new()));
            collect_entries(&entry.path(), &path, out);
        } else {
            let executable = name.to_ascii_lowercase().ends_with(".exe");
            out.push((path, b'f', executable, fs::read(entry.path()).unwrap()));
        }
    }
}

fn read_only_files(root: &Path) -> Vec<(PathBuf, bool)> {
    let mut files = Vec::new();

    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();

        if entry.file_type().unwrap().is_dir() {
            files.extend(read_only_files(&entry.path()));
        } else {
            let read_only = entry.metadata().unwrap().permissions().readonly();
            files.push((entry.path(), read_only));
        }
    }

    files
}

#[test]
fn install_publishes_a_frozen_read_only_generation_named_by_its_windows_digest() {
    let fixture = TestDirectory::new("install");
    let source = source(&fixture, "cedar");
    fs::write(source.join("prefix/helper.EXE"), "helper").unwrap();
    let store = store(&fixture.path().join("builds"));

    let outcome = store.install(&source, None).unwrap();

    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(outcome.previous, None);
    assert_eq!(outcome.build_id.as_str(), windows_digest(&source));

    let generation = store.generation_path(&outcome.build_id);
    let files = read_only_files(&generation);
    assert_eq!(files.len(), 4);
    assert!(files.iter().all(|(_, read_only)| *read_only), "{files:?}");
    assert!(fs::write(generation.join("worker.exe"), "replaced").is_err());

    let listing = store.list(RuntimeVerification::Full).unwrap();
    assert_eq!(listing.current, CurrentBuild::Absent);
    assert_eq!(listing.builds.len(), 1);
    assert_eq!(listing.builds[0].id, outcome.build_id);
    assert_eq!(listing.builds[0].state, BuildState::Ready);
    assert_eq!(
        listing.builds[0].verification,
        Some(BuildVerification::Verified)
    );

    let root = fixture.path().join("builds");
    for managed in ["staging", "transactions"] {
        assert_eq!(
            fs::read_dir(root.join(managed)).unwrap().count(),
            0,
            "{managed}"
        );
    }

    let shown = store
        .show(
            &BuildSelector::parse(&outcome.build_id.as_str()[..12]).unwrap(),
            RuntimeVerification::Structural,
        )
        .unwrap();
    assert_eq!(shown.id, outcome.build_id);
    assert_eq!(shown.state, BuildState::Ready);
    assert!(!shown.selected);
}

#[test]
fn a_freshly_copied_executable_publishes_while_real_time_scanning_reads_it() {
    let fixture = TestDirectory::new("scanned");
    let source = source(&fixture, "larch");
    fs::copy(std::env::current_exe().unwrap(), source.join("worker.exe")).unwrap();
    // A fresh hash keeps the scanner from reusing a cached verdict.
    fs::OpenOptions::new()
        .append(true)
        .open(source.join("worker.exe"))
        .unwrap()
        .write_all(std::process::id().to_string().as_bytes())
        .unwrap();
    let store = store(&fixture.path().join("builds"));

    let outcome = store.install(&source, None).unwrap();

    assert_eq!(outcome.build_id.as_str(), windows_digest(&source));
    assert_eq!(
        fs::read(store.generation_path(&outcome.build_id).join("worker.exe")).unwrap(),
        fs::read(source.join("worker.exe")).unwrap()
    );
}

#[test]
fn installing_the_same_tree_twice_reuses_the_generation() {
    let fixture = TestDirectory::new("reuse");
    let first = source(&fixture, "pine");
    let copy = fixture.path().join("copy");
    fs::create_dir_all(copy.join("prefix/lib")).unwrap();
    fs::copy(
        first.join("prefix/lib/php8.lib"),
        copy.join("prefix/lib/php8.lib"),
    )
    .unwrap();
    fs::copy(first.join("worker.exe"), copy.join("worker.exe")).unwrap();
    fs::copy(first.join("README.txt"), copy.join("README.txt")).unwrap();
    let store = store(&fixture.path().join("builds"));

    let published = store.install(&first, None).unwrap();
    let reused = store.install(&copy, None).unwrap();

    assert_eq!(
        published.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(reused.disposition, RuntimePublicationDisposition::Reused);
    assert_eq!(reused.build_id, published.build_id);
    assert_eq!(
        store
            .list(RuntimeVerification::Structural)
            .unwrap()
            .builds
            .len(),
        1
    );
}

#[test]
fn a_source_holding_a_hard_link_or_a_link_is_refused_before_anything_is_published() {
    let fixture = TestDirectory::new("hostile");
    let root = fixture.path().join("builds");
    let store = store(&root);

    let hard_linked = source(&fixture, "hard");
    fs::hard_link(
        hard_linked.join("README.txt"),
        hard_linked.join("prefix/README.txt"),
    )
    .unwrap();

    let symlinked = source(&fixture, "symlink");
    std::os::windows::fs::symlink_file(
        symlinked.join("README.txt"),
        symlinked.join("prefix/notes.txt"),
    )
    .unwrap();

    let junctioned = source(&fixture, "junction");
    let junction = Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(junctioned.join("prefix").join("escape"))
        .arg(fixture.path())
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");

    for hostile in [&hard_linked, &symlinked, &junctioned] {
        let error = store.install(hostile, None).unwrap_err();

        assert_eq!(error.code(), "runtime_tree_invalid", "{hostile:?}: {error}");
    }

    assert!(
        store
            .list(RuntimeVerification::Structural)
            .unwrap()
            .builds
            .is_empty()
    );
}

#[test]
fn the_default_is_a_registered_name_and_current_moves_are_refused() {
    let fixture = TestDirectory::new("default");
    let root = fixture.path().join("builds");
    let store = store(&root);
    let stable = name("stable");
    let id = store
        .install(&source(&fixture, "maple"), None)
        .unwrap()
        .build_id;
    store.name_build(&stable, &id).unwrap();

    let selection = store.select_named(&stable, &id).unwrap();

    assert_eq!(
        selection,
        BuildSelection {
            name: stable,
            build_id: id.clone(),
        }
    );
    assert_eq!(store.default_build().unwrap(), Some(selection));
    assert!(root.join("selection.toml").is_file());
    assert!(fs::symlink_metadata(root.join("current")).is_err());

    let unsupported = |error: BuildStoreError<io::Error>| {
        matches!(
            error,
            BuildStoreError::Storage(RuntimePublicationStoreError::UnsupportedPlatform)
        )
    };
    assert!(unsupported(
        store.select(&BuildSelector::from(&id)).unwrap_err()
    ));
    for mode in [
        RuntimeActivationMode::Initialize,
        RuntimeActivationMode::ReplaceCurrent,
    ] {
        assert!(unsupported(
            store
                .install(&source(&fixture, "birch"), Some(mode))
                .unwrap_err()
        ));
    }
    assert_eq!(
        store
            .list(RuntimeVerification::Structural)
            .unwrap()
            .builds
            .len(),
        1
    );
}

#[test]
fn two_installers_of_the_same_tree_both_succeed() {
    let fixture = TestDirectory::new("racing");
    let source = source(&fixture, "hemlock");
    let root = fixture.path().join("builds");

    let outcomes = std::thread::scope(|scope| {
        let installers = [(); 2].map(|()| scope.spawn(|| store(&root).install(&source, None)));

        installers.map(|installer| installer.join().unwrap().unwrap())
    });

    let mut dispositions = outcomes
        .iter()
        .map(|outcome| outcome.disposition)
        .collect::<Vec<_>>();
    dispositions.sort_by_key(|disposition| disposition.code());
    assert_eq!(
        dispositions,
        [
            RuntimePublicationDisposition::Published,
            RuntimePublicationDisposition::Reused
        ]
    );
    assert_eq!(outcomes[0].build_id, outcomes[1].build_id);
}

#[test]
fn named_builds_register_select_and_replace_through_the_records() {
    let fixture = TestDirectory::new("named");
    let store = store(&fixture.path().join("builds"));
    let stable = name("stable");
    let edge = name("edge");

    let first = store
        .install_named(&source(&fixture, "ash"), &stable)
        .unwrap()
        .build_id;
    let second = store
        .install(&source(&fixture, "fir"), None)
        .unwrap()
        .build_id;
    store.name_build(&edge, &second).unwrap();
    store.name_build(&edge, &second).unwrap();

    let names = store.named_builds().unwrap();
    assert_eq!(names.get(&stable), Some(&first));
    assert_eq!(names.get(&edge), Some(&second));
    assert!(matches!(
        store.name_build(&edge, &first),
        Err(BuildStoreError::BuildNameTaken { .. })
    ));

    assert!(store.select_named_if_unset(&stable, &first).unwrap());
    assert!(!store.select_named_if_unset(&edge, &second).unwrap());
    assert_eq!(
        store.select_named(&edge, &second).unwrap(),
        BuildSelection {
            name: edge.clone(),
            build_id: second.clone(),
        }
    );
    assert!(matches!(
        store.select_named(&stable, &second),
        Err(BuildStoreError::BuildChanged { .. })
    ));

    assert!(store.replace_name(&edge, &second, &first).unwrap());
    assert_eq!(
        store.default_build().unwrap(),
        Some(BuildSelection {
            name: edge,
            build_id: first,
        })
    );
}

#[test]
fn a_generation_whose_name_already_exists_is_never_overwritten() {
    let fixture = TestDirectory::new("no-replace");
    let source = source(&fixture, "spruce");
    let probe = store(&fixture.path().join("probe"));
    let id: BuildId = probe.install(&source, None).unwrap().build_id;
    let root = fixture.path().join("builds");
    let occupied = root.join("generations").join(id.as_str());
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join("squatter.txt"), "squatter").unwrap();
    let store = store(&root);

    let error = store.install(&source, None).unwrap_err();

    assert_eq!(error.code(), "store_failed", "{error}");
    assert_eq!(
        fs::read_to_string(occupied.join("squatter.txt")).unwrap(),
        "squatter"
    );
    assert!(!occupied.join("worker.exe").exists());
}
