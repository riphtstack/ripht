use std::num::NonZeroUsize;
use std::sync::{Arc, Weak};

use crate::managed_service::{CleanupError, FailureGuard};
use crate::process::failure_conduit::{FailureListener, FailureReceiver};
use crate::process::{
    FailedLaunch, ProcessLaunchSpec, ProcessRegistryError, ProcessSignal, ProcessTopology,
};

use super::*;

fn guarded() -> (Config, FailureGuard, Weak<FailureReceiver>) {
    guarded_with(ProcessLaunchSpec::new("/bin/sh").arguments(["-c", "exec sleep 30"]))
}

fn guarded_tree() -> (Config, FailureGuard, Weak<FailureReceiver>) {
    guarded_with(
        ProcessLaunchSpec::new("/bin/sh")
            .arguments([
                "-c",
                "trap '' TERM; /bin/sh -c 'trap \"\" TERM; exec sleep 30' & descendant=$!; echo \"descendant:$descendant\"; wait",
            ])
            .capture_output(true),
    )
}

fn guarded_with(launch: ProcessLaunchSpec) -> (Config, FailureGuard, Weak<FailureReceiver>) {
    let run_id = NonZeroU64::new(8).unwrap();
    let listener = FailureListener::bind(run_id).unwrap();
    let endpoint = Arc::new(listener.into_async().unwrap());
    let weak = Arc::downgrade(&endpoint);
    let configuration = Config::new(launch, run_id).command_capacity(NonZeroUsize::new(1).unwrap());
    let (configuration, guard) =
        configuration.with_failure_guard(endpoint, Duration::from_millis(20));

    (configuration, guard, weak)
}

async fn captured_descendant(controller: &Control) -> ProcessIdentity {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let output = controller.read_output(16).await.unwrap();

            for line in output.lines() {
                let Ok(line) = std::str::from_utf8(line.bytes()) else {
                    continue;
                };
                let Some(pid) = line.strip_prefix("descendant:") else {
                    continue;
                };
                let pid = pid.parse::<u32>().unwrap();

                return ProcessIdentity::read(pid).unwrap().unwrap();
            }

            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

// A killed orphan stays in the process table as a zombie until its new parent reaps it.
fn left_process_table(process: ProcessIdentity) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while process.is_current().unwrap() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[tokio::test]
async fn successful_launch_rollback_releases_the_endpoint_before_acknowledgment() {
    let (mut configuration, guard, endpoint) = guarded();

    configuration.launch = ProcessLaunchSpec::new("/does/not/exist");

    let mut cleanup = guard.subscribe_cleanup();

    assert!(Service::launch(configuration).await.is_err());

    assert!(cleanup.wait().await.is_ok());

    assert!(endpoint.upgrade().is_none());
}

#[tokio::test]
async fn a_launch_that_cannot_be_rolled_back_fails_every_cleanup_subscriber() {
    let (configuration, guard, _endpoint) = guarded();
    let mut children = Children::new(OwnedProcessRegistry::default(), configuration.failure);
    let mut cleanup = guard.subscribe_cleanup();
    let error = children.roll_back(FailedLaunch::from(ProcessRegistryError::Cleanup {
        program: "sleep".into(),
        pid: 1,
        source: std::io::Error::other("a member of the group remains"),
    }));

    drop(children);

    assert!(matches!(error, ProcessRegistryError::Cleanup { .. }));

    assert!(matches!(
        cleanup.wait().await,
        Err(CleanupError::LaunchRollbackUnverified)
    ));
}

/// A process outside the group holds the output pipe open, so cleanup waits
/// for it after it has reaped the leader.
#[tokio::test]
async fn other_tasks_run_while_cleanup_waits() {
    let launch = ProcessLaunchSpec::new("bash")
        .arguments([
            "-c",
            "set -m; sleep 30 & echo \"descendant:$!\"; exec sleep 30",
        ])
        .capture_output(true);
    let mut service = Service::launch(Config::new(launch, NonZeroU64::MIN))
        .await
        .unwrap();
    let leader = service.status.borrow().root.pid().get();
    let descendant = captured_descendant(&service.control).await;

    service.control.request_stop(Stop::Forced).await.unwrap();

    while !is_reaped(leader) {
        tokio::task::yield_now().await;
    }

    let finished = tokio::time::timeout(Duration::ZERO, &mut service.completion)
        .await
        .is_ok();

    ProcessTopology::capture_descendants(descendant.pid().get())
        .unwrap()
        .signal_all(ProcessSignal::Kill)
        .unwrap();

    assert!(!finished, "cleanup finished before another task could run");

    service.completion.await.unwrap().output.unwrap();
}

fn is_reaped(pid: u32) -> bool {
    let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: `information` is writable, and `WNOWAIT` reaps nothing.
    let answered = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            information.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };

    answered == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
}

