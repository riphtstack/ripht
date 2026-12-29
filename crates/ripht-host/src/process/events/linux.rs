//! Linux backend for [`super::ProcessEventWait`] built on `epoll`, `signalfd`,
//! and `pidfd_open`.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use nix::errno::Errno;
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, sigaction};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use super::{
    BackendBatch, BackendEvent, ObservedSignal, ProcessEventError, ProcessEventOperation,
    ProcessEventOptions, WakeReceiver, WatchToken,
};
use crate::process::ProcessIdentity;

/// The waiter that owns signal delivery; mirrors the process's one signal disposition.
static SIGNAL_AUTHORITY_OWNER: AtomicU32 = AtomicU32::new(0);

const PROCESS_READY: EpollFlags = EpollFlags::EPOLLIN.union(EpollFlags::EPOLLHUP);
const WAKE_READY: EpollFlags = EpollFlags::EPOLLIN
    .union(EpollFlags::EPOLLRDHUP)
    .union(EpollFlags::EPOLLHUP);
const INTERRUPTED_READ_LIMIT: usize = 8;

#[derive(Clone, Copy)]
struct ClaimedSignal {
    signal: Signal,
    previous_action: SigAction,
}

struct SignalClaim {
    owner: u32,
    selected: SigSet,
    previously_blocked: SigSet,
    claimed: Vec<ClaimedSignal>,
}

impl SignalClaim {
    fn acquire(mask: &SigSet) -> Result<Self, ProcessEventError> {
        let owner = std::process::id();
        claim_signal_authority(owner)?;

        let previously_blocked = match mask.thread_swap_mask(SigmaskHow::SIG_BLOCK) {
            Ok(mask) => mask,
            Err(error) => {
                release_signal_authority(owner);
                return Err(kernel_error(ProcessEventOperation::RegisterSignals, error));
            }
        };

        // The live claim owns rollback before the first disposition changes, so every later
        // setup failure restores the actions already captured and the selected mask bits.
        let mut claim = Self {
            owner,
            selected: *mask,
            previously_blocked,
            claimed: Vec::new(),
        };
        let default_action = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        claim.claimed.reserve(mask.iter().count());

        for signal in mask {
            // SAFETY: The post-fork waiter is the exclusive owner of each selected disposition.
            // The exact action returned here remains owned by the claim until teardown restores it.
            let previous_action = unsafe { sigaction(signal, &default_action) }
                .map_err(|error| kernel_error(ProcessEventOperation::RegisterSignals, error))?;
            claim.claimed.push(ClaimedSignal {
                signal,
                previous_action,
            });
        }

        Ok(claim)
    }
}

impl Drop for SignalClaim {
    fn drop(&mut self) {
        let current = std::process::id();
        let authority_owner = SIGNAL_AUTHORITY_OWNER.load(Ordering::Acquire);
        if !may_restore_signal_state(self.owner, current, authority_owner) {
            return;
        }

        let _ = self.selected.thread_block();
        restore_claimed_signals(&self.claimed);
        release_signal_authority(self.owner);
        // Only selected signals belong to this lease. Unrelated mask changes made while it was
        // active remain exactly as the owner thread left them.
        let _ =
            selected_signals_to_unblock(&self.selected, &self.previously_blocked).thread_unblock();
    }
}

struct WatchedProcess {
    identity: ProcessIdentity,
    descriptor: OwnedFd,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ConsumedSignals {
    interrupt: bool,
    terminate: bool,
}

enum SignalRead {
    Observed(u32),
    Empty,
    Interrupted,
}

pub(super) struct PlatformBackend {
    wait_set: Epoll,
    wake: WakeReceiver,
    signals: Option<SignalFd>,
    signal_claim: Option<SignalClaim>,
    watches: BTreeMap<WatchToken, WatchedProcess>,
    watched_descriptors: BTreeMap<RawFd, WatchToken>,
    ready_events: Vec<EpollEvent>,
    wake_source_open: bool,
}

impl PlatformBackend {
    pub(super) fn after_fork(
        wake: WakeReceiver,
        options: ProcessEventOptions,
    ) -> Result<Self, ProcessEventError> {
        let signal_mask = selected_signal_mask(options);
        let signal_claim = signal_mask.as_ref().map(SignalClaim::acquire).transpose()?;
        let signals = signal_mask
            .as_ref()
            .map(|mask| {
                SignalFd::with_flags(mask, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)
                    .map_err(|error| kernel_error(ProcessEventOperation::RegisterSignals, error))
            })
            .transpose()?;

        let wait_set = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)
            .map_err(|error| kernel_error(ProcessEventOperation::CreateWaitSet, error))?;
        wait_set
            .add(
                wake.as_fd(),
                EpollEvent::new(WAKE_READY, descriptor_data(wake.as_fd().as_raw_fd())),
            )
            .map_err(|error| kernel_error(ProcessEventOperation::RegisterWakeSource, error))?;

