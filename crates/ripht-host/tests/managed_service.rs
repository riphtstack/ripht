#![cfg(unix)]

use std::num::NonZeroU64;
use std::time::Duration;

use ripht_host::managed_service::{
    Config, Drain, Health, LaunchError, Outcome, Phase, Readiness, Refusal, Service, Stop,
};
use ripht_host::process::{ProcessLaunchSpec, ProcessSignal};

/// No passing test reaches it.
const LIMIT: Duration = Duration::from_secs(10);

fn configuration(script: &str) -> Config {
    Config::new(
        ProcessLaunchSpec::new("/bin/sh")
            .arguments(["-c", script])
            .capture_output(true),
        NonZeroU64::MIN,
    )
}

#[tokio::test]
async fn captured_output_has_a_changed_only_wake() {
    let silence = tempfile::NamedTempFile::new().expect("silence");
    let script = format!(
        "while [ -e '{}' ]; do sleep 0.01; done; printf 'woken\\n'; exec sleep 30",
        silence.path().display()
    );
    let service = Service::launch(configuration(&script))
        .await
        .expect("launch managed service");
    let mut activity = service
        .control
        .subscribe_output()
        .expect("captured output subscription");
    drop(silence);

    tokio::time::timeout(LIMIT, activity.changed())
        .await
        .expect("output activity deadline")
        .expect("output activity source");
    assert!(activity.borrow_and_update().revision() > 0);
    let output = service
        .control
        .read_output(10)
        .await
        .expect("read woken output");
    assert!(output.lines().iter().any(|line| line.bytes() == b"woken"));

    service
        .control
        .request_stop(Stop::Forced)
        .await
        .expect("stop managed service");
    service
        .completion
        .await
        .expect("managed service completion");
}

#[tokio::test]
async fn ready_health_drain_and_reap_are_one_owned_lifecycle() {
    // The child drains for as long as this file exists.
    let draining_work = tempfile::NamedTempFile::new().expect("draining work");
    let script = format!(
        "trap 'while [ -e \"{}\" ]; do sleep 0.01; done; exit' TERM; \
         printf 'started\\n'; while :; do sleep 0.01; done",
        draining_work.path().display()
    );
    let service =
        Service::launch(configuration(&script).drain_signal(Some(ProcessSignal::Terminate)))
            .await
            .expect("launch managed service");
    let controller = service.control;

    let started = tokio::time::timeout(LIMIT, async {
        loop {
            let output = controller.read_output(10).await.expect("read output");
            if output.lines().iter().any(|line| line.bytes() == b"started") {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(started.is_ok(), "startup output was not captured");

    let ready = controller.report_ready().await.expect("report ready");
    assert_eq!(ready.phase, Phase::Ready);
    assert_eq!(ready.readiness, Readiness::Ready);
    let revision = ready.revision;
    assert_eq!(
        controller
            .report_ready()
            .await
            .expect("repeat readiness")
            .revision,
        revision
    );

    let healthy = controller
        .report_health(Health::Healthy)
        .await
        .expect("report health");
    assert_eq!(healthy.health, Health::Healthy);
    let draining = controller
        .request_drain(Drain::default())
        .await
        .expect("request drain");
    assert_eq!(draining.phase, Phase::Draining);
    assert!(draining.stop_deadline.is_none());
    assert!(draining.kill_deadline.is_none());

    drop(draining_work);

    let completion = tokio::time::timeout(LIMIT, service.completion)
        .await
        .expect("managed service completion deadline")
        .expect("managed service completion");
    assert_eq!(completion.status.phase, Phase::Stopped);
    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Stopped { forced: false, .. })
    ));
    assert!(
        !completion
            .status
            .root
            .is_current()
            .expect("revalidate reaped root")
    );
    let output = completion
        .output
        .expect("final output drain")
        .expect("captured output");
    assert!(output.is_captured());
}

#[tokio::test(start_paused = true)]
async fn kill_deadline_escalates_a_term_ignoring_child_once() {
    let service = Service::launch(configuration(
        "trap '' TERM; printf 'started\\n'; while sleep 30; do :; done",
    ))
    .await
    .expect("launch managed service");
    let controller = service.control;

    // The script prints once it ignores SIGTERM.
    controller
        .subscribe_output()
        .expect("captured output")
        .wait_for(|activity| activity.revision() > 0)
        .await
        .expect("script output");

    controller.report_ready().await.expect("report ready");
    let stopping = controller
        .request_stop(Stop::Graceful {
            kill_after: Some(Duration::from_secs(60)),
        })
        .await
        .expect("request graceful stop");
    assert_eq!(stopping.phase, Phase::Stopping);
    assert!(stopping.stop_deadline.is_none());
    assert!(stopping.kill_deadline.is_some());

    let output_controller = controller.clone();
    let output_flood =
        tokio::spawn(async move { while output_controller.read_output(1).await.is_ok() {} });
    tokio::time::advance(Duration::from_secs(60)).await;
    let completion = service.completion.await.expect("forced completion");
    output_flood.await.expect("output flood task");
    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Stopped { forced: true, .. })
    ));
    assert!(completion.status.stop_deadline.is_none());
    assert!(completion.status.kill_deadline.is_none());
    assert!(
        !completion
            .status
            .root
            .is_current()
            .expect("revalidate dropped-controller root")
    );
}

