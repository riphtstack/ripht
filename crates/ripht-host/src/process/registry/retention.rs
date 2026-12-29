//! Background retirement worker that retains custody of child processes and
//! registries whose immediate cleanup timed out, retrying with exponential
//! backoff until every owned process group is verified exited and reaped.

use std::ops::{Deref, DerefMut};
use std::sync::{OnceLock, mpsc};

use super::*;

const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Hands work to a worker that starts with the first handover, so a program
/// whose children all end in time runs no thread for them.
#[derive(Clone, Default)]
pub(super) struct Owner {
    worker: Arc<OnceLock<Worker>>,
}

/// Its thread runs until every owner is gone and its work is done. Fallible
/// cleanup runs inside the thread's unwind fence.
struct Worker {
    sender: mpsc::Sender<Work>,
    _thread: Arc<thread::JoinHandle<()>>,
}

impl Worker {
    fn start(
        gate: Option<mpsc::Receiver<()>>,
        retry_observer: Option<mpsc::Sender<Duration>>,
    ) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel::<Work>();
        let thread = thread::Builder::new()
            .name("owned-retirement".to_owned())
            .spawn(move || {
                if let Some(gate) = gate {
                    let _ = gate.recv();
                }

                let mut pending = VecDeque::new();
                let mut retry = RetryDelay::default();

                loop {
                    if pending.is_empty() {
                        match receiver.recv() {
                            Ok(work) => {
                                pending.push_back(work);
                                retry.reset();
                            }
                            Err(_) => break,
                        }
                    }

                    let mut progressed = false;

                    while let Ok(work) = receiver.try_recv() {
                        pending.push_back(work);
                        progressed = true;
                    }

                    // Every retained item advances once per recovery round.
                    // One uncollectable child cannot starve later handoffs.
                    let mut earlier_pending = false;

                    for _ in 0..pending.len() {
                        let mut work = pending.pop_front().expect("captured recovery round");
                        let advancement =
                            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                work.advance(!earlier_pending)
                            })) {
                                Ok(advancement) => advancement,
                                Err(payload) => {
                                    drop(payload);

                                    Advancement::Pending
                                }
                            };

                        match advancement {
                            Advancement::Finished => progressed = true,
                            Advancement::Progress => {
                                progressed = true;
                                earlier_pending = true;
                                pending.push_back(work);
                            }
                            Advancement::Pending => {
                                earlier_pending = true;
                                pending.push_back(work);
                            }
                        }
                    }

                    if pending.is_empty() {
                        continue;
                    }

                    if progressed {
                        retry.reset();
                    }

                    let delay = retry.current();

                    if let Some(observer) = &retry_observer {
                        let _ = observer.send(delay);
                    }

                    let received = match receiver.recv_timeout(delay) {
                        Ok(work) => {
                            pending.push_back(work);
                            retry.reset();

                            true
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => false,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            thread::park_timeout(delay);

                            false
                        }
                    };

                    if !received {
                        retry.increase();
                    }
                }
            })?;

        Ok(Self {
            sender,
            _thread: Arc::new(thread),
        })
    }
}

impl Owner {
    pub(super) fn has_worker(&self) -> bool {
        self.worker.get().is_some()
    }

    fn worker(&self) -> io::Result<&Worker> {
        if !self.has_worker() {
            // A worker that lost to another thread's ends without work.
            let _ = self.worker.set(Worker::start(None, None)?);
        }

        Ok(self.worker.get().expect("set above"))
    }

    fn send(&self, mut work: Work) {
        let Ok(worker) = self.worker() else {
            // The system has no thread left, so the caller makes the one
            // attempt.
            work.advance(true);

            return;
        };

        // The receiver exits only after every sender closes. No external
        // callback or fallible cleanup runs outside its unwind fence, so this
        // live sender proves that receiving custody is still available.
        if worker.sender.send(work).is_err() {
            unreachable!("the retirement receiver outlives every sender");
        }
    }

    pub(super) fn registry(
        &self,
        registry: OwnedProcessRegistry,
        completed: Box<dyn FnOnce() + Send>,
        result: oneshot::Sender<Result<(), ProcessRegistryError>>,
    ) {
        self.send(Work::Registry {
            registry: Box::new(registry),
            completed: Some(completed),
            result: Some(result),
        });
    }

