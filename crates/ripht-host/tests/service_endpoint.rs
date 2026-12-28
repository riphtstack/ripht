#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::num::{NonZeroU64, NonZeroUsize};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use ripht_host::managed_service::{Config, Outcome, Service};
use ripht_host::process::{ProcessIdentity, ProcessLaunchSpec};
use ripht_host::service_endpoint::{
    Client, ClientError, Credentials, ENDPOINT_TOKEN_ENV, Endpoint, EndpointConfig, EndpointError,
    Health, Observer, Phase,
};
use serde_json::{Value, json};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

const MAGIC: &[u8; 8] = b"RIPHTMS1";
const FRAME_LIMIT: usize = 16 * 1024;

fn generation() -> NonZeroU64 {
    NonZeroU64::new(41).expect("generation")
}

async fn fixture(endpoint: EndpointConfig) -> (Service, Endpoint, Credentials) {
    let reservation = Endpoint::reserve(generation(), endpoint)
        .await
        .expect("reserve endpoint");
    let credentials = reservation.credentials();
    // `exec`, not a trap loop: a shell runs a trap only after its foreground
    // child exits, so a group TERM that races the child's fork is lost.
    let launch = credentials.apply_to_launch(
        ProcessLaunchSpec::new("/bin/sh")
            .arguments([
                "-c",
                "test -n \"$RIPHT_MANAGED_SERVICE_ADDRESS\" && test -n \"$RIPHT_MANAGED_SERVICE_TOKEN\" && test \"$RIPHT_MANAGED_SERVICE_RUN_ID\" = 41 || exit 70; exec sleep 30",
            ]),
    );
    let service = Service::launch(Config::new(launch, generation()))
        .await
        .expect("launch service");
    let endpoint = reservation
        .start(service.control.clone())
        .expect("start endpoint");

    (service, endpoint, credentials)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_client_attaches_reconnects_and_drives_typed_lifecycle() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;

    let final_snapshot = tokio::task::spawn_blocking(move || {
        let (mut client, attached) = Client::attach(credentials, "event_worker")?;
        assert_eq!(attached.phase, Phase::Booting);
        assert_eq!(client.report_ready()?.phase, Phase::Ready);
        let healthy = client.report_health(Health::Healthy)?;
        assert_eq!(healthy.health, Health::Healthy);
        assert_eq!(client.observe()?.revision, healthy.revision);
        client.request_drain(Some(Duration::ZERO), Some(Duration::from_secs(5)))
    })
    .await
    .expect("join endpoint client")
    .expect("typed endpoint flow");
    assert!(matches!(
        final_snapshot.phase,
        Phase::Draining | Phase::Stopping
    ));

    let completion = tokio::time::timeout(Duration::from_secs(2), service.completion)
        .await
        .expect("service completion deadline")
        .expect("service completion");
    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Stopped { forced: false, .. })
    ));
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_stop_cancels_soft_signal_but_keeps_hard_deadline() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;

    let (draining, accepted) = tokio::task::spawn_blocking(move || {
        let (mut client, _) = Client::attach(credentials, "event_worker")?;
        client.report_ready()?;
        let draining = client.request_drain(
            Some(Duration::from_millis(50)),
            Some(Duration::from_millis(250)),
        )?;
        let accepted = client.accept_stop()?;

        Ok::<_, ClientError>((draining, accepted))
    })
    .await
    .expect("join endpoint client")
    .expect("accept managed stop");
    assert_eq!(draining.phase, Phase::Draining);
    let stop_after_ms = draining.stop_after_ms.expect("graceful deadline");
    let kill_after_ms = draining.kill_after_ms.expect("forced deadline");
    assert!(kill_after_ms > stop_after_ms);
    assert_eq!(accepted.phase, Phase::Stopping);
    assert!(!accepted.forced);
    assert_eq!(accepted.stop_after_ms, None);
    assert!(
        accepted
            .kill_after_ms
            .is_some_and(|remaining| remaining > 50)
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        service
            .control
            .subscribe()
            .borrow()
            .root
            .is_current()
            .expect("revalidate managed root"),
        "soft stop signal was not suppressed"
    );

    let completion = tokio::time::timeout(Duration::from_secs(2), service.completion)
        .await
        .expect("forced-stop completion deadline")
        .expect("forced-stop completion");
    assert!(matches!(
        completion.status.outcome,
        Some(Outcome::Stopped { forced: true, .. })
    ));
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_activity_wakes_once_per_new_exact_client() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;
    let mut activity = endpoint.subscribe_activity();
    let client = json!({"pid": std::process::id(), "start_token": 991});

    let attached = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        let client = client.clone();
        move || {
            raw_exchange(
                &credentials,
                json!({
                    "version": 3, "run_id": generation().get(), "client": client,
                    "sequence": 1, "command": {"kind": "attach", "role": "event_worker"}
                }),
            )
        }
    })
    .await
    .expect("join attachment");
    assert_eq!(attached["result"]["kind"], "state");
    tokio::time::timeout(Duration::from_secs(1), activity.changed())
        .await
        .expect("attachment activity deadline")
        .expect("attachment activity source");
    assert_eq!(activity.borrow_and_update().revision(), 1);

    let observed = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        move || {
            raw_exchange(
                &credentials,
                json!({
                    "version": 3, "run_id": generation().get(),
                    "client": {"pid": std::process::id(), "start_token": 991},
                    "sequence": 2, "command": {"kind": "observe"}
                }),
            )
        }
    })
    .await
    .expect("join observation");
    assert_eq!(observed["result"]["kind"], "state");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), activity.changed())
            .await
            .is_err(),
        "a repeated client command published attachment activity"
    );

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_activity_wakes_for_each_applied_command_but_not_observation() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;
    let mut activity = endpoint.subscribe_command_activity();
    let (mut client, _) = tokio::task::spawn_blocking(move || {
        Client::attach(credentials, "event_worker").expect("attach lifecycle client")
    })
    .await
    .expect("join lifecycle attachment");

    tokio::time::timeout(Duration::from_secs(1), activity.changed())
        .await
        .expect("attach command activity deadline")
        .expect("attach command activity source");
    assert_eq!(activity.borrow_and_update().revision(), 1);

    for revision in 2..=3 {
        client = tokio::task::spawn_blocking(move || {
            client
                .report_health(Health::Healthy)
                .expect("publish repeated healthy state");
            client
        })
        .await
        .expect("join repeated health command");
        tokio::time::timeout(Duration::from_secs(1), activity.changed())
            .await
            .expect("health command activity deadline")
            .expect("health command activity source");
        assert_eq!(activity.borrow_and_update().revision(), revision);
    }

    tokio::task::spawn_blocking(move || client.observe().expect("observe lifecycle state"))
        .await
        .expect("join lifecycle observation");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), activity.changed())
            .await
            .is_err(),
        "a read-only observation published command activity"
    );

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observer_marks_each_delivered_revision_seen_before_waiting_again() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;
    let client_identity = json!({"pid": std::process::id(), "start_token": 177});
    let attached = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        let client_identity = client_identity.clone();
        move || {
            raw_exchange(
                &credentials,
                json!({
                    "version": 3, "run_id": generation().get(), "client": client_identity,
                    "sequence": 1, "command": {"kind": "attach", "role": "master"}
                }),
            )
        }
    })
    .await
    .expect("join lifecycle attachment");
    assert_eq!(attached["result"]["state"]["revision"], 0);

    let (observed, mut observations) = tokio::sync::mpsc::unbounded_channel();
    let observer = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        move || -> Result<(), ClientError> {
            let mut observer = Observer::new(credentials)?;
            let first = observer.wait_for_change(0)?;
            let first_revision = first.revision;
            observed.send(first).expect("receive first observation");

            let second = observer.wait_for_change(first_revision)?;
            observed.send(second).expect("receive second observation");

            Ok(())
        }
    });

    assert!(
        tokio::time::timeout(Duration::from_millis(50), observations.recv())
            .await
            .is_err(),
        "observer returned before the first state change"
    );

    let ready = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        let client_identity = client_identity.clone();
        move || {
            raw_exchange(
                &credentials,
                json!({
                    "version": 3, "run_id": generation().get(), "client": client_identity,
                    "sequence": 2, "command": {"kind": "ready"}
                }),
            )
        }
    })
    .await
    .expect("join lifecycle readiness");
    let first = tokio::time::timeout(Duration::from_secs(1), observations.recv())
        .await
        .expect("first observer wake deadline")
        .expect("first observed state");

    assert_eq!(
        first.revision,
        ready["result"]["state"]["revision"]
            .as_u64()
            .expect("ready revision")
    );
    assert_eq!(first.phase, Phase::Ready);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), observations.recv())
            .await
            .is_err(),
        "the delivered revision was not marked seen before the next wait"
    );

    let healthy = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        move || {
            raw_exchange(
                &credentials,
                json!({
                    "version": 3, "run_id": generation().get(), "client": client_identity,
                    "sequence": 3, "command": {
                        "kind": "health", "health": {"kind": "healthy"}
                    }
                }),
            )
        }
    })
    .await
    .expect("join lifecycle health");
    let second = tokio::time::timeout(Duration::from_secs(1), observations.recv())
        .await
        .expect("second observer wake deadline")
        .expect("second observed state");

    assert_eq!(
        second.revision,
        healthy["result"]["state"]["revision"]
            .as_u64()
            .expect("healthy revision")
    );
    assert_eq!(second.health, Health::Healthy);
    observer
        .await
        .expect("join consecutive observer")
        .expect("complete consecutive observer");

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observer_capacity_leaves_lifecycle_control_available() {
    let config = EndpointConfig::default()
        .connection_limit(NonZeroUsize::new(2).expect("connection limit"))
        .observer_limit(NonZeroUsize::new(1).expect("observer limit"));
    let (service, endpoint, credentials) = fixture(config).await;
    let pending = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        move || {
            let mut observer = Observer::new(credentials)?;
            observer.wait_for_change(0)
        }
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !pending.is_finished(),
        "first observer did not remain pending"
    );

    let (mut client, attached) = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        move || Client::attach(credentials, "master")
    })
    .await
    .expect("join lifecycle attachment")
    .expect("attach lifecycle client at observer capacity");
    assert_eq!(attached.revision, 0);
    assert!(!pending.is_finished(), "attachment woke the observer");

    let refused = tokio::task::spawn_blocking({
        let credentials = credentials.clone();
        move || {
            raw_exchange(
                &credentials,
                json!({
                    "version": 3, "run_id": generation().get(),
                    "client": {"pid": std::process::id(), "start_token": 188},
                    "sequence": 1, "command": {"kind": "wait", "revision": 0}
                }),
            )
        }
    })
    .await
    .expect("join excess observer");
    assert_error(&refused, "backpressure");

    let ready = tokio::task::spawn_blocking(move || client.report_ready())
        .await
        .expect("join lifecycle control")
        .expect("report readiness at observer capacity");
    assert_eq!(ready.phase, Phase::Ready);
    let observed = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .expect("pending observer wake deadline")
        .expect("join pending observer")
        .expect("wake pending observer");
    assert_eq!(observed.revision, ready.revision);

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_that_disconnects_gives_its_place_back() {
    let config =
        EndpointConfig::default().observer_limit(NonZeroUsize::new(1).expect("observer limit"));
    let (service, endpoint, credentials) = fixture(config).await;

    tokio::task::spawn_blocking(move || {
        let waiting = send_request(&credentials, &wait_request(0));

        // Time for the endpoint to admit the observer.
        std::thread::sleep(Duration::from_millis(50));
        drop(waiting);

        wait_until("another observer is admitted", || can_observe(&credentials));
    })
    .await
    .expect("replace the observer");

    stop(service).await;
    endpoint.shutdown().await;
}