#[tokio::test(start_paused = true)]
async fn status_preserves_both_deadlines_through_stop_acceptance() {
    let service = Service::launch(configuration(
        "trap '' TERM; printf 'started\\n'; while sleep 30; do :; done",
    ))
    .await
    .expect("launch managed service");
    let controller = service.control;

    controller.report_ready().await.expect("report ready");
    let now = tokio::time::Instant::now();
    let draining = controller
        .request_drain(Drain {
            stop_after: Some(Duration::from_secs(60)),
            kill_after: Some(Duration::from_secs(120)),
        })
        .await
        .expect("request drain");

    assert_eq!(draining.stop_deadline, Some(now + Duration::from_secs(60)));
    assert_eq!(draining.kill_deadline, Some(now + Duration::from_secs(120)));

    let accepted = controller.accept_stop().await.expect("accept managed stop");

    assert_eq!(accepted.phase, Phase::Stopping);
    assert_eq!(accepted.stop_deadline, None);
    assert_eq!(accepted.kill_deadline, draining.kill_deadline);
    assert!(accepted.revision > draining.revision);

    controller
        .request_stop(Stop::Forced)
        .await
        .expect("force managed stop");
    let completion = service.completion.await.expect("forced completion");

    assert_eq!(completion.status.stop_deadline, None);
    assert_eq!(completion.status.kill_deadline, None);
}

#[tokio::test]
async fn startup_refusal_remains_the_terminal_outcome() {
    let service = Service::launch(
        configuration("exec sleep 30").refusal_kill_after(Some(Duration::from_secs(1))),
    )
    .await
    .expect("launch managed service");
    let refusal = Refusal {
        message: "address in use".to_string(),
        exit_code: Some(78),
    };

    service
        .control
        .report_refused(refusal.clone())
        .await
        .expect("report refusal");
    let completion = tokio::time::timeout(LIMIT, service.completion)
        .await
        .expect("refusal completion deadline")
        .expect("refusal completion");

    assert_eq!(completion.status.phase, Phase::Failed);
    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Refused { refusal: found, .. }) if found == refusal
    ));
}

#[tokio::test]
async fn unexpected_child_exit_is_not_relabeled_as_a_clean_stop() {
    let service = Service::launch(configuration("exit 7"))
        .await
        .expect("launch managed service");

    let completion = tokio::time::timeout(LIMIT, service.completion)
        .await
        .expect("crash completion deadline")
        .expect("crash completion");

    assert_eq!(completion.status.phase, Phase::Failed);
    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Exited { exit }) if exit.code == Some(7)
    ));
}