    #[cfg(test)]
    fn with(worker: Worker) -> Self {
        Self {
            worker: Arc::new(OnceLock::from(worker)),
        }
    }

    #[cfg(test)]
    pub(super) fn paused() -> io::Result<(Self, mpsc::Sender<()>)> {
        let (release, gate) = mpsc::channel();

        Ok((Self::with(Worker::start(Some(gate), None)?), release))
    }

    /// Starts the worker if it has not started, and returns its thread.
    #[cfg(test)]
    pub(super) fn completion(&self) -> Arc<thread::JoinHandle<()>> {
        self.worker().unwrap()._thread.clone()
    }

    #[cfg(test)]
    fn observing_retries() -> io::Result<(Self, mpsc::Receiver<Duration>)> {
        let (observed, retries) = mpsc::channel();

        Ok((Self::with(Worker::start(None, Some(observed))?), retries))
    }

    #[cfg(test)]
    fn probe(&self, completed: mpsc::Sender<()>) {
        self.send(Work::Probe(Some(completed)));
    }

    #[cfg(test)]
    fn panic_once(&self, recovered: mpsc::Sender<()>) {
        self.send(Work::PanicOnce {
            attempted: false,
            recovered: Some(recovered),
        });
    }

    #[cfg(test)]
    fn pending_until(&self, released: Arc<std::sync::atomic::AtomicBool>) {
        self.send(Work::PendingUntil(released));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Advancement {
    Pending,
    Progress,
    Finished,
}

struct RetryDelay(Duration);

impl Default for RetryDelay {
    fn default() -> Self {
        Self(INITIAL_RETRY_DELAY)
    }
}

impl RetryDelay {
    fn current(&self) -> Duration {
        self.0
    }

    fn reset(&mut self) {
        self.0 = INITIAL_RETRY_DELAY;
    }

    fn increase(&mut self) {
        self.0 = self.0.saturating_mul(2).min(MAX_RETRY_DELAY);
    }
}

enum Work {
    Child(RetainedChild),
    Registry {
        registry: Box<OwnedProcessRegistry>,
        completed: Option<Box<dyn FnOnce() + Send>>,
        result: Option<oneshot::Sender<Result<(), ProcessRegistryError>>>,
    },
    #[cfg(test)]
    Probe(Option<mpsc::Sender<()>>),
    #[cfg(test)]
    PanicOnce {
        attempted: bool,
        recovered: Option<mpsc::Sender<()>>,
    },
    #[cfg(test)]
    PendingUntil(Arc<std::sync::atomic::AtomicBool>),
}

impl Work {
    fn advance(&mut self, may_complete: bool) -> Advancement {
        match self {
            Self::Child(child) => match finish_owned(&mut child.leader, child.capture.as_mut()) {
                Ok(()) => Advancement::Finished,
                Err(_) => Advancement::Pending,
            },
            Self::Registry {
                registry,
                completed,
                result,
            } => {
                let mut children = registry
                    .children
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let before = children.len();
                let mut failure = None;

                children.retain(|_, launched| match launched.finish_retained() {
                    Ok(()) => false,
                    Err(error) => {
                        failure.get_or_insert(error);

                        true
                    }
                });

                let progressed = children.len() < before;

                if let Some(failure) = failure {
                    if let Some(result) = result.take() {
                        let _ = result.send(Err(failure));
                    }

                    return if progressed {
                        Advancement::Progress
                    } else {
                        Advancement::Pending
                    };
                }

                drop(children);

                if let Some(result) = result.take() {
                    let _ = result.send(Ok(()));
                }

                // Earlier partial-launch handoffs must finish before this
                // registry's acknowledgment releases its endpoint lease.
                if !may_complete {
                    return if progressed {
                        Advancement::Progress
                    } else {
                        Advancement::Pending
                    };
                }

                if let Some(completed) = completed.take() {
                    completed();
                }

                Advancement::Finished
            }
            #[cfg(test)]
            Self::Probe(completed) => {
                if let Some(completed) = completed.take() {
                    let _ = completed.send(());
                }

                Advancement::Finished
            }
            #[cfg(test)]
            Self::PanicOnce {
                attempted,
                recovered,
            } => {
                if !*attempted {
                    *attempted = true;

                    panic!("injected retained-work advancement failure");
                }

                if let Some(recovered) = recovered.take() {
                    let _ = recovered.send(());
                }

                Advancement::Finished
            }
            #[cfg(test)]
            Self::PendingUntil(released) => {
                if released.load(std::sync::atomic::Ordering::Acquire) {
                    Advancement::Finished
                } else {
                    Advancement::Pending
                }
            }
        }
    }
}

pub(super) struct OwnedChild {
    leader: Option<Leader>,
    owner: Owner,
}

impl OwnedChild {
    pub(super) fn new(leader: Leader, owner: Owner) -> Self {
        Self {
            leader: Some(leader),
            owner,
        }
    }

    /// Kills the group and leaves the rest of its cleanup to the worker, so a
    /// program that ends now leaves no member running.
    pub(super) fn transfer(&mut self, capture: Option<Capture>) {
        let Some(leader) = self.leader.take() else {
            return;
        };

        if leader.exit_status().is_some()
            && capture
                .as_ref()
                .is_none_or(|capture| capture.readers.is_empty())
        {
            return;
        }

        let _ = leader.signal(Recipient::Group, ProcessSignal::Kill);

        self.owner
            .send(Work::Child(RetainedChild { leader, capture }));
    }
}

impl Deref for OwnedChild {
    type Target = Leader;

    fn deref(&self) -> &Leader {
        self.leader
            .as_ref()
            .expect("child custody has not transferred")
    }
}

impl DerefMut for OwnedChild {
    fn deref_mut(&mut self) -> &mut Leader {
        self.leader
            .as_mut()
            .expect("child custody has not transferred")
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.transfer(None);
    }
}

struct RetainedChild {
    leader: Leader,
    capture: Option<Capture>,
}

/// Ends the group, reaps its leader and waits for its output readers.
pub(super) fn finish_owned(leader: &mut Leader, capture: Option<&mut Capture>) -> io::Result<()> {
    let deadline = cleanup::deadline();

    match leader.retire(deadline, cleanup::retire_group) {
        Ok(_) => {}
        // Other code in this process reaped the child, so its PID and group
        // number may already name something else.
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {}
        Err(error) => return Err(error),
    }

    let Some(capture) = capture else {
        return Ok(());
    };

    match capture.finish(deadline) {
        Err(error) if !capture.readers.is_empty() => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_capture(owner: &Owner) -> (u32, mpsc::Sender<()>) {
        let child = retirement_tests::sleeping();
        let pid = child.id();
        let mut owned = OwnedChild::new(child, owner.clone());

        owned
            .retire(cleanup::deadline(), cleanup::retire_group)
            .unwrap();

        let (release, blocked) = mpsc::channel::<()>();
        let reader = thread::spawn(move || {
            let _ = blocked.recv();

            Ok(())
        });
        let (activity, _) = watch::channel(ProcessOutputActivity::default());
        let capture = Capture {
            transcript: Arc::new(Mutex::new(Transcript::default())),
            activity,
            readers: vec![reader],
            cancel: child_output::CancelSignal::open().unwrap(),
        };

        owned.transfer(Some(capture));

        drop(owned);

        (pid, release)
    }

    #[test]
    fn retry_delay_backs_off_to_its_cap_and_resets_after_progress() {
        let mut retry = RetryDelay::default();

        assert_eq!(retry.current(), Duration::from_millis(100));

        for expected in [200, 400, 800, 1_600, 2_000, 2_000] {
            retry.increase();

            assert_eq!(retry.current(), Duration::from_millis(expected));
        }

        retry.reset();

        assert_eq!(retry.current(), Duration::from_millis(100));
    }

    #[test]
    fn a_registry_acknowledgment_waits_for_earlier_partial_capture_retention() {
        let owner = Owner::default();
        let completed = owner.completion();
        let child = retirement_tests::sleeping();
        let mut owned = OwnedChild::new(child, owner.clone());

        owned
            .retire(cleanup::deadline(), cleanup::retire_group)
            .unwrap();

        let (release, blocked) = mpsc::channel::<()>();
        let reader = thread::spawn(move || {
            let _ = blocked.recv();

            Ok(())
        });
        let (activity, _) = watch::channel(ProcessOutputActivity::default());
        let capture = Capture {
            transcript: Arc::new(Mutex::new(Transcript::default())),
            activity,
            readers: vec![reader],
            cancel: child_output::CancelSignal::open().unwrap(),
        };
        let (acknowledged, acknowledgment) = mpsc::channel();
        let (result, _cleanup) = oneshot::channel();

        owned.transfer(Some(capture));

        drop(owned);

        owner.registry(
            OwnedProcessRegistry::default(),
            Box::new(move || {
                let _ = acknowledged.send(());
            }),
            result,
        );

        assert!(matches!(
            acknowledgment.recv_timeout(Duration::from_millis(750)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));

        drop(release);

        acknowledgment.recv_timeout(Duration::from_secs(2)).unwrap();

        drop(owner);

        retirement_tests::finish_worker(completed);
    }

    #[test]
    fn a_blocked_capture_does_not_starve_later_child_retirement() {
        let owner = Owner::default();
        let completed = owner.completion();
        let (blocked_pid, release) = block_capture(&owner);
        let child = retirement_tests::sleeping();
        let later_pid = child.id();
        let (observed, observation) = mpsc::channel();

        drop(OwnedChild::new(child, owner.clone()));

        owner.probe(observed);

        observation.recv_timeout(Duration::from_secs(4)).unwrap();

        retirement_tests::assert_collected(later_pid);

        assert!(!completed.is_finished());

        drop(release);

        drop(owner);

        retirement_tests::finish_worker(completed);

        retirement_tests::assert_collected(blocked_pid);
    }

    #[test]
    fn new_work_interrupts_maximum_backoff_and_resets_the_delay() {
        let (owner, retries) = Owner::observing_retries().unwrap();
        let completed = owner.completion();
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));

        owner.pending_until(released.clone());

        loop {
            let delay = retries.recv_timeout(Duration::from_secs(4)).unwrap();

            if delay == MAX_RETRY_DELAY {
                break;
            }
        }

        let (observed, observation) = mpsc::channel();

        owner.probe(observed);

        observation.recv_timeout(MAX_RETRY_DELAY / 2).unwrap();

        assert_eq!(
            retries.recv_timeout(Duration::from_secs(4)).unwrap(),
            INITIAL_RETRY_DELAY
        );

        released.store(true, std::sync::atomic::Ordering::Release);

        let (wake, _woken) = mpsc::channel();

        owner.probe(wake);

        drop(owner);

        retirement_tests::finish_worker(completed);
    }

    #[test]
    fn a_caught_advancement_panic_allows_later_and_retried_work_to_finish() {
        let owner = Owner::default();
        let completed = owner.completion();
        let (recovered, recovery) = mpsc::channel();
        let (continued, continuation) = mpsc::channel();

        owner.panic_once(recovered);
        owner.probe(continued);

        continuation.recv_timeout(Duration::from_secs(2)).unwrap();

        recovery.recv_timeout(Duration::from_secs(2)).unwrap();

        drop(owner);

        retirement_tests::finish_worker(completed);
    }

    #[test]
    fn a_caught_completion_callback_panic_does_not_stop_the_worker() {
        let owner = Owner::default();
        let completed = owner.completion();
        let (entered, callback) = mpsc::channel();
        let (continued, continuation) = mpsc::channel();
        let (result, _cleanup) = oneshot::channel();

        owner.registry(
            OwnedProcessRegistry::default(),
            Box::new(move || {
                let _ = entered.send(());

                panic!("injected retention callback failure");
            }),
            result,
        );
        owner.probe(continued);

        callback.recv_timeout(Duration::from_secs(2)).unwrap();

        continuation.recv_timeout(Duration::from_secs(2)).unwrap();

        drop(owner);

        retirement_tests::finish_worker(completed);
    }
}
