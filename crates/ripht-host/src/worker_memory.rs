//! Worker RSS observation for the host supervisor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use crate::process::ProcessIdentity;
use ripht_php_protocol::WorkerIdentity;

pub(crate) enum WorkerMemoryObservation {
    Measured {
        identity: WorkerIdentity,
        rss_bytes: u64,
    },
    Unavailable {
        identity: WorkerIdentity,
        reason: WorkerMemoryUnavailableReason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkerMemoryUnavailableReason {
    RegistrationMissing,
    GenerationNotRegistered,
    IdentityUnavailableBefore,
    IdentityChangedBefore,
    MemoryReadFailed(String),
    IdentityUnavailableAfter,
    IdentityChangedAfter,
    ZeroRss,
}

impl fmt::Display for WorkerMemoryUnavailableReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RegistrationMissing => {
                formatter.write_str("worker process identity was not registered")
            }
            Self::GenerationNotRegistered => {
                formatter.write_str("worker generation was not registered for this slot")
            }
            Self::IdentityUnavailableBefore => {
                formatter.write_str("worker process identity was unavailable before memory read")
            }
            Self::IdentityChangedBefore => formatter
                .write_str("PID no longer identifies the registered child before memory read"),
            Self::MemoryReadFailed(reason) => formatter.write_str(reason),
            Self::IdentityUnavailableAfter => {
                formatter.write_str("worker process identity was unavailable after memory read")
            }
            Self::IdentityChangedAfter => formatter
                .write_str("PID no longer identifies the registered child after memory read"),
            Self::ZeroRss => formatter.write_str("worker RSS was zero or unavailable"),
        }
    }
}

pub(crate) trait WorkerMemoryProbe {
    fn register(&mut self, _workers: &[WorkerIdentity]) {}

    fn observe(&mut self, workers: &[WorkerIdentity]) -> Vec<WorkerMemoryObservation>;
}

/// Reads a process's start token, which tells it from a later one with its PID.
trait StartTokenReader {
    fn read(&mut self, pid: u32) -> Result<Option<u64>, String>;
}

struct SystemStartTokenReader;

impl StartTokenReader for SystemStartTokenReader {
    fn read(&mut self, pid: u32) -> Result<Option<u64>, String> {
        ProcessIdentity::read(pid)
            .map(|identity| identity.map(|identity| identity.start_token()))
            .map_err(|error| error.to_string())
    }
}

trait ProcessMemoryReader {
    fn read(&mut self, pid: u32) -> Result<u64, String>;
}

struct SysinfoMemoryReader;

impl ProcessMemoryReader for SysinfoMemoryReader {
    fn read(&mut self, pid: u32) -> Result<u64, String> {
        let process_pid = Pid::from_u32(pid);
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[process_pid]),
            true,
            ProcessRefreshKind::nothing().with_memory(),
        );

        let Some(process) = system.process(process_pid) else {
            return Err("process was not present after targeted refresh".to_string());
        };
        Ok(process.memory())
    }
}

#[derive(Clone, Copy)]
struct RegisteredWorker {
    identity: WorkerIdentity,
    start_token: u64,
}

#[derive(Clone)]
enum RegistrationState {
    Registered(RegisteredWorker),
    Quarantined {
        identity: WorkerIdentity,
        reason: WorkerMemoryUnavailableReason,
    },
}

pub(crate) struct SystemWorkerMemoryProbe {
    start_tokens: Box<dyn StartTokenReader + Send>,
    memory_reader: Box<dyn ProcessMemoryReader + Send>,
    registrations: HashMap<u32, RegistrationState>,
}

impl Default for SystemWorkerMemoryProbe {
    fn default() -> Self {
        Self {
            start_tokens: Box::new(SystemStartTokenReader),
            memory_reader: Box::new(SysinfoMemoryReader),
            registrations: HashMap::new(),
        }
    }
}

impl SystemWorkerMemoryProbe {
    #[cfg(test)]
    fn with_readers<T, M>(start_tokens: T, memory_reader: M) -> Self
    where
        T: StartTokenReader + Send + 'static,
        M: ProcessMemoryReader + Send + 'static,
    {
        Self {
            start_tokens: Box::new(start_tokens),
            memory_reader: Box::new(memory_reader),
            registrations: HashMap::new(),
        }
    }

