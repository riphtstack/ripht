#![cfg(windows)]

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use ripht_build::{
    BuildId, BuildName, BuildSelection, BuildSelector, BuildState, BuildStore, BuildStoreError,
    BuildVerification, CurrentBuild, RuntimeActivationMode, RuntimeGcKeepReason, RuntimeGcKept,
    RuntimeGcLeftover, RuntimeGcLeftoverOutcome, RuntimeGcOptions, RuntimeGcReport,
    RuntimePublicationDisposition, RuntimePublicationStoreError, RuntimeVerification,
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

/// Runs `operation` again while another publisher holds the store: a slow disk
/// can keep the lock held longer than one call waits for it.
fn retry_busy<T>(
    operation: impl Fn() -> Result<T, BuildStoreError<io::Error>>,
) -> Result<T, BuildStoreError<io::Error>> {
    let deadline = Instant::now() + Duration::from_secs(30);

    loop {
        match operation() {
            Err(BuildStoreError::Storage(RuntimePublicationStoreError::PublisherBusy {
                ..
            })) if Instant::now() < deadline => {}
            other => return other,
        }
    }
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

    let outcomes = thread::scope(|scope| {
        let installers =
            [(); 2].map(|()| scope.spawn(|| retry_busy(|| store(&root).install(&source, None))));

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

const FILE_LIST_DIRECTORY: u32 = 0x0001;
const DELETE: u32 = 0x0001_0000;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const FILE_SHARE_DELETE: u32 = 0x4;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

const FIXTURE: &str = "process_fixture";
const ROLE: &str = "RIPHT_TEST_ROLE";
const STORE: &str = "RIPHT_TEST_STORE";
const BUILD: &str = "RIPHT_TEST_BUILD";

fn gc(store: &Store) -> RuntimeGcReport {
    store.gc(RuntimeGcOptions::default()).unwrap()
}

fn leased(id: &BuildId) -> RuntimeGcKept {
    RuntimeGcKept {
        build_id: id.clone(),
        reason: RuntimeGcKeepReason::Leased,
    }
}

/// Opens `path` the way Explorer or an indexer does: listing access, sharing
/// read and write but not delete.
fn open_like_explorer(path: &Path) -> fs::File {
    fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap()
}

/// How long a fixture may take to answer before the test kills it and fails.
const REPLY_DEADLINE: Duration = Duration::from_secs(30);

/// This test binary, running [`process_fixture`] in `role`, driven over its
/// standard input and output. Dropping it kills the process.
struct Fixture {
    child: Child,
    input: Option<ChildStdin>,
    replies: Receiver<String>,
}

impl Fixture {
    fn start(program: &Path, role: &str, root: &Path, id: &BuildId) -> Self {
        let mut child = Command::new(program)
            .args([
                "--exact",
                FIXTURE,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, role)
            .env(STORE, root)
            .env(BUILD, id.as_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                // libtest's `test process_fixture ... ` shares the first reply's line.
                if let Some((_, reply)) = line.split_once("fixture: ")
                    && sender.send(reply.trim().to_owned()).is_err()
                {
                    return;
                }
            }
        });
        let mut fixture = Self {
            child,
            input,
            replies,
        };

        assert_eq!(fixture.next_reply("start"), "ready");
        fixture
    }

    fn ask(&mut self, request: &str) -> String {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{request}").unwrap();
        input.flush().unwrap();
        self.next_reply(request)
    }

    fn next_reply(&mut self, request: &str) -> String {
        match self.replies.recv_timeout(REPLY_DEADLINE) {
            Ok(reply) => reply,
            Err(RecvTimeoutError::Timeout) => {
                panic!("fixture gave no reply to {request} within {REPLY_DEADLINE:?}")
            }
            Err(RecvTimeoutError::Disconnected) => panic!("fixture exited on {request}"),
        }
    }

    fn finish(mut self) {
        assert_eq!(self.ask("exit"), "exiting");
        self.input = None;
        let deadline = Instant::now() + REPLY_DEADLINE;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "fixture failed: {status}");
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("fixture did not exit within {REPLY_DEADLINE:?}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A child process the store tests start: `lease` holds a lease on the build,
/// `exclusive` tries the open a collector makes, and `wait` only runs.
#[test]
#[ignore = "a child process the Windows store tests start"]
fn process_fixture() {
    let role = std::env::var(ROLE).unwrap();
    let root = PathBuf::from(std::env::var_os(STORE).unwrap());
    let id = BuildId::parse(std::env::var(BUILD).unwrap()).unwrap();
    let _lease = (role == "lease").then(|| store(&root).acquire_build(&id).unwrap());
    let reply = |text: &str| println!("fixture: {text}");

    reply("ready");
    for request in io::stdin().lock().lines() {
        match request.unwrap().as_str() {
            "exclusive" => {
                let opened = fs::OpenOptions::new()
                    .access_mode(DELETE)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(root.join("generations").join(id.as_str()));
                reply(if opened.is_ok() { "opened" } else { "refused" });
            }
            "exit" => {
                reply("exiting");
                return;
            }
            other => panic!("unknown request {other}"),
        }
    }
}

#[test]
fn gc_removes_an_unleased_frozen_generation() {
    let fixture = TestDirectory::new("gc");
    let store = store(&fixture.path().join("builds"));
    let id = store
        .install(&source(&fixture, "alder"), None)
        .unwrap()
        .build_id;

    let report = gc(&store);

    assert_eq!(report.retired, std::slice::from_ref(&id));
    assert!(report.kept.is_empty(), "{report:?}");
    assert!(report.leftovers.is_empty(), "{report:?}");
    assert_eq!(
        fs::read_dir(fixture.path().join("builds/generations"))
            .unwrap()
            .count(),
        0
    );
    assert!(matches!(
        store.acquire_build(&id),
        Err(BuildStoreError::BuildMissing { build_id }) if build_id == id
    ));
}

#[test]
fn leases_share_a_generation_and_keep_gc_and_removal_off_it() {
    let fixture = TestDirectory::new("leased");
    let store = store(&fixture.path().join("builds"));
    let stable = name("stable");
    let named = store
        .install_named(&source(&fixture, "cherry"), &stable)
        .unwrap()
        .build_id;
    let unnamed = store
        .install(&source(&fixture, "walnut"), None)
        .unwrap()
        .build_id;

    let first = store.acquire_named(&stable).unwrap();
    let second = store.acquire_build(&named).unwrap();
    assert_eq!(first.build_id(), &named);
    assert_eq!(second.path(), store.generation_path(&named));
    assert!(matches!(
        store.remove_name(&stable),
        Err(BuildStoreError::LeaseContended)
    ));
    drop(first);
    assert!(matches!(
        store.remove_name(&stable),
        Err(BuildStoreError::LeaseContended)
    ));
    assert_eq!(store.named_builds().unwrap().get(&stable), Some(&named));

    let held = store.acquire_build(&unnamed).unwrap();
    assert!(gc(&store).kept.contains(&leased(&unnamed)));
    assert!(store.generation_path(&unnamed).is_dir());
    drop(held);
    assert_eq!(gc(&store).retired, [unnamed]);

    drop(second);
    assert_eq!(store.remove_name(&stable).unwrap(), named);
    assert_eq!(gc(&store).retired, [named]);
}

#[test]
fn the_default_lease_and_the_worker_lease_resolve_through_the_selection() {
    let fixture = TestDirectory::new("default-lease");
    let store = store(&fixture.path().join("builds"));
    let stable = name("stable");
    let id = store
        .install_named(&source(&fixture, "poplar"), &stable)
        .unwrap()
        .build_id;

    assert!(matches!(
        store.acquire_lease(),
        Err(BuildStoreError::NoCurrentBuild)
    ));
    store.select_named(&stable, &id).unwrap();

    assert_eq!(store.acquire_lease().unwrap().build_id(), &id);
    assert_eq!(store.acquire_default().unwrap().unwrap().build_id(), &id);
    let worker = store.lease_default_worker().unwrap().unwrap();
    assert_eq!(
        worker.worker(),
        store.generation_path(&id).join("worker.exe")
    );
    assert_eq!(store.lease_named_worker(&stable).unwrap().build_id(), &id);
    assert_eq!(store.lease_worker(&id).unwrap().build_id(), &id);
}

#[test]
fn a_lease_in_another_process_keeps_gc_and_removal_off_the_generation() {
    let fixture = TestDirectory::new("process-lease");
    let root = fixture.path().join("builds");
    let store = store(&root);
    let id = store
        .install(&source(&fixture, "linden"), None)
        .unwrap()
        .build_id;
    let leaseholder = Fixture::start(&std::env::current_exe().unwrap(), "lease", &root, &id);

    assert_eq!(gc(&store).kept, [leased(&id)]);
    let stable = name("stable");
    store.name_build(&stable, &id).unwrap();
    let refused = store.remove_name(&stable).unwrap_err();
    assert!(matches!(refused, BuildStoreError::LeaseContended));
    assert_eq!(refused.to_string(), "the PHP build is in use");

    leaseholder.finish();
    assert_eq!(store.remove_name(&stable).unwrap(), id);
    assert_eq!(gc(&store).retired, [id]);
}

#[test]
fn a_child_process_never_inherits_a_lease() {
    let fixture = TestDirectory::new("inherit");
    let root = fixture.path().join("builds");
    let store = store(&root);
    let id = store
        .install(&source(&fixture, "hazel"), None)
        .unwrap()
        .build_id;
    let lease = store.acquire_build(&id).unwrap();
    let mut child = Fixture::start(&std::env::current_exe().unwrap(), "exclusive", &root, &id);

    assert_eq!(child.ask("exclusive"), "refused");
    drop(lease);
    assert_eq!(child.ask("exclusive"), "opened");
    child.finish();
}

#[test]
fn another_program_holding_the_folder_keeps_it_until_released() {
    let fixture = TestDirectory::new("foreign");
    let store = store(&fixture.path().join("builds"));
    let id = store
        .install(&source(&fixture, "rowan"), None)
        .unwrap()
        .build_id;
    let explorer = open_like_explorer(&store.generation_path(&id));

    assert_eq!(gc(&store).kept, [leased(&id)]);
    assert!(store.generation_path(&id).is_dir());

    drop(explorer);
    assert_eq!(gc(&store).retired, [id]);
}

#[test]
fn a_retired_generation_whose_worker_still_runs_is_removed_once_it_exits() {
    let fixture = TestDirectory::new("running");
    let root = fixture.path().join("builds");
    let store = store(&root);
    let source = source(&fixture, "sumac");
    fs::copy(std::env::current_exe().unwrap(), source.join("worker.exe")).unwrap();
    let id = store.install(&source, None).unwrap().build_id;
    let worker = Fixture::start(
        &store.generation_path(&id).join("worker.exe"),
        "wait",
        &root,
        &id,
    );
    let leftover = |outcome| RuntimeGcLeftover {
        name: format!(".retired-{id}-0"),
        outcome,
    };

    let first = gc(&store);
    assert_eq!(first.retired, std::slice::from_ref(&id));
    assert_eq!(
        first.leftovers,
        [leftover(RuntimeGcLeftoverOutcome::Leased)]
    );
    assert!(!store.generation_path(&id).exists());
    assert!(
        root.join("generations")
            .join(format!(".retired-{id}-0"))
            .is_dir()
    );

    assert_eq!(
        gc(&store).leftovers,
        [leftover(RuntimeGcLeftoverOutcome::Leased)]
    );

    worker.finish();
    assert_eq!(
        gc(&store).leftovers,
        [leftover(RuntimeGcLeftoverOutcome::Removed)]
    );
    assert_eq!(fs::read_dir(root.join("generations")).unwrap().count(), 0);
}
