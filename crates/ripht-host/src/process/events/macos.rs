//! macOS backend for [`super::ProcessEventWait`] built on `kqueue`
//! (`EVFILT_READ`, `EVFILT_SIGNAL`, and `EVFILT_PROC` `NOTE_EXIT`).

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use nix::sys::signal::{
    SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, pthread_sigmask, sigaction,
};

use super::{
    BackendBatch, BackendEvent, ObservedSignal, ProcessEventError, ProcessEventOperation,
    ProcessEventOptions, ProcessIdentity, WakeReceiver, WatchToken,
};
use crate::process::registry::pid_has_exited;

/// The waiter that owns signal delivery; mirrors the process's one signal disposition.
static SIGNAL_AUTHORITY_OWNER: AtomicU32 = AtomicU32::new(0);
const INTERRUPTED_READ_LIMIT: usize = 8;
const REAPABLE_LIMIT: Duration = Duration::from_secs(1);

pub(super) struct PlatformBackend {
    queue: Option<Kqueue>,
    wake: WakeReceiver,
    owner: ProcessIdentity,
    watched_by_pid: BTreeMap<u32, WatchedProcess>,
    observed_signals: Vec<ObservedSignal>,
    startup_signals: Vec<ObservedSignal>,
    kernel_events: Vec<KEvent>,
    pending_kernel_facts: Vec<KernelFact>,
    wake_registered: bool,
    work_source_closed_pending: bool,
    work_source_closed_reported: bool,
    signal_authority: Option<SignalAuthority>,
}

