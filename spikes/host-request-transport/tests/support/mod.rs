//! A minimal host: spawns the spike worker, speaks protocol v6 frames plus the
//! spike-private kinds, and timestamps every frame the moment it arrives.

#![allow(dead_code)]

use std::io::Write;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use host_request_transport_spike::frames::{
    PRIVATE_RESPONSE_KINDS, SpikeHostFrame, SpikeWorkerFrame,
};
use http::header::HOST;
use http::{HeaderMap, HeaderValue, Method, Version};
use ripht_php_protocol::{
    ConnectionMetadata, PhpRequestFrame, PhpRequestParts, WorkerControlAction,
    WorkerExecutionReport, WorkerIdentity, WorkerInit, WorkerInputFrame, WorkerReady,
    WorkerResponseFrame, read_frame, write_frame,
};
use serde_json::Value;
use tempfile::TempDir;

/// The worker has to boot PHP; a freshly linked binary can take minutes to
/// start the first time it runs.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
const RUN_TIMEOUT: Duration = Duration::from_secs(30);

pub enum Seen {
    Production(WorkerResponseFrame),
    Private(SpikeWorkerFrame),
}

pub struct Arrival {
    pub at: Instant,
    pub json: Value,
    pub seen: Seen,
}

enum Event {
    Frame(Arrival),
    Ended(String),
}

pub struct Run {
    pub request_id: u64,
    pub sent_at: Instant,
    pub arrivals: Vec<Arrival>,
    pub observed: PathBuf,
}

impl Run {
    /// Production frames only, with the per-run request id blanked so two
    /// runs of equivalent scripts compare equal.
    pub fn production_json(&self) -> Vec<Value> {
        self.arrivals
            .iter()
            .filter(|arrival| matches!(arrival.seen, Seen::Production(_)))
            .map(|arrival| {
                let mut json = arrival.json.clone();

                json["request_id"] = Value::from(0);

                json
            })
            .collect()
    }

    pub fn kinds(&self) -> Vec<String> {
        self.arrivals
            .iter()
            .map(|arrival| arrival.json["kind"].as_str().unwrap_or("?").to_string())
            .collect()
    }

    pub fn report(&self) -> &WorkerExecutionReport {
        self.arrivals
            .iter()
            .find_map(|arrival| match &arrival.seen {
                Seen::Production(WorkerResponseFrame::RequestDone { report, .. }) => Some(report),
                _ => None,
            })
            .expect("a completed run carries RequestDone")
    }

    pub fn wait_ended(&self) -> Vec<(&Arrival, &SpikeWorkerFrame)> {
        self.arrivals
            .iter()
            .filter_map(|arrival| match &arrival.seen {
                Seen::Private(frame @ SpikeWorkerFrame::WaitEnded { .. }) => Some((arrival, frame)),
                _ => None,
            })
            .collect()
    }

    /// What PHP itself recorded after the native returned.
    pub fn observed(&self) -> Value {
        let text = std::fs::read_to_string(&self.observed).expect("PHP wrote its observation");

        serde_json::from_str(&text).expect("the observation is JSON")
    }

    /// Checks the response-frame order the host's `ResponseSequence` enforces,
    /// with the spike-private kinds accepted anywhere and required to carry
    /// the run's request id and the worker's identity.
    pub fn validate_sequence(&self, identity: WorkerIdentity) -> Result<(), String> {
        #[derive(Clone, Copy, PartialEq)]
        enum Phase {
            AwaitingHead,
            Streaming,
            Terminal,
            Complete,
        }

        let mut phase = Phase::AwaitingHead;

        for arrival in &self.arrivals {
            match &arrival.seen {
                Seen::Private(frame) => {
                    let (request_id, frame_identity) = match frame {
                        SpikeWorkerFrame::HostRequest {
                            request_id,
                            identity,
                            ..
                        }
                        | SpikeWorkerFrame::WaitEnded {
                            request_id,
                            identity,
                            ..
                        } => (*request_id, *identity),
                    };

                    if request_id != self.request_id || frame_identity != identity {
                        return Err(format!(
                            "private frame carries the wrong identity: {frame:?}"
                        ));
                    }

                    if phase == Phase::Complete {
                        return Err("a private frame arrived after RequestDone".to_string());
                    }
                }
                Seen::Production(frame) => {
                    if frame.request_id() != self.request_id || frame.identity() != identity {
                        return Err(format!(
                            "production frame carries the wrong identity: {}",
                            frame.kind()
                        ));
                    }

                    phase = match (phase, frame) {
                        (Phase::AwaitingHead, WorkerResponseFrame::Head { .. }) => Phase::Streaming,
                        (
                            Phase::Streaming,
                            WorkerResponseFrame::Body { .. } | WorkerResponseFrame::Flush { .. },
                        ) => Phase::Streaming,
                        (
                            Phase::AwaitingHead | Phase::Streaming,
                            WorkerResponseFrame::ResponseEnd { .. }
                            | WorkerResponseFrame::ResponseAbort { .. },
                        ) => Phase::Terminal,
                        (Phase::Terminal, WorkerResponseFrame::Trace { .. }) => Phase::Terminal,
                        (Phase::Terminal, WorkerResponseFrame::RequestDone { .. }) => {
                            Phase::Complete
                        }
                        (_, other) => {
                            return Err(format!("frame {} is out of order", other.kind()));
                        }
                    };
                }
            }
        }

        if phase == Phase::Complete {
            Ok(())
        } else {
            Err("the run ended before RequestDone".to_string())
        }
    }
}

