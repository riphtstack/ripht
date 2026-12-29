use std::cell::Cell;
use std::sync::mpsc;

use super::*;

/// Only a hang takes this long, and less than the `sleep 30` a test starts.
pub(super) const LIMIT: Duration = Duration::from_secs(20);

thread_local! {
    /// How many more output readers this thread may start.
    static READERS_LEFT: Cell<Option<usize>> = const { Cell::new(None) };
}

pub(super) fn fail_injected_reader() -> io::Result<()> {
    match READERS_LEFT.get() {
        Some(0) => {
            READERS_LEFT.set(None);

            Err(io::Error::other("injected reader thread failure"))
        }
        left => {
            READERS_LEFT.set(left.map(|left| left - 1));

            Ok(())
        }
    }
}

fn launched() -> (OwnedProcessRegistry, ProcessIdentity) {
    let registry = OwnedProcessRegistry::default();
    let identity = registry
        .launch(ProcessLaunchSpec::new("/bin/sh").arguments(["-c", "exec sleep 30"]))
        .unwrap()
        .identity();

    (registry, identity)
}

#[test]
fn failed_retirement_is_sticky_and_never_restarts_verification() {
    let (registry, identity) = launched();
    let completed = registry.retention.completion();
    let mut children = registry.children.lock().unwrap();
    let child = children.get_mut(&identity).unwrap();
    let deadline = cleanup::deadline();
    let first = child
        .retire_with(deadline, |_, received| {
            assert_eq!(received, deadline);

            Err(io::Error::other("injected verification failure"))
        })
        .unwrap_err();
    let second = child
        .retire_with(cleanup::deadline(), |_, _| {
            panic!("caller cannot restart verification")
        })
        .unwrap_err();

    assert_eq!(first.to_string(), second.to_string());

    assert!(child.exit().is_none());

    drop(children);

    drop(registry);

    finish_worker(completed);
}

#[test]
fn an_interrupted_retirement_stays_failed() {
    let (registry, identity) = launched();
    let completed = registry.retention.completion();
    let mut owned = registry.children.lock().unwrap().remove(&identity).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        owned.retire_with(cleanup::deadline(), |_, _| panic!("interrupt verification"))
    }));
    let retirement = owned.retire(cleanup::deadline());

    drop(owned);

    drop(registry);

    assert!(result.is_err());

    assert!(retirement.unwrap_err().to_string().contains("interrupted"));

    finish_worker(completed);
}

#[test]
fn partial_launch_guard_transfers_its_child_during_unwind() {
    let owner = retention::Owner::default();
    let completed = owner.completion();
    let mut identity = None;
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let child = sleeping();
        let mut pending = PendingChild::new(retention::OwnedChild::new(child, owner));

        identity = ProcessIdentity::read(pending.child().id()).unwrap();

        panic!("interrupt identity and capture setup");
    }));

    finish_worker(completed);

    assert!(outcome.is_err());

    assert!(!identity.unwrap().is_current().unwrap());
}

#[test]
fn unfinished_capture_is_a_failure_without_a_blocking_join() {
    let (release, waiting) = mpsc::channel();
    let (finished, completion) = mpsc::channel();
    let reader = thread::spawn(move || {
        let _ = waiting.recv();
        let _ = finished.send(());

        Ok(())
    });
    let (activity, _) = watch::channel(ProcessOutputActivity::default());
    let mut capture = Capture {
        transcript: Arc::new(Mutex::new(Transcript::default())),
        activity,
        readers: vec![reader],
        cancel: child_output::CancelSignal::open().unwrap(),
    };
    // The reader is released only below, so a join here would never return.
    let error = capture.finish(Instant::now()).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::TimedOut);

    assert_eq!(capture.readers.len(), 1);

    release.send(()).unwrap();
    completion.recv_timeout(LIMIT).unwrap();

    capture.finish(cleanup::deadline()).unwrap();
}

#[test]
fn completed_capture_reader_errors_are_not_discarded() {
    let reader = thread::spawn(|| Err(io::Error::other("injected reader failure")));

    assert_eq!(
        child_output::wait_for_threads(std::slice::from_ref(&reader), Instant::now() + LIMIT),
        child_output::ThreadWait::Finished
    );

    let (activity, _) = watch::channel(ProcessOutputActivity::default());
    let mut capture = Capture {
        transcript: Arc::new(Mutex::new(Transcript::default())),
        activity,
        readers: vec![reader],
        cancel: child_output::CancelSignal::open().unwrap(),
    };

    assert!(
        capture
            .finish(cleanup::deadline())
            .unwrap_err()
            .to_string()
            .contains("injected reader failure")
    );
}