#[derive(Clone)]
struct WatchedProcess {
    token: WatchToken,
    process: ProcessIdentity,
    state: ProcessWatchState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProcessWatchState {
    Pending,
    Active,
    Quarantined,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KernelFact {
    WorkReady,
    WorkSourceClosed,
    SignalObserved(ObservedSignal),
    ProcessCompleted { pid: u32, generation: u64 },
}

impl PlatformBackend {
    pub(super) fn after_fork(
        wake: WakeReceiver,
        options: ProcessEventOptions,
    ) -> Result<Self, ProcessEventError> {
        let owner = ProcessIdentity::current()?;
        let queue = Kqueue::new()
            .map_err(|error| kernel_error(ProcessEventOperation::CreateWaitSet, error))?;
        fcntl(&queue, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
            .map_err(|error| kernel_error(ProcessEventOperation::CreateWaitSet, error))?;

        let wake_ident = descriptor_ident(wake.as_fd().as_raw_fd())?;
        register_filter(
            &queue,
            KEvent::new(
                wake_ident,
                EventFilter::EVFILT_READ,
                EvFlags::EV_ADD | EvFlags::EV_ENABLE,
                FilterFlag::empty(),
                0,
                0,
            ),
            ProcessEventOperation::RegisterWakeSource,
        )?;

        let observed_signals = observed_signals(options);
        let mut signal_authority = SignalAuthority::begin(&observed_signals)?;
        let setup = (|| {
            for signal in &observed_signals {
                register_filter(
                    &queue,
                    KEvent::new(
                        signal_ident(*signal),
                        EventFilter::EVFILT_SIGNAL,
                        EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_CLEAR,
                        FilterFlag::empty(),
                        0,
                        0,
                    ),
                    ProcessEventOperation::RegisterSignals,
                )?;
            }
            let startup_signals = pending_observed_signals(&observed_signals)?;
            if let Some(authority) = &mut signal_authority {
                authority.preserve_signals(&startup_signals);
                authority.install_ignored()?;
                authority.activate()?;
            }

            Ok(startup_signals)
        })();
        let startup_signals = match setup {
            Ok(startup_signals) => startup_signals,
            Err(error) => {
                if let Some(authority) = &mut signal_authority {
                    authority.restore_before_queue_teardown(&queue, 1 + observed_signals.len());
                }
                drop(signal_authority);
                drop(queue);
                return Err(error);
            }
        };

        Ok(Self {
            queue: Some(queue),
            wake,
            owner,
            watched_by_pid: BTreeMap::new(),
            observed_signals,
            startup_signals,
            kernel_events: Vec::new(),
            pending_kernel_facts: Vec::new(),
            wake_registered: true,
            work_source_closed_pending: false,
            work_source_closed_reported: false,
            signal_authority,
        })
    }

    pub(super) fn watch(
        &mut self,
        token: WatchToken,
        process: ProcessIdentity,
    ) -> Result<(), ProcessEventError> {
        self.ensure_owner()?;
        self.validate_initial_identity(process)?;

        let pid = process.pid().get();
        if let Some(watched) = self.watched_by_pid.get(&pid).cloned() {
            match watched.state {
                ProcessWatchState::Active => {
                    return Err(ProcessEventError::AlreadyWatched(watched.process));
                }
                ProcessWatchState::Quarantined => self.clear_quarantined_watch(pid)?,
                ProcessWatchState::Pending => {
                    unreachable!("a synchronous watch cannot observe its pending registration")
                }
            }
        }

        let registration = KEvent::new(
            usize::try_from(pid).expect("a u32 process id must fit usize on macOS"),
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_ONESHOT,
            FilterFlag::NOTE_EXIT,
            0,
            watch_generation(&token),
        );
        if let Err(error) = submit_filter(self.queue(), registration) {
            if error == Errno::ESRCH {
                return self.registration_race_error(process, error);
            }
            return Err(kernel_error(ProcessEventOperation::RegisterProcess, error));
        }

        self.watched_by_pid.insert(
            pid,
            WatchedProcess {
                token,
                process,
                state: ProcessWatchState::Pending,
            },
        );
        self.finish_watch_registration(pid, process, ProcessIdentity::read(pid))
    }

    pub(super) fn unwatch(
        &mut self,
        token: WatchToken,
        process: ProcessIdentity,
    ) -> Result<(), ProcessEventError> {
        self.ensure_owner()?;
        let Some((&pid, watched)) = self.watched_by_pid.iter().find(|(_, watched)| {
            watched.state == ProcessWatchState::Active && watched.token == token
        }) else {
            return Err(ProcessEventError::StaleWatchToken);
        };
        if watched.process != process {
            return Err(ProcessEventError::StaleWatchToken);
        }

        delete_filter(
            self.queue(),
            usize::try_from(pid).expect("a u32 process id must fit usize on macOS"),
            EventFilter::EVFILT_PROC,
            ProcessEventOperation::UnregisterProcess,
        )?;
        self.watched_by_pid.remove(&pid);
        Ok(())
    }

    pub(super) fn wait_until(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<BackendBatch, ProcessEventError> {
        self.ensure_owner()?;

        loop {
            if self.pending_kernel_facts.is_empty() {
                let force_poll =
                    self.work_source_closed_pending || !self.startup_signals.is_empty();
                let timeout = if force_poll {
                    Some(zero_timespec())
                } else {
                    deadline.map(deadline_timeout).transpose()?
                };
                let capacity = 1 + self.observed_signals.len() + self.watched_by_pid.len();
                let mut kernel_events = std::mem::take(&mut self.kernel_events);
                kernel_events.resize(capacity.max(1), empty_event());

                let count = match self.queue().kevent(&[], &mut kernel_events, timeout) {
                    Ok(count) => count,
                    Err(Errno::EINTR) => {
                        self.kernel_events = kernel_events;
                        continue;
                    }
                    Err(error) => {
                        self.kernel_events = kernel_events;
                        return Err(kernel_error(ProcessEventOperation::Wait, error));
                    }
                };

                let (facts, decoding_error) = self.decode_kernel_batch(&kernel_events[..count]);
                self.kernel_events = kernel_events;
                // A returned one-shot process event cannot be recovered from kqueue. Keep every
                // valid fact available after reporting a malformed neighboring record.
                self.pending_kernel_facts = facts;
                if let Some(error) = decoding_error {
                    return Err(error);
                }
            }

            let mut events = self.commit_kernel_facts()?;

            for signal in self.startup_signals.drain(..) {
                events.push(BackendEvent::SignalObserved(signal));
            }

            if self.work_source_closed_pending && !self.work_source_closed_reported {
                self.work_source_closed_pending = false;
                self.work_source_closed_reported = true;
                events.push(BackendEvent::WorkSourceClosed);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                events.push(BackendEvent::DeadlineReached);
            }

            if !events.is_empty() {
                return Ok(BackendBatch { events });
            }
        }
    }

    pub(super) fn consume_work_notification(&mut self) -> Result<(), ProcessEventError> {
        self.ensure_owner()?;
        self.consume_work_notification_after_snapshot(|| {})
    }

    fn consume_work_notification_after_snapshot(
        &mut self,
        after_snapshot: impl FnOnce(),
    ) -> Result<(), ProcessEventError> {
        let mut buffer = [0_u8; 4096];
        let mut interrupted_reads = 0;
        let mut remaining =
            self.wake
                .pending_bytes()
                .map_err(|source| ProcessEventError::Kernel {
                    operation: ProcessEventOperation::ConsumeWake,
                    source,
                })?;
        after_snapshot();

        while remaining > 0 {
            let mut socket = self.wake.socket();
            let chunk = remaining.min(buffer.len());
            match socket.read(&mut buffer[..chunk]) {
                Ok(0) => {
                    self.close_work_source()?;
                    if !self.work_source_closed_reported {
                        self.work_source_closed_pending = true;
                    }
                    return Ok(());
                }
                Ok(read) => remaining = remaining.saturating_sub(read),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    interrupted_reads += 1;
                    if interrupted_reads >= INTERRUPTED_READ_LIMIT {
                        return Err(ProcessEventError::Kernel {
                            operation: ProcessEventOperation::ConsumeWake,
                            source: error,
                        });
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(source) => {
                    return Err(ProcessEventError::Kernel {
                        operation: ProcessEventOperation::ConsumeWake,
                        source,
                    });
                }
            }
        }

        Ok(())
    }

    fn decode_kernel_batch(
        &self,
        kernel_events: &[KEvent],
    ) -> (Vec<KernelFact>, Option<ProcessEventError>) {
        let mut facts = Vec::with_capacity(kernel_events.len() + 1);
        let mut first_error = None;

        for event in kernel_events {
            if let Err(error) = self.decode_kernel_event(event, &mut facts)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }

        (facts, first_error)
    }

    fn decode_kernel_event(
        &self,
        event: &KEvent,
        facts: &mut Vec<KernelFact>,
    ) -> Result<(), ProcessEventError> {
        let flags = event.flags();
        if flags.contains(EvFlags::EV_ERROR) {
            let source = event_error(event.data());
            return Err(ProcessEventError::Kernel {
                operation: ProcessEventOperation::Wait,
                source,
            });
        }

        match event
            .filter()
            .map_err(|error| kernel_error(ProcessEventOperation::Wait, error))?
        {
            EventFilter::EVFILT_READ if event.ident() == self.wake_ident()? => {
                if event.data() > 0 || !flags.contains(EvFlags::EV_EOF) {
                    facts.push(KernelFact::WorkReady);
                }
                if flags.contains(EvFlags::EV_EOF) {
                    facts.push(KernelFact::WorkSourceClosed);
                }
            }
            EventFilter::EVFILT_SIGNAL => {
                let signal = observed_signal(event.ident()).ok_or_else(invalid_kernel_event)?;
                facts.push(KernelFact::SignalObserved(signal));
            }
            EventFilter::EVFILT_PROC => {
                let pid = u32::try_from(event.ident()).map_err(|_| invalid_kernel_event())?;
                facts.push(KernelFact::ProcessCompleted {
                    pid,
                    generation: event_generation(event),
                });
            }
            _ => return Err(invalid_kernel_event()),
        }

        Ok(())
    }

    fn commit_kernel_facts(&mut self) -> Result<Vec<BackendEvent>, ProcessEventError> {
        if self
            .pending_kernel_facts
            .contains(&KernelFact::WorkSourceClosed)
        {
            self.close_work_source()?;
        }

        let facts = std::mem::take(&mut self.pending_kernel_facts);
        let mut events = Vec::with_capacity(facts.len() + 2);
        for fact in facts {
            match fact {
                KernelFact::WorkReady => events.push(BackendEvent::WorkReady),
                KernelFact::WorkSourceClosed if !self.work_source_closed_reported => {
                    self.work_source_closed_reported = true;
                    self.work_source_closed_pending = false;
                    events.push(BackendEvent::WorkSourceClosed);
                }
                KernelFact::WorkSourceClosed => {}
                KernelFact::SignalObserved(signal) => {
                    events.push(BackendEvent::SignalObserved(signal));
                }
                KernelFact::ProcessCompleted { pid, generation } => {
                    if let Some(watched) = self.watched_by_pid.get(&pid)
                        && generation == watched.token.generation.get()
                    {
                        let watched = self
                            .watched_by_pid
                            .remove(&pid)
                            .expect("the matching process watch must remain registered");
                        if watched.state == ProcessWatchState::Active {
                            wait_until_reapable(pid);
                            events.push(BackendEvent::ProcessExited(watched.token));
                        }
                    }
                }
            }
        }

        Ok(events)
    }

    fn validate_initial_identity(&self, process: ProcessIdentity) -> Result<(), ProcessEventError> {
        match ProcessIdentity::read(process.pid().get())? {
            Some(current) if current == process => Ok(()),
            Some(current) => Err(ProcessEventError::StaleProcessIdentity {
                expected: process,
                actual: current,
            }),
            None => Err(ProcessEventError::ProcessGone(process)),
        }
    }

    fn registration_race_error(
        &self,
        process: ProcessIdentity,
        registration_error: Errno,
    ) -> Result<(), ProcessEventError> {
        match ProcessIdentity::read(process.pid().get())? {
            None => Err(ProcessEventError::ProcessGone(process)),
            Some(actual) if actual != process => Err(ProcessEventError::StaleProcessIdentity {
                expected: process,
                actual,
            }),
            Some(_) => Err(kernel_error(
                ProcessEventOperation::RegisterProcess,
                registration_error,
            )),
        }
    }

    fn finish_watch_registration(
        &mut self,
        pid: u32,
        process: ProcessIdentity,
        current: Result<Option<ProcessIdentity>, super::ProcessIdentityError>,
    ) -> Result<(), ProcessEventError> {
        let failure = match current {
            Ok(Some(actual)) if actual == process => {
                self.watched_by_pid
                    .get_mut(&pid)
                    .expect("a submitted process watch must remain represented")
                    .state = ProcessWatchState::Active;
                return Ok(());
            }
            Ok(Some(actual)) => ProcessEventError::StaleProcessIdentity {
                expected: process,
                actual,
            },
            Ok(None) => ProcessEventError::ProcessGone(process),
            Err(error) => ProcessEventError::Identity(error),
        };
        let cleanup = delete_filter(
            self.queue(),
            usize::try_from(pid).expect("a u32 process id must fit usize on macOS"),
            EventFilter::EVFILT_PROC,
            ProcessEventOperation::UnregisterProcess,
        );

        finish_failed_registration(&mut self.watched_by_pid, pid, failure, cleanup)
    }

    fn clear_quarantined_watch(&mut self, pid: u32) -> Result<(), ProcessEventError> {
        let cleanup = delete_filter(
            self.queue(),
            usize::try_from(pid).expect("a u32 process id must fit usize on macOS"),
            EventFilter::EVFILT_PROC,
            ProcessEventOperation::UnregisterProcess,
        );

        self.finish_quarantined_cleanup(pid, cleanup)
    }

    fn finish_quarantined_cleanup(
        &mut self,
        pid: u32,
        cleanup: Result<(), ProcessEventError>,
    ) -> Result<(), ProcessEventError> {
        cleanup?;
        self.watched_by_pid.remove(&pid);
        Ok(())
    }

    fn close_work_source(&mut self) -> Result<(), ProcessEventError> {
        if !self.wake_registered {
            return Ok(());
        }

        delete_filter(
            self.queue(),
            self.wake_ident()?,
            EventFilter::EVFILT_READ,
            ProcessEventOperation::UnregisterWakeSource,
        )?;
        self.wake_registered = false;
        Ok(())
    }

    fn wake_ident(&self) -> Result<usize, ProcessEventError> {
        descriptor_ident(self.wake.as_fd().as_raw_fd())
    }

    fn queue(&self) -> &Kqueue {
        self.queue
            .as_ref()
            .expect("the creating process must retain its kqueue")
    }

    fn ensure_owner(&self) -> Result<(), ProcessEventError> {
        let current = NonZeroU32::new(std::process::id())
            .expect("the operating system process id must be nonzero");
        if current == self.owner.pid() {
            return Ok(());
        }

        Err(ProcessEventError::WrongProcess {
            owner: self.owner,
            current,
        })
    }
}

impl Drop for PlatformBackend {
    fn drop(&mut self) {
        if std::process::id() == self.owner.pid().get() {
            let event_capacity = 1 + self.observed_signals.len() + self.watched_by_pid.len();
            if let (Some(queue), Some(authority)) =
                (self.queue.as_ref(), self.signal_authority.as_mut())
            {
                authority.preserve_signals(&self.startup_signals);
                for fact in &self.pending_kernel_facts {
                    if let KernelFact::SignalObserved(signal) = fact {
                        authority.preserve_signal(*signal);
                    }
                }
                authority.restore_before_queue_teardown(queue, event_capacity);
            }
            drop(self.signal_authority.take());
            drop(self.queue.take());
            return;
        }

        // macOS does not inherit kqueues across fork. The inherited Rust owner therefore holds
        // a stale descriptor number that may already have been reused in the child.
        if let Some(queue) = self.queue.take() {
            std::mem::forget(queue);
        }
    }
}

struct ClaimedSignal {
    signal: Signal,
    previous: SigAction,
}

struct SignalAuthority {
    owner_pid: u32,
    signals: Vec<Signal>,
    claimed: Vec<ClaimedSignal>,
    rollback_signals: Vec<Signal>,
    setup_previous_mask: Option<SigSet>,
}

impl SignalAuthority {
    fn begin(signals: &[ObservedSignal]) -> Result<Option<Self>, ProcessEventError> {
        if signals.is_empty() {
            return Ok(None);
        }

        let owner_pid = std::process::id();
        claim_signal_authority(owner_pid)?;
        let signals: Vec<_> = signals.iter().copied().map(native_signal).collect();
        let mut signal_set = SigSet::empty();
        for signal in &signals {
            signal_set.add(*signal);
        }
        let mut previous_mask = SigSet::empty();
        if let Err(error) = pthread_sigmask(
            SigmaskHow::SIG_BLOCK,
            Some(&signal_set),
            Some(&mut previous_mask),
        ) {
            release_signal_authority(owner_pid);
            return Err(kernel_error(ProcessEventOperation::RegisterSignals, error));
        }

        Ok(Some(Self {
            owner_pid,
            signals,
            claimed: Vec::new(),
            rollback_signals: Vec::new(),
            setup_previous_mask: Some(previous_mask),
        }))
    }

    fn preserve_signals(&mut self, signals: &[ObservedSignal]) {
        for signal in signals {
            self.preserve_signal(*signal);
        }
    }

    fn preserve_signal(&mut self, signal: ObservedSignal) {
        let signal = native_signal(signal);
        if !self.rollback_signals.contains(&signal) {
            self.rollback_signals.push(signal);
        }
    }

    fn install_ignored(&mut self) -> Result<(), ProcessEventError> {
        let ignored = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
        self.claimed.reserve(self.signals.len());

        for signal in &self.signals {
            // SAFETY: No user callback is installed. The process-event waiter owns the selected
            // dispositions until this authority restores the exact actions returned here.
            match unsafe { sigaction(*signal, &ignored) } {
                Ok(previous) => self.claimed.push(ClaimedSignal {
                    signal: *signal,
                    previous,
                }),
                Err(error) => {
                    return Err(kernel_error(ProcessEventOperation::RegisterSignals, error));
                }
            }
        }

        Ok(())
    }

    fn activate(&mut self) -> Result<(), ProcessEventError> {
        let previous_mask = self
            .setup_previous_mask
            .as_ref()
            .expect("signal setup must retain its prior mask until activation");
        pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(previous_mask), None)
            .map_err(|error| kernel_error(ProcessEventOperation::RegisterSignals, error))?;
        self.setup_previous_mask = None;
        self.rollback_signals.clear();
        Ok(())
    }

    fn restore_before_queue_teardown(&mut self, queue: &Kqueue, event_capacity: usize) {
        if !owns_signal_authority(
            std::process::id(),
            SIGNAL_AUTHORITY_OWNER.load(Ordering::SeqCst),
            self.owner_pid,
        ) {
            return;
        }

        let previous_mask = self
            .setup_previous_mask
            .take()
            .or_else(|| block_signals(&self.signals));

        restore_claimed_signals(&self.claimed);
        self.claimed.clear();
        self.preserve_queued_signals(queue, event_capacity);
        restore_pending_signals(&self.rollback_signals);
        self.rollback_signals.clear();
        release_signal_authority(self.owner_pid);

        if let Some(previous_mask) = previous_mask {
            let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&previous_mask), None);
        }
    }

    fn preserve_queued_signals(&mut self, queue: &Kqueue, event_capacity: usize) {
        let mut events = vec![empty_event(); event_capacity.max(1)];

        for _ in 0..INTERRUPTED_READ_LIMIT {
            match queue.kevent(&[], &mut events, Some(zero_timespec())) {
                Ok(count) => {
                    for event in &events[..count] {
                        if event.filter() == Ok(EventFilter::EVFILT_SIGNAL)
                            && event.data() > 0
                            && let Some(signal) = observed_signal(event.ident()).map(native_signal)
                            && !self.rollback_signals.contains(&signal)
                        {
                            self.rollback_signals.push(signal);
                        }
                    }
                    return;
                }
                Err(Errno::EINTR) => {}
                Err(_) => return,
            }
        }
    }
}

impl Drop for SignalAuthority {
    fn drop(&mut self) {
        if !owns_signal_authority(
            std::process::id(),
            SIGNAL_AUTHORITY_OWNER.load(Ordering::SeqCst),
            self.owner_pid,
        ) {
            return;
        }

        let previous_mask = self
            .setup_previous_mask
            .take()
            .or_else(|| block_signals(&self.signals));

        restore_claimed_signals(&self.claimed);
        restore_pending_signals(&self.rollback_signals);
        release_signal_authority(self.owner_pid);

        if let Some(previous_mask) = previous_mask {
            let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&previous_mask), None);
        }
    }
}