#[tokio::test]
async fn a_stopped_child_keeps_its_service_until_it_exits() {
    let service = Service::launch(configuration("kill -STOP $$; exit 7"))
        .await
        .expect("launch managed service");
    let pid = service.status.borrow().root.pid().get();
    let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: `information` is writable, and `WNOWAIT` leaves the child as it is.
    let stopped = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            information.as_mut_ptr(),
            libc::WSTOPPED | libc::WNOWAIT,
        )
    };
    assert_eq!(stopped, 0);

    let ready = service.control.report_ready().await.expect("report ready");

    assert_eq!(ready.phase, Phase::Ready);

    // SAFETY: `pid` is the service's child, which it has not reaped.
    assert_eq!(unsafe { libc::kill(pid.cast_signed(), libc::SIGCONT) }, 0);
    let completion = tokio::time::timeout(LIMIT, service.completion)
        .await
        .expect("exit deadline")
        .expect("exit completion");

    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Exited { exit }) if exit.code == Some(7)
    ));
}

#[tokio::test]
async fn dropping_every_controller_forces_owned_cleanup() {
    let service = Service::launch(configuration("trap '' TERM; while sleep 30; do :; done"))
        .await
        .expect("launch managed service");

    drop(service.control);
    drop(service.status);
    let completion = tokio::time::timeout(LIMIT, service.completion)
        .await
        .expect("dropped-controller completion deadline")
        .expect("dropped-controller completion");

    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Stopped { forced: true, .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn stable_idle_has_no_state_cadence() {
    let service = Service::launch(configuration("exec sleep 30"))
        .await
        .expect("launch managed service");
    let controller = service.control;

    let ready = controller.report_ready().await.expect("report ready");
    tokio::time::advance(Duration::from_secs(3_600)).await;
    tokio::task::yield_now().await;
    assert_eq!(controller.subscribe().borrow().revision, ready.revision);

    controller
        .request_stop(Stop::Forced)
        .await
        .expect("force stop");
    service.completion.await.expect("forced completion");
}

#[test]
fn a_service_stops_while_the_blocking_pool_is_full() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("runtime");
    let (release, held) = std::sync::mpsc::channel::<()>();

    runtime.spawn_blocking(move || held.recv());

    let completion = runtime.block_on(async {
        tokio::time::timeout(LIMIT, async {
            let service = Service::launch(configuration("exec sleep 30"))
                .await
                .expect("launch managed service");

            service
                .control
                .request_stop(Stop::Forced)
                .await
                .expect("stop managed service");
            service
                .completion
                .await
                .expect("managed service completion")
        })
        .await
    });

    drop(release);

    assert_eq!(
        completion.expect("the service stops").status.phase,
        Phase::Stopped
    );
}

#[test]
fn a_service_launches_on_a_runtime_that_is_not_running_yet() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let handle = runtime.handle().clone();
    let (launched, launch) = std::sync::mpsc::channel();

    // Only `Runtime::block_on` would run the runtime's tasks.
    std::thread::spawn(move || {
        launched.send(handle.block_on(Service::launch(configuration("exec sleep 30"))))
    });

    let service = launch
        .recv_timeout(LIMIT)
        .expect("the launch responds")
        .expect("launch managed service");

    let completion = runtime.block_on(async {
        service
            .control
            .request_stop(Stop::Forced)
            .await
            .expect("stop managed service");
        service
            .completion
            .await
            .expect("managed service completion")
    });

    assert_eq!(completion.status.phase, Phase::Stopped);
}

#[test]
fn a_stopped_runtime_refuses_to_launch() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let handle = runtime.handle().clone();

    drop(runtime);

    let (launched, launch) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        launched.send(handle.block_on(Service::launch(configuration("exec sleep 30"))))
    });

    assert!(matches!(
        launch.recv_timeout(LIMIT),
        Ok(Err(LaunchError::RuntimeStopped))
    ));
}