#[test]
fn a_completed_reader_panic_drops_its_payload() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Payload(Arc<AtomicBool>);

    impl Drop for Payload {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let payload = Payload(dropped.clone());
    let reader = thread::spawn(move || -> io::Result<()> { std::panic::panic_any(payload) });

    assert_eq!(
        child_output::wait_for_threads(std::slice::from_ref(&reader), Instant::now() + LIMIT,),
        child_output::ThreadWait::Finished,
    );

    let (activity, _) = watch::channel(ProcessOutputActivity::default());
    let mut capture = Capture {
        transcript: Arc::new(Mutex::new(Transcript::default())),
        activity,
        readers: vec![reader],
        cancel: child_output::CancelSignal::open().unwrap(),
    };

    assert!(capture.finish(cleanup::deadline()).is_err());

    assert!(dropped.load(Ordering::Acquire));
}

#[test]
fn a_handover_kills_the_child_before_the_worker_acts() {
    let (owner, release, _) = retention::Owner::paused().unwrap();
    let completed = owner.completion();
    let child = sleeping();
    let pid = child.id();

    drop(retention::OwnedChild::new(child, owner));

    assert_eq!(ending_signal(pid), libc::SIGKILL);

    drop(release);

    finish_worker(completed);

    assert_collected(pid);
}

#[test]
fn a_registry_handover_kills_its_children_before_the_worker_acts() {
    let mut registry = OwnedProcessRegistry::default();
    let (release, completed) = registry.pause_retention();
    let pid = registry
        .launch(ProcessLaunchSpec::new("sleep").arguments(["30"]))
        .unwrap()
        .identity()
        .pid()
        .get();

    drop(registry.retain_cleanup(|| {}));

    assert_eq!(ending_signal(pid), libc::SIGKILL);

    drop(release);

    finish_worker(completed);

    assert_collected(pid);
}

#[test]
fn a_signal_reaches_the_group_of_an_exited_leader() {
    let registry = OwnedProcessRegistry::default();
    let identity = registry
        .launch(
            ProcessLaunchSpec::new("/bin/sh")
                .arguments([
                    "-c",
                    "exec 2>/dev/null; (trap 'echo stopped; exit' TERM; echo ready; while :; do sleep 0.01; done) &",
                ])
                .capture_output(true),
        )
        .unwrap()
        .identity();

    assert_eq!(next_line(&registry, identity), b"ready");

    assert_eq!(ending_signal(identity.pid().get()), 0);

    assert_eq!(
        registry.signal(identity, ProcessSignal::Terminate).unwrap(),
        ProcessSignalOutcome::Signaled
    );

    assert_eq!(next_line(&registry, identity), b"stopped");

    assert_eq!(
        registry
            .signal_root(identity, ProcessSignal::Terminate)
            .unwrap(),
        ProcessSignalOutcome::Gone
    );
}

#[test]
fn a_child_reaped_by_other_code_is_not_signaled_and_ends_its_cleanup() {
    let registry = OwnedProcessRegistry::default();
    let completed = registry.retention.completion();
    let identity = registry
        .launch(
            ProcessLaunchSpec::new("/bin/sh")
                .arguments([
                    "-c",
                    "sh -c 'trap \"echo stopped; exit\" TERM; echo $$; while :; do sleep 0.01; done' & exec sleep 30",
                ])
                .capture_output(true),
        )
        .unwrap()
        .identity();
    let pid = identity.pid().get() as libc::pid_t;
    let member = String::from_utf8(next_line(&registry, identity))
        .unwrap()
        .parse::<libc::pid_t>()
        .unwrap();

    // SAFETY: `pid` is this fixture's unreaped child.
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
        assert_eq!(libc::waitpid(pid, std::ptr::null_mut(), 0), pid);
    }

    assert_eq!(
        registry.signal(identity, ProcessSignal::Kill).unwrap(),
        ProcessSignalOutcome::Gone
    );

    // SAFETY: the member runs until this signal ends it.
    assert_eq!(unsafe { libc::kill(member, libc::SIGTERM) }, 0);

    assert_eq!(next_line(&registry, identity), b"stopped");

    assert_eq!(
        registry.poll(identity).unwrap_err().to_string(),
        format!("could not wait for /bin/sh (process {pid}): No child processes (os error 10)"),
    );

    drop(registry);

    finish_worker(completed);
}

#[test]
fn a_cleanup_failure_names_the_program_once() {
    let (registry, identity) = launched();

    registry.inject_cleanup_failure(identity);

    assert_eq!(
        registry.poll(identity).unwrap_err().to_string(),
        format!(
            "could not end every process of /bin/sh (process {}): injected owned cleanup failure",
            identity.pid(),
        ),
    );
}