const fn owns_signal_authority(current_pid: u32, claimed_pid: u32, owner_pid: u32) -> bool {
    current_pid == owner_pid && claimed_pid == owner_pid
}

/// Waits until the exited process `pid` can be reaped, if it is a child of this
/// process. The kernel sends `NOTE_EXIT` a few microseconds before that.
fn wait_until_reapable(pid: u32) {
    let started = Instant::now();

    while matches!(pid_has_exited(pid), Ok(false)) && started.elapsed() < REAPABLE_LIMIT {
        std::thread::sleep(Duration::from_micros(10));
    }
}

fn finish_failed_registration(
    watched_by_pid: &mut BTreeMap<u32, WatchedProcess>,
    pid: u32,
    failure: ProcessEventError,
    cleanup: Result<(), ProcessEventError>,
) -> Result<(), ProcessEventError> {
    match cleanup {
        Ok(()) => {
            watched_by_pid.remove(&pid);
            Err(failure)
        }
        Err(cleanup) => {
            watched_by_pid
                .get_mut(&pid)
                .expect("a failed process watch must remain represented")
                .state = ProcessWatchState::Quarantined;
            Err(cleanup)
        }
    }
}

fn pending_observed_signals(
    observed: &[ObservedSignal],
) -> Result<Vec<ObservedSignal>, ProcessEventError> {
    if observed.is_empty() {
        return Ok(Vec::new());
    }

    let mut pending = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `pending` supplies writable storage for one signal set and is read only after
    // `sigpending` reports success.
    if unsafe { libc::sigpending(pending.as_mut_ptr()) } != 0 {
        return Err(ProcessEventError::Kernel {
            operation: ProcessEventOperation::RegisterSignals,
            source: io::Error::last_os_error(),
        });
    }
    // SAFETY: The successful `sigpending` call initialized the complete signal set.
    let pending = unsafe { pending.assume_init() };
    observed_signals_in_set(observed, &pending)
}

