use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ripht_host::{
    DynamicRequest, FactSubscriber, HostFact, HostRouterConfig, HostRuntime, PhpRequestPayload,
    PhpResponseEvent, PoolConfig, RequestTrace, ResolverConfig, RestartPolicy, RuntimeAdapter,
    RuntimeError, ServeResolver, ShutdownRequest, TracePatterns, TraceValueKind, WorkerCommand,
    WorkerCount, host_router, project_request, serve_router,
};
use ripht_php_sapi::{Engine, SapiConfig};
use ripht_php_worker::{
    PhpWorker, WorkerEngine, WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
    is_trace_observer_requested,
};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

type TraceEvents = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

#[derive(Clone, Deserialize, Serialize)]
struct TestInit;

struct PhpAdapter {
    status: Option<u16>,
    body: Vec<u8>,
}

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = (http::StatusCode, Vec<u8>);

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        match frame {
            PhpResponseEvent::Head { status, .. } => self.status = Some(*status),
            PhpResponseEvent::Body { bytes } => self.body.extend_from_slice(bytes),
            _ => {}
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        let status = http::StatusCode::from_u16(self.status.unwrap_or(500))
            .map_err(|error| RuntimeError::Io(std::io::Error::other(error)))?;

        Ok((status, self.body))
    }
}

#[derive(Clone)]
struct TraceCapture(TraceEvents);

impl<S> Layer<S> for TraceCapture
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        if event.metadata().target() != "ripht::trace" {
            return;
        }
        let mut fields = BTreeMap::new();
        event.record(&mut FieldCapture(&mut fields));
        self.0.lock().expect("trace capture lock").push(fields);
    }
}

struct FieldCapture<'a>(&'a mut BTreeMap<String, String>);

impl Visit for FieldCapture<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
}

pub(super) fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        return worker();
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(TraceCapture(Arc::clone(&events))),
    )?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(prove_real_php_trace(events))
}

fn worker() -> Result<(), Box<dyn std::error::Error>> {
    Engine::configure(
        SapiConfig::new()
            .sapi_name("embed")
            .function_tracing(is_trace_observer_requested()),
    )?;
    PhpWorker::new(|_init: TestInit| {
        Engine::start().expect("engine failed to start");
        Ok::<_, WorkerRuntimeIdentityError>(WorkerEngine::new(WorkerRuntimeIdentity::try_new(
            "fixture:php-trace",
            "fixture",
            Vec::new(),
        )?))
    })
    .serve()?;

    Ok(())
}

async fn prove_real_php_trace(events: TraceEvents) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let public = root.path().join("public");
    std::fs::create_dir(&public)?;
    std::fs::write(
        public.join("index.php"),
        "<?php namespace RealTrace; function leaf(): void { usleep(2000); } \
         function selected(): string { leaf(); usleep(3000); leaf(); return 'real-php'; } echo selected();",
    )?;

    prove_armed_worker(root.path()).await?;
    prove_unarmed_worker(root.path(), events).await?;

    eprintln!("php_host_trace: real routed trace and default-unarmed cases passed");
    Ok(())
}

async fn prove_armed_worker(root: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let (runtime, mut facts) = runtime(true, root).await?;
    runtime
        .set_trace_patterns(TracePatterns::from_lists(
            vec!["RealTrace\\*".to_string()],
            Vec::new(),
        ))
        .await?;
    let (address, shutdown, server) = server(Arc::clone(&runtime)).await?;
    let before = unix_ns();
    assert_eq!(request(address).await?, b"real-php");
    let after = unix_ns();
    let trace = receive_request_facts(&mut facts)
        .await?
        .ok_or("selected request did not publish a trace")?
        .trace;
    let names: Vec<&str> = trace
        .nodes
        .iter()
        .map(|node| trace.names[node.name as usize].as_str())
        .collect();
    assert_eq!(
        names,
        ["RealTrace\\selected", "RealTrace\\leaf", "RealTrace\\leaf"]
    );
    assert!(
        (before..=after).contains(&trace.started_unix_ns),
        "{trace:?}"
    );
    let [selected, first, second] = [&trace.nodes[0], &trace.nodes[1], &trace.nodes[2]];
    for leaf in [first, second] {
        assert!(leaf.started_ns >= selected.started_ns, "{trace:?}");
        assert!(
            leaf.started_ns + leaf.elapsed_ns <= selected.started_ns + selected.elapsed_ns,
            "{trace:?}"
        );
    }
    assert!(
        second.started_ns >= first.started_ns + first.elapsed_ns + 3_000_000,
        "the 3 ms between the two calls shows as a gap: {trace:?}"
    );
    assert!(
        trace.types.is_empty(),
        "types are captured only when selected"
    );

    runtime
        .set_trace_patterns(
            TracePatterns::from_lists(vec!["RealTrace\\*".to_string()], Vec::new())
                .capture_types(true),
        )
        .await?;
    assert_eq!(request(address).await?, b"real-php");
    let trace = receive_request_facts(&mut facts)
        .await?
        .ok_or("the typed request did not publish a trace")?
        .trace;
    let returns = |name: &str| {
        trace
            .types
            .iter()
            .find(|function| trace.names[function.name as usize] == name)
            .map(|function| function.returns.kinds.clone())
    };
    assert_eq!(
        returns("RealTrace\\selected"),
        Some(vec![TraceValueKind::String])
    );
    assert_eq!(returns("RealTrace\\leaf"), Some(vec![TraceValueKind::Null]));

    runtime
        .set_trace_patterns(TracePatterns::from_lists(vec![String::new()], Vec::new()))
        .await?;
    assert_eq!(request(address).await?, b"real-php");
    assert!(receive_request_facts(&mut facts).await?.is_none());
    assert_eq!(request(address).await?, b"real-php");
    assert!(receive_request_facts(&mut facts).await?.is_none());

    runtime
        .set_trace_patterns(TracePatterns::from_lists(
            (0..33)
                .map(|index| format!("RealTrace\\f{index}"))
                .collect(),
            Vec::new(),
        ))
        .await?;
    assert_eq!(request(address).await?, b"real-php");
    assert!(receive_request_facts(&mut facts).await?.is_none());
    assert_eq!(request(address).await?, b"real-php");
    assert!(receive_request_facts(&mut facts).await?.is_none());

    stop_server(runtime, shutdown, server).await?;
    Ok(())
}

