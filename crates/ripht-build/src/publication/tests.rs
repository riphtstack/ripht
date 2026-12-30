//! Crash-recovery and race tests for store garbage collection and leases.
//!
//! Uses internal step hooks to interrupt `clean` and `lease_current` between
//! filesystem operations and verify recovery on the next call.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use cap_std::fs::Dir;

use super::gc::{self, GcStep};
use super::lease::{self, LeaseStep};
use super::reader;
use super::{
    BuildActivationMode, BuildCleanMode, BuildId, BuildSelector, BuildStore, BuildStoreError,
    BuildVerification, BuildVerificationMode, GENERATIONS_DIRECTORY, open_child_directory,
    read_directory_names,
};

mod publisher;

static COUNTER: AtomicU64 = AtomicU64::new(0);

type Validator = fn(&Path) -> io::Result<()>;

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ripht-publication-unit-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));

        fs::create_dir(&path).unwrap();

        Self { path }
    }

    fn root(&self) -> PathBuf {
        self.path.join("store")
    }

    fn source(&self, label: &str) -> PathBuf {
        let path = self.path.join(format!("source-{label}"));

        fs::create_dir_all(path.join("prefix/lib")).unwrap();
        fs::write(path.join("prefix/lib/libphp.a"), label).unwrap();
        fs::write(path.join("worker"), format!("worker-{label}")).unwrap();

        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        thaw(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Renames a read-only build. macOS 15 renames no directory that its owner
/// cannot write to.
fn rename_build(from: &Path, to: &Path) -> io::Result<()> {
    let read_only = fs::metadata(from)?.permissions();
    fs::set_permissions(from, fs::Permissions::from_mode(0o755))?;
    fs::rename(from, to)?;
    fs::set_permissions(to, read_only)
}

fn thaw(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };

    if metadata.file_type().is_symlink() {
        return;
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() | 0o700);

    let _ = fs::set_permissions(path, permissions);

    if metadata.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            thaw(&entry.path());
        }
    }
}

fn validate(path: &Path) -> io::Result<()> {
    fs::metadata(path.join("prefix/lib/libphp.a")).map(|_| ())
}

fn open(root: &Path) -> BuildStore<Validator> {
    BuildStore::open(root, validate as Validator).unwrap()
}

fn selector(generation: &BuildId) -> BuildSelector {
    BuildSelector::from(generation)
}

fn install(store: &BuildStore<Validator>, source: &Path, current: bool) -> BuildId {
    let outcome = if current {
        store.install_and_activate(source, BuildActivationMode::ReplaceCurrent)
    } else {
        store.install(source)
    };
    outcome.unwrap().build_id
}

fn names(path: &Path) -> Vec<String> {
    let mut names = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();

    names.sort();

    names
}

fn crash_at(target: GcStep, occurrence: usize) -> impl FnMut(GcStep) -> io::Result<()> {
    let mut seen = 0;

    move |step| {
        if step != target {
            return Ok(());
        }

        seen += 1;

        if seen == occurrence {
            Err(io::Error::other("simulated crash"))
        } else {
            Ok(())
        }
    }
}

/// A store whose first generation was current and was then replaced.
fn store_with_stale_generation(label: &str) -> (Scratch, BuildStore<Validator>, BuildId, BuildId) {
    let scratch = Scratch::new(label);
    let store = open(&scratch.root());
    let stale = install(&store, &scratch.source("stale"), true);
    let current = install(&store, &scratch.source("current"), true);

    (scratch, store, stale, current)
}