/// Lowers this process's descriptor limit, so it runs in a process of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_has_finished_sending_gets_its_answer() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;

    tokio::task::spawn_blocking(move || {
        for _ in 0..50 {
            let mut stream = send_request(&credentials, &wait_request(99));

            stream
                .shutdown(std::net::Shutdown::Write)
                .expect("finish sending");

            assert_eq!(read_response(&mut stream)["sequence"], 1);
        }
    })
    .await
    .expect("every request is answered");

    stop(service).await;
    endpoint.shutdown().await;
}

#[test]
fn the_endpoint_accepts_again_after_running_out_of_descriptors() {
    let output = Command::new(std::env::current_exe().expect("test program"))
        .args([
            "--exact",
            "exhausted_descriptors",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .expect("run the fixture");

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run by the_endpoint_accepts_again_after_running_out_of_descriptors"]
async fn exhausted_descriptors() {
    let failures = AcceptFailures::default();

    tracing_subscriber::registry().with(failures.clone()).init();

    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;

    tokio::task::spawn_blocking(move || {
        lower_descriptor_limit();

        for outage in 1..=2 {
            let mut held = Vec::new();

            while let Ok(file) = File::open("/dev/null") {
                held.push(file);
            }

            // The client takes the last descriptor, which leaves none for
            // `accept`.
            held.pop();

            let refused =
                TcpStream::connect(credentials.address()).expect("connect without descriptors");

            wait_until("the endpoint fails to accept", || {
                failures.count() == outage
            });

            let before = processor_time();

            // Long enough for several more attempts.
            std::thread::sleep(Duration::from_millis(500));

            let spent = processor_time() - before;

            drop((held, refused));

            assert!(can_observe(&credentials));

            assert_eq!(failures.count(), outage, "one entry per outage");

            assert!(
                spent < Duration::from_millis(250),
                "the endpoint used {spent:?} of processor time to retry"
            );
        }
    })
    .await
    .expect("exhaust and release descriptors");

    stop(service).await;
    endpoint.shutdown().await;
}

fn lower_descriptor_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };

    // SAFETY: `limit` is a live, writable `rlimit`.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) },
        0
    );

    limit.rlim_cur = 64;

    // SAFETY: `limit` is a live `rlimit`.
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) },
        0
    );
}

