use std::collections::BTreeMap;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use nix::errno::Errno;
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::signal::{SigSet, SigmaskHow, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use super::{
    BackendBatch, BackendEvent, ObservedSignal, ProcessEventError, ProcessEventOperation,
    ProcessEventOptions, WakeReceiver, WatchToken,
};
use crate::process::ProcessIdentity;

static SIGNAL_AUTHORITY_OWNER: AtomicU32 = AtomicU32::new(0);

const PROCESS_READY: EpollFlags = EpollFlags::EPOLLIN.union(EpollFlags::EPOLLHUP);
const WAKE_READY: EpollFlags = EpollFlags::EPOLLIN
    .union(EpollFlags::EPOLLRDHUP)
    .union(EpollFlags::EPOLLHUP);

struct SignalClaim {
    owner: u32,
    previous_mask: SigSet,
}

impl SignalClaim {
    fn acquire(mask: &SigSet) -> Result<Self, ProcessEventError> {
        let owner = std::process::id();
        claim_signal_authority(owner)?;

        let previous_mask = match mask.thread_swap_mask(SigmaskHow::SIG_BLOCK) {
            Ok(mask) => mask,
            Err(error) => {
                release_signal_authority(owner);
                return Err(kernel_error(ProcessEventOperation::RegisterSignals, error));
            }
        };

        Ok(Self {
            owner,
            previous_mask,
        })
    }
}

impl Drop for SignalClaim {
    fn drop(&mut self) {
        if SIGNAL_AUTHORITY_OWNER.load(Ordering::Acquire) != self.owner {
            return;
        }

        let _ = self.previous_mask.thread_set_mask();
        release_signal_authority(self.owner);
    }
}

struct WatchedProcess {
    identity: ProcessIdentity,
    descriptor: OwnedFd,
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
        // The identity reads bracket pidfd_open so PID reuse cannot silently bind
        // this watch to a process instance other than the one requested.
        validate_process_identity(process)?;

        let raw_pid = i32::try_from(process.pid().get())
            .expect("a live Linux process identifier must fit pid_t");
        let pid = Pid::from_raw(raw_pid).expect("a process identity has a nonzero PID");
        let descriptor = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(descriptor) => descriptor,
            Err(error) if error == rustix::io::Errno::NOSYS => {
                return Err(ProcessEventError::ExactProcessWatchUnsupported);
            }
            Err(error) if error == rustix::io::Errno::SRCH => {
                return Err(ProcessEventError::ProcessGone(process));
            }
            Err(error) => {
                return Err(ProcessEventError::Kernel {
                    operation: ProcessEventOperation::RegisterProcess,
                    source: error.into(),
                });
            }
        };

        validate_process_identity(process)?;

        let raw_descriptor = descriptor.as_raw_fd();
        self.wait_set
            .add(
                descriptor.as_fd(),
                EpollEvent::new(PROCESS_READY, descriptor_data(raw_descriptor)),
            )
            .map_err(|error| kernel_error(ProcessEventOperation::RegisterProcess, error))?;

        self.watched_descriptors.insert(raw_descriptor, token);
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
                } else if let Some(token) = self.watched_descriptors.get(&descriptor).copied() {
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
                self.remove_exited_watch(token)?;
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
        let mut buffer = [0; 256];
        let mut socket = self.wake.socket();

        loop {
            match socket.read(&mut buffer) {
                Ok(0) => return Ok(()),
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

    fn observe_wake_event(
        &mut self,
        readiness: EpollFlags,
        batch: &mut BackendBatch,
    ) -> Result<(), ProcessEventError> {
        if readiness.contains(EpollFlags::EPOLLIN) && self.wake_has_data()? {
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

    fn wake_has_data(&self) -> Result<bool, ProcessEventError> {
        let mut byte = [MaybeUninit::uninit()];

        loop {
            match self
                .wake
                .socket()
                .recv_with_flags(&mut byte, libc::MSG_PEEK)
            {
                Ok(0) => return Ok(false),
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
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
        let mut interrupt = false;
        let mut terminate = false;

        loop {
            match signals.read_signal() {
                Ok(Some(info)) if info.ssi_signo == Signal::SIGINT as u32 => interrupt = true,
                Ok(Some(info)) if info.ssi_signo == Signal::SIGTERM as u32 => terminate = true,
                Ok(Some(info)) => return Err(unexpected_signal(info.ssi_signo)),
                Ok(None) => break,
                Err(Errno::EINTR) => {}
                Err(error) => return Err(kernel_error(ProcessEventOperation::Wait, error)),
            }
        }

        if interrupt {
            batch
                .events
                .push(BackendEvent::SignalObserved(ObservedSignal::Interrupt));
        }
        if terminate {
            batch
                .events
                .push(BackendEvent::SignalObserved(ObservedSignal::Terminate));
        }

        Ok(())
    }

    fn remove_exited_watch(&mut self, token: WatchToken) -> Result<(), ProcessEventError> {
        let watched = self
            .watches
            .get(&token)
            .expect("an epoll pidfd event must name a registered watch");
        self.wait_set
            .delete(watched.descriptor.as_fd())
            .map_err(|error| kernel_error(ProcessEventOperation::UnregisterProcess, error))?;

        let raw_descriptor = watched.descriptor.as_raw_fd();
        self.watches.remove(&token);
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
            actual: Some(current),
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
    use super::*;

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
                actual: Some(actual),
            }) if stale == expected && actual == replacement
        ));
    }
}