#[tokio::test]
async fn independent_guard_bypasses_a_saturated_command_mailbox() {
    let (configuration, mut guard, _endpoint) = guarded();
    let mut cleanup = guard.subscribe_cleanup();
    let service = Service::launch(configuration).await.unwrap();
    let (response, received) = oneshot::channel();

    assert!(
        service
            .control
            .commands
            .try_send(ServiceCommand::Ready(response))
            .is_ok()
    );

    assert_eq!(service.control.commands.capacity(), 0);

    guard.report(tokio::time::Instant::now() - Duration::from_secs(1));

    let completion = tokio::time::timeout(Duration::from_secs(4), service.completion)
        .await
        .unwrap()
        .unwrap();

    assert!(completion.status.forced);

    if let Ok(response) = received.await {
        assert!(
            response.unwrap().forced,
            "the independent guard must win before the queued command"
        );
    }

    assert!(cleanup.wait().await.is_ok());
}

#[tokio::test]
async fn actor_panic_cleans_a_captured_term_resistant_tree_before_releasing_its_lease() {
    let (configuration, guard, endpoint) = guarded_tree();
    let mut cleanup = guard.subscribe_cleanup();
    let service = Service::launch(configuration).await.unwrap();
    let identity = service.status.borrow().root;
    let descendant = captured_descendant(&service.control).await;

    assert!(endpoint.upgrade().is_some());

    assert!(descendant.is_current().unwrap());

    assert!(
        service
            .control
            .commands
            .try_send(ServiceCommand::Panic)
            .is_ok()
    );

    assert!(
        tokio::time::timeout(Duration::from_secs(4), service.completion)
            .await
            .unwrap()
            .is_err()
    );

    assert!(cleanup.wait().await.is_ok());

    assert!(!identity.is_current().unwrap());

    assert!(left_process_table(descendant));

    assert!(endpoint.upgrade().is_none());
}

#[test]
fn runtime_shutdown_cleans_a_captured_term_resistant_tree_before_releasing_its_lease() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut cleanup, endpoint, identity) = runtime.block_on(async {
        let (configuration, guard, endpoint) = guarded_tree();
        let cleanup = guard.subscribe_cleanup();
        let service = Service::launch(configuration).await.unwrap();
        let identity = service.status.borrow().root;
        let descendant = captured_descendant(&service.control).await;

        // Keep the controller live until the runtime cancels its tasks, so
        // cancellation itself must own and complete process cleanup.
        (cleanup, endpoint, (identity, descendant, service, guard))
    });

    drop(runtime);

    let (identity, descendant, _service, _guard) = identity;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    assert!(runtime.block_on(cleanup.wait()).is_ok());

    assert!(!identity.is_current().unwrap());

    assert!(left_process_table(descendant));

    assert!(endpoint.upgrade().is_none());
}

