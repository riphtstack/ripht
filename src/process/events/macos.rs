use std::collections::BTreeMap;
use std::io::{self, Read};
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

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

static SIGNAL_AUTHORITY_OWNER: AtomicU32 = AtomicU32::new(0);

pub(super) struct PlatformBackend {
    queue: Option<Kqueue>,
    wake: WakeReceiver,
    owner: ProcessIdentity,
    watched_by_pid: BTreeMap<u32, WatchedProcess>,
    observed_signals: Vec<ObservedSignal>,
    wake_registered: bool,
    work_source_closed_pending: bool,
    work_source_closed_reported: bool,
    _signal_authority: Option<SignalAuthority>,
}

#[derive(Clone, Copy)]
struct WatchedProcess {
    token: WatchToken,
    process: ProcessIdentity,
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
        if let Some(authority) = &mut signal_authority {
            authority.install_ignored()?;
            authority.activate()?;
        }

        Ok(Self {
            queue: Some(queue),
            wake,
            owner,
            watched_by_pid: BTreeMap::new(),
            observed_signals,
            wake_registered: true,
            work_source_closed_pending: false,
            work_source_closed_reported: false,
            _signal_authority: signal_authority,
        })
    }

    pub(super) fn watch(
        &mut self,
        token: WatchToken,
        process: ProcessIdentity,
    ) -> Result<(), ProcessEventError> {
        self.assert_owner()?;
        self.validate_initial_identity(process)?;

        let pid = process.pid().get();
        if let Some(watched) = self.watched_by_pid.get(&pid) {
            return Err(ProcessEventError::AlreadyWatched(watched.process));
        }

        let registration = KEvent::new(
            usize::try_from(pid).expect("a u32 process id must fit usize on macOS"),
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_ONESHOT,
            FilterFlag::NOTE_EXIT,
            0,
            watch_generation(token),
        );
        if let Err(error) = submit_filter(self.queue(), registration) {
            if error == Errno::ESRCH {
                return self.registration_race_error(process, error);
            }
            return Err(kernel_error(ProcessEventOperation::RegisterProcess, error));
        }

        let current = ProcessIdentity::read(pid)?;
        if current != Some(process) {
            let _ = delete_filter(
                self.queue(),
                usize::try_from(pid).expect("a u32 process id must fit usize on macOS"),
                EventFilter::EVFILT_PROC,
                ProcessEventOperation::UnregisterProcess,
            );
            return match current {
                Some(actual) => Err(ProcessEventError::StaleProcessIdentity {
                    expected: process,
                    actual: Some(actual),
                }),
                None => Err(ProcessEventError::ProcessGone(process)),
            };
        }

        self.watched_by_pid
            .insert(pid, WatchedProcess { token, process });
        Ok(())
    }

    pub(super) fn unwatch(
        &mut self,
        token: WatchToken,
        process: ProcessIdentity,
    ) -> Result<(), ProcessEventError> {
        self.assert_owner()?;
        let Some((&pid, watched)) = self
            .watched_by_pid
            .iter()
            .find(|(_, watched)| watched.token == token)
        else {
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
        self.assert_owner()?;

        loop {
            let force_poll = self.work_source_closed_pending;
            let timeout = if force_poll {
                Some(zero_timespec())
            } else {
                deadline.map(deadline_timeout).transpose()?
            };
            let capacity = 1 + self.observed_signals.len() + self.watched_by_pid.len();
            let mut kernel_events = vec![empty_event(); capacity.max(1)];

            let count = match self.queue().kevent(&[], &mut kernel_events, timeout) {
                Ok(count) => count,
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(kernel_error(ProcessEventOperation::Wait, error)),
            };

            let mut events = Vec::with_capacity(count + 2);
            for event in &kernel_events[..count] {
                self.decode_event(event, &mut events)?;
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
        self.assert_owner()?;
        let mut buffer = [0_u8; 4096];

        loop {
            let mut socket = self.wake.socket();
            match socket.read(&mut buffer) {
                Ok(0) => {
                    self.close_work_source()?;
                    if !self.work_source_closed_reported {
                        self.work_source_closed_pending = true;
                    }
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(source) => {
                    return Err(ProcessEventError::Kernel {
                        operation: ProcessEventOperation::ConsumeWake,
                        source,
                    });
                }
            }
        }
    }

    fn decode_event(
        &mut self,
        event: &KEvent,
        events: &mut Vec<BackendEvent>,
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
                    events.push(BackendEvent::WorkReady);
                }
                if flags.contains(EvFlags::EV_EOF) {
                    self.close_work_source()?;
                    if !self.work_source_closed_reported {
                        self.work_source_closed_reported = true;
                        self.work_source_closed_pending = false;
                        events.push(BackendEvent::WorkSourceClosed);
                    }
                }
            }
            EventFilter::EVFILT_SIGNAL => {
                if let Some(signal) = observed_signal(event.ident()) {
                    events.push(BackendEvent::SignalObserved(signal));
                }
            }
            EventFilter::EVFILT_PROC => {
                let pid = u32::try_from(event.ident()).map_err(|_| invalid_kernel_event())?;
                if let Some(watched) = self.watched_by_pid.get(&pid)
                    && event_generation(event) == watched.token.generation.get()
                {
                    let watched = self
                        .watched_by_pid
                        .remove(&pid)
                        .expect("the matching process watch must remain registered");
                    events.push(BackendEvent::ProcessExited(watched.token));
                }
            }
            _ => return Err(invalid_kernel_event()),
        }

        Ok(())
    }

    fn validate_initial_identity(&self, process: ProcessIdentity) -> Result<(), ProcessEventError> {
        match ProcessIdentity::read(process.pid().get())? {
            Some(current) if current == process => Ok(()),
            Some(current) => Err(ProcessEventError::StaleProcessIdentity {
                expected: process,
                actual: Some(current),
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
                actual: Some(actual),
            }),
            Some(_) => Err(kernel_error(
                ProcessEventOperation::RegisterProcess,
                registration_error,
            )),
        }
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

    fn assert_owner(&self) -> Result<(), ProcessEventError> {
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
            if let Some(authority) = &mut self._signal_authority {
                authority.block_for_teardown();
            }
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
            setup_previous_mask: Some(previous_mask),
        }))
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
        Ok(())
    }

    fn block_for_teardown(&mut self) {
        if self.setup_previous_mask.is_some() {
            return;
        }

        let mut signals = SigSet::empty();
        for signal in &self.signals {
            signals.add(*signal);
        }
        let mut previous_mask = SigSet::empty();
        if pthread_sigmask(
            SigmaskHow::SIG_BLOCK,
            Some(&signals),
            Some(&mut previous_mask),
        )
        .is_ok()
        {
            self.setup_previous_mask = Some(previous_mask);
        }
    }
}

impl Drop for SignalAuthority {
    fn drop(&mut self) {
        if SIGNAL_AUTHORITY_OWNER.load(Ordering::SeqCst) != self.owner_pid {
            return;
        }

        if let Some(previous_mask) = self.setup_previous_mask.take() {
            restore_claimed_signals(&self.claimed);
            release_signal_authority(self.owner_pid);
            let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&previous_mask), None);
            return;
        }

        let mut signals = SigSet::empty();
        for signal in &self.signals {
            signals.add(*signal);
        }
        let mut previous_mask = SigSet::empty();
        let blocked = pthread_sigmask(
            SigmaskHow::SIG_BLOCK,
            Some(&signals),
            Some(&mut previous_mask),
        )
        .is_ok();

        restore_claimed_signals(&self.claimed);
        release_signal_authority(self.owner_pid);

        if blocked {
            let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&previous_mask), None);
        }
    }
}

fn restore_claimed_signals(claimed: &[ClaimedSignal]) {
    for claimed in claimed.iter().rev() {
        // SAFETY: Each action came from a successful `sigaction` call for the same signal.
        let _ = unsafe { sigaction(claimed.signal, &claimed.previous) };
    }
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

fn watch_generation(token: WatchToken) -> libc::intptr_t {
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