pub struct SpikeHost {
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<Event>,
    pub identity: WorkerIdentity,
    next_request: u64,
    scripts: u32,
    dir: TempDir,
    root: PathBuf,
}

impl SpikeHost {
    pub fn spawn() -> Self {
        let dir = tempfile::tempdir().expect("script directory");
        let root = dir
            .path()
            .canonicalize()
            .expect("canonical script directory");
        let mut child = Command::new(env!("CARGO_BIN_EXE_spike_worker"))
            .env_clear()
            .env("RUST_BACKTRACE", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn the spike worker");
        let mut stdin = child.stdin.take().expect("worker stdin");
        let mut stdout = child.stdout.take().expect("worker stdout");
        let generation = NonZeroU64::new(1).expect("generation");

        write_frame(
            &mut stdin,
            &WorkerInit::new(1, generation, serde_json::json!({})),
        )
        .expect("write the init frame");

        let (events_tx, events) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();

        thread::spawn(move || {
            let mut first = true;

            loop {
                match read_frame::<Value>(&mut stdout) {
                    Ok(Some(json)) => {
                        let at = Instant::now();

                        if first {
                            first = false;
                            let _ = ready_tx.send(json);

                            continue;
                        }

                        let kind = json["kind"].as_str().unwrap_or("").to_string();
                        let decoded = if PRIVATE_RESPONSE_KINDS.contains(&kind.as_str()) {
                            serde_json::from_value::<SpikeWorkerFrame>(json.clone())
                                .map(Seen::Private)
                        } else {
                            serde_json::from_value::<WorkerResponseFrame>(json.clone())
                                .map(Seen::Production)
                        };

                        match decoded {
                            Ok(seen) => {
                                let _ = events_tx.send(Event::Frame(Arrival { at, json, seen }));
                            }
                            Err(error) => {
                                let _ = events_tx.send(Event::Ended(format!(
                                    "undecodable frame {json}: {error}"
                                )));

                                return;
                            }
                        }
                    }
                    Ok(None) => {
                        let _ = events_tx.send(Event::Ended("end of stream".to_string()));

                        return;
                    }
                    Err(error) => {
                        let _ = events_tx.send(Event::Ended(format!("read failed: {error}")));

                        return;
                    }
                }
            }
        });

        let ready: WorkerReady = serde_json::from_value(
            ready_rx
                .recv_timeout(STARTUP_TIMEOUT)
                .expect("the worker announced readiness"),
        )
        .expect("a WorkerReady frame");
        let identity = ready
            .validate(
                1,
                generation,
                std::num::NonZeroU32::new(child.id()).expect("child pid"),
            )
            .expect("the worker's identity matches its process");

        Self {
            child,
            stdin: Some(stdin),
            events,
            identity,
            next_request: 0,
            scripts: 0,
            dir,
            root,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn dir(&self) -> &Path {
        &self.root
    }

    /// Writes `template` (with `{obs}` replaced by the observation file name)
    /// and returns the script name and the observation path.
    fn write_script(&mut self, template: &str) -> (String, PathBuf) {
        self.scripts += 1;

        let name = format!("s{}.php", self.scripts);
        let observed = format!("o{}.json", self.scripts);

        std::fs::write(self.root.join(&name), template.replace("{obs}", &observed))
            .expect("write the script");

        (name, self.root.join(observed))
    }

    fn payload(&self, script: &str) -> PhpRequestFrame {
        let mut headers = HeaderMap::new();

        headers.insert(HOST, HeaderValue::from_static("localhost"));

        PhpRequestFrame::from_http_parts(PhpRequestParts {
            method: Method::GET,
            version: Version::HTTP_11,
            request_uri: format!("/{script}"),
            query_string: String::new(),
            headers: &headers,
            body: &[],
            script_filename: self.root.join(script).to_string_lossy().into_owned(),
            script_name: format!("/{script}"),
            path_info: String::new(),
            document_root: self.root.to_string_lossy().into_owned(),
            authority: None,
            target_scheme: None,
            connection: Some(ConnectionMetadata::new(
                "127.0.0.1:40000".parse().expect("remote"),
                "127.0.0.1:8080".parse().expect("local"),
                false,
            )),
        })
        .expect("a valid request frame")
    }

    fn send<T: serde::Serialize>(&mut self, frame: &T) {
        let stdin = self.stdin.as_mut().expect("worker stdin is open");

        write_frame(stdin, frame).expect("write a frame to the worker");
    }

    pub fn send_control(&mut self, request_id: u64, action: WorkerControlAction) -> Instant {
        let frame = WorkerInputFrame::<()>::control(request_id, self.identity, action);
        let at = Instant::now();

        self.send(&frame);

        at
    }

    pub fn send_reply(&mut self, request_id: u64, call_id: u64, decision: &str) {
        let frame = SpikeHostFrame::HostReply {
            request_id,
            identity: self.identity,
            call_id,
            decision: decision.to_string(),
        };

        self.send(&frame);
    }

    /// Writes an arbitrary JSON frame to the worker, for cases that need a
    /// frame the typed helpers do not model.
    pub fn send_raw(&mut self, frame: &Value) {
        self.send(frame);
    }

    pub fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let limit = Instant::now() + timeout;

        while Instant::now() < limit {
            if let Some(status) = self.child.try_wait().expect("poll the worker") {
                return Some(status);
            }

            thread::sleep(Duration::from_millis(5));
        }

        None
    }

    /// Runs one request to `RequestDone`, calling `on_request` for every
    /// `host_request` frame the moment it arrives.
    pub fn run(
        &mut self,
        template: &str,
        deadline: Option<Duration>,
        on_request: impl FnMut(&mut Self, u64, &Arrival, &SpikeWorkerFrame),
    ) -> Run {
        self.run_after_send(template, deadline, |_, _| {}, on_request)
    }

    /// As [`run`](Self::run), with a hook that runs right after the request
    /// frame is written, before any response frame is read.
    pub fn run_after_send(
        &mut self,
        template: &str,
        deadline: Option<Duration>,
        after_send: impl FnOnce(&mut Self, u64),
        mut on_request: impl FnMut(&mut Self, u64, &Arrival, &SpikeWorkerFrame),
    ) -> Run {
        let (script, observed) = self.write_script(template);

        self.next_request += 1;

        let request_id = self.next_request;
        let payload = self.payload(&script);
        let sent_at = Instant::now();

        self.send(&WorkerInputFrame::request(
            request_id,
            self.identity,
            deadline,
            &payload,
        ));

        after_send(self, request_id);

        let mut arrivals = Vec::new();

        loop {
            match self.events.recv_timeout(RUN_TIMEOUT) {
                Ok(Event::Frame(arrival)) => {
                    let done = matches!(
                        arrival.seen,
                        Seen::Production(WorkerResponseFrame::RequestDone { .. })
                    );

                    if let Seen::Private(frame @ SpikeWorkerFrame::HostRequest { .. }) =
                        &arrival.seen
                    {
                        let frame = frame.clone();

                        on_request(self, request_id, &arrival, &frame);
                    }

                    arrivals.push(arrival);

                    if done {
                        break;
                    }
                }
                Ok(Event::Ended(reason)) => {
                    panic!("the worker transport ended before RequestDone: {reason}")
                }
                Err(_) => panic!("no frame within {RUN_TIMEOUT:?}"),
            }
        }

        Run {
            request_id,
            sent_at,
            arrivals,
            observed,
        }
    }
}

impl Drop for SpikeHost {
    fn drop(&mut self) {
        self.close_stdin();

        if self.wait_exit(Duration::from_secs(5)).is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Reads `call_id` out of a `host_request` frame.
pub fn call_id(frame: &SpikeWorkerFrame) -> u64 {
    match frame {
        SpikeWorkerFrame::HostRequest { call_id, .. }
        | SpikeWorkerFrame::WaitEnded { call_id, .. } => *call_id,
    }
}

/// The native called once, its result written where PHP's own observation can
/// be read back after the response is gone.
pub fn one_call(verb: &str, timeout_ms: u64) -> String {
    format!(
        "<?php $r = spike_host_request('{verb}', {timeout_ms}); \
         file_put_contents(__DIR__ . '/{{obs}}', json_encode($r)); echo 'done';"
    )
}

pub fn percentile(sorted: &[u64], numerator: usize, denominator: usize) -> u64 {
    let index = (sorted.len() * numerator)
        .div_ceil(denominator)
        .saturating_sub(1);

    sorted[index.min(sorted.len() - 1)]
}

pub fn note(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{text}");
}
