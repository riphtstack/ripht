use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Duration;

use ripht_server::{ChildWorker, SmokeInit, SmokeRequest, WorkerCommand, WorkerResponseFrame};

fn command() -> WorkerCommand {
    WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_ripht-server-smoke")),
        args: vec!["--worker".to_string()],
        env: BTreeMap::new(),
        current_dir: None,
    }
}

fn body(frames: &[WorkerResponseFrame]) -> &[u8] {
    frames
        .iter()
        .find_map(|frame| match frame {
            WorkerResponseFrame::Body { bytes, .. } => Some(bytes.as_slice()),
            _ => None,
        })
        .expect("body frame")
}

#[tokio::test]
async fn fake_worker_serves_static_and_front_controller_requests_then_reaps() {
    let mut worker = ChildWorker::spawn(
        &command(),
        0,
        NonZeroU64::MIN,
        SmokeInit {
            application: "smoke".to_string(),
        },
        Duration::from_secs(2),
    )
    .await
    .expect("worker starts");

    let static_frames = worker
        .execute(
            1,
            SmokeRequest {
                path: "/asset.txt".to_string(),
            },
            Duration::from_secs(2),
        )
        .await
        .expect("static request");
    let front_frames = worker
        .execute(
            2,
            SmokeRequest {
                path: "/orders/42".to_string(),
            },
            Duration::from_secs(2),
        )
        .await
        .expect("front controller request");

    assert_eq!(body(&static_frames), b"static-smoke");
    assert_eq!(body(&front_frames), b"front-controller:/orders/42");
    assert!(
        worker
            .stop(Duration::from_secs(1))
            .await
            .expect("reaped")
            .success()
    );
}

#[tokio::test]
async fn fake_worker_crash_is_observed_without_orphaning_child() {
    let mut worker = ChildWorker::spawn(
        &command(),
        0,
        NonZeroU64::MIN,
        SmokeInit {
            application: "smoke".to_string(),
        },
        Duration::from_secs(2),
    )
    .await
    .expect("worker starts");

    let result = worker
        .execute(
            1,
            SmokeRequest {
                path: "/crash".to_string(),
            },
            Duration::from_secs(2),
        )
        .await;

    assert!(result.is_err());
    assert!(
        !worker
            .stop(Duration::from_secs(1))
            .await
            .expect("reaped")
            .success()
    );
}