    /// Registers a worker, or leaves it unregistered when its start token
    /// cannot be read, so the next sample registers it again.
    fn register_one(&mut self, identity: WorkerIdentity) {
        let slot_id = identity.slot_id();
        let Ok(Some(start_token)) = self.start_tokens.read(identity.pid().get()) else {
            self.registrations.remove(&slot_id);
            return;
        };

        self.registrations.insert(
            slot_id,
            RegistrationState::Registered(RegisteredWorker {
                identity,
                start_token,
            }),
        );
    }
}

impl WorkerMemoryProbe for SystemWorkerMemoryProbe {
    fn register(&mut self, workers: &[WorkerIdentity]) {
        for identity in workers.iter().copied() {
            self.register_one(identity);
        }
    }

    fn observe(&mut self, workers: &[WorkerIdentity]) -> Vec<WorkerMemoryObservation> {
        let live_slots = workers
            .iter()
            .map(|worker| worker.slot_id())
            .collect::<HashSet<_>>();
        self.registrations
            .retain(|slot_id, _| live_slots.contains(slot_id));

        workers
            .iter()
            .copied()
            .map(|identity| {
                let Some(state) = self.registrations.get(&identity.slot_id()).cloned() else {
                    return WorkerMemoryObservation::Unavailable {
                        identity,
                        reason: WorkerMemoryUnavailableReason::RegistrationMissing,
                    };
                };
                let expected = match state {
                    RegistrationState::Registered(expected) if expected.identity == identity => {
                        expected
                    }
                    RegistrationState::Quarantined {
                        identity: previous,
                        reason,
                    } if previous == identity => {
                        return WorkerMemoryObservation::Unavailable { identity, reason };
                    }
                    RegistrationState::Registered(_) | RegistrationState::Quarantined { .. } => {
                        return WorkerMemoryObservation::Unavailable {
                            identity,
                            reason: WorkerMemoryUnavailableReason::GenerationNotRegistered,
                        };
                    }
                };

                let Ok(Some(before)) = self.start_tokens.read(identity.pid().get()) else {
                    return WorkerMemoryObservation::Unavailable {
                        identity,
                        reason: WorkerMemoryUnavailableReason::IdentityUnavailableBefore,
                    };
                };
                if before != expected.start_token {
                    let reason = WorkerMemoryUnavailableReason::IdentityChangedBefore;
                    self.registrations.insert(
                        identity.slot_id(),
                        RegistrationState::Quarantined {
                            identity,
                            reason: reason.clone(),
                        },
                    );
                    return WorkerMemoryObservation::Unavailable { identity, reason };
                }

                let rss_bytes = match self.memory_reader.read(identity.pid().get()) {
                    Ok(memory) => memory,
                    Err(reason) => {
                        return WorkerMemoryObservation::Unavailable {
                            identity,
                            reason: WorkerMemoryUnavailableReason::MemoryReadFailed(reason),
                        };
                    }
                };
                if rss_bytes == 0 {
                    return WorkerMemoryObservation::Unavailable {
                        identity,
                        reason: WorkerMemoryUnavailableReason::ZeroRss,
                    };
                }

                let Ok(Some(after)) = self.start_tokens.read(identity.pid().get()) else {
                    return WorkerMemoryObservation::Unavailable {
                        identity,
                        reason: WorkerMemoryUnavailableReason::IdentityUnavailableAfter,
                    };
                };
                if after != expected.start_token {
                    let reason = WorkerMemoryUnavailableReason::IdentityChangedAfter;
                    self.registrations.insert(
                        identity.slot_id(),
                        RegistrationState::Quarantined {
                            identity,
                            reason: reason.clone(),
                        },
                    );
                    return WorkerMemoryObservation::Unavailable { identity, reason };
                }

                WorkerMemoryObservation::Measured {
                    identity,
                    rss_bytes,
                }
            })
            .collect()
    }
}

enum MemorySamplerRequest {
    Register(Vec<WorkerIdentity>),
    Sample(Vec<WorkerIdentity>),
}

