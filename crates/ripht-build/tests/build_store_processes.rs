//! Several processes sharing one build store: installs, lookups, cleaning and
//! naming that overlap, and installs that are killed.

#![cfg(any(unix, windows))]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ripht_build::{
    BuildCleanMode, BuildId, BuildKeepReason, BuildName, BuildState, BuildStore, BuildVerification,
    BuildVerificationMode, KeptBuild,
};

mod support;

use support::{ChildTest, TestDirectory, reply};

const STORE: &str = "RIPHT_TEST_STORE";
const SOURCE: &str = "RIPHT_TEST_SOURCE";

/// Longer than anything but a running install keeps the store locked.
const STILL_WAITING: Duration = Duration::from_millis(600);

/// How long a child process may take to replace the build in every round.
const REPLACE_DEADLINE: Duration = Duration::from_secs(120);

type Store = BuildStore<fn(&Path) -> io::Result<()>>;

fn store(root: &Path) -> Store {
    BuildStore::open(root, (|_| Ok(())) as fn(&Path) -> io::Result<()>).unwrap()
}

fn source(parent: &TestDirectory, label: &str) -> PathBuf {
    let path = parent.join(&format!("source-{label}"));
    let worker = path.join(if cfg!(windows) {
        "worker.exe"
    } else {
        "worker"
    });

    fs::create_dir_all(path.join("prefix/lib")).unwrap();
    fs::write(path.join("prefix/lib/libphp.a"), label).unwrap();
    fs::write(&worker, format!("worker-{label}")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
    }

    path
}

fn stable() -> BuildName {
    BuildName::parse("stable").unwrap()
}

/// An install in another process, which stops each time the store validates the
/// tree and holds the store's lock until [`Installer::proceed`].
struct Installer(ChildTest);

impl Installer {
    fn start(root: &Path, source: &Path) -> Self {
        Self(ChildTest::start(
            &std::env::current_exe().unwrap(),
            "install_process",
            &[(STORE, root), (SOURCE, source)],
        ))
    }

    /// Starts an install and waits until it holds the store's lock.
    fn start_holding(root: &Path, source: &Path) -> Self {
        let installer = Self::start(root, source);

        assert_eq!(installer.0.next_reply(), "validating");
        installer
    }

    fn proceed(&mut self) {
        self.0.send("proceed");
    }

    /// Lets the install run to its end, and returns what it reported.
    fn finish(mut self) -> String {
        loop {
            self.proceed();

            match self.0.next_reply().as_str() {
                "validating" => {}
                outcome => {
                    let outcome = outcome.to_owned();
                    self.0.finish();

                    return outcome;
                }
            }
        }
    }
}

#[test]
#[ignore = "a child process the tests in this file start"]
fn install_process() {
    let store = BuildStore::open(std::env::var_os(STORE).unwrap(), |_: &Path| {
        reply("validating");
        io::stdin().read_line(&mut String::new()).map(|_| ())
    })
    .unwrap();

    match store.install(Path::new(&std::env::var_os(SOURCE).unwrap())) {
        Ok(outcome) => reply(outcome.disposition.code()),
        Err(error) => reply(error.code()),
    }
}

#[test]
fn lookups_answer_while_another_process_installs() {
    let fixture = TestDirectory::new("lookup-during-install");
    let root = fixture.join("builds");
    let store = store(&root);
    let name = stable();
    let id = store
        .install_named(&source(&fixture, "cedar"), &name)
        .unwrap()
        .build_id;
    store.select_named(&name, &id).unwrap();
    let running = Installer::start_holding(&root, &source(&fixture, "pine"));

    assert_eq!(store.named_builds().unwrap().get(&name), Some(&id));
    assert_eq!(store.default_build().unwrap().unwrap().build_id, id);
    assert_eq!(store.lease_named(&name).unwrap().build_id(), &id);
    assert_eq!(store.lease_named_worker(&name).unwrap().build_id(), &id);
    assert_eq!(store.lease_default().unwrap().unwrap().build_id(), &id);
    assert_eq!(
        store.lease_default_worker().unwrap().unwrap().build_id(),
        &id
    );
    assert_eq!(store.lease_build(&id).unwrap().build_id(), &id);
    assert_eq!(
        store
            .list(BuildVerificationMode::Full)
            .unwrap()
            .builds
            .iter()
            .map(|entry| &entry.id)
            .collect::<Vec<_>>(),
        [&id]
    );

    assert_eq!(running.finish(), "published");
}

#[test]
fn a_second_install_of_a_build_waits_for_the_first_and_reuses_it() {
    let fixture = TestDirectory::new("same-build");
    let root = fixture.join("builds");
    let tree = source(&fixture, "cedar");
    let first = Installer::start_holding(&root, &tree);
    let second = Installer::start(&root, &tree);

    assert_eq!(second.0.reply_within(STILL_WAITING), None);

    assert_eq!(first.finish(), "published");
    assert_eq!(second.0.next_reply(), "validating");
    assert_eq!(second.finish(), "reused");
}

