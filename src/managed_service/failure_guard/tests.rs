use std::num::NonZeroU64;

use crate::process::failure_conduit::FailureListener;

use super::*;

fn registration(budget: Duration) -> (FailureRegistration, ManagedServiceFailureGuard) {
    let listener = FailureListener::bind(NonZeroU64::new(1).unwrap()).unwrap();
    let endpoint = Arc::new(listener.into_async().unwrap());

    FailureRegistration::new(endpoint, budget)
}

#[tokio::test(start_paused = true)]
async fn first_observation_fixes_absolute_deadline_before_actor_receives() {
    let (mut registration, mut guard) = registration(Duration::from_secs(3));
    let first = Instant::now();

    guard.report(first);

    tokio::time::advance(Duration::from_secs(10)).await;

    guard.report(Instant::now());

    match registration.observe().await {
        ServiceEvent::Drain { stop_at, kill_at } => {
            assert_eq!(stop_at, None);

            assert_eq!(kill_at, Some(first + Duration::from_secs(3)));
        }
        _ => panic!("failure must request bounded drain"),
    }
}

#[tokio::test]
async fn dropping_guard_and_overflow_force_owned_cleanup() {
    let (mut registration, guard) = registration(Duration::MAX);

    drop(guard);

    assert!(matches!(
        registration.observe().await,
        ServiceEvent::Stop { forced: true, .. }
    ));
}

#[tokio::test]
async fn registration_loss_is_not_verified_cleanup() {
    let (registration, guard) = registration(Duration::ZERO);
    let mut cleanup = guard.subscribe_cleanup();

    drop(registration);

    assert!(matches!(
        cleanup.wait().await,
        Err(ManagedServiceCleanupError::Abandoned)
    ));
}

#[tokio::test]
async fn cleanup_outcome_survives_registration_drop() {
    let (registration, guard) = registration(Duration::ZERO);
    let mut cleanup = guard.subscribe_cleanup();

    registration.fail(ManagedServiceCleanupError::LaunchRollbackUnverified);

    drop(registration);

    assert!(matches!(
        cleanup.wait().await,
        Err(ManagedServiceCleanupError::LaunchRollbackUnverified)
    ));
}

#[tokio::test]
async fn confirmed_cleanup_is_replayable_for_every_subscriber() {
    let (registration, guard) = registration(Duration::ZERO);
    let mut first = guard.subscribe_cleanup();
    let mut second = first.clone();

    registration.finish(Ok(()));

    assert!(first.wait().await.is_ok());

    assert!(second.wait().await.is_ok());
}

#[tokio::test]
async fn eventual_cleanup_cannot_overwrite_the_initial_failure() {
    let (registration, guard) = registration(Duration::ZERO);
    let mut cleanup = guard.subscribe_cleanup();

    registration.fail(ManagedServiceCleanupError::LaunchRollbackUnverified);

    registration.finish(Ok(()));

    assert!(matches!(
        cleanup.wait().await,
        Err(ManagedServiceCleanupError::LaunchRollbackUnverified)
    ));
}
