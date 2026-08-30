#![cfg(unix)]

use std::num::NonZeroU64;
use std::time::Duration;

use ripht_host::managed_service::{
    ManagedService, ManagedServiceConfig, ManagedServiceDrain, ManagedServiceHealth,
    ManagedServiceOutcome, ManagedServicePhase, ManagedServiceReadiness, ManagedServiceRefusal,
    ManagedServiceStop,
};
use ripht_host::process::{ProcessLaunchSpec, ProcessSignal};

fn configuration(script: &str) -> ManagedServiceConfig {
    ManagedServiceConfig::new(
        ProcessLaunchSpec::new("/bin/sh")
            .arguments(["-c", script])
            .capture_output(true),
        NonZeroU64::new(1).expect("generation"),
    )
}

#[tokio::test]
async fn captured_output_has_a_changed_only_wake() {
    let service = ManagedService::launch(configuration(
        "sleep 0.05; printf 'woken\\n'; exec sleep 30",
    ))
    .await
    .expect("launch managed service");
    let mut activity = service
        .controller
        .subscribe_output()
        .expect("captured output subscription");

    tokio::time::timeout(Duration::from_secs(2), activity.changed())
        .await
        .expect("output activity deadline")
        .expect("output activity source");
    assert!(activity.borrow_and_update().revision() > 0);
    let output = service
        .controller
        .read_output(10)
        .await
        .expect("read woken output");
    assert!(output.lines().iter().any(|line| line.bytes() == b"woken"));

    service
        .controller
        .request_stop(ManagedServiceStop::Forced)
        .await
        .expect("stop managed service");
    service
        .completion
        .await
        .expect("managed service completion");
}