#[test]
fn installs_of_two_builds_run_one_after_the_other() {
    let fixture = TestDirectory::new("two-builds");
    let root = fixture.join("builds");
    let first = Installer::start_holding(&root, &source(&fixture, "cedar"));
    let second = Installer::start(&root, &source(&fixture, "pine"));

    assert_eq!(second.0.reply_within(STILL_WAITING), None);

    assert_eq!(first.finish(), "published");
    assert_eq!(second.0.next_reply(), "validating");
    assert_eq!(second.finish(), "published");
    assert_eq!(
        store(&root)
            .list(BuildVerificationMode::Structural)
            .unwrap()
            .builds
            .len(),
        2
    );
}

/// An install validates the copied tree, then the tree in its transaction, then
/// the frozen build.
#[test]
fn an_install_waiting_for_a_killed_one_completes() {
    for validations in 0..3 {
        let fixture = TestDirectory::new("killed-install");
        let root = fixture.join("builds");
        let tree = source(&fixture, "cedar");
        let mut first = Installer::start_holding(&root, &tree);

        for _ in 0..validations {
            first.proceed();
            assert_eq!(first.0.next_reply(), "validating");
        }

        let second = Installer::start(&root, &tree);
        assert_eq!(second.0.reply_within(STILL_WAITING), None);

        first.0.kill();
        assert_eq!(second.0.next_reply(), "validating");
        assert_eq!(
            second.finish(),
            if validations == 0 {
                "published"
            } else {
                "reused"
            },
            "killed after {validations} validations"
        );

        let listing = store(&root).list(BuildVerificationMode::Full).unwrap();
        assert_eq!(listing.pending_transactions, 0);
        assert_eq!(listing.builds.len(), 1);
        assert_eq!(listing.builds[0].state, BuildState::Ready);
        assert_eq!(
            listing.builds[0].verification,
            Some(BuildVerification::Verified)
        );
        assert_eq!(fs::read_dir(root.join("staging")).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[test]
#[ignore = "a child process the tests in this file start"]
fn interrupted_install_process() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    extern "C" fn interrupted(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::Release);
    }

    // SAFETY: a zeroed `sigaction` is valid and asks for no restart of the call
    // a signal interrupts; the handler only stores to an atomic.
    let installing = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = interrupted as *const () as libc::sighandler_t;
        assert_eq!(
            libc::sigaction(libc::SIGUSR1, &raw const action, std::ptr::null_mut()),
            0
        );
        libc::pthread_self()
    };
    std::thread::spawn(move || {
        io::stdin().read_line(&mut String::new()).unwrap();
        // SAFETY: the test thread is alive: it waits for the store's lock.
        assert_eq!(unsafe { libc::pthread_kill(installing, libc::SIGUSR1) }, 0);
        while !INTERRUPTED.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        reply("interrupted");
    });
    let store = store(Path::new(&std::env::var_os(STORE).unwrap()));

    match store.install(Path::new(&std::env::var_os(SOURCE).unwrap())) {
        Ok(outcome) => reply(outcome.disposition.code()),
        Err(error) => reply(&error.to_string()),
    }
}

#[cfg(unix)]
#[test]
fn an_install_keeps_waiting_after_a_signal() {
    let fixture = TestDirectory::new("interrupted-wait");
    let root = fixture.join("builds");
    let cedar = source(&fixture, "cedar");
    let running = Installer::start_holding(&root, &cedar);
    let mut waiting = ChildTest::start(
        &std::env::current_exe().unwrap(),
        "interrupted_install_process",
        &[(STORE, &root), (SOURCE, &cedar)],
    );
    assert_eq!(waiting.reply_within(STILL_WAITING), None);

    assert_eq!(waiting.ask("interrupt"), "interrupted");

    assert_eq!(waiting.reply_within(STILL_WAITING), None);
    assert_eq!(running.finish(), "published");
    assert_eq!(waiting.next_reply(), "reused");
    waiting.finish();
}

/// An install that the system ends when it writes a file of more than 100 bytes,
/// which only the record of the change is.
#[cfg(unix)]
#[test]
#[ignore = "a child process the tests in this file start"]
fn install_process_with_a_file_size_limit() {
    let store = store(Path::new(&std::env::var_os(STORE).unwrap()));
    let limit = libc::rlimit {
        rlim_cur: 100,
        rlim_max: 100,
    };
    // SAFETY: both calls change this process alone; `limit` outlives its call.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const limit), 0);
    }

    let outcome = store.install(Path::new(&std::env::var_os(SOURCE).unwrap()));

    panic!("the install ended with {outcome:?}");
}

#[cfg(unix)]
#[test]
fn an_install_killed_while_it_records_its_change_blocks_nothing() {
    use std::os::unix::process::ExitStatusExt;

    let fixture = TestDirectory::new("killed-while-recording");
    let root = fixture.join("builds");
    let cedar = source(&fixture, "cedar");
    let killed = ChildTest::start(
        &std::env::current_exe().unwrap(),
        "install_process_with_a_file_size_limit",
        &[(STORE, &root), (SOURCE, &cedar)],
    );
    assert_eq!(killed.wait().signal(), Some(libc::SIGXFSZ));
    assert_eq!(fs::read_dir(root.join("transactions")).unwrap().count(), 1);

    let outcome = store(&root).install(&cedar).unwrap();

    assert_eq!(outcome.disposition.code(), "published");
    assert_eq!(fs::read_dir(root.join("transactions")).unwrap().count(), 0);
}