fn observed_signals_in_set(
    observed: &[ObservedSignal],
    pending: &libc::sigset_t,
) -> Result<Vec<ObservedSignal>, ProcessEventError> {
    let mut signals = Vec::with_capacity(observed.len());

    for signal in observed {
        // SAFETY: `pending` is an initialized signal set and `native_signal` returns a valid signal.
        match unsafe { libc::sigismember(pending, native_signal(*signal) as libc::c_int) } {
            1 => signals.push(*signal),
            0 => {}
            _ => {
                return Err(ProcessEventError::Kernel {
                    operation: ProcessEventOperation::RegisterSignals,
                    source: io::Error::last_os_error(),
                });
            }
        }
    }

    Ok(signals)
}

fn restore_claimed_signals(claimed: &[ClaimedSignal]) {
    for claimed in claimed.iter().rev() {
        // SAFETY: Each action came from a successful `sigaction` call for the same signal.
        let _ = unsafe { sigaction(claimed.signal, &claimed.previous) };
    }
}

fn restore_pending_signals(signals: &[Signal]) {
    for signal in signals {
        let _ = nix::sys::signal::raise(*signal);
    }
}

fn block_signals(signals: &[Signal]) -> Option<SigSet> {
    let mut signal_set = SigSet::empty();
    for signal in signals {
        signal_set.add(*signal);
    }
    let mut previous_mask = SigSet::empty();

    pthread_sigmask(
        SigmaskHow::SIG_BLOCK,
        Some(&signal_set),
        Some(&mut previous_mask),
    )
    .ok()
    .map(|()| previous_mask)
}