#[test]
fn a_launch_that_hangs_holds_up_no_other_launch() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;

    let (mut child, mut parent) = UnixStream::pair().unwrap();
    let mut hanging = Command::new("sleep");

    hanging.arg("30");

    // SAFETY: before it runs the program, the child only writes to and reads
    // from its socket.
    unsafe {
        hanging.pre_exec(move || {
            child.write_all(b"1")?;
            child.read_exact(&mut [0])
        });
    }

    let hung = thread::spawn(move || Leader::spawn(hanging));

    parent.read_exact(&mut [0]).unwrap();

    let (launched, launch) = mpsc::channel();

    thread::spawn(move || launched.send(sleeping()));

    let other = launch.recv_timeout(LIMIT);

    parent.write_all(b"1").unwrap();

    for mut child in [hung.join().unwrap().unwrap(), other.unwrap()] {
        child
            .retire(cleanup::deadline(), cleanup::retire_group)
            .unwrap();
    }
}

/// Linux sends the parent-death signal when the thread that forked ends.
#[cfg(target_os = "linux")]
#[test]
fn a_child_outlives_the_thread_that_launched_it() {
    let registry = OwnedProcessRegistry::default();
    let (identity, launcher) = thread::scope(|scope| {
        scope
            .spawn(|| {
                let launched = registry
                    .launch(ProcessLaunchSpec::new("sleep").arguments(["30"]))
                    .unwrap();

                // SAFETY: gettid only reads the caller's identity.
                (launched.identity(), unsafe { libc::gettid() })
            })
            .join()
            .unwrap()
    });
    let launcher = PathBuf::from(format!("/proc/self/task/{launcher}"));

    while launcher.exists() {
        thread::yield_now();
    }

    registry.signal(identity, ProcessSignal::Terminate).unwrap();

    assert_eq!(ending_signal(identity.pid().get()), libc::SIGTERM);
}

#[test]
fn an_exited_child_keeps_its_identity_until_it_is_reaped() {
    let mut child = sleeping();
    let running = ProcessIdentity::read(child.id()).unwrap().unwrap();

    child
        .signal(Recipient::Leader, ProcessSignal::Kill)
        .unwrap();
    ending_signal(child.id());

    assert_eq!(leader::unreaped_identity(child.id()), Ok(running));

    child
        .retire(cleanup::deadline(), cleanup::retire_group)
        .unwrap();
}

#[test]
fn failed_capture_setup_keeps_custody_after_unsuccessful_cleanup() {
    let (owner, release, _) = retention::Owner::paused().unwrap();
    let completed = owner.completion();
    let child = sleeping();
    let pid = child.id();
    let mut pending = PendingChild::new(retention::OwnedChild::new(child, owner));

    assert!(Capture::start(pending.child()).is_err());

    assert!(
        pending
            .child()
            .retire(Instant::now(), cleanup::retire_group)
            .is_err()
    );

    assert!(pending.child.is_some());

    drop(pending);

    // SAFETY: the failed attempt left this fixture's child unreaped.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);

    drop(release);

    finish_worker(completed);

    assert_collected(pid);
}

#[test]
fn second_reader_spawn_failure_cleans_up_the_partial_launch() {
    let registry = OwnedProcessRegistry::default();

    READERS_LEFT.set(Some(1));

    let error = registry
        .launch(
            ProcessLaunchSpec::new("sleep")
                .arguments(["30"])
                .capture_output(true),
        )
        .unwrap_err();
    let completed = registry.retention.completion();

    assert!(matches!(
        error,
        ProcessRegistryError::Capture { ref source, .. }
            if source.to_string() == "injected reader thread failure"
    ));

    assert!(registry.children.lock().unwrap().is_empty());

    drop(registry);

    finish_worker(completed);
}

#[test]
fn partial_capture_spawn_failure_retains_the_started_reader_and_child() {
    let (owner, start_worker, retries) = retention::Owner::paused().unwrap();
    let completed = owner.completion();
    let child = sleeping();
    let pid = child.id();
    let mut pending = PendingChild::new(retention::OwnedChild::new(child, owner));
    let (release_reader, wait_for_reader) = mpsc::channel::<()>();
    let reader = thread::spawn(move || {
        let _ = wait_for_reader.recv();

        Ok(())
    });
    let (activity, _) = watch::channel(ProcessOutputActivity::default());
    let capture = Capture {
        transcript: Arc::new(Mutex::new(Transcript::default())),
        activity,
        readers: vec![reader],
        cancel: child_output::CancelSignal::open().unwrap(),
    };
    let failure = capture.with_reader(Err(io::Error::other("second reader unavailable")));
    let CaptureStartError { source, capture } = match failure {
        Ok(_) => panic!("injected second-reader failure must fail capture setup"),
        Err(error) => error,
    };

    assert_eq!(source.to_string(), "second reader unavailable");

    assert_eq!(capture.as_ref().unwrap().readers.len(), 1);

    pending.capture = capture;

    drop(pending);

    // SAFETY: the paused worker retains this fixture-owned Child and PID.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);

    drop(start_worker);

    retries.recv_timeout(LIMIT).unwrap();

    assert!(!completed.is_finished());

    drop(release_reader);

    finish_worker(completed);

    assert_collected(pid);
}