        if let Some(signals) = signals.as_ref() {
            wait_set
                .add(
                    signals.as_fd(),
                    EpollEvent::new(EpollFlags::EPOLLIN, descriptor_data(signals.as_raw_fd())),
                )
                .map_err(|error| kernel_error(ProcessEventOperation::RegisterSignals, error))?;
        }

        Ok(Self {
            wait_set,
            wake,
            signals,
            signal_claim,
            watches: BTreeMap::new(),
            watched_descriptors: BTreeMap::new(),
            ready_events: vec![EpollEvent::empty(); 2],
            wake_source_open: true,
        })
    }

    pub(super) fn watch(
        &mut self,
        token: WatchToken,
        process: ProcessIdentity,
    ) -> Result<(), ProcessEventError> {
        // The identity reads bracket pidfd_open so every PID reuse distinguishable by the
        // platform start token is rejected. Once acquired, the pidfd pins the exact kernel
        // process object represented by that descriptor; Linux start tokens retain clock-tick
        // granularity during the association step.
        validate_process_identity(process)?;

        let raw_pid = i32::try_from(process.pid().get())
            .expect("a live Linux process identifier must fit pid_t");
        let pid = Pid::from_raw(raw_pid).expect("a process identity has a nonzero PID");
        let descriptor = pidfd_open(pid, PidfdFlags::empty())
            .map_err(|error| classify_pidfd_open_error(process, error))?;

        validate_process_identity(process)?;

        let raw_descriptor = descriptor.as_raw_fd();
        self.wait_set
            .add(
                descriptor.as_fd(),
                EpollEvent::new(PROCESS_READY, descriptor_data(raw_descriptor)),
            )
            .map_err(|error| kernel_error(ProcessEventOperation::RegisterProcess, error))?;

        self.watched_descriptors
            .insert(raw_descriptor, token.clone());
        self.watches.insert(
            token,
            WatchedProcess {
                identity: process,
                descriptor,
            },
        );

        Ok(())
    }

    pub(super) fn unwatch(
        &mut self,
        token: WatchToken,
        process: ProcessIdentity,
    ) -> Result<(), ProcessEventError> {
        let Some(watched) = self.watches.get(&token) else {
            return Err(ProcessEventError::StaleWatchToken);
        };
        if watched.identity != process {
            return Err(ProcessEventError::StaleWatchToken);
        }

        self.wait_set
            .delete(watched.descriptor.as_fd())
            .map_err(|error| kernel_error(ProcessEventOperation::UnregisterProcess, error))?;

        let raw_descriptor = watched.descriptor.as_raw_fd();
        self.watches.remove(&token);
        self.watched_descriptors.remove(&raw_descriptor);

        Ok(())
    }