fn claim_signal_authority(owner_pid: u32) -> Result<(), ProcessEventError> {
    let mut observed_owner = SIGNAL_AUTHORITY_OWNER.load(Ordering::SeqCst);
    loop {
        if observed_owner == owner_pid {
            return Err(ProcessEventError::SignalAuthorityInUse);
        }
        match SIGNAL_AUTHORITY_OWNER.compare_exchange_weak(
            observed_owner,
            owner_pid,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return Ok(()),
            Err(actual) => observed_owner = actual,
        }
    }
}

fn release_signal_authority(owner_pid: u32) {
    let _ =
        SIGNAL_AUTHORITY_OWNER.compare_exchange(owner_pid, 0, Ordering::SeqCst, Ordering::SeqCst);
}

fn observed_signals(options: ProcessEventOptions) -> Vec<ObservedSignal> {
    [ObservedSignal::Interrupt, ObservedSignal::Terminate]
        .into_iter()
        .filter(|signal| options.observes(*signal))
        .collect()
}

const fn native_signal(signal: ObservedSignal) -> Signal {
    match signal {
        ObservedSignal::Interrupt => Signal::SIGINT,
        ObservedSignal::Terminate => Signal::SIGTERM,
    }
}

fn signal_ident(signal: ObservedSignal) -> usize {
    usize::try_from(native_signal(signal) as libc::c_int)
        .expect("a macOS signal number must be nonnegative")
}

fn observed_signal(ident: usize) -> Option<ObservedSignal> {
    if ident == signal_ident(ObservedSignal::Interrupt) {
        Some(ObservedSignal::Interrupt)
    } else if ident == signal_ident(ObservedSignal::Terminate) {
        Some(ObservedSignal::Terminate)
    } else {
        None
    }
}

fn watch_generation(token: &WatchToken) -> libc::intptr_t {
    libc::intptr_t::from_ne_bytes(token.generation.get().to_ne_bytes())
}

fn event_generation(event: &KEvent) -> u64 {
    u64::from_ne_bytes(event.udata().to_ne_bytes())
}

fn register_filter(
    queue: &Kqueue,
    event: KEvent,
    operation: ProcessEventOperation,
) -> Result<(), ProcessEventError> {
    submit_filter(queue, event).map_err(|error| kernel_error(operation, error))
}

fn submit_filter(queue: &Kqueue, event: KEvent) -> Result<(), Errno> {
    queue
        .kevent(&[event], &mut [], Some(zero_timespec()))
        .map(drop)
}

fn delete_filter(
    queue: &Kqueue,
    ident: usize,
    filter: EventFilter,
    operation: ProcessEventOperation,
) -> Result<(), ProcessEventError> {
    let deletion = KEvent::new(ident, filter, EvFlags::EV_DELETE, FilterFlag::empty(), 0, 0);
    match queue.kevent(&[deletion], &mut [], Some(zero_timespec())) {
        Ok(_) | Err(Errno::ENOENT | Errno::ESRCH) => Ok(()),
        Err(error) => Err(kernel_error(operation, error)),
    }
}

fn descriptor_ident(descriptor: RawFd) -> Result<usize, ProcessEventError> {
    usize::try_from(descriptor).map_err(|_| ProcessEventError::Kernel {
        operation: ProcessEventOperation::RegisterWakeSource,
        source: io::Error::new(io::ErrorKind::InvalidInput, "negative wake descriptor"),
    })
}

fn deadline_timeout(deadline: Instant) -> Result<libc::timespec, ProcessEventError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let tv_sec = libc::time_t::try_from(remaining.as_secs())
        .map_err(|_| ProcessEventError::DeadlineOutOfRange)?;

    Ok(libc::timespec {
        tv_sec,
        tv_nsec: libc::c_long::from(remaining.subsec_nanos()),
    })
}

const fn zero_timespec() -> libc::timespec {
    libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    }
}

fn empty_event() -> KEvent {
    KEvent::new(
        0,
        EventFilter::EVFILT_READ,
        EvFlags::empty(),
        FilterFlag::empty(),
        0,
        0,
    )
}

fn event_error(data: libc::intptr_t) -> io::Error {
    i32::try_from(data).map_or_else(
        |_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "kqueue returned an invalid error code",
            )
        },
        io::Error::from_raw_os_error,
    )
}

fn invalid_kernel_event() -> ProcessEventError {
    ProcessEventError::Kernel {
        operation: ProcessEventOperation::Wait,
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            "kqueue returned an unknown event",
        ),
    }
}