/// The processor time this program has used.
fn processor_time() -> Duration {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();

    // SAFETY: `usage` is a live, writable `rusage`.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
        0
    );

    // SAFETY: the call filled it.
    let usage = unsafe { usage.assume_init() };

    [usage.ru_utime, usage.ru_stime]
        .into_iter()
        .map(|time| {
            Duration::from_secs(time.tv_sec as u64) + Duration::from_micros(time.tv_usec as u64)
        })
        .sum()
}

#[derive(Clone, Default)]
struct AcceptFailures(Arc<AtomicUsize>);

impl AcceptFailures {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl<S: tracing::Subscriber> Layer<S> for AcceptFailures {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "ripht::service" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Whether the endpoint has room for one more observer. Revision 99 is never
/// current, so an admitted observer is answered at once.
fn can_observe(credentials: &Credentials) -> bool {
    let mut stream = send_request(credentials, &wait_request(99));

    read_response(&mut stream)["result"]["code"] != "backpressure"
}

fn wait_request(revision: u64) -> Value {
    json!({
        "version": 3, "run_id": generation().get(),
        "client": {"pid": std::process::id(), "start_token": 188},
        "sequence": 1, "command": {"kind": "wait", "revision": revision}
    })
}

fn wait_until(expected: &str, mut reached: impl FnMut() -> bool) {
    let hang = Instant::now() + Duration::from_secs(10);

    while !reached() {
        assert!(Instant::now() < hang, "{expected}: never happened");

        std::thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_shutdown_releases_a_real_pending_observer() {
    let config = EndpointConfig::default()
        .connection_limit(NonZeroUsize::new(2).expect("connection limit"))
        .observer_limit(NonZeroUsize::new(1).expect("observer limit"));
    let (service, endpoint, credentials) = fixture(config).await;
    let observer = tokio::task::spawn_blocking(move || {
        let mut observer = Observer::new(credentials)?;
        observer.wait_for_change(0)
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!observer.is_finished(), "observer did not remain pending");
    tokio::time::timeout(Duration::from_secs(1), endpoint.shutdown())
        .await
        .expect("endpoint shutdown deadline");
    let result = tokio::time::timeout(Duration::from_secs(1), observer)
        .await
        .expect("observer shutdown deadline")
        .expect("join shutdown observer");
    assert!(matches!(result, Err(ClientError::Transport(_))));

    stop(service).await;
}

#[tokio::test]
async fn observer_limit_must_leave_a_connection_slot_before_binding() {
    let config = EndpointConfig::default()
        .connection_limit(NonZeroUsize::new(2).expect("connection limit"))
        .observer_limit(NonZeroUsize::new(2).expect("observer limit"));
    let error = match Endpoint::reserve(generation(), config).await {
        Ok(_) => panic!("invalid observer limit reserved an endpoint"),
        Err(error) => error,
    };

    assert!(matches!(&error, EndpointError::ObserverLimit { .. }));
    assert_eq!(
        error.to_string(),
        "managed-service observer limit 2 must be lower than connection limit 2"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authentication_precedes_length_and_frame_parsing() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;
    let address = credentials.address();

    let read = tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(address).expect("connect endpoint");
        stream.write_all(MAGIC).expect("write magic");
        stream.write_all(&[0_u8; 32]).expect("write wrong token");
        stream
            .write_all(&u32::MAX.to_be_bytes())
            .expect("write malicious length");
        let mut response = [0_u8; 4];
        stream.read_exact(&mut response)
    })
    .await
    .expect("join wrong-token client");
    assert!(
        read.is_err(),
        "unauthenticated input received a parsed response"
    );

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_v1_is_refused_with_a_typed_error() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;

    let response = tokio::task::spawn_blocking(move || {
        raw_exchange(
            &credentials,
            json!({
                "version": 1,
                "generation": generation().get(),
                "client": {"pid": std::process::id(), "start_token": 1},
                "sequence": 1,
                "command": {"kind": "attach", "role": "master"}
            }),
        )
    })
    .await
    .expect("join version-one client");

    assert_eq!(response["version"], 3);
    assert_error(&response, "wrong_version");

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn framing_version_generation_and_message_failures_are_typed_and_bounded() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;

    let results = tokio::task::spawn_blocking(move || {
        let v2_frame = raw_exchange(
            &credentials,
            json!({
                "version": 2,
                "generation": generation().get(),
                "client": {"pid": std::process::id(), "start_token": 1},
                "sequence": 1,
                "command": {"kind": "attach", "role": "master"}
            }),
        );
        let future_version = raw_exchange(
            &credentials,
            json!({
                "version": 4,
                "run_id": generation().get(),
                "client": {"pid": std::process::id(), "start_token": 1},
                "sequence": 1,
                "command": {"kind": "attach", "role": "master"}
            }),
        );
        let wrong_run_id = raw_exchange(
            &credentials,
            json!({
                "version": 3,
                "run_id": generation().get() + 1,
                "client": {"pid": std::process::id(), "start_token": 2},
                "sequence": 1,
                "command": {"kind": "attach", "role": "master"}
            }),
        );
        let unknown = raw_exchange(
            &credentials,
            json!({
                "version": 3,
                "run_id": generation().get(),
                "client": {"pid": std::process::id(), "start_token": 3},
                "sequence": 1,
                "command": {"kind": "execute_process", "pid": 1}
            }),
        );
        let oversized = raw_length(&credentials, FRAME_LIMIT + 1);

        (v2_frame, future_version, wrong_run_id, unknown, oversized)
    })
    .await
    .expect("join malformed clients");

    assert_error(&results.0, "wrong_version");
    assert_error(&results.1, "wrong_version");
    assert_error(&results.2, "wrong_run_id");
    assert_error(&results.3, "invalid_message");
    assert_error(&results.4, "invalid_message");

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_sequence_replays_and_stale_sequence_is_refused() {
    let (service, endpoint, credentials) = fixture(EndpointConfig::default()).await;

    let (attached, ready, duplicate, stale) = tokio::task::spawn_blocking(move || {
        let client = json!({"pid": std::process::id(), "start_token": 91});
        let attached = raw_exchange(
            &credentials,
            json!({
                "version": 3, "run_id": generation().get(), "client": client,
                "sequence": 1, "command": {"kind": "attach", "role": "master"}
            }),
        );
        let request = json!({
            "version": 3, "run_id": generation().get(),
            "client": {"pid": std::process::id(), "start_token": 91},
            "sequence": 2, "command": {"kind": "ready"}
        });
        let ready = raw_exchange(&credentials, request.clone());
        let duplicate = raw_exchange(&credentials, request);
        let stale = raw_exchange(
            &credentials,
            json!({
                "version": 3, "run_id": generation().get(),
                "client": {"pid": std::process::id(), "start_token": 91},
                "sequence": 1, "command": {"kind": "observe"}
            }),
        );

        (attached, ready, duplicate, stale)
    })
    .await
    .expect("join sequence client");

    assert_eq!(attached["result"]["kind"], "state");
    assert_eq!(ready, duplicate);
    assert_error(&stale, "stale_sequence");

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_limit_refuses_an_additional_live_attachment() {
    let config =
        EndpointConfig::default().client_limit(NonZeroUsize::new(1).expect("client limit"));
    let (service, endpoint, credentials) = fixture(config).await;

    let current = ProcessIdentity::current().expect("current process identity");
    let managed_root = service.control.subscribe().borrow().root;
    let refused = tokio::task::spawn_blocking(move || {
        let attached = raw_attach(&credentials, current, "master");
        assert_eq!(attached["result"]["kind"], "state");

        raw_attach(&credentials, managed_root, "manager")
    })
    .await
    .expect("join bounded client");
    assert_error(&refused, "client_limit");

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_limit_reclaims_only_proven_dead_clients() {
    let config =
        EndpointConfig::default().client_limit(NonZeroUsize::new(2).expect("client limit"));
    let (service, endpoint, credentials) = fixture(config).await;
    let current = ProcessIdentity::current().expect("current process identity");
    let managed_root = service.control.subscribe().borrow().root;
    let departed = json!({
        "pid": current.pid().get(),
        "start_token": current.start_token() ^ 1,
    });

    let (admitted, retained) = tokio::task::spawn_blocking(move || {
        let stale = raw_attach_value(&credentials, departed, "former_worker");
        assert_eq!(stale["result"]["kind"], "state");

        let attached = raw_attach(&credentials, current, "master");
        assert_eq!(attached["result"]["kind"], "state");

        let admitted = raw_attach(&credentials, managed_root, "manager");
        let retained = raw_exchange(
            &credentials,
            json!({
                "version": 3, "run_id": generation().get(),
                "client": exact_client(current),
                "sequence": 2, "command": {"kind": "observe"}
            }),
        );

        (admitted, retained)
    })
    .await
    .expect("join reclaiming clients");

    assert_eq!(admitted["result"]["kind"], "state");
    assert_eq!(retained["result"]["kind"], "state");

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_limit_serializes_contenders_for_one_reclaimed_slot() {
    let config =
        EndpointConfig::default().client_limit(NonZeroUsize::new(1).expect("client limit"));
    let (service, endpoint, credentials) = fixture(config).await;
    let current = ProcessIdentity::current().expect("current process identity");
    let managed_root = service.control.subscribe().borrow().root;
    let departed = json!({
        "pid": current.pid().get(),
        "start_token": current.start_token() ^ 1,
    });

    let responses = tokio::task::spawn_blocking(move || {
        let stale = raw_attach_value(&credentials, departed, "former_worker");
        assert_eq!(stale["result"]["kind"], "state");

        let barrier = Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            let first_credentials = credentials.clone();
            let first_barrier = Arc::clone(&barrier);
            let first = scope.spawn(move || {
                first_barrier.wait();
                raw_attach(&first_credentials, current, "master")
            });
            let second_barrier = Arc::clone(&barrier);
            let second = scope.spawn(move || {
                second_barrier.wait();
                raw_attach(&credentials, managed_root, "manager")
            });

            [
                first.join().expect("join first contender"),
                second.join().expect("join second contender"),
            ]
        })
    })
    .await
    .expect("join concurrent attachments");

    assert_eq!(
        responses
            .iter()
            .filter(|response| response["result"]["kind"] == "state")
            .count(),
        1
    );
    assert_eq!(
        responses
            .iter()
            .filter(|response| response["result"]["code"] == "client_limit")
            .count(),
        1
    );

    stop(service).await;
    endpoint.shutdown().await;
}

/// Replacements the bounded proof drives, and the limit it drives them past.
///
/// Crossing the limit is what forces the client table to reclaim the clients it
/// can prove are dead, and the crossing is a property of the configured limit
/// rather than of its default value. A small injected limit proves the same code
/// path with a bounded number of live connections and child spawns; the
/// 256-entry default is left to the opt-in proof below, which is the only place
/// an ordinary run can produce enough socket turnover to matter.
const BOUNDED_CLIENT_LIMIT: usize = 8;
const BOUNDED_CLIENT_REPLACEMENTS: usize = 12;
const DEFAULT_CLIENT_LIMIT_REPLACEMENTS: usize = 257;

async fn prove_client_limit_survives_replacements(endpoint: EndpointConfig, replacements: usize) {
    let (service, endpoint, credentials) = fixture(endpoint).await;

    for replacement in 0..replacements {
        let child = ChildGuard::spawn();
        let identity = child.identity();
        let response = tokio::task::spawn_blocking({
            let credentials = credentials.clone();
            move || raw_attach(&credentials, identity, "event_worker")
        })
        .await
        .expect("join replacement attachment");

        child.stop();
        assert_eq!(
            response["result"]["kind"], "state",
            "replacement {replacement} was refused: {response}"
        );
    }

    stop(service).await;
    endpoint.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_limit_survives_replacements_past_a_bounded_limit() {
    let limit = NonZeroUsize::new(BOUNDED_CLIENT_LIMIT).expect("bounded client limit");

    prove_client_limit_survives_replacements(
        EndpointConfig::default().client_limit(limit),
        BOUNDED_CLIENT_REPLACEMENTS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit RIPHT_HOST_CLIENT_TURNOVER_PROOF=1 after all safety preflights"]
async fn client_limit_survives_more_than_256_sequential_replacements() {
    assert_eq!(
        std::env::var("RIPHT_HOST_CLIENT_TURNOVER_PROOF")
            .ok()
            .as_deref(),
        Some("1"),
        "set RIPHT_HOST_CLIENT_TURNOVER_PROOF=1 only after all safety preflights pass",
    );

    prove_client_limit_survives_replacements(
        EndpointConfig::default(),
        DEFAULT_CLIENT_LIMIT_REPLACEMENTS,
    )
    .await;
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn() -> Self {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn exact replacement process");

        Self { child: Some(child) }
    }

    fn identity(&self) -> ProcessIdentity {
        ProcessIdentity::read(self.child.as_ref().expect("child is present").id())
            .expect("inspect exact replacement process")
            .expect("exact replacement process is alive")
    }

    fn stop(mut self) {
        let mut child = self.child.take().expect("child is present");
        child.kill().expect("stop exact replacement process");
        child.wait().expect("reap exact replacement process");
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn raw_attach(credentials: &Credentials, identity: ProcessIdentity, role: &str) -> Value {
    raw_attach_value(credentials, exact_client(identity), role)
}

fn raw_attach_value(credentials: &Credentials, client: Value, role: &str) -> Value {
    raw_exchange(
        credentials,
        json!({
            "version": 3, "run_id": generation().get(), "client": client,
            "sequence": 1, "command": {"kind": "attach", "role": role}
        }),
    )
}

fn exact_client(identity: ProcessIdentity) -> Value {
    json!({
        "pid": identity.pid().get(),
        "start_token": identity.start_token(),
    })
}

fn raw_exchange(credentials: &Credentials, request: Value) -> Value {
    read_response(&mut send_request(credentials, &request))
}

fn send_request(credentials: &Credentials, request: &Value) -> TcpStream {
    let bytes = serde_json::to_vec(request).expect("encode raw request");
    let mut stream = authenticated_stream(credentials);
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|()| stream.write_all(&bytes))
        .expect("write raw request");

    stream
}

fn raw_length(credentials: &Credentials, length: usize) -> Value {
    let mut stream = authenticated_stream(credentials);
    stream
        .write_all(&(length as u32).to_be_bytes())
        .expect("write raw length");
    read_response(&mut stream)
}

fn authenticated_stream(credentials: &Credentials) -> TcpStream {
    let token = credentials
        .environment()
        .into_iter()
        .find(|(name, _)| name == ENDPOINT_TOKEN_ENV)
        .and_then(|(_, value)| value.into_string().ok())
        .expect("endpoint token environment");
    let token = (0..32)
        .map(|index| u8::from_str_radix(&token[index * 2..index * 2 + 2], 16).expect("token byte"))
        .collect::<Vec<_>>();
    let mut stream = TcpStream::connect(credentials.address()).expect("connect endpoint");
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("set read timeout");
    stream.write_all(MAGIC).expect("write magic");
    stream.write_all(&token).expect("write token");
    stream
}

fn read_response(stream: &mut TcpStream) -> Value {
    let mut length = [0_u8; 4];
    stream
        .read_exact(&mut length)
        .expect("read response length");
    let mut bytes = vec![0_u8; u32::from_be_bytes(length) as usize];
    stream.read_exact(&mut bytes).expect("read response");
    serde_json::from_slice(&bytes).expect("decode response")
}

fn assert_error(response: &Value, code: &str) {
    assert_eq!(response["result"]["kind"], "error");
    assert_eq!(response["result"]["code"], code);
}

async fn stop(service: Service) {
    service
        .control
        .request_stop(ripht_host::managed_service::Stop::Forced)
        .await
        .expect("force service stop");
    service.completion.await.expect("service completion");
}