#[test]
fn poisoned_insertion_retains_the_child_and_failed_cleanup_result() {
    let mut registry = OwnedProcessRegistry::default();
    let (owner, release, _) = retention::Owner::paused().unwrap();
    let completed = owner.completion();

    registry.retention = owner.clone();

    let child = sleeping();
    let pid = child.id();
    let identity = ProcessIdentity::read(pid).unwrap().unwrap();
    let launched = Launched {
        child: retention::OwnedChild::new(child, owner),
        identity,
        capture: None,
        retirement: None,
        retained_cleanup_blocked: None,
    };

    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = registry.children.lock().unwrap();

        panic!("poison insertion");
    }));

    assert!(matches!(
        registry.insert_until(launched, Instant::now()),
        Err(ProcessRegistryError::Cleanup { .. })
    ));

    assert!(registry.children.is_poisoned());

    assert!(
        registry
            .children
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(&identity)
    );

    assert!(registry.cleanup().is_err());

    drop(registry);

    // SAFETY: the paused worker holds this fixture's unreaped child.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);

    drop(release);

    finish_worker(completed);

    assert_collected(pid);
}

#[test]
fn normal_collection_does_not_accumulate_retirement_workers() {
    let mut completed = Vec::new();

    for _ in 0..8 {
        let (mut registry, _) = launched();

        completed.push(registry.retention.completion());

        registry.cleanup().unwrap();

        drop(registry);
    }

    for worker in completed {
        finish_worker(worker);
    }
}

#[test]
fn repeated_second_reader_failures_release_descriptors_and_workers() {
    #[cfg(target_os = "macos")]
    const DESCRIPTORS: &str = "/dev/fd";
    #[cfg(target_os = "linux")]
    const DESCRIPTORS: &str = "/proc/self/fd";

    let before = std::fs::read_dir(DESCRIPTORS).unwrap().count();

    for _ in 0..8 {
        let registry = OwnedProcessRegistry::default();

        READERS_LEFT.set(Some(1));

        assert!(
            registry
                .launch(
                    ProcessLaunchSpec::new("sleep")
                        .arguments(["30"])
                        .capture_output(true),
                )
                .is_err()
        );

        let completed = registry.retention.completion();

        drop(registry);

        finish_worker(completed);
    }

    let after = std::fs::read_dir(DESCRIPTORS).unwrap().count();

    assert_eq!(after, before);
}

/// A child that sleeps until it is signaled.
pub(super) fn sleeping() -> Leader {
    let mut command = Command::new("sleep");

    command.arg("30");

    Leader::spawn(command).unwrap()
}

pub(super) fn finish_worker(worker: Arc<thread::JoinHandle<()>>) {
    assert_eq!(
        child_output::wait_for_threads(
            std::slice::from_ref(worker.as_ref()),
            Instant::now() + LIMIT,
        ),
        child_output::ThreadWait::Finished,
    );

    Arc::try_unwrap(worker)
        .expect("all senders released their worker handle")
        .join()
        .unwrap();
}

fn next_line(registry: &OwnedProcessRegistry, identity: ProcessIdentity) -> Vec<u8> {
    let deadline = Instant::now() + LIMIT;

    loop {
        let output = registry.read_output(identity, 1).unwrap();

        if let Some(line) = output.lines().first() {
            return line.bytes().to_vec();
        }

        assert!(Instant::now() < deadline, "the child wrote no line");

        thread::sleep(Duration::from_millis(1));
    }
}

/// Waits for the child to end and leaves it for its owner to reap.
fn ending_signal(pid: u32) -> i32 {
    let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();

    // SAFETY: `information` is writable and `pid` is this fixture's child.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            information.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT,
        )
    };

    assert_eq!(result, 0);

    // SAFETY: the successful wait filled in the child's status.
    unsafe { information.assume_init().si_status() }
}

/// Waits until the child is stopped and leaves that for its owner to see.
pub(super) fn wait_until_stopped(pid: u32) {
    let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();

    // SAFETY: `information` is writable and `pid` is this fixture's child.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            information.as_mut_ptr(),
            libc::WSTOPPED | libc::WNOWAIT,
        )
    };

    assert_eq!(result, 0);
}

pub(super) fn assert_collected(pid: u32) {
    let mut status = 0;

    // SAFETY: this is the exact fixture-owned PID; WNOHANG never blocks.
    assert_eq!(
        unsafe { libc::waitpid(pid as libc::pid_t, &raw mut status, libc::WNOHANG) },
        -1
    );

    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}