    pub(super) fn wait_until(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<BackendBatch, ProcessEventError> {
        loop {
            let source_count = self.watches.len()
                + usize::from(self.wake_source_open)
                + usize::from(self.signals.is_some());
            self.ready_events
                .resize(source_count.max(1), EpollEvent::empty());

            let timeout = deadline_timeout(deadline);
            let ready_count = match self.wait_set.wait(&mut self.ready_events, timeout) {
                Ok(count) => count,
                Err(Errno::EINTR) => continue,
                Err(error) => {
                    return Err(kernel_error(ProcessEventOperation::Wait, error));
                }
            };

            if ready_count == 0 {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Ok(BackendBatch {
                        events: vec![BackendEvent::DeadlineReached],
                    });
                }

                continue;
            }

            let mut batch = BackendBatch::default();
            let mut exited = Vec::new();
            let wake_descriptor = self.wake.as_fd().as_raw_fd();
            let signal_descriptor = self.signals.as_ref().map(AsRawFd::as_raw_fd);

            for index in 0..ready_count {
                let event = self.ready_events[index];
                let descriptor = raw_descriptor(event.data())?;

                if descriptor == wake_descriptor {
                    self.observe_wake_event(event.events(), &mut batch)?;
                } else if Some(descriptor) == signal_descriptor {
                    self.consume_signals(&mut batch)?;
                } else if let Some(token) = self.watched_descriptors.get(&descriptor).cloned() {
                    if event.events().intersects(PROCESS_READY) {
                        exited.push(token);
                    } else {
                        return Err(unexpected_ready_state("pidfd", event.events()));
                    }
                } else {
                    return Err(unexpected_descriptor(descriptor));
                }
            }

            exited.sort_unstable();
            exited.dedup();
            for token in exited {
                self.remove_exited_watch(&token)?;
                batch.events.push(BackendEvent::ProcessExited(token));
            }

            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                batch.events.push(BackendEvent::DeadlineReached);
            }
            if !batch.events.is_empty() {
                return Ok(batch);
            }
        }
    }

    pub(super) fn consume_work_notification(&mut self) -> Result<(), ProcessEventError> {
        let mut remaining =
            self.wake
                .pending_bytes()
                .map_err(|source| ProcessEventError::Kernel {
                    operation: ProcessEventOperation::ConsumeWake,
                    source,
                })?;
        let mut buffer = [0; 4096];
        let mut socket = self.wake.socket();
        let mut interrupted = 0_usize;

        while remaining > 0 {
            let requested = remaining.min(buffer.len());
            match socket.read(&mut buffer[..requested]) {
                Ok(0) => return Ok(()),
                Ok(consumed) => remaining -= consumed,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    interrupted += 1;
                    if interrupted >= INTERRUPTED_READ_LIMIT {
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

    fn observe_wake_event(
        &mut self,
        readiness: EpollFlags,
        batch: &mut BackendBatch,
    ) -> Result<(), ProcessEventError> {
        if readiness.contains(EpollFlags::EPOLLIN) && self.has_pending_wake()? {
            batch.events.push(BackendEvent::WorkReady);
        }

        if readiness.intersects(EpollFlags::EPOLLRDHUP | EpollFlags::EPOLLHUP) {
            if self.wake_source_open {
                self.wait_set.delete(self.wake.as_fd()).map_err(|error| {
                    kernel_error(ProcessEventOperation::UnregisterWakeSource, error)
                })?;
                self.wake_source_open = false;
                batch.events.push(BackendEvent::WorkSourceClosed);
            }
        } else if !readiness.contains(EpollFlags::EPOLLIN) {
            return Err(unexpected_ready_state("wake socket", readiness));
        }

        Ok(())
    }

    fn has_pending_wake(&self) -> Result<bool, ProcessEventError> {
        let mut byte = [MaybeUninit::uninit()];
        let mut interrupted = 0_usize;

        loop {
            match self
                .wake
                .socket()
                .recv_with_flags(&mut byte, libc::MSG_PEEK)
            {
                Ok(0) => return Ok(false),
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    interrupted += 1;
                    if interrupted >= INTERRUPTED_READ_LIMIT {
                        return Err(ProcessEventError::Kernel {
                            operation: ProcessEventOperation::Wait,
                            source: error,
                        });
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(source) => {
                    return Err(ProcessEventError::Kernel {
                        operation: ProcessEventOperation::Wait,
                        source,
                    });
                }
            }
        }
    }

    fn consume_signals(&self, batch: &mut BackendBatch) -> Result<(), ProcessEventError> {
        let signals = self
            .signals
            .as_ref()
            .expect("a registered signal descriptor must still be owned");
        let selected = self
            .signal_claim
            .as_ref()
            .expect("a signal descriptor must retain its signal claim")
            .selected;
        let consumed = consume_selected_signals(
            selected,
            || match signals.read_signal() {
                Ok(Some(info)) => Ok(SignalRead::Observed(info.ssi_signo)),
                Ok(None) => Ok(SignalRead::Empty),
                Err(Errno::EINTR) => Ok(SignalRead::Interrupted),
                Err(error) => Err(kernel_error(ProcessEventOperation::Wait, error)),
            },
            |mask| {
                signals
                    .set_mask(mask)
                    .map_err(|error| kernel_error(ProcessEventOperation::Wait, error))
            },
        )?;

        if consumed.interrupt {
            batch
                .events
                .push(BackendEvent::SignalObserved(ObservedSignal::Interrupt));
        }
        if consumed.terminate {
            batch
                .events
                .push(BackendEvent::SignalObserved(ObservedSignal::Terminate));
        }

        Ok(())
    }

    fn remove_exited_watch(&mut self, token: &WatchToken) -> Result<(), ProcessEventError> {
        let watched = self
            .watches
            .get(token)
            .expect("an epoll pidfd event must name a registered watch");
        self.wait_set
            .delete(watched.descriptor.as_fd())
            .map_err(|error| kernel_error(ProcessEventOperation::UnregisterProcess, error))?;

        let raw_descriptor = watched.descriptor.as_raw_fd();
        self.watches.remove(token);
        self.watched_descriptors.remove(&raw_descriptor);

        Ok(())
    }
}

impl Drop for PlatformBackend {
    fn drop(&mut self) {
        self.signals.take();
        self.signal_claim.take();
    }
}

fn selected_signal_mask(options: ProcessEventOptions) -> Option<SigSet> {
    let mut mask = SigSet::empty();
    let mut selected = false;

    if options.observes(ObservedSignal::Interrupt) {
        mask.add(Signal::SIGINT);
        selected = true;
    }
    if options.observes(ObservedSignal::Terminate) {
        mask.add(Signal::SIGTERM);
        selected = true;
    }

    selected.then_some(mask)
}

fn claim_signal_authority(owner: u32) -> Result<(), ProcessEventError> {
    loop {
        let observed = SIGNAL_AUTHORITY_OWNER.load(Ordering::Acquire);
        if observed == owner {
            return Err(ProcessEventError::SignalAuthorityInUse);
        }

        // A different PID is a claim copied from the parent at fork, not an
        // authority held in this process.
        if SIGNAL_AUTHORITY_OWNER
            .compare_exchange(observed, owner, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Ok(());
        }
    }
}

fn release_signal_authority(owner: u32) {
    let _ = SIGNAL_AUTHORITY_OWNER.compare_exchange(owner, 0, Ordering::AcqRel, Ordering::Acquire);
}

fn may_restore_signal_state(owner: u32, current: u32, authority_owner: u32) -> bool {
    current == owner && authority_owner == owner
}

fn selected_signals_to_unblock(selected: &SigSet, previously_blocked: &SigSet) -> SigSet {
    selected
        .iter()
        .filter(|signal| !previously_blocked.contains(*signal))
        .collect()
}

fn exclude_observed_signal(remaining: &mut SigSet, signal: Signal) {
    remaining.remove(signal);
}

fn consume_selected_signals(
    selected: SigSet,
    mut read: impl FnMut() -> Result<SignalRead, ProcessEventError>,
    mut set_mask: impl FnMut(&SigSet) -> Result<(), ProcessEventError>,
) -> Result<ConsumedSignals, ProcessEventError> {
    let mut consumed = ConsumedSignals::default();
    let mut remaining = selected;
    let mut interrupted = 0_usize;
    let result = loop {
        match read() {
            Ok(SignalRead::Observed(signal)) if signal == Signal::SIGINT as u32 => {
                consumed.interrupt = true;
                exclude_observed_signal(&mut remaining, Signal::SIGINT);
            }
            Ok(SignalRead::Observed(signal)) if signal == Signal::SIGTERM as u32 => {
                consumed.terminate = true;
                exclude_observed_signal(&mut remaining, Signal::SIGTERM);
            }
            Ok(SignalRead::Observed(signal)) => break Err(unexpected_signal(signal)),
            Ok(SignalRead::Empty) => break Ok(consumed),
            Ok(SignalRead::Interrupted) => {
                interrupted += 1;
                if interrupted >= INTERRUPTED_READ_LIMIT {
                    if consumed.interrupt || consumed.terminate {
                        break Ok(consumed);
                    }
                    break Err(kernel_error(ProcessEventOperation::Wait, Errno::EINTR));
                }
                continue;
            }
            Err(error) => break Err(error),
        }

        if remaining.iter().next().is_none() {
            break Ok(consumed);
        }

        // Standard signals coalesce, but a newly arriving lower-numbered signal can refill
        // immediately after its record is read. Narrowing the descriptor to signals not yet
        // observed prevents that refill from starving another selected signal in this turn.
        if let Err(error) = set_mask(&remaining) {
            break Err(error);
        }
    };

    finish_with_restore(result, || set_mask(&selected))
}

fn restore_claimed_signals(claimed: &[ClaimedSignal]) {
    for claimed in claimed.iter().rev() {
        // SAFETY: Each action came from a successful sigaction call for this exact signal.
        let _ = unsafe { sigaction(claimed.signal, &claimed.previous_action) };
    }
}

fn finish_with_restore<T, E>(
    primary: Result<T, E>,
    restore: impl FnOnce() -> Result<(), E>,
) -> Result<T, E> {
    let restored = restore();
    match primary {
        Err(error) => Err(error),
        Ok(value) => restored.map(|()| value),
    }
}

fn classify_pidfd_open_error(
    process: ProcessIdentity,
    error: rustix::io::Errno,
) -> ProcessEventError {
    match error {
        rustix::io::Errno::NOSYS | rustix::io::Errno::NODEV => {
            ProcessEventError::ExactProcessWatchUnsupported
        }
        rustix::io::Errno::SRCH => ProcessEventError::ProcessGone(process),
        error => ProcessEventError::Kernel {
            operation: ProcessEventOperation::RegisterProcess,
            source: error.into(),
        },
    }
}

fn validate_process_identity(process: ProcessIdentity) -> Result<(), ProcessEventError> {
    classify_process_identity(process, ProcessIdentity::read(process.pid().get())?)
}

fn classify_process_identity(
    process: ProcessIdentity,
    actual: Option<ProcessIdentity>,
) -> Result<(), ProcessEventError> {
    match actual {
        None => Err(ProcessEventError::ProcessGone(process)),
        Some(current) if current != process => Err(ProcessEventError::StaleProcessIdentity {
            expected: process,
            actual: current,
        }),
        Some(_) => Ok(()),
    }
}

fn deadline_timeout(deadline: Option<Instant>) -> EpollTimeout {
    let Some(deadline) = deadline else {
        return EpollTimeout::NONE;
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return EpollTimeout::ZERO;
    }

    let milliseconds = remaining.as_nanos().div_ceil(1_000_000);
    let milliseconds = milliseconds.min(i32::MAX as u128);
    EpollTimeout::try_from(milliseconds).expect("the epoll timeout was clamped to its range")
}

fn descriptor_data(descriptor: RawFd) -> u64 {
    u64::try_from(descriptor).expect("an owned file descriptor must be nonnegative")
}

fn raw_descriptor(data: u64) -> Result<RawFd, ProcessEventError> {
    i32::try_from(data).map_err(|_| unexpected_descriptor_data(data))
}

fn kernel_error(operation: ProcessEventOperation, error: Errno) -> ProcessEventError {
    ProcessEventError::Kernel {
        operation,
        source: error.into(),
    }
}

fn unexpected_descriptor(descriptor: RawFd) -> ProcessEventError {
    ProcessEventError::Kernel {
        operation: ProcessEventOperation::Wait,
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            format!("epoll returned unknown descriptor {descriptor}"),
        ),
    }
}

fn unexpected_descriptor_data(data: u64) -> ProcessEventError {
    ProcessEventError::Kernel {
        operation: ProcessEventOperation::Wait,
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            format!("epoll returned invalid descriptor data {data}"),
        ),
    }
}

fn unexpected_ready_state(source: &str, readiness: EpollFlags) -> ProcessEventError {
    ProcessEventError::Kernel {
        operation: ProcessEventOperation::Wait,
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{source} returned unexpected epoll readiness {readiness:?}"),
        ),
    }
}

fn unexpected_signal(signal: u32) -> ProcessEventError {
    ProcessEventError::Kernel {
        operation: ProcessEventOperation::Wait,
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            format!("signalfd returned unregistered signal {signal}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::process::Command;

    use super::*;

    const SIGNAL_CLAIM_PROBE: &str = "RIPHT_PROCESS_EVENTS_SIGNAL_CLAIM_PROBE";

    #[test]
    fn signal_claim_restores_ignored_disposition_and_unrelated_mask() {
        if std::env::var_os(SIGNAL_CLAIM_PROBE).is_some() {
            run_signal_claim_probe();
            return;
        }

        let current_executable = std::env::current_exe().expect("locate unit-test executable");
        let mut child = Command::new(current_executable)
            .args([
                "--exact",
                "process::events::linux::tests::signal_claim_restores_ignored_disposition_and_unrelated_mask",
                "--test-threads=1",
            ])
            .env(SIGNAL_CLAIM_PROBE, "1")
            .spawn()
            .expect("launch isolated signal-claim probe");
        let deadline = Instant::now()
            .checked_add(std::time::Duration::from_secs(20))
            .expect("represent signal-claim probe deadline");
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll signal-claim probe") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let cleanup_deadline = Instant::now()
                    .checked_add(std::time::Duration::from_secs(1))
                    .expect("represent signal-claim cleanup deadline");
                loop {
                    if child
                        .try_wait()
                        .expect("poll timed-out signal-claim probe")
                        .is_some()
                    {
                        panic!("isolated signal-claim probe exceeded its deadline");
                    }
                    assert!(
                        Instant::now() < cleanup_deadline,
                        "timed-out signal-claim probe could not be reaped"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };

        assert!(status.success(), "isolated signal-claim probe failed");
    }

    fn run_signal_claim_probe() {
        let original_mask = SigSet::thread_get_mask().expect("read original signal mask");
        let selected = SigSet::from(Signal::SIGINT);
        let unrelated = SigSet::from(Signal::SIGUSR1);
        selected
            .thread_unblock()
            .expect("start with interrupt unblocked");
        unrelated
            .thread_unblock()
            .expect("start with unrelated signal unblocked");

        let ignored = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
        // SAFETY: This isolated process installs no callable handler, retains the returned action,
        // and restores it before the probe exits.
        let original_action = unsafe { sigaction(Signal::SIGINT, &ignored) }
            .expect("install ignored interrupt disposition");

        let claim = SignalClaim::acquire(&selected).expect("claim ignored interrupt");
        let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        // SAFETY: Installing the same default action lets the probe inspect the action owned by the
        // claim without introducing a callable handler.
        let claimed_action = unsafe { sigaction(Signal::SIGINT, &default) }
            .expect("inspect claimed interrupt disposition");
        assert!(matches!(claimed_action.handler(), SigHandler::SigDfl));

        let signals =
            SignalFd::with_flags(&selected, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)
                .expect("create ignored-disposition signal descriptor");
        // `raise` targets this exact blocked test thread. A process-directed kill could instead
        // select an unblocked libtest harness thread, which would test the harness rather than the
        // post-fork waiter contract.
        nix::sys::signal::raise(Signal::SIGINT)
            .expect("queue selected interrupt for signal descriptor");
        let deadline = Instant::now()
            .checked_add(std::time::Duration::from_secs(20))
            .expect("represent ignored-disposition observation deadline");
        loop {
            match signals.read_signal() {
                Ok(Some(info)) => {
                    assert_eq!(info.ssi_signo, Signal::SIGINT as u32);
                    break;
                }
                Ok(None) | Err(Errno::EINTR) if Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(None) | Err(Errno::EINTR) => {
                    panic!("ignored selected interrupt was not observable before its deadline");
                }
                Err(error) => panic!("could not read ignored selected interrupt: {error}"),
            }
        }
        drop(signals);

        unrelated
            .thread_block()
            .expect("change unrelated signal mask during claim");
        drop(claim);

        // SAFETY: Reinstalling the ignored action returns the disposition restored by the claim.
        let restored_action = unsafe { sigaction(Signal::SIGINT, &ignored) }
            .expect("inspect restored interrupt disposition");
        assert!(matches!(restored_action.handler(), SigHandler::SigIgn));

        let restored_mask = SigSet::thread_get_mask().expect("read restored signal mask");
        assert!(!restored_mask.contains(Signal::SIGINT));
        assert!(restored_mask.contains(Signal::SIGUSR1));

        // SAFETY: The exact action saved before the probe is restored to its original signal.
        unsafe { sigaction(Signal::SIGINT, &original_action) }
            .expect("restore original interrupt disposition");
        original_mask
            .thread_set_mask()
            .expect("restore original signal mask");
    }

    #[test]
    fn signal_restoration_requires_the_creating_process_and_live_claim() {
        assert!(may_restore_signal_state(41, 41, 41));
        assert!(!may_restore_signal_state(41, 42, 41));
        assert!(!may_restore_signal_state(41, 41, 42));
    }

    #[test]
    fn signal_restoration_unblocks_only_selected_signals_that_started_unblocked() {
        let selected = Signal::SIGINT | Signal::SIGTERM;
        let previously_blocked = Signal::SIGTERM | Signal::SIGUSR1;

        let to_unblock = selected_signals_to_unblock(&selected, &previously_blocked);

        assert!(to_unblock.contains(Signal::SIGINT));
        assert!(!to_unblock.contains(Signal::SIGTERM));
        assert!(!to_unblock.contains(Signal::SIGUSR1));
    }

    #[test]
    fn signal_mask_restoration_runs_after_failure_and_preserves_the_primary_error() {
        let mut restored = false;

        let result = finish_with_restore::<(), _>(Err("read"), || {
            restored = true;
            Err("restore")
        });

        assert!(restored);
        assert_eq!(result, Err("read"));
    }

    #[test]
    fn continuous_refill_cannot_starve_an_unobserved_signal() {
        struct RefillingSignals {
            mask: SigSet,
            terminate_pending: bool,
            reads: usize,
            masks: Vec<SigSet>,
        }

        let selected = Signal::SIGINT | Signal::SIGTERM;
        let source = RefCell::new(RefillingSignals {
            mask: selected,
            terminate_pending: true,
            reads: 0,
            masks: Vec::new(),
        });
        let consumed = consume_selected_signals(
            selected,
            || {
                let mut source = source.borrow_mut();
                source.reads += 1;
                if source.mask.contains(Signal::SIGINT) {
                    return Ok(SignalRead::Observed(Signal::SIGINT as u32));
                }
                if source.mask.contains(Signal::SIGTERM) && source.terminate_pending {
                    source.terminate_pending = false;
                    return Ok(SignalRead::Observed(Signal::SIGTERM as u32));
                }
                Ok(SignalRead::Empty)
            },
            |mask| {
                let mut source = source.borrow_mut();
                source.mask = *mask;
                source.masks.push(*mask);
                Ok(())
            },
        )
        .expect("consume both selected signals");
        let source = source.into_inner();

        assert_eq!(
            consumed,
            ConsumedSignals {
                interrupt: true,
                terminate: true,
            }
        );
        assert_eq!(source.reads, 2);
        assert_eq!(source.masks.len(), 2);
        assert!(!source.masks[0].contains(Signal::SIGINT));
        assert!(source.masks[0].contains(Signal::SIGTERM));
        assert_eq!(source.masks[1], selected);
    }

    #[test]
    fn pidfd_open_error_classifies_unavailable_kernel_facilities() {
        let process = ProcessIdentity::current().expect("read current process identity");

        assert!(matches!(
            classify_pidfd_open_error(process, rustix::io::Errno::NOSYS),
            ProcessEventError::ExactProcessWatchUnsupported
        ));
        assert!(matches!(
            classify_pidfd_open_error(process, rustix::io::Errno::NODEV),
            ProcessEventError::ExactProcessWatchUnsupported
        ));
        assert!(matches!(
            classify_pidfd_open_error(process, rustix::io::Errno::SRCH),
            ProcessEventError::ProcessGone(actual) if actual == process
        ));
        assert!(matches!(
            classify_pidfd_open_error(process, rustix::io::Errno::INVAL),
            ProcessEventError::Kernel {
                operation: ProcessEventOperation::RegisterProcess,
                ..
            }
        ));
    }

    #[test]
    fn identity_classification_distinguishes_disappearance_from_replacement() {
        let expected = ProcessIdentity::current().expect("read current process identity");
        let replacement = ProcessIdentity::from_start_token(
            expected.pid().get(),
            expected.start_token().wrapping_add(1),
        )
        .expect("construct replacement identity");

        assert!(matches!(
            classify_process_identity(expected, None),
            Err(ProcessEventError::ProcessGone(process)) if process == expected
        ));
        assert!(matches!(
            classify_process_identity(expected, Some(replacement)),
            Err(ProcessEventError::StaleProcessIdentity {
                expected: stale,
                actual,
            }) if stale == expected && actual == replacement
        ));
    }
}