#[tokio::test]
async fn ready_health_drain_and_reap_are_one_owned_lifecycle() {
    let service = ManagedService::launch(
        configuration("printf 'started\\n'; exec sleep 30")
            .drain_signal(Some(ProcessSignal::Terminate)),
    )
    .await
    .expect("launch managed service");
    let controller = service.controller;

    let started = tokio::time::timeout(Duration::from_secs(2), async {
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
    assert_eq!(ready.phase, ManagedServicePhase::Ready);
    assert_eq!(ready.readiness, ManagedServiceReadiness::Ready);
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
        .report_health(ManagedServiceHealth::Healthy)
        .await
        .expect("report health");
    assert_eq!(healthy.health, ManagedServiceHealth::Healthy);
    let draining = controller
        .request_drain(ManagedServiceDrain::default())
        .await
        .expect("request drain");
    assert_eq!(draining.phase, ManagedServicePhase::Draining);
    assert!(draining.stop_deadline.is_none());
    assert!(draining.kill_deadline.is_none());

    let completion = tokio::time::timeout(Duration::from_secs(2), service.completion)
        .await
        .expect("managed service completion deadline")
        .expect("managed service completion");
    assert_eq!(completion.status.phase, ManagedServicePhase::Stopped);
    assert!(matches!(
        completion.status.outcome,
        Some(ManagedServiceOutcome::Stopped { forced: false, .. })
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
    assert!(output.captured());
}

#[tokio::test(start_paused = true)]
async fn kill_deadline_escalates_a_term_ignoring_child_once() {
    let service = ManagedService::launch(configuration(
        "trap '' TERM; printf 'started\\n'; while sleep 30; do :; done",
    ))
    .await
    .expect("launch managed service");
    let controller = service.controller;

    controller.report_ready().await.expect("report ready");
    let stopping = controller
        .request_stop(ManagedServiceStop::Graceful {
            kill_after: Some(Duration::from_secs(60)),
        })
        .await
        .expect("request graceful stop");
    assert_eq!(stopping.phase, ManagedServicePhase::Stopping);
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
        Some(ManagedServiceOutcome::Stopped { forced: true, .. })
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
    let service = ManagedService::launch(configuration(
        "trap '' TERM; printf 'started\\n'; while sleep 30; do :; done",
    ))
    .await
    .expect("launch managed service");
    let controller = service.controller;

    controller.report_ready().await.expect("report ready");
    let now = tokio::time::Instant::now();
    let draining = controller
        .request_drain(ManagedServiceDrain {
            stop_after: Some(Duration::from_secs(60)),
            kill_after: Some(Duration::from_secs(120)),
        })
        .await
        .expect("request drain");

    assert_eq!(draining.stop_deadline, Some(now + Duration::from_secs(60)));
    assert_eq!(draining.kill_deadline, Some(now + Duration::from_secs(120)));

    let accepted = controller.accept_stop().await.expect("accept managed stop");

    assert_eq!(accepted.phase, ManagedServicePhase::Stopping);
    assert_eq!(accepted.stop_deadline, None);
    assert_eq!(accepted.kill_deadline, draining.kill_deadline);
    assert!(accepted.revision > draining.revision);

    controller
        .request_stop(ManagedServiceStop::Forced)
        .await
        .expect("force managed stop");
    let completion = service.completion.await.expect("forced completion");

    assert_eq!(completion.status.stop_deadline, None);
    assert_eq!(completion.status.kill_deadline, None);
}

#[tokio::test]
async fn startup_refusal_remains_the_terminal_outcome() {
    let service = ManagedService::launch(
        configuration("trap 'exit 78' TERM; while sleep 30; do :; done")
            .refusal_kill_after(Some(Duration::from_secs(1))),
    )
    .await
    .expect("launch managed service");
    let refusal = ManagedServiceRefusal {
        message: "address in use".to_string(),
        exit_code: Some(78),
    };

    service
        .controller
        .report_refused(refusal.clone())
        .await
        .expect("report refusal");
    let completion = tokio::time::timeout(Duration::from_secs(2), service.completion)
        .await
        .expect("refusal completion deadline")
        .expect("refusal completion");

    assert_eq!(completion.status.phase, ManagedServicePhase::Failed);
    assert!(matches!(
        completion.status.outcome,
        Some(ManagedServiceOutcome::Refused { refusal: found, .. }) if found == refusal
    ));
}

#[tokio::test]
async fn unexpected_child_exit_is_not_relabelled_as_a_clean_stop() {
    let service = ManagedService::launch(configuration("exit 7"))
        .await
        .expect("launch managed service");

    let completion = tokio::time::timeout(Duration::from_secs(2), service.completion)
        .await
        .expect("crash completion deadline")
        .expect("crash completion");

    assert_eq!(completion.status.phase, ManagedServicePhase::Failed);
    assert!(matches!(
        completion.status.outcome,
        Some(ManagedServiceOutcome::Exited { exit }) if exit.code == Some(7)
    ));
}

#[tokio::test]
async fn dropping_every_controller_forces_owned_cleanup() {
    let service = ManagedService::launch(configuration("trap '' TERM; while sleep 30; do :; done"))
        .await
        .expect("launch managed service");

    drop(service.controller);
    drop(service.status);
    let completion = tokio::time::timeout(Duration::from_secs(2), service.completion)
        .await
        .expect("dropped-controller completion deadline")
        .expect("dropped-controller completion");

    assert!(matches!(
        completion.status.outcome,
        Some(ManagedServiceOutcome::Stopped { forced: true, .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn stable_idle_has_no_state_cadence() {
    let service = ManagedService::launch(configuration(
        "trap 'exit 0' TERM; while sleep 30; do :; done",
    ))
    .await
    .expect("launch managed service");
    let controller = service.controller;

    let ready = controller.report_ready().await.expect("report ready");
    tokio::time::advance(Duration::from_secs(3_600)).await;
    tokio::task::yield_now().await;
    assert_eq!(controller.subscribe().borrow().revision, ready.revision);

    controller
        .request_stop(ManagedServiceStop::Forced)
        .await
        .expect("force stop");
    service.completion.await.expect("forced completion");
}