enum MemorySamplerResult {
    Observations(Vec<WorkerMemoryObservation>),
    Failed(MemorySamplerFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemorySamplerRequestStatus {
    Queued,
    Deferred,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemorySamplerFailure {
    RegistrationTaskPanicked,
    SampleTaskPanicked,
    ResultChannelClosed,
}

pub(crate) enum MemorySamplerPoll {
    Pending,
    Observations(Vec<WorkerMemoryObservation>),
    Failed(MemorySamplerFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemorySamplerShutdown {
    Complete,
    TimedOut,
}

const MEMORY_SAMPLER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Async boundary around the synchronous process inspector.
///
/// Registration and sampling are sent without awaiting the bounded command
/// queue. The owned probe runs on Tokio's blocking pool, so a slow process
/// inspection cannot delay admission, request completion, or shutdown control.
pub(crate) struct MemorySampler {
    request_tx: mpsc::Sender<MemorySamplerRequest>,
    result_rx: mpsc::Receiver<MemorySamplerResult>,
    wake: Arc<Notify>,
    pending_registrations: BTreeMap<u32, WorkerIdentity>,
    in_flight: bool,
    terminal: bool,
    task: Option<JoinHandle<()>>,
}

impl MemorySampler {
    pub(crate) fn spawn(probe: Box<dyn WorkerMemoryProbe + Send + 'static>) -> Self {
        let (request_tx, mut request_rx) = mpsc::channel(8);
        let (result_tx, result_rx) = mpsc::channel(1);
        let wake = Arc::new(Notify::new());
        let task_wake = Arc::clone(&wake);
        let task = tokio::spawn(async move {
            let mut probe = probe;
            while let Some(request) = request_rx.recv().await {
                match request {
                    MemorySamplerRequest::Register(workers) => {
                        let result = tokio::task::spawn_blocking(move || {
                            probe.register(&workers);
                            probe
                        })
                        .await;
                        match result {
                            Ok(next_probe) => probe = next_probe,
                            Err(_) => {
                                let _ = result_tx
                                    .send(MemorySamplerResult::Failed(
                                        MemorySamplerFailure::RegistrationTaskPanicked,
                                    ))
                                    .await;
                                break;
                            }
                        }
                        task_wake.notify_one();
                    }
                    MemorySamplerRequest::Sample(workers) => {
                        let result = tokio::task::spawn_blocking(move || {
                            let observations = probe.observe(&workers);
                            let retry = observations
                                .iter()
                                .filter_map(|observation| match observation {
                                    WorkerMemoryObservation::Unavailable {
                                        identity,
                                        reason: WorkerMemoryUnavailableReason::RegistrationMissing,
                                    } => Some(*identity),
                                    _ => None,
                                })
                                .collect::<Vec<_>>();
                            probe.register(&retry);
                            (probe, observations)
                        })
                        .await;
                        let Ok((next_probe, observations)) = result else {
                            let _ = result_tx
                                .send(MemorySamplerResult::Failed(
                                    MemorySamplerFailure::SampleTaskPanicked,
                                ))
                                .await;
                            break;
                        };
                        probe = next_probe;
                        if result_tx
                            .send(MemorySamplerResult::Observations(observations))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        task_wake.notify_one();
                    }
                }
            }
            task_wake.notify_one();
        });

        Self {
            request_tx,
            result_rx,
            wake,
            pending_registrations: BTreeMap::new(),
            in_flight: false,
            terminal: false,
            task: Some(task),
        }
    }

    fn flush_pending_registrations(&mut self) -> MemorySamplerRequestStatus {
        if self.terminal {
            return MemorySamplerRequestStatus::Closed;
        }
        if self.pending_registrations.is_empty() {
            return MemorySamplerRequestStatus::Queued;
        }
        let workers = self
            .pending_registrations
            .values()
            .copied()
            .collect::<Vec<_>>();
        match self
            .request_tx
            .try_send(MemorySamplerRequest::Register(workers))
        {
            Ok(()) => {
                self.pending_registrations.clear();
                MemorySamplerRequestStatus::Queued
            }
            Err(mpsc::error::TrySendError::Full(_)) => MemorySamplerRequestStatus::Deferred,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.terminal = true;
                MemorySamplerRequestStatus::Closed
            }
        }
    }

    pub(crate) fn register(&mut self, workers: &[WorkerIdentity]) -> MemorySamplerRequestStatus {
        for identity in workers.iter().copied() {
            self.pending_registrations
                .insert(identity.slot_id(), identity);
        }
        self.flush_pending_registrations()
    }

    pub(crate) fn request_sample(
        &mut self,
        workers: &[WorkerIdentity],
    ) -> MemorySamplerRequestStatus {
        if self.terminal {
            return MemorySamplerRequestStatus::Closed;
        }
        if self.in_flight {
            return MemorySamplerRequestStatus::Deferred;
        }
        let registration_status = self.flush_pending_registrations();
        if registration_status != MemorySamplerRequestStatus::Queued {
            return registration_status;
        }
        match self
            .request_tx
            .try_send(MemorySamplerRequest::Sample(workers.to_vec()))
        {
            Ok(()) => {
                self.in_flight = true;
                MemorySamplerRequestStatus::Queued
            }
            Err(mpsc::error::TrySendError::Full(_)) => MemorySamplerRequestStatus::Deferred,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.terminal = true;
                MemorySamplerRequestStatus::Closed
            }
        }
    }

    pub(crate) fn poll(&mut self) -> MemorySamplerPoll {
        if self.terminal {
            return MemorySamplerPoll::Pending;
        }
        match self.result_rx.try_recv() {
            Ok(MemorySamplerResult::Observations(observations)) => {
                self.in_flight = false;
                self.flush_pending_registrations();
                MemorySamplerPoll::Observations(observations)
            }
            Ok(MemorySamplerResult::Failed(failure)) => {
                self.in_flight = false;
                self.terminal = true;
                MemorySamplerPoll::Failed(failure)
            }
            Err(mpsc::error::TryRecvError::Empty) => MemorySamplerPoll::Pending,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                self.in_flight = false;
                self.terminal = true;
                MemorySamplerPoll::Failed(MemorySamplerFailure::ResultChannelClosed)
            }
        }
    }

    pub(crate) fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    pub(crate) async fn shutdown(mut self) -> MemorySamplerShutdown {
        drop(self.request_tx);
        let Some(mut task) = self.task.take() else {
            return MemorySamplerShutdown::Complete;
        };
        tokio::select! {
            _ = &mut task => MemorySamplerShutdown::Complete,
            _ = tokio::time::sleep(MEMORY_SAMPLER_SHUTDOWN_TIMEOUT) => {
                task.abort();
                let _ = task.await;
                MemorySamplerShutdown::TimedOut
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::num::{NonZeroU32, NonZeroU64};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    use super::*;

    /// Only a hang takes this long.
    const LIMIT: Duration = Duration::from_secs(20);

    fn identity(slot_id: u32, generation: u64, pid: u32) -> WorkerIdentity {
        WorkerIdentity::new(
            slot_id,
            NonZeroU64::new(generation).expect("generation"),
            NonZeroU32::new(pid).expect("pid"),
        )
    }

    #[test]
    fn a_registration_replaces_older_generations_and_prunes_dead_slots() {
        let mut probe = SystemWorkerMemoryProbe::default();
        for generation in 1..=100 {
            let worker = identity(7, generation, generation as u32);
            probe.registrations.insert(
                worker.slot_id(),
                RegistrationState::Registered(RegisteredWorker {
                    identity: worker,
                    start_token: generation,
                }),
            );
        }

        assert_eq!(probe.registrations.len(), 1);
        probe.registrations.insert(
            8,
            RegistrationState::Registered(RegisteredWorker {
                identity: identity(8, 1, 101),
                start_token: 1,
            }),
        );
        probe.observe(&[identity(7, 100, 100)]);

        assert_eq!(probe.registrations.len(), 1);
        assert!(probe.registrations.contains_key(&7));
    }

    struct ScriptedStartTokens {
        responses: VecDeque<Result<Option<u64>, String>>,
    }

    impl ScriptedStartTokens {
        fn new(responses: impl IntoIterator<Item = Result<Option<u64>, String>>) -> Self {
            Self {
                responses: responses.into_iter().collect(),
            }
        }
    }

    impl StartTokenReader for ScriptedStartTokens {
        fn read(&mut self, _pid: u32) -> Result<Option<u64>, String> {
            self.responses
                .pop_front()
                .unwrap_or_else(|| Err("start token script exhausted".to_string()))
        }
    }

    struct ScriptedMemoryReader {
        result: Result<u64, String>,
    }

    impl ProcessMemoryReader for ScriptedMemoryReader {
        fn read(&mut self, _pid: u32) -> Result<u64, String> {
            self.result.clone()
        }
    }

    #[tokio::test]
    async fn a_worker_whose_identity_could_not_be_read_is_registered_by_the_next_sample() {
        let worker = identity(0, 1, 42);
        let known = || Ok(Some(100));
        let probe = SystemWorkerMemoryProbe::with_readers(
            ScriptedStartTokens::new([Err("busy".to_string()), known(), known(), known()]),
            ScriptedMemoryReader { result: Ok(123) },
        );
        let mut sampler = MemorySampler::spawn(Box::new(probe));

        sampler.register(&[worker]);
        sampler.request_sample(&[worker]);
        assert!(matches!(
            receive_sample(&mut sampler).await.as_slice(),
            [WorkerMemoryObservation::Unavailable { .. }]
        ));

        sampler.request_sample(&[worker]);
        assert!(matches!(
            receive_sample(&mut sampler).await.as_slice(),
            [WorkerMemoryObservation::Measured { rss_bytes: 123, .. }]
        ));
    }

    #[test]
    fn same_pid_with_a_new_token_is_quarantined_without_rebinding() {
        let worker = identity(0, 1, 42);
        let start_tokens = ScriptedStartTokens::new([Ok(Some(100)), Ok(Some(101))]);
        let memory_reader = ScriptedMemoryReader { result: Ok(1) };
        let mut probe = SystemWorkerMemoryProbe::with_readers(start_tokens, memory_reader);

        probe.register(&[worker]);
        let observations = probe.observe(&[worker]);

        assert!(matches!(
            observations.as_slice(),
            [WorkerMemoryObservation::Unavailable {
                reason: WorkerMemoryUnavailableReason::IdentityChangedBefore,
                ..
            }]
        ));
        assert!(matches!(
            probe.registrations.get(&0),
            Some(RegistrationState::Quarantined { .. })
        ));
    }

    #[test]
    fn token_change_during_memory_read_is_quarantined() {
        let worker = identity(0, 1, 42);
        let start_tokens = ScriptedStartTokens::new([Ok(Some(100)), Ok(Some(100)), Ok(Some(101))]);
        let memory_reader = ScriptedMemoryReader { result: Ok(1) };
        let mut probe = SystemWorkerMemoryProbe::with_readers(start_tokens, memory_reader);

        probe.register(&[worker]);
        let observations = probe.observe(&[worker]);

        assert!(matches!(
            observations.as_slice(),
            [WorkerMemoryObservation::Unavailable {
                reason: WorkerMemoryUnavailableReason::IdentityChangedAfter,
                ..
            }]
        ));
        assert!(matches!(
            probe.registrations.get(&0),
            Some(RegistrationState::Quarantined { .. })
        ));
    }

    #[test]
    fn zero_memory_is_unavailable() {
        let worker = identity(0, 1, 42);
        let start_tokens = ScriptedStartTokens::new([Ok(Some(100)), Ok(Some(100)), Ok(Some(100))]);
        let memory_reader = ScriptedMemoryReader { result: Ok(0) };
        let mut probe = SystemWorkerMemoryProbe::with_readers(start_tokens, memory_reader);

        probe.register(&[worker]);
        let observations = probe.observe(&[worker]);

        assert!(matches!(
            observations.as_slice(),
            [WorkerMemoryObservation::Unavailable {
                reason: WorkerMemoryUnavailableReason::ZeroRss,
                ..
            }]
        ));
    }

    #[test]
    fn matching_identity_before_and_after_allows_measurement() {
        let worker = identity(0, 1, 42);
        let start_tokens = ScriptedStartTokens::new([Ok(Some(100)), Ok(Some(100)), Ok(Some(100))]);
        let memory_reader = ScriptedMemoryReader { result: Ok(123) };
        let mut probe = SystemWorkerMemoryProbe::with_readers(start_tokens, memory_reader);

        probe.register(&[worker]);
        let observations = probe.observe(&[worker]);

        assert!(matches!(
            observations.as_slice(),
            [WorkerMemoryObservation::Measured { rss_bytes: 123, .. }]
        ));
    }

    struct RetryProbe {
        registered: bool,
    }

    impl WorkerMemoryProbe for RetryProbe {
        fn register(&mut self, _workers: &[WorkerIdentity]) {
            self.registered = true;
        }

        fn observe(&mut self, workers: &[WorkerIdentity]) -> Vec<WorkerMemoryObservation> {
            workers
                .iter()
                .copied()
                .map(|identity| {
                    if self.registered {
                        WorkerMemoryObservation::Measured {
                            identity,
                            rss_bytes: 1,
                        }
                    } else {
                        WorkerMemoryObservation::Unavailable {
                            identity,
                            reason: WorkerMemoryUnavailableReason::RegistrationMissing,
                        }
                    }
                })
                .collect()
        }
    }

    struct PanicProbe;

    impl WorkerMemoryProbe for PanicProbe {
        fn observe(&mut self, _workers: &[WorkerIdentity]) -> Vec<WorkerMemoryObservation> {
            panic!("synthetic sampler panic")
        }
    }

    struct BlockingProbe {
        started: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
    }

    impl WorkerMemoryProbe for BlockingProbe {
        fn observe(&mut self, _workers: &[WorkerIdentity]) -> Vec<WorkerMemoryObservation> {
            self.started.store(true, Ordering::Release);
            while !self.release.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
            Vec::new()
        }
    }

    async fn receive_sample(sampler: &mut MemorySampler) -> Vec<WorkerMemoryObservation> {
        tokio::time::timeout(LIMIT, async {
            loop {
                match sampler.poll() {
                    MemorySamplerPoll::Observations(observations) => return observations,
                    MemorySamplerPoll::Failed(failure) => panic!("sample failed: {failure:?}"),
                    MemorySamplerPoll::Pending => tokio::task::yield_now().await,
                }
            }
        })
        .await
        .expect("sample result")
    }

    #[tokio::test]
    async fn sampler_is_single_flight_and_retries_missing_registration() {
        let worker = identity(0, 1, 1);
        let mut sampler = MemorySampler::spawn(Box::new(RetryProbe { registered: false }));

        assert_eq!(
            sampler.request_sample(&[worker]),
            MemorySamplerRequestStatus::Queued
        );
        assert_eq!(
            sampler.request_sample(&[worker]),
            MemorySamplerRequestStatus::Deferred
        );
        assert!(matches!(
            receive_sample(&mut sampler).await.as_slice(),
            [WorkerMemoryObservation::Unavailable { .. }]
        ));

        assert_eq!(
            sampler.request_sample(&[worker]),
            MemorySamplerRequestStatus::Queued
        );
        assert!(matches!(
            receive_sample(&mut sampler).await.as_slice(),
            [WorkerMemoryObservation::Measured { rss_bytes: 1, .. }]
        ));

        assert_eq!(sampler.shutdown().await, MemorySamplerShutdown::Complete);
    }

    #[tokio::test]
    async fn sampler_reports_terminal_probe_failure() {
        let worker = identity(0, 1, 1);
        let mut sampler = MemorySampler::spawn(Box::new(PanicProbe));

        assert_eq!(
            sampler.request_sample(&[worker]),
            MemorySamplerRequestStatus::Queued
        );
        let failure = tokio::time::timeout(LIMIT, async {
            loop {
                match sampler.poll() {
                    MemorySamplerPoll::Failed(failure) => return failure,
                    MemorySamplerPoll::Observations(_) => panic!("unexpected observations"),
                    MemorySamplerPoll::Pending => tokio::task::yield_now().await,
                }
            }
        })
        .await
        .expect("sampler failure");

        assert_eq!(failure, MemorySamplerFailure::SampleTaskPanicked);
        assert_eq!(sampler.shutdown().await, MemorySamplerShutdown::Complete);
    }

    #[tokio::test]
    async fn sampler_shutdown_is_bounded_when_probe_is_blocked() {
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let mut sampler = MemorySampler::spawn(Box::new(BlockingProbe {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }));
        let worker = identity(0, 1, 1);

        assert_eq!(
            sampler.request_sample(&[worker]),
            MemorySamplerRequestStatus::Queued
        );
        tokio::time::timeout(LIMIT, async {
            while !started.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("probe started");

        assert_eq!(sampler.shutdown().await, MemorySamplerShutdown::TimedOut);
        release.store(true, Ordering::Release);
    }
}