fn kernel_error(operation: ProcessEventOperation, error: Errno) -> ProcessEventError {
    ProcessEventError::Kernel {
        operation,
        source: error.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io;
    use std::num::NonZeroU64;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use nix::sys::signal::{
        SaFlags, SigAction, SigHandler, SigSet, Signal, kill, raise, sigaction,
    };
    use nix::unistd::Pid;

    use super::super::{
        BackendEvent, ProcessEventError, ProcessEventOperation, ProcessEventOptions, WaiterOwner,
        WakeStatus, WatchToken, wake_channel,
    };
    use super::{
        EvFlags, EventFilter, FilterFlag, KEvent, KernelFact, Kqueue, ObservedSignal,
        PlatformBackend, ProcessWatchState, SignalAuthority, WatchedProcess,
        finish_failed_registration, observed_signals_in_set, owns_signal_authority,
        pending_observed_signals, register_filter, signal_ident, watch_generation,
    };
    use crate::process::ProcessIdentity;

    #[test]
    fn successful_registration_cleanup_preserves_identity_error() {
        let process = process(71, 100);
        let mut watches = pending_watch(process, 1);

        let result = finish_failed_registration(
            &mut watches,
            71,
            ProcessEventError::ProcessGone(process),
            Ok(()),
        );

        assert!(matches!(result, Err(ProcessEventError::ProcessGone(actual)) if actual == process));
        assert!(watches.is_empty());
    }

    #[test]
    fn failed_registration_cleanup_quarantines_the_knote() {
        let process = process(72, 101);
        let mut watches = pending_watch(process, 2);
        let cleanup = ProcessEventError::Kernel {
            operation: ProcessEventOperation::UnregisterProcess,
            source: io::Error::from_raw_os_error(libc::EBUSY),
        };

        let result = finish_failed_registration(
            &mut watches,
            72,
            ProcessEventError::ProcessGone(process),
            Err(cleanup),
        );

        assert!(matches!(
            result,
            Err(ProcessEventError::Kernel {
                operation: ProcessEventOperation::UnregisterProcess,
                source,
            }) if source.raw_os_error() == Some(libc::EBUSY)
        ));
        assert_eq!(
            watches.get(&72).map(|watch| watch.state),
            Some(ProcessWatchState::Quarantined)
        );
    }

    #[test]
    fn inherited_authority_never_owns_descendant_signal_state() {
        assert!(owns_signal_authority(41, 41, 41));
        assert!(!owns_signal_authority(42, 41, 41));
        assert!(!owns_signal_authority(41, 42, 41));
    }

    #[test]
    fn pending_signal_capture_preserves_observed_order() {
        // SAFETY: A zeroed signal set is immediately initialized with `sigemptyset` before use.
        let mut pending = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        // SAFETY: `pending` is writable storage for one signal set.
        assert_eq!(unsafe { libc::sigemptyset(&mut pending) }, 0);
        // SAFETY: `pending` is an initialized signal set and SIGTERM is valid.
        assert_eq!(unsafe { libc::sigaddset(&mut pending, libc::SIGTERM) }, 0);

        let observed = [ObservedSignal::Interrupt, ObservedSignal::Terminate];
        let captured = observed_signals_in_set(&observed, &pending)
            .expect("inspect the staged pending signal set");

        assert_eq!(captured, [ObservedSignal::Terminate]);
    }

    #[test]
    fn startup_pending_signal_is_preserved_exactly_once() {
        const CHILD_ENV: &str = "RIPHT_MACOS_PENDING_SIGNAL_PROOF";

        if std::env::var_os(CHILD_ENV).is_some() {
            prove_startup_pending_signal_is_preserved_exactly_once();
            return;
        }

        let executable = std::env::current_exe().expect("locate the private test executable");
        let mut child = Command::new(executable)
            .args([
                "--exact",
                "process::events::macos::tests::startup_pending_signal_is_preserved_exactly_once",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .stdin(Stdio::null())
            .spawn()
            .expect("start the isolated signal proof");
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(20))
            .expect("the child deadline must be representable");

        loop {
            if let Some(status) = child.try_wait().expect("poll the isolated signal proof") {
                assert!(status.success(), "isolated signal proof failed: {status}");
                return;
            }
            if Instant::now() >= deadline {
                child.kill().expect("stop the timed-out signal proof");
                let reap_deadline = Instant::now()
                    .checked_add(Duration::from_secs(1))
                    .expect("the child reap deadline must be representable");
                loop {
                    if child
                        .try_wait()
                        .expect("poll the killed signal proof")
                        .is_some()
                    {
                        panic!("isolated signal proof exceeded its deadline");
                    }
                    assert!(
                        Instant::now() < reap_deadline,
                        "killed signal proof was not reaped within one second"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }

            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn quarantined_completion_is_retired_without_an_exit_event() {
        let (_, receiver) = wake_channel().expect("create test wake channel");
        let options = ProcessEventOptions::default()
            .observe_interrupt(false)
            .observe_terminate(false);
        let mut backend = PlatformBackend::after_fork(receiver, options)
            .expect("create signal-free macOS backend");
        let process = process(73, 102);
        let mut watched = pending_watch(process, 3)
            .remove(&73)
            .expect("create represented process watch");
        watched.state = ProcessWatchState::Quarantined;
        let watch_token = watched.token.clone();
        backend.watched_by_pid.insert(73, watched);
        let event = KEvent::new(
            73,
            EventFilter::EVFILT_PROC,
            EvFlags::empty(),
            FilterFlag::NOTE_EXIT,
            0,
            watch_generation(&watch_token),
        );
        let (facts, error) = backend.decode_kernel_batch(&[event]);
        assert!(error.is_none());
        backend.pending_kernel_facts = facts;
        let events = backend
            .commit_kernel_facts()
            .expect("retire quarantined completion");

        assert!(events.is_empty());
        assert!(!backend.watched_by_pid.contains_key(&73));
    }

    #[test]
    fn quarantined_registration_retries_cleanup_and_rejects_its_stale_generation() {
        let (_, receiver) = wake_channel().expect("create test wake channel");
        let options = ProcessEventOptions::default()
            .observe_interrupt(false)
            .observe_terminate(false);
        let mut backend = PlatformBackend::after_fork(receiver, options)
            .expect("create signal-free macOS backend");
        let old_process = process(74, 103);
        let old_watch = pending_watch(old_process, 4)
            .remove(&74)
            .expect("create the old represented process watch");
        let old_token = old_watch.token.clone();
        backend.watched_by_pid.insert(74, old_watch);

        let failure = finish_failed_registration(
            &mut backend.watched_by_pid,
            74,
            ProcessEventError::ProcessGone(old_process),
            Err(unregister_error(libc::EBUSY)),
        );
        assert!(matches!(
            failure,
            Err(ProcessEventError::Kernel { source, .. })
                if source.raw_os_error() == Some(libc::EBUSY)
        ));
        assert_eq!(
            backend.watched_by_pid.get(&74).map(|watch| watch.state),
            Some(ProcessWatchState::Quarantined)
        );

        let retry = backend.finish_quarantined_cleanup(74, Err(unregister_error(libc::EBUSY)));
        assert!(retry.is_err());
        assert!(backend.watched_by_pid.contains_key(&74));
        backend
            .finish_quarantined_cleanup(74, Ok(()))
            .expect("retire the quarantined registration after cleanup succeeds");

        let new_process = process(74, 104);
        let mut new_watch = pending_watch(new_process, 5)
            .remove(&74)
            .expect("create the reused-PID process watch");
        new_watch.state = ProcessWatchState::Active;
        let new_token = new_watch.token.clone();
        backend.watched_by_pid.insert(74, new_watch);
        let stale_event = process_exit_event(74, &old_token);
        let (facts, error) = backend.decode_kernel_batch(&[stale_event]);
        assert!(error.is_none());
        backend.pending_kernel_facts = facts;
        let events = backend
            .commit_kernel_facts()
            .expect("reject the quarantined registration's stale generation");
        assert!(events.is_empty());
        assert_eq!(
            backend
                .watched_by_pid
                .get(&74)
                .map(|watch| watch.token.clone()),
            Some(new_token.clone())
        );

        let live_event = process_exit_event(74, &new_token);
        let (facts, error) = backend.decode_kernel_batch(&[live_event]);
        assert!(error.is_none());
        backend.pending_kernel_facts = facts;
        let events = backend
            .commit_kernel_facts()
            .expect("accept the reused PID's live generation");
        assert!(matches!(
            events.as_slice(),
            [BackendEvent::ProcessExited(token)] if token == &new_token
        ));
        assert!(!backend.watched_by_pid.contains_key(&74));
    }

    #[test]
    fn an_exit_is_reported_once_the_child_can_be_reaped() {
        let (_, receiver) = wake_channel().expect("create test wake channel");
        let options = ProcessEventOptions::default()
            .observe_interrupt(false)
            .observe_terminate(false);
        let mut backend = PlatformBackend::after_fork(receiver, options)
            .expect("create signal-free macOS backend");
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .expect("start a child");
        let pid = child.id();
        let mut watch = pending_watch(process(pid, 106), 7)
            .remove(&pid)
            .expect("create represented process watch");
        watch.state = ProcessWatchState::Active;
        let (facts, error) =
            backend.decode_kernel_batch(&[process_exit_event(pid as usize, &watch.token)]);
        assert!(error.is_none());
        backend.watched_by_pid.insert(pid, watch);
        backend.pending_kernel_facts = facts;

        let input = child.stdin.take();
        let ending = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(input);
        });
        let events = backend.commit_kernel_facts().expect("report the exit");
        let status = child.try_wait().expect("reap the child");
        ending.join().expect("end the child");
        child.wait().expect("reap the child");

        assert!(matches!(
            events.as_slice(),
            [BackendEvent::ProcessExited(_)]
        ));
        assert!(status.is_some(), "the child could not be reaped yet");
    }

    #[test]
    fn malformed_batch_defers_valid_facts_and_state_changes() {
        let (_, receiver) = wake_channel().expect("create test wake channel");
        let options = ProcessEventOptions::default()
            .observe_interrupt(false)
            .observe_terminate(false);
        let mut backend = PlatformBackend::after_fork(receiver, options)
            .expect("create signal-free macOS backend");
        let process = process(75, 105);
        let mut watch = pending_watch(process, 6)
            .remove(&75)
            .expect("create represented process watch");
        watch.state = ProcessWatchState::Active;
        let watch_token = watch.token.clone();
        backend.watched_by_pid.insert(75, watch);
        let closed_wake = KEvent::new(
            backend.wake_ident().expect("resolve the wake descriptor"),
            EventFilter::EVFILT_READ,
            EvFlags::EV_EOF,
            FilterFlag::empty(),
            0,
            0,
        );
        let malformed = KEvent::new(
            0,
            EventFilter::EVFILT_TIMER,
            EvFlags::empty(),
            FilterFlag::empty(),
            0,
            0,
        );

        let (facts, error) = backend.decode_kernel_batch(&[
            process_exit_event(75, &watch_token),
            closed_wake,
            malformed,
        ]);

        assert!(matches!(
            error,
            Some(ProcessEventError::Kernel {
                operation: ProcessEventOperation::Wait,
                source,
            }) if source.kind() == io::ErrorKind::InvalidData
        ));
        assert_eq!(
            backend
                .watched_by_pid
                .get(&75)
                .map(|watched| watched.token.clone()),
            Some(watch_token.clone())
        );
        assert!(backend.wake_registered);

        backend.pending_kernel_facts = facts;
        let events = backend
            .commit_kernel_facts()
            .expect("commit the retained kernel facts");

        assert!(matches!(
            events.as_slice(),
            [BackendEvent::ProcessExited(token), BackendEvent::WorkSourceClosed]
                if token == &watch_token
        ));
        assert!(!backend.watched_by_pid.contains_key(&75));
        assert!(!backend.wake_registered);
    }

    #[test]
    fn consumption_drains_only_the_snapshotted_bytes_and_reuses_the_event_buffer() {
        let (sender, receiver) = wake_channel().expect("create test wake channel");
        let options = ProcessEventOptions::default()
            .observe_interrupt(false)
            .observe_terminate(false);
        let mut backend = PlatformBackend::after_fork(receiver, options)
            .expect("create signal-free macOS backend");
        assert_eq!(
            sender.notify().expect("publish first wake"),
            WakeStatus::Signaled
        );

        let first = backend
            .wait_until(Some(deadline()))
            .expect("observe first wake");
        assert!(matches!(first.events.as_slice(), [BackendEvent::WorkReady]));
        let event_buffer = backend.kernel_events.as_ptr();
        let event_capacity = backend.kernel_events.capacity();

        backend
            .consume_work_notification_after_snapshot(|| {
                assert_eq!(
                    sender.notify().expect("publish wake after snapshot"),
                    WakeStatus::Signaled
                );
            })
            .expect("consume only the first wake");
        assert_eq!(
            backend
                .wake
                .pending_bytes()
                .expect("inspect remaining wake bytes"),
            1
        );

        let second = backend
            .wait_until(Some(deadline()))
            .expect("observe wake published after snapshot");
        assert!(matches!(
            second.events.as_slice(),
            [BackendEvent::WorkReady]
        ));
        assert_eq!(backend.kernel_events.as_ptr(), event_buffer);
        assert_eq!(backend.kernel_events.capacity(), event_capacity);
    }

    fn prove_startup_pending_signal_is_preserved_exactly_once() {
        arm_isolated_deadline();

        let original_mask = SigSet::thread_get_mask().expect("capture the original signal mask");
        let proof_action = SigAction::new(
            SigHandler::Handler(proof_signal_handler),
            SaFlags::empty(),
            SigSet::empty(),
        );
        // SAFETY: The proof handler has the required C ABI and returns without touching Rust state.
        let original_action = unsafe { sigaction(Signal::SIGTERM, &proof_action) }
            .expect("install the proof signal action");
        let selected = SigSet::from(Signal::SIGTERM);
        selected
            .thread_block()
            .expect("block the selected signal before publishing it");
        raise(Signal::SIGTERM).expect("publish the selected pending signal");
        assert_eq!(
            pending_observed_signals(&[ObservedSignal::Terminate])
                .expect("inspect the pending selected signal"),
            [ObservedSignal::Terminate]
        );

        let (sender, receiver) = wake_channel().expect("create the proof wake channel");
        let options = ProcessEventOptions::default().observe_interrupt(false);
        let mut backend = PlatformBackend::after_fork(receiver, options)
            .expect("create a waiter after the signal is already pending");

        let first = backend
            .wait_until(Some(deadline()))
            .expect("observe the staged startup signal");
        assert!(matches!(
            first.events.as_slice(),
            [BackendEvent::SignalObserved(ObservedSignal::Terminate)]
        ));

        let second = backend
            .wait_until(Some(
                Instant::now()
                    .checked_add(Duration::from_millis(50))
                    .expect("the duplicate-check deadline must be representable"),
            ))
            .expect("prove the staged signal is not repeated");
        assert!(matches!(
            second.events.as_slice(),
            [BackendEvent::DeadlineReached]
        ));

        kill(Pid::this(), Signal::SIGTERM)
            .expect("publish a process signal before waiter teardown");
        drop(backend);
        drop(sender);

        let restored_mask = SigSet::thread_get_mask().expect("inspect the restored signal mask");
        assert!(restored_mask.contains(Signal::SIGTERM));
        assert_eq!(
            selected
                .wait()
                .expect("consume the signal preserved across waiter teardown"),
            Signal::SIGTERM
        );
        assert!(
            pending_observed_signals(&[ObservedSignal::Terminate])
                .expect("inspect pending signals after waiter teardown")
                .is_empty()
        );

        raise(Signal::SIGTERM)
            .expect("publish a pending signal before unobserved startup teardown");
        let (startup_sender, startup_receiver) =
            wake_channel().expect("create startup wake channel");
        let startup_backend = PlatformBackend::after_fork(
            startup_receiver,
            ProcessEventOptions::default().observe_interrupt(false),
        )
        .expect("create a waiter without consuming its startup signal");
        drop(startup_backend);
        drop(startup_sender);
        assert_eq!(
            selected
                .wait()
                .expect("consume the unobserved startup signal preserved by teardown"),
            Signal::SIGTERM
        );

        let (fact_sender, fact_receiver) =
            wake_channel().expect("create retained-fact wake channel");
        let mut fact_backend = PlatformBackend::after_fork(
            fact_receiver,
            ProcessEventOptions::default().observe_interrupt(false),
        )
        .expect("create a waiter for a retained signal fact");
        fact_backend
            .pending_kernel_facts
            .push(KernelFact::SignalObserved(ObservedSignal::Terminate));
        drop(fact_backend);
        drop(fact_sender);
        assert_eq!(
            selected
                .wait()
                .expect("consume the retained signal fact preserved by teardown"),
            Signal::SIGTERM
        );

        let rollback_queue = Kqueue::new().expect("create the setup rollback kqueue");
        let mut rollback = SignalAuthority::begin(&[ObservedSignal::Terminate])
            .expect("claim authority for the rollback proof")
            .expect("create rollback signal authority");
        register_filter(
            &rollback_queue,
            KEvent::new(
                signal_ident(ObservedSignal::Terminate),
                EventFilter::EVFILT_SIGNAL,
                EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_CLEAR,
                FilterFlag::empty(),
                0,
                0,
            ),
            ProcessEventOperation::RegisterSignals,
        )
        .expect("register the rollback signal filter");
        let staged = pending_observed_signals(&[ObservedSignal::Terminate])
            .expect("stage the signal before injected setup failure");
        assert!(staged.is_empty());
        rollback.preserve_signals(&staged);
        rollback
            .install_ignored()
            .expect("reach the post-staging setup failure seam");
        kill(Pid::this(), Signal::SIGTERM)
            .expect("publish a process signal after the rollback snapshot");
        rollback.restore_before_queue_teardown(&rollback_queue, 1);
        drop(rollback);
        drop(rollback_queue);
        assert_eq!(
            pending_observed_signals(&[ObservedSignal::Terminate])
                .expect("inspect the restored pending signal"),
            [ObservedSignal::Terminate]
        );
        assert_eq!(
            selected
                .wait()
                .expect("consume the restored pending signal"),
            Signal::SIGTERM
        );
        assert!(
            pending_observed_signals(&[ObservedSignal::Terminate])
                .expect("prove the rollback restored one signal only")
                .is_empty()
        );

        // SAFETY: Reinstalling the proof action returns the action restored by waiter teardown.
        let restored_action = unsafe { sigaction(Signal::SIGTERM, &proof_action) }
            .expect("inspect the restored signal action");
        assert!(matches!(
            restored_action.handler(),
            SigHandler::Handler(handler) if std::ptr::fn_addr_eq(handler, proof_signal_handler as extern "C" fn(libc::c_int))
        ));

        // SAFETY: This restores the exact process action captured before the isolated proof.
        unsafe { sigaction(Signal::SIGTERM, &original_action) }
            .expect("restore the original signal action");
        original_mask
            .thread_set_mask()
            .expect("restore the original signal mask");

        // SAFETY: This cancels the isolated process deadline before the exact child test exits.
        unsafe { libc::alarm(0) };
    }

    fn arm_isolated_deadline() {
        let default_action = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        // SAFETY: SIGALRM is valid and the default action contains no user callback.
        unsafe { sigaction(Signal::SIGALRM, &default_action) }
            .expect("restore the isolated deadline signal action");
        SigSet::from(Signal::SIGALRM)
            .thread_unblock()
            .expect("unblock the isolated deadline signal");
        // SAFETY: The isolated child intentionally arms one process-local deadline.
        unsafe { libc::alarm(4) };
    }

    extern "C" fn proof_signal_handler(_: libc::c_int) {}

    fn process_exit_event(pid: usize, token: &WatchToken) -> KEvent {
        KEvent::new(
            pid,
            EventFilter::EVFILT_PROC,
            EvFlags::empty(),
            FilterFlag::NOTE_EXIT,
            0,
            watch_generation(token),
        )
    }

    fn unregister_error(code: libc::c_int) -> ProcessEventError {
        ProcessEventError::Kernel {
            operation: ProcessEventOperation::UnregisterProcess,
            source: io::Error::from_raw_os_error(code),
        }
    }

    fn pending_watch(process: ProcessIdentity, generation: u64) -> BTreeMap<u32, WatchedProcess> {
        let pid = process.pid().get();
        let mut watches = BTreeMap::new();
        watches.insert(
            pid,
            WatchedProcess {
                token: WatchToken {
                    owner: WaiterOwner::new(
                        ProcessIdentity::current().expect("current test identity"),
                    ),
                    generation: NonZeroU64::new(generation)
                        .expect("the watch generation must be nonzero"),
                },
                process,
                state: ProcessWatchState::Pending,
            },
        );
        watches
    }

    fn process(pid: u32, start_token: u64) -> ProcessIdentity {
        ProcessIdentity::from_start_token(pid, start_token)
            .expect("the test process identity must be valid")
    }

    fn deadline() -> Instant {
        Instant::now()
            .checked_add(Duration::from_secs(20))
            .expect("the test deadline must be representable")
    }
}