#[test]
fn a_name_is_written_once_the_running_install_ends() {
    let fixture = TestDirectory::new("name-during-install");
    let root = fixture.join("builds");
    let store = store(&root);
    let id = store.install(&source(&fixture, "cedar")).unwrap().build_id;
    let name = stable();
    let running = Installer::start_holding(&root, &source(&fixture, "pine"));

    std::thread::scope(|scope| {
        let naming = scope.spawn(|| {
            store.name_build(&name, &id)?;
            store.select_named(&name, &id)
        });

        std::thread::sleep(STILL_WAITING);
        assert!(!naming.is_finished());

        assert_eq!(running.finish(), "published");
        assert_eq!(naming.join().unwrap().unwrap().build_id, id);
    });
}

#[test]
fn cleaning_is_refused_at_once_while_another_process_installs() {
    let fixture = TestDirectory::new("clean-during-install");
    let root = fixture.join("builds");
    let store = store(&root);
    let id = store.install(&source(&fixture, "cedar")).unwrap().build_id;
    let running = Installer::start_holding(&root, &source(&fixture, "pine"));

    let refused = store.clean(BuildCleanMode::Apply).unwrap_err();

    assert_eq!(refused.code(), "store_busy");
    assert!(store.build_path(&id).is_dir());
    assert_eq!(running.finish(), "published");
}

#[test]
#[ignore = "a child process the tests in this file start"]
fn replace_process() {
    let store = store(Path::new(&std::env::var_os(STORE).unwrap()));
    let sources = PathBuf::from(std::env::var_os(SOURCE).unwrap());
    let name = stable();
    let trees = [sources.join("source-cedar"), sources.join("source-pine")];

    for round in 0..20 {
        let replacement = store.install(&trees[round % 2]).unwrap().build_id;
        let named = store.named_builds().unwrap()[&name].clone();

        store.replace_name(&name, &named, &replacement).unwrap();
        store.clean(BuildCleanMode::Apply).unwrap();
    }
    reply("replaced");
}

#[test]
fn lookups_succeed_while_another_process_replaces_and_cleans_builds() {
    let fixture = TestDirectory::new("lookup-during-replace");
    let root = fixture.join("builds");
    let store = store(&root);
    let name = stable();
    let id = store
        .install_named(&source(&fixture, "pine"), &name)
        .unwrap()
        .build_id;
    source(&fixture, "cedar");
    store.select_named(&name, &id).unwrap();
    let replacing = ChildTest::start(
        &std::env::current_exe().unwrap(),
        "replace_process",
        &[(STORE, &root), (SOURCE, fixture.path())],
    );
    let started = Instant::now();
    let mut lookups = 0;

    while replacing.reply_within(Duration::ZERO).is_none() {
        assert!(started.elapsed() < REPLACE_DEADLINE);
        let named = store.lease_named(&name).unwrap();
        let default = store.lease_default_worker().unwrap().unwrap();

        for lease in [named, default] {
            assert!(lease.path().join("prefix/lib/libphp.a").is_file());
        }
        assert!(store.named_builds().unwrap().contains_key(&name));
        assert_eq!(store.default_build().unwrap().unwrap().name, name);
        lookups += 1;
    }

    assert!(lookups > 1);
    replacing.finish();
}

#[test]
#[ignore = "a child process the tests in this file start"]
fn lease_process() {
    let lease = store(Path::new(&std::env::var_os(STORE).unwrap()))
        .lease_named(&stable())
        .unwrap();

    reply(lease.build_id().as_str());
    io::stdin().read_line(&mut String::new()).unwrap();
}

#[test]
fn a_replaced_build_stays_while_another_process_leases_it() {
    let fixture = TestDirectory::new("replace-leased");
    let root = fixture.join("builds");
    let store = store(&root);
    let name = stable();
    let id = store
        .install_named(&source(&fixture, "cedar"), &name)
        .unwrap()
        .build_id;
    let replacement = store.install(&source(&fixture, "pine")).unwrap().build_id;
    let mut leasing = ChildTest::start(
        &std::env::current_exe().unwrap(),
        "lease_process",
        &[(STORE, &root)],
    );
    assert_eq!(leasing.next_reply(), id.as_str());

    store.replace_name(&name, &id, &replacement).unwrap();
    let kept = store.clean(BuildCleanMode::Apply).unwrap().kept;

    assert_eq!(kept_as(&kept, &id), Some(&BuildKeepReason::Leased));
    assert_eq!(store.lease_named(&name).unwrap().build_id(), &replacement);

    leasing.send("release");
    leasing.finish();
    assert_eq!(store.clean(BuildCleanMode::Apply).unwrap().removed, [id]);
}

fn kept_as<'a>(kept: &'a [KeptBuild], id: &BuildId) -> Option<&'a BuildKeepReason> {
    kept.iter()
        .find(|kept| &kept.build_id == id)
        .map(|kept| &kept.reason)
}