async fn prove_unarmed_worker(
    root: &std::path::Path,
    events: TraceEvents,
) -> Result<(), Box<dyn std::error::Error>> {
    let (runtime, _facts) = runtime(false, root).await?;
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let refusals = refusal_count(&events);
    runtime
        .set_trace_patterns(TracePatterns::from_lists(
            vec!["RealTrace\\selected".to_string()],
            Vec::new(),
        ))
        .await?;
    let (address, shutdown, server) = server(Arc::clone(&runtime)).await?;
    assert_eq!(request(address).await?, b"real-php");
    wait_for_event_count(&events, "trace.selection_refused", refusals + 1).await?;
    assert_eq!(refusal_count(&events), refusals + 1);
    assert_eq!(request(address).await?, b"real-php");
    assert_eq!(refusal_count(&events), refusals + 1);
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0].pid,
        original.pid
    );
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0].generation,
        original.generation
    );

    stop_server(runtime, shutdown, server).await?;
    Ok(())
}

async fn runtime(
    tracing: bool,
    root: &std::path::Path,
) -> Result<
    (
        Arc<HostRuntime<TestInit, PhpRequestPayload>>,
        FactSubscriber,
    ),
    Box<dyn std::error::Error>,
> {
    let command = WorkerCommand::new(std::env::current_exe()?)?
        .arg("--worker")
        .function_tracing(tracing);
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::new(100).expect("request budget"))
        .request_timeout(Duration::from_secs(5))
        .startup_timeout(Duration::from_secs(5))
        .shutdown_grace(Duration::from_millis(50))
        .restart(RestartPolicy::OnCrash)
        .build()?;
    let resolver = ServeResolver::new(root, &ResolverConfig::default())?;

    let (runtime, facts) =
        HostRuntime::start_with_facts(config, vec![command], TestInit, resolver).await?;

    Ok((Arc::new(runtime), facts))
}

async fn server(
    runtime: Arc<HostRuntime<TestInit, PhpRequestPayload>>,
) -> Result<
    (
        std::net::SocketAddr,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<Result<(), RuntimeError>>,
    ),
    Box<dyn std::error::Error>,
> {
    let router = host_router(
        runtime,
        || PhpAdapter {
            status: None,
            body: Vec::new(),
        },
        HostRouterConfig::new(NonZeroUsize::new(1024).expect("body limit")),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown, signal) = oneshot::channel();
    let server = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    Ok((address, shutdown, server))
}

async fn stop_server(
    runtime: Arc<HostRuntime<TestInit, PhpRequestPayload>>,
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), RuntimeError>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let _ = shutdown.send(());
    server.await??;
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await?;

    Ok(())
}

async fn request(address: std::net::SocketAddr) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream
        .write_all(b"GET /index.php HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let body = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| response[index + 4..].to_vec())
        .ok_or("HTTP response has no body separator")?;

    Ok(body)
}

fn unix_ns() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past 1970");
    u64::try_from(since.as_nanos()).expect("nanoseconds fit u64")
}

fn refusal_count(events: &TraceEvents) -> usize {
    event_count(events, "trace.selection_refused")
}

fn event_count(events: &TraceEvents, name: &str) -> usize {
    events
        .lock()
        .expect("trace capture lock")
        .iter()
        .filter(|event| event.get("event").is_some_and(|event| event == name))
        .count()
}

async fn receive_request_facts(
    facts: &mut FactSubscriber,
) -> Result<Option<RequestTrace>, Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut trace = None;

        loop {
            match facts.receive().await? {
                HostFact::RequestTraced(next) => {
                    if trace.replace(next).is_some() {
                        return Err("request published more than one trace".into());
                    }
                }
                HostFact::RequestCompleted(completion) => {
                    if trace
                        .as_ref()
                        .is_some_and(|trace| trace.request_id != completion.request_id)
                    {
                        return Err("trace and completion request identities differ".into());
                    }

                    return Ok(trace);
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for request facts")?
}

async fn wait_for_event_count(
    events: &TraceEvents,
    name: &str,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(2), async {
        while event_count(events, name) < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for {name} event {count}"))?;

    Ok(())
}