#[tokio::test]
async fn unverified_cleanup_fails_completion_and_every_cleanup_subscriber() {
    let (mut configuration, guard, endpoint) = guarded();

    configuration.launch = configuration.launch.capture_output(true);

    let mut cleanup = guard.subscribe_cleanup();
    let mut replay = cleanup.clone();
    let service = Service::launch(configuration).await.unwrap();
    let identity = service.status.borrow().root;

    service
        .control
        .commands
        .try_send(ServiceCommand::FailCleanup)
        .unwrap();

    let completion = tokio::time::timeout(Duration::from_secs(4), service.completion)
        .await
        .unwrap()
        .unwrap();

    assert!(
        completion
            .output
            .unwrap_err()
            .to_string()
            .contains("injected owned cleanup failure")
    );

    assert!(
        cleanup
            .wait()
            .await
            .unwrap_err()
            .to_string()
            .contains("injected owned cleanup failure")
    );

    assert!(
        replay
            .wait()
            .await
            .unwrap_err()
            .to_string()
            .contains("injected owned cleanup failure")
    );

    tokio::time::timeout(Duration::from_secs(4), async {
        while endpoint.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();

    assert!(endpoint.upgrade().is_none());
    assert!(!identity.is_current().unwrap());
}

#[tokio::test]
async fn failed_cleanup_keeps_the_endpoint_and_unreaped_leader_until_worker_completion() {
    let (configuration, guard, endpoint) = guarded();
    let mut cleanup = guard.subscribe_cleanup();
    let mut registry = OwnedProcessRegistry::default();
    let (release, worker) = registry.pause_retention();
    let launched = registry.launch(configuration.launch).unwrap();
    let identity = launched.identity();
    let state = ServiceState::new(
        configuration.run_id,
        identity,
        configuration.drain_signal,
        configuration.stop_signal,
    );
    let (status, _) = watch::channel(state.status().clone());
    let (_commands, command_rx) = mpsc::channel(1);
    let (completion, completed) = oneshot::channel();

    registry.inject_cleanup_failure(identity);
    let retained_cleanup_blocked = registry.block_retained_cleanup(identity);

    let actor = ServiceActor {
        children: Children::new(registry, configuration.failure),
        state,
        identity,
        captured: false,
        refusal_kill_after: configuration.refusal_kill_after,
        commands: command_rx,
        status,
        completion,
        child_events: tokio::signal::unix::signal(SignalKind::child()).unwrap(),
        commands_open: true,
    };

    actor.complete().await;

    let completion = completed.await.unwrap();
    let mut retained_cleanup = Box::pin(completion.cleanup);

    assert!(completion.output.is_err());

    assert!(cleanup.wait().await.is_err());

    assert!(
        tokio::time::timeout(Duration::from_millis(20), retained_cleanup.as_mut())
            .await
            .is_err()
    );

    assert!(endpoint.upgrade().is_some());

    // SAFETY: the retained, unreaped leader still reserves this fixture PID.
    assert_eq!(
        unsafe { libc::kill(identity.pid().get() as libc::pid_t, 0) },
        0
    );

    drop(release);

    let retained_error = tokio::time::timeout(Duration::from_secs(2), retained_cleanup.as_mut())
        .await
        .expect("first retained recovery round is bounded")
        .unwrap_err();

    assert!(matches!(retained_error, CleanupError::Operation(_)));

    assert!(endpoint.upgrade().is_some());

    // SAFETY: the retention worker still holds the exact fixture-owned child.
    assert_eq!(
        unsafe { libc::kill(identity.pid().get() as libc::pid_t, 0) },
        0
    );

    retained_cleanup_blocked.store(false, std::sync::atomic::Ordering::Release);

    assert_eq!(
        crate::child_output::wait_for_threads(
            std::slice::from_ref(worker.as_ref()),
            std::time::Instant::now() + Duration::from_secs(4),
        ),
        crate::child_output::ThreadWait::Finished,
    );

    Arc::try_unwrap(worker).unwrap().join().unwrap();

    assert!(endpoint.upgrade().is_none());

    assert!(cleanup.wait().await.is_err());

    let mut status = 0;

    // SAFETY: only the exact fixture-owned PID is queried, without blocking.
    assert_eq!(
        unsafe {
            libc::waitpid(
                identity.pid().get() as libc::pid_t,
                &raw mut status,
                libc::WNOHANG,
            )
        },
        -1
    );

    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}
