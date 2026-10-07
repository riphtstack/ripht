use std::num::{NonZeroU32, NonZeroU64};

use super::matches_expected_identity;
use ripht_php_protocol::WorkerIdentity;

#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use tokio::sync::{Mutex, mpsc};

#[cfg(unix)]
use super::{OwnedChild, SlotCommand, SlotEvent, run_slot};
#[cfg(unix)]
use crate::WorkerExit;
#[cfg(unix)]
use crate::host::supervisor::OperationId;
#[cfg(unix)]
use crate::runtime::{ChildWorker, RuntimeError, WorkerCommand};

#[test]
fn stale_run_identity_is_rejected() {
    let current = WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), NonZeroU32::MIN);
    let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);

    assert!(!matches_expected_identity(Some(current), stale));
}

#[test]
fn stale_stop_identity_is_rejected() {
    let current = WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), NonZeroU32::MIN);
    let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);

    assert!(!matches_expected_identity(Some(current), stale));
}

#[cfg(unix)]
#[tokio::test]
async fn closed_event_channel_returns_live_child_after_cleanup_failure() {
    use std::process::Stdio;

    let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30")
        .with_process_failures(0, 1, 1);
    let mut process = tokio::process::Command::new("/bin/sleep");
    process
        .arg("30")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = process.spawn().expect("sleep process");
    let child =
        ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("owned child");
    let identity = child.identity();
    let (commands, command_rx) = mpsc::channel::<SlotCommand<()>>(1);
    let (events, event_rx) = mpsc::channel::<SlotEvent<()>>(1);
    drop(event_rx);
    commands
        .send(SlotCommand::Stop {
            operation: OperationId(1),
            expected: identity,
            deadline: tokio::sync::watch::channel(tokio::time::Instant::now()).1,
            exit: WorkerExit::Crash,
        })
        .await
        .expect("stop command");
    let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
    let exit = run_slot(
        0,
        owner,
        command,
        Arc::new(()),
        Duration::from_secs(1),
        command_rx,
        events,
    )
    .await;

    assert_eq!(exit.identity, Some(identity));
    assert!(exit.cleanup.is_err());
    let mut retained = exit.retained.expect("live child returned to supervisor");
    assert!(retained.is_live());
    retained.stop().await.expect("retry reaps exact child");
    assert!(!retained.is_live());
}

#[cfg(unix)]
#[tokio::test]
async fn actor_panic_returns_live_child_until_confirmed_reap() {
    use std::process::Stdio;

    let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30")
        .with_process_failures(0, 0, 1);
    let mut process = tokio::process::Command::new("/bin/sleep");
    process
        .arg("30")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = process.spawn().expect("sleep process");
    let child =
        ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("owned child");
    let identity = child.identity();
    let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
    let (commands, command_rx) = mpsc::channel::<SlotCommand<()>>(1);
    let (events, _event_rx) = mpsc::channel::<SlotEvent<()>>(1);
    commands
        .send(SlotCommand::Panic)
        .await
        .expect("panic command");

    let exit = run_slot(
        0,
        owner,
        command,
        Arc::new(()),
        Duration::from_secs(1),
        command_rx,
        events,
    )
    .await;

    assert_eq!(exit.identity, Some(identity));
    assert!(exit.actor_failure.is_some());
    assert!(exit.cleanup.is_err());
    let mut retained = exit.retained.expect("panic retained exact child");
    assert!(retained.is_live());
    retained.stop().await.expect("retry confirms reap");
    assert!(!retained.is_live());
}

#[cfg(unix)]
#[tokio::test]
async fn actor_cancellation_leaves_child_in_supervisor_owner() {
    use std::process::Stdio;

    let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30");
    let mut process = tokio::process::Command::new("/bin/sleep");
    process
        .arg("30")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = process.spawn().expect("sleep process");
    let child =
        ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("owned child");
    let identity = child.identity();
    let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
    let (_commands, command_rx) = mpsc::channel::<SlotCommand<()>>(1);
    let (events, _event_rx) = mpsc::channel::<SlotEvent<()>>(1);
    let task = tokio::spawn(run_slot(
        0,
        Arc::clone(&owner),
        command,
        Arc::new(()),
        Duration::from_secs(1),
        command_rx,
        events,
    ));
    tokio::task::yield_now().await;
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));

    let mut child = owner.lock().await;
    let retained = child.as_mut().expect("supervisor retained child");
    assert_eq!(retained.identity(), Some(identity));
    assert!(retained.is_live());
    retained.stop().await.expect("supervisor confirms reap");
    assert!(!retained.is_live());
}

#[cfg(unix)]
#[tokio::test]
async fn startup_deadline_overflow_precedes_process_spawn() {
    let command =
        WorkerCommand::new(std::path::PathBuf::from("/bin/true")).expect("absolute command");
    let failure = match ChildWorker::spawn(&command, 0, NonZeroU64::MIN, (), Duration::MAX).await {
        Ok(_) => panic!("deadline overflow accepted"),
        Err(failure) => failure,
    };
    let (error, retained) = failure.into_parts();

    assert!(matches!(
        error,
        RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Startup)
    ));
    assert!(retained.is_none());
}