#[test]
fn a_crash_at_each_retirement_step_leaves_a_state_the_next_collection_finishes() {
    let cases = [
        (GcStep::BeforeRename, 1),
        (GcStep::AfterRename, 1),
        (GcStep::AfterThaw, 1),
        (GcStep::Deleting, 1),
        (GcStep::Deleting, 3),
    ];

    for (step, occurrence) in cases {
        let (scratch, store, stale, current) = store_with_stale_generation("crash");
        let root = scratch.root();
        let generations = root.join("generations");
        let retired = generations.join(format!(".retired-{stale}-0"));
        let error = gc::collect_with(
            &root,
            &(validate as Validator),
            BuildCleanMode::default(),
            &mut crash_at(step, occurrence),
        )
        .unwrap_err();

        assert!(
            matches!(error, BuildStoreError::Storage(_)),
            "{step:?}: {error:?}"
        );

        match step {
            GcStep::BeforeRename => {
                let generation = generations.join(stale.as_str());
                assert_ne!(
                    fs::metadata(&generation).unwrap().permissions().mode() & 0o200,
                    0
                );
                assert!(!retired.exists());
            }
            GcStep::AfterRename => {
                assert!(!generations.join(stale.as_str()).exists());
                assert_ne!(
                    fs::metadata(&retired).unwrap().permissions().mode() & 0o200,
                    0
                );
                assert_eq!(
                    fs::metadata(retired.join("prefix"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o222,
                    0
                );
            }
            GcStep::AfterThaw => {
                assert_ne!(
                    fs::metadata(&retired).unwrap().permissions().mode() & 0o200,
                    0
                );
                assert!(retired.join("worker").exists());
            }
            GcStep::Deleting => {
                assert!(retired.join("worker").is_file());
                assert!(!retired.join("prefix/lib/libphp.a").exists());
                assert_eq!(retired.join("prefix").exists(), occurrence == 1);
            }
        }

        assert!(
            names(&root.join("transactions")).is_empty(),
            "{step:?}: a retired entry must never sit under transactions/"
        );

        let listing = store.list(BuildVerificationMode::Structural).unwrap();

        assert!(listing.unrecognized.is_empty(), "{step:?}");
        assert_eq!(
            listing.builds.iter().any(|entry| entry.id == stale),
            step == GcStep::BeforeRename,
            "{step:?}"
        );

        store.install(&scratch.source("while-interrupted")).unwrap();

        let report = store.clean(BuildCleanMode::default()).unwrap();

        assert!(!retired.exists(), "{step:?}");
        assert!(!generations.join(stale.as_str()).exists(), "{step:?}");
        assert!(generations.join(current.as_str()).is_dir(), "{step:?}");
        assert_eq!(
            report.removed.contains(&stale),
            step == GcStep::BeforeRename,
            "{step:?}"
        );
        assert_eq!(
            report.leftovers.len(),
            usize::from(step != GcStep::BeforeRename),
            "{step:?}"
        );
    }
}

/// Collection deletes and crashes in this order on every filesystem: APFS
/// lists in hash order and tmpfs newest first.
#[test]
fn directory_names_are_listed_in_byte_order() {
    let scratch = Scratch::new("order");
    let created = ["worker", "prefix", "b", "a", "Z", ".retired", "10", "9"];
    for name in created {
        fs::write(scratch.path.join(name), b"").unwrap();
    }
    let directory = Dir::open_ambient_dir(&scratch.path, cap_std::ambient_authority()).unwrap();

    let listed = read_directory_names(&directory, &scratch.path).unwrap();

    let mut expected = created.map(std::ffi::OsString::from).to_vec();
    expected.sort();
    assert_eq!(listed, expected);
}

#[test]
fn an_interrupted_collection_releases_its_lock() {
    let (scratch, store, stale, _current) = store_with_stale_generation("released");
    let root = scratch.root();

    gc::collect_with(
        &root,
        &(validate as Validator),
        BuildCleanMode::default(),
        &mut crash_at(GcStep::AfterRename, 1),
    )
    .unwrap_err();

    let retired = File::open(root.join(format!("generations/.retired-{stale}-0"))).unwrap();

    retired.try_lock().unwrap();
    drop(retired);
    store.clean(BuildCleanMode::default()).unwrap();
}

/// Opens the `generations` directory the way `list`/`show` do, for a test
/// that calls [`reader::verify`] directly.
fn open_generations(root: &Path) -> (Dir, PathBuf) {
    let generations_path = root.join("generations");
    let root_dir = reader::open_root(root).unwrap().unwrap();
    let generations =
        open_child_directory(&root_dir, GENERATIONS_DIRECTORY.as_ref(), &generations_path).unwrap();

    (generations, generations_path)
}

#[test]
fn verify_reports_contended_while_a_collection_holds_the_shared_lock() {
    let (scratch, _store, stale, _current) = store_with_stale_generation("verify-contended");
    let root = scratch.root();
    let collection_root = root.clone();
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();

    // `collect_generation` takes the candidate's exclusive `flock` before
    // `GcStep::BeforeRename`, so pausing the collection there and letting the
    // test thread call `reader::verify` in the meantime is a deterministic
    // way to observe `SharedLock::Contended` without racing real timing.
    let collection = thread::spawn(move || {
        gc::collect_with(
            &collection_root,
            &(validate as Validator),
            BuildCleanMode::default(),
            &mut |step| {
                if step == GcStep::BeforeRename {
                    reached_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                }

                Ok(())
            },
        )
    });

    reached_rx.recv().unwrap();

    let (generations, generations_path) = open_generations(&root);
    let path = generations_path.join(stale.as_str());
    let outcome = reader::verify(&generations, &stale, &path, &(validate as Validator)).unwrap();

    resume_tx.send(()).unwrap();
    let report = collection.join().unwrap().unwrap();

    assert!(
        matches!(
            &outcome,
            BuildVerification::Invalid { reason } if reason.contains("being retired")
        ),
        "{outcome:?}"
    );
    assert!(report.removed.contains(&stale));
}

#[test]
fn verify_reports_vanished_after_a_collection_retires_the_generation() {
    let (scratch, _store, stale, _current) = store_with_stale_generation("verify-vanished");
    let root = scratch.root();

    // Interrupting right after `GcStep::AfterRename` leaves `stale` renamed
    // away from its original path but not yet deleted, the same shape a real
    // collection leaves it in between the rename and the delete.
    gc::collect_with(
        &root,
        &(validate as Validator),
        BuildCleanMode::default(),
        &mut crash_at(GcStep::AfterRename, 1),
    )
    .unwrap_err();

    let (generations, generations_path) = open_generations(&root);
    let path = generations_path.join(stale.as_str());
    let outcome = reader::verify(&generations, &stale, &path, &(validate as Validator)).unwrap();

    assert!(
        matches!(
            &outcome,
            BuildVerification::Invalid { reason } if reason.contains("no longer exists")
        ),
        "{outcome:?}"
    );
}

#[test]
fn a_lease_rejects_a_generation_selected_away_from_after_it_was_locked() {
    let scratch = Scratch::new("lease-reread");
    let store = open(&scratch.root());
    let first = install(&store, &scratch.source("first"), true);
    let second = install(&store, &scratch.source("second"), false);
    let mut steps = Vec::new();
    let mut switched = false;
    let lease = lease::acquire::<io::Error>(&scratch.root(), &mut |step| {
        steps.push(step);

        if step == LeaseStep::Locked && !switched {
            switched = true;
            store.select(&selector(&second)).unwrap();
        }
    })
    .unwrap();

    assert_eq!(lease.build_id(), &second);
    assert_eq!(
        steps,
        [
            LeaseStep::Opened,
            LeaseStep::Locked,
            LeaseStep::Opened,
            LeaseStep::Locked
        ]
    );
    assert_ne!(lease.build_id(), &first);
}

#[test]
fn a_lease_rejects_a_directory_that_was_renamed_after_it_was_locked() {
    let scratch = Scratch::new("lease-inode");
    let store = open(&scratch.root());
    let only = install(&store, &scratch.source("only"), true);
    let generations = scratch.root().join("generations");
    let error = lease::acquire::<io::Error>(&scratch.root(), &mut |step| {
        if step == LeaseStep::Locked {
            rename_build(
                &generations.join(only.as_str()),
                &generations.join(format!(".retired-{only}-0")),
            )
            .unwrap();
        }
    })
    .unwrap_err();

    assert!(
        matches!(error, BuildStoreError::BuildMissing { ref build_id } if build_id == &only),
        "{error:?}"
    );
}

/// A generation that is retired and published again between opening its
/// directory and locking it leaves the lock on the retired inode. The lease must
/// notice and lock the directory that `current` now names.
#[test]
fn a_lease_locks_the_inode_of_the_directory_current_names_now() {
    use std::os::unix::fs::MetadataExt;

    let scratch = Scratch::new("lease-reinstalled");
    let store = open(&scratch.root());
    let source = scratch.source("x");
    let x = install(&store, &source, true);
    let other = install(&store, &scratch.source("y"), false);
    let mut steps = Vec::new();
    let mut churned = false;
    let lease = lease::acquire::<io::Error>(&scratch.root(), &mut |step| {
        steps.push(step);

        if step == LeaseStep::Opened && !churned {
            churned = true;
            store.select(&selector(&other)).unwrap();

            let report = store.clean(BuildCleanMode::default()).unwrap();

            assert_eq!(report.removed, std::slice::from_ref(&x));
            assert_eq!(install(&store, &source, false), x);
            store.select(&selector(&x)).unwrap();
        }
    })
    .unwrap();
    let published = scratch.root().join("generations").join(x.as_str());

    assert_eq!(lease.build_id(), &x);
    assert_eq!(
        lease.locked_inode(),
        fs::metadata(&published).unwrap().ino()
    );
    assert_eq!(
        steps,
        [
            LeaseStep::Opened,
            LeaseStep::Locked,
            LeaseStep::Opened,
            LeaseStep::Locked
        ]
    );

    let collector = File::open(&published).unwrap();

    assert!(matches!(
        collector.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
}

/// The descriptors that carry a lock are close-on-exec, so a worker started by
/// the leasing process does not inherit it. Both come from a capability-based
/// directory handle, so the check runs on those, not on a standard `File`.
#[test]
fn the_descriptors_that_carry_locks_are_close_on_exec() {
    fn assert_close_on_exec(descriptor: std::os::fd::RawFd) {
        // SAFETY: `descriptor` belongs to a value that is alive for this call,
        // and `F_GETFD` reads a flag without changing the descriptor.
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };

        assert!(flags >= 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }

    let scratch = Scratch::new("lease-cloexec");
    let store = open(&scratch.root());
    let only = install(&store, &scratch.source("only"), true);
    let lease = lease::acquire_current::<io::Error>(&scratch.root()).unwrap();

    assert_close_on_exec(lease.descriptor());

    let root = scratch.root();
    let root_dir = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority()).unwrap();
    let generations_path = root.join("generations");
    let generations =
        super::open_child_directory(&root_dir, "generations".as_ref(), &generations_path).unwrap();

    match lease::lock_shared(
        &generations,
        only.as_str().as_ref(),
        &generations_path.join(only.as_str()),
    )
    .unwrap()
    {
        lease::SharedLock::Held(file) => {
            use std::os::fd::AsRawFd;

            assert_close_on_exec(file.as_raw_fd());
        }
        _ => panic!("the generation is not locked by anyone else"),
    }
}

#[test]
fn a_lease_retries_while_a_collector_holds_the_directory() {
    let scratch = Scratch::new("lease-retry");
    let store = open(&scratch.root());
    let only = install(&store, &scratch.source("only"), true);
    let held = File::open(scratch.root().join("generations").join(only.as_str())).unwrap();

    held.try_lock().unwrap();

    thread::scope(|scope| {
        let release = scope.spawn(|| {
            thread::sleep(Duration::from_millis(40));
            drop(held);
        });
        let lease = lease::acquire_current::<io::Error>(&scratch.root()).unwrap();

        assert_eq!(lease.build_id(), &only);
        release.join().unwrap();
    });
}

#[test]
fn a_lease_gives_up_when_the_directory_stays_locked() {
    let scratch = Scratch::new("lease-contended");
    let store = open(&scratch.root());
    let only = install(&store, &scratch.source("only"), true);
    let held = File::open(scratch.root().join("generations").join(only.as_str())).unwrap();

    held.try_lock().unwrap();

    assert!(matches!(
        lease::acquire_current::<io::Error>(&scratch.root()),
        Err(BuildStoreError::LeaseContended)
    ));
}

#[test]
fn a_lease_refuses_an_unfrozen_current_generation() {
    let scratch = Scratch::new("lease-unfrozen");
    let store = open(&scratch.root());
    let only = install(&store, &scratch.source("only"), true);
    let path = scratch.root().join("generations").join(only.as_str());

    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(matches!(
        store.lease_current().unwrap_err(),
        BuildStoreError::BuildNotReady { .. }
    ));
}

/// Reading `current` while another thread switches it never fails.
///
/// The link is replaced by `rename` over an existing link, which is how the
/// publisher switches it; the reader must see one of the two generations on
/// every attempt.
#[test]
fn reading_current_while_it_is_switched_never_fails() {
    let scratch = Scratch::new("readlink-race");
    let root = scratch.root();
    let generations = root.join("generations");

    fs::create_dir_all(&generations).unwrap();

    let first = "a".repeat(64);
    let second = "b".repeat(64);

    for name in [&first, &second] {
        fs::create_dir(generations.join(name)).unwrap();
    }

    std::os::unix::fs::symlink(format!("generations/{first}"), root.join("current")).unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switcher = {
        let stop = std::sync::Arc::clone(&stop);
        let root = root.clone();
        let names = [first.clone(), second.clone()];

        thread::spawn(move || {
            let mut turn = 0_usize;

            while !stop.load(Ordering::Relaxed) {
                turn += 1;
                let temporary = root.join("current.next");
                let _ = fs::remove_file(&temporary);
                std::os::unix::fs::symlink(format!("generations/{}", names[turn % 2]), &temporary)
                    .unwrap();
                fs::rename(&temporary, root.join("current")).unwrap();
            }
        })
    };

    let directory =
        cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority()).unwrap();

    for _ in 0..20_000 {
        let pointer = super::read_current_pointer(&directory, &root);

        assert!(
            matches!(pointer, Ok(super::CurrentPointer::Names(_))),
            "reading a link that is being switched must not fail"
        );
    }

    stop.store(true, Ordering::Relaxed);
    switcher.join().unwrap();
}

#[test]
fn an_opened_store_directory_can_be_synced() {
    let root = tempfile::tempdir().unwrap();
    let directory = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
    super::sync_cap_directory(&directory, root.path()).unwrap();
}
