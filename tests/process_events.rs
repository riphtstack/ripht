#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native {
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::{Duration, Instant};

    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    use ripht_host::process::ProcessIdentity;
    use ripht_host::process::events::{
        ObservedSignal, ProcessEvent, ProcessEventError, ProcessEventOptions, ProcessEventWait,
        WakeSender, WakeStatus, WorkToken, wake_channel,
    };

    const CASE_TIMEOUT: Duration = Duration::from_secs(4);
    const IDLE_CASE_TIMEOUT: Duration = Duration::from_secs(8);
    const WAIT_TIMEOUT: Duration = Duration::from_secs(2);
    const CONTROL_READY: u8 = b'R';
    const CONTROL_GO: u8 = b'G';
    const CONTROL_CONSUMED: u8 = b'C';
    const CONTROL_DROPPED: u8 = b'D';
    const CONTROL_BLOCKING: u8 = b'B';
    const DESCRIPTOR_REPETITIONS: usize = 8;
    const IDLE_SAMPLE_COUNT: usize = 5;
    const IDLE_SAMPLE_WALL: Duration = Duration::from_secs(1);
    const IDLE_CPU_LIMIT: Duration = Duration::from_millis(20);
    const NOTIFY_SATURATION_LIMIT: usize = 262_144;

    type CaseResult<T = ()> = Result<T, String>;
    type ManualCase = (&'static str, fn() -> CaseResult);

    static RESTORED_SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--exit-target")) {
            return exit_target();
        }

        let cases: [ManualCase; 21] = [
            ("wake consume handshake", wake_consume_handshake),
            ("closed receiver notification", closed_receiver_notification),
            ("final sender closure", final_sender_closure),
            ("final cloned sender closure", final_cloned_sender_closure),
            (
                "data and final sender closure",
                data_and_final_sender_closure,
            ),
            ("foreign work token", foreign_work_token),
            ("absent deadline wake", absent_deadline_wake),
            ("durable work drain race", durable_work_drain_race),
            ("signals and restoration", signals_and_restoration),
            ("repeated signal coalescing", repeated_signal_coalescing),
            (
                "unrelated signal interruption",
                unrelated_signal_interruption,
            ),
            ("mixed canonical order", mixed_canonical_order),
            ("mixed work and process exit", mixed_work_and_process_exit),
            ("normal exit observation", normal_exit_observation),
            ("signaled exit observation", signaled_exit_observation),
            ("launched child signal reset", launched_child_signal_reset),
            ("watch lifecycle errors", watch_lifecycle_errors),
            ("wrong process rejection", wrong_process_rejection),
            ("deadline behavior", deadline_behavior),
            ("idle CPU budget", idle_cpu_budget),
            ("descriptor stability", descriptor_stability),
        ];

        for (name, case) in cases {
            case().map_err(|error| io::Error::other(format!("{name}: {error}")))?;
            eprintln!("process_events: {name} passed");
        }

        eprintln!("process_events: {} manual cases passed", cases.len());
        Ok(())
    }

    fn disabled_signals() -> ProcessEventOptions {
        ProcessEventOptions::default()
            .with_interrupt(false)
            .with_terminate(false)
    }

    fn wake_consume_handshake() -> CaseResult {
        let mut case = spawn_observer(
            "wake-consume",
            disabled_signals(),
            |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                expect_control(&mut control, CONTROL_GO)?;
                let first = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let first_token = only_work_token(first.as_slice())?;

                match waiter.wait_until(Some(Instant::now())) {
                    Err(ProcessEventError::WorkNotificationPending(token))
                        if token == first_token => {}
                    other => return Err(format!("pending work token was not enforced: {other:?}")),
                }

                waiter
                    .consume_work_notification(first_token)
                    .map_err(text)?;
                send_control(&mut control, CONTROL_CONSUMED)?;

                let second = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let second_token = only_work_token(second.as_slice())?;
                ensure(
                    second_token != first_token,
                    "work token generation was reused",
                )?;
                waiter.consume_work_notification(second_token).map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        let mut saturated = false;
        for _ in 0..NOTIFY_SATURATION_LIMIT {
            if case.notify()? == WakeStatus::AlreadyPending {
                saturated = true;
                break;
            }
        }
        ensure(saturated, "wake transport did not reach bounded saturation")?;
        case.send_control(CONTROL_GO)?;
        case.expect_control(CONTROL_CONSUMED)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "second notification was already pending",
        )?;
        case.finish(CASE_TIMEOUT)
    }

    fn closed_receiver_notification() -> CaseResult {
        let (sender, receiver) = wake_channel().map_err(text)?;
        drop(receiver);
        match sender.notify() {
            Err(ProcessEventError::WakeReceiverClosed) => Ok(()),
            other => Err(format!("closed receiver notification returned {other:?}")),
        }
    }

    fn final_sender_closure() -> CaseResult {
        let mut case = spawn_observer(
            "sender-closure",
            disabled_signals(),
            |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                let batch = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                ensure(
                    batch.as_slice() == [ProcessEvent::WorkSourceClosed],
                    format!("unexpected closure batch: {:?}", batch.as_slice()),
                )
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        case.close_sender();
        case.finish(CASE_TIMEOUT)
    }

    fn final_cloned_sender_closure() -> CaseResult {
        let mut case = spawn_observer(
            "cloned-sender-closure",
            disabled_signals(),
            |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                let open = waiter
                    .wait_until(Some(deadline_after(Duration::from_millis(80))?))
                    .map_err(text)?;
                ensure(
                    open.as_slice() == [ProcessEvent::DeadlineReached],
                    format!("a retained sender clone did not keep the source open: {open:?}"),
                )?;
                send_control(&mut control, CONTROL_CONSUMED)?;

                let closed = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                ensure(
                    closed.as_slice() == [ProcessEvent::WorkSourceClosed],
                    format!("final sender clone closure returned {closed:?}"),
                )
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        let clone = case.clone_sender()?;
        case.close_sender();
        case.expect_control(CONTROL_CONSUMED)?;
        drop(clone);
        case.finish(CASE_TIMEOUT)
    }

    fn data_and_final_sender_closure() -> CaseResult {
        let mut case =
            spawn_observer("data-eof", disabled_signals(), |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                expect_control(&mut control, CONTROL_GO)?;

                let batch = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let token = match batch.as_slice() {
                    [
                        ProcessEvent::WorkReady(token),
                        ProcessEvent::WorkSourceClosed,
                    ] => *token,
                    events => return Err(format!("data and EOF were not coalesced: {events:?}")),
                };
                waiter.consume_work_notification(token).map_err(text)?;

                let deadline = waiter.wait_until(Some(Instant::now())).map_err(text)?;
                ensure(
                    deadline.as_slice() == [ProcessEvent::DeadlineReached],
                    format!(
                        "work closure repeated after consumption: {:?}",
                        deadline.as_slice()
                    ),
                )
            })?;

        case.expect_control(CONTROL_READY)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "data notification was already pending",
        )?;
        case.close_sender();
        case.send_control(CONTROL_GO)?;
        case.finish(CASE_TIMEOUT)
    }

    fn foreign_work_token() -> CaseResult {
        let (second_sender, second_receiver) = wake_channel().map_err(text)?;
        let mut case = spawn_observer(
            "foreign-work-token",
            disabled_signals(),
            move |mut first_waiter, mut control| {
                let mut second_waiter =
                    ProcessEventWait::after_fork(second_receiver, disabled_signals())
                        .map_err(text)?;
                send_control(&mut control, CONTROL_READY)?;

                let first = first_waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let first_token = only_work_token(first.as_slice())?;
                let second = second_waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let second_token = only_work_token(second.as_slice())?;

                ensure(
                    matches!(
                        second_waiter.consume_work_notification(first_token),
                        Err(ProcessEventError::ForeignWorkToken)
                    ),
                    "first waiter's token was accepted by the second waiter",
                )?;
                ensure(
                    matches!(
                        first_waiter.consume_work_notification(second_token),
                        Err(ProcessEventError::ForeignWorkToken)
                    ),
                    "second waiter's token was accepted by the first waiter",
                )?;
                first_waiter
                    .consume_work_notification(first_token)
                    .map_err(text)?;
                second_waiter
                    .consume_work_notification(second_token)
                    .map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "first waiter notification was already pending",
        )?;
        ensure(
            second_sender.notify().map_err(text)? == WakeStatus::Signaled,
            "second waiter notification was already pending",
        )?;
        case.finish(CASE_TIMEOUT)
    }

    fn absent_deadline_wake() -> CaseResult {
        let mut case = spawn_observer(
            "absent-deadline",
            disabled_signals(),
            |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                let batch = waiter.wait_until(None).map_err(text)?;
                let token = only_work_token(batch.as_slice())?;
                waiter.consume_work_notification(token).map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "absent-deadline notification was already pending",
        )?;
        case.finish(CASE_TIMEOUT)
    }

    fn durable_work_drain_race() -> CaseResult {
        let (mut publisher, mut durable_source) = UnixStream::pair().map_err(text)?;
        durable_source.set_nonblocking(true).map_err(text)?;
        let mut case = spawn_observer(
            "durable-drain-race",
            disabled_signals(),
            move |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                let first = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let first_token = only_work_token(first.as_slice())?;
                waiter
                    .consume_work_notification(first_token)
                    .map_err(text)?;
                send_control(&mut control, CONTROL_CONSUMED)?;
                expect_control(&mut control, CONTROL_GO)?;

                let mut durable = Vec::new();
                loop {
                    let mut buffer = [0_u8; 16];
                    match durable_source.read(&mut buffer) {
                        Ok(0) => return Err("durable work source closed".to_string()),
                        Ok(count) => durable.extend_from_slice(&buffer[..count]),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error.to_string()),
                    }
                }
                ensure(
                    durable == b"AB",
                    format!("durable drain returned {durable:?}"),
                )?;

                let raced = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let raced_token = only_work_token(raced.as_slice())?;
                waiter.consume_work_notification(raced_token).map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        publisher.write_all(b"A").map_err(text)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "first durable notification was already pending",
        )?;
        case.expect_control(CONTROL_CONSUMED)?;
        publisher.write_all(b"B").map_err(text)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "raced durable notification was already pending",
        )?;
        case.send_control(CONTROL_GO)?;
        case.finish(CASE_TIMEOUT)
    }

    fn signals_and_restoration() -> CaseResult {
        let signal_pipe = SignalPipe::new().map_err(text)?;
        RESTORED_SIGNAL_FD.store(signal_pipe.write.as_raw_fd(), Ordering::Release);
        let mut dispositions = SignalDispositionGuard::install().map_err(text)?;

        let mut case = spawn_observer(
            "signal-restoration",
            ProcessEventOptions::default(),
            move |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;

                let mut interrupt = false;
                let mut terminate = false;
                let deadline = deadline_after(WAIT_TIMEOUT)?;
                while !(interrupt && terminate) {
                    for event in waiter.wait_until(Some(deadline)).map_err(text)?.as_slice() {
                        match event {
                            ProcessEvent::SignalObserved(ObservedSignal::Interrupt) => {
                                interrupt = true
                            }
                            ProcessEvent::SignalObserved(ObservedSignal::Terminate) => {
                                terminate = true
                            }
                            ProcessEvent::DeadlineReached => {
                                return Err("signal observation reached its deadline".to_string());
                            }
                            other => return Err(format!("unexpected signal event: {other:?}")),
                        }
                    }
                }

                drop(waiter);
                send_control(&mut control, CONTROL_DROPPED)?;
                let restored = signal_pipe.read_two(deadline_after(WAIT_TIMEOUT)?)?;
                ensure(
                    restored.contains(&(libc::SIGINT as u8))
                        && restored.contains(&(libc::SIGTERM as u8)),
                    format!("restored handlers did not receive both signals: {restored:?}"),
                )
            },
        )?;

        dispositions.restore().map_err(text)?;
        RESTORED_SIGNAL_FD.store(-1, Ordering::Release);

        case.expect_control(CONTROL_READY)?;
        case.signal(libc::SIGINT)?;
        case.signal(libc::SIGTERM)?;
        case.expect_control(CONTROL_DROPPED)?;
        case.signal(libc::SIGINT)?;
        case.signal(libc::SIGTERM)?;
        case.finish(CASE_TIMEOUT)
    }

    fn repeated_signal_coalescing() -> CaseResult {
        let mut case = spawn_observer(
            "signal-coalescing",
            ProcessEventOptions::default(),
            |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                expect_control(&mut control, CONTROL_GO)?;

                let batch = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                ensure(
                    batch.as_slice() == [ProcessEvent::SignalObserved(ObservedSignal::Interrupt)],
                    format!("repeated signal batch was not coalesced: {batch:?}"),
                )?;
                let next = waiter.wait_until(Some(Instant::now())).map_err(text)?;
                ensure(
                    next.as_slice() == [ProcessEvent::DeadlineReached],
                    format!("coalesced signal repeated on the next turn: {next:?}"),
                )
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        for _ in 0..8 {
            case.signal(libc::SIGINT)?;
        }
        case.send_control(CONTROL_GO)?;
        case.finish(CASE_TIMEOUT)
    }

    fn unrelated_signal_interruption() -> CaseResult {
        let signal_pipe = SignalPipe::new().map_err(text)?;
        RESTORED_SIGNAL_FD.store(signal_pipe.write.as_raw_fd(), Ordering::Release);
        let mut disposition = UserSignalDispositionGuard::install().map_err(text)?;

        let mut case = spawn_observer(
            "unrelated-signal-eintr",
            disabled_signals(),
            move |mut waiter, mut control| {
                let started = Instant::now();
                let deadline = started
                    .checked_add(Duration::from_millis(600))
                    .ok_or_else(|| "EINTR deadline overflowed".to_string())?;
                send_control(&mut control, CONTROL_BLOCKING)?;
                let batch = waiter.wait_until(Some(deadline)).map_err(text)?;
                let elapsed = started.elapsed();

                ensure(
                    batch.as_slice() == [ProcessEvent::DeadlineReached],
                    format!("unrelated signal changed the deadline batch: {batch:?}"),
                )?;
                ensure(
                    elapsed >= Duration::from_millis(540),
                    format!("interrupted deadline returned early after {elapsed:?}"),
                )?;
                ensure(
                    elapsed <= Duration::from_millis(800),
                    format!("interruption extended the absolute deadline to {elapsed:?}"),
                )?;
                let observed = signal_pipe.read_one(deadline_after(Duration::from_millis(100))?)?;
                ensure(
                    observed == libc::SIGUSR1 as u8,
                    format!("unrelated handler recorded signal {observed}"),
                )
            },
        )?;

        disposition.restore().map_err(text)?;
        RESTORED_SIGNAL_FD.store(-1, Ordering::Release);

        case.expect_control(CONTROL_BLOCKING)?;
        std::thread::sleep(Duration::from_millis(300));
        case.signal(libc::SIGUSR1)?;
        case.finish(CASE_TIMEOUT)
    }

    fn mixed_canonical_order() -> CaseResult {
        let mut case = spawn_observer(
            "mixed-order",
            ProcessEventOptions::default(),
            |mut waiter, mut control| {
                send_control(&mut control, CONTROL_READY)?;
                expect_control(&mut control, CONTROL_GO)?;

                let batch = waiter.wait_until(Some(Instant::now())).map_err(text)?;
                let token = match batch.as_slice() {
                    [
                        ProcessEvent::WorkReady(token),
                        ProcessEvent::SignalObserved(ObservedSignal::Interrupt),
                        ProcessEvent::SignalObserved(ObservedSignal::Terminate),
                        ProcessEvent::DeadlineReached,
                    ] => *token,
                    events => return Err(format!("mixed batch was not canonical: {events:?}")),
                };
                waiter.consume_work_notification(token).map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "mixed notification was already pending",
        )?;
        case.signal(libc::SIGTERM)?;
        case.signal(libc::SIGINT)?;
        case.send_control(CONTROL_GO)?;
        case.finish(CASE_TIMEOUT)
    }

    fn mixed_work_and_process_exit() -> CaseResult {
        let mut case = spawn_observer(
            "mixed-work-process-exit",
            disabled_signals(),
            |mut waiter, mut control| {
                let mut child = TargetChild::spawn()?;
                let identity = child.identity()?;
                let watch = waiter.watch(identity).map_err(text)?;
                child.release()?;
                wait_without_reaping(child.pid())?;
                send_control(&mut control, CONTROL_READY)?;
                expect_control(&mut control, CONTROL_GO)?;

                let batch = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let work = match batch.as_slice() {
                    [
                        ProcessEvent::WorkReady(work),
                        ProcessEvent::ProcessExited {
                            watch: actual,
                            process,
                        },
                    ] if *actual == watch && *process == identity => *work,
                    events => return Err(format!("mixed work/exit batch was {events:?}")),
                };
                waiter.consume_work_notification(work).map_err(text)?;
                ensure(
                    child.wait(deadline_after(WAIT_TIMEOUT)?)?.success(),
                    "mixed-batch child did not exit successfully",
                )
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        ensure(
            case.notify()? == WakeStatus::Signaled,
            "mixed work/exit notification was already pending",
        )?;
        case.send_control(CONTROL_GO)?;
        case.finish(CASE_TIMEOUT)
    }

    fn normal_exit_observation() -> CaseResult {
        exit_observation(None)
    }

    fn signaled_exit_observation() -> CaseResult {
        exit_observation(Some(libc::SIGKILL))
    }

    fn launched_child_signal_reset() -> CaseResult {
        let case = spawn_observer(
            "launched-child-signal-reset",
            ProcessEventOptions::default(),
            |mut waiter, _control| {
                let mut child = TargetChild::spawn_resetting_signals()?;
                let identity = child.identity()?;
                let watch = waiter.watch(identity).map_err(text)?;
                child.signal(libc::SIGTERM)?;

                let deadline = deadline_after(WAIT_TIMEOUT)?;
                match waiter.wait_until(Some(deadline)).map_err(text)?.as_slice() {
                    [
                        ProcessEvent::ProcessExited {
                            watch: actual,
                            process,
                        },
                    ] if *actual == watch && *process == identity => {}
                    events => return Err(format!("reset child exit batch was {events:?}")),
                }
                let status = child.wait(deadline_after(WAIT_TIMEOUT)?)?;
                ensure(
                    status.signal() == Some(libc::SIGTERM),
                    format!("reset child did not honor SIGTERM: {status}"),
                )
            },
        )?;

        case.finish(CASE_TIMEOUT)
    }

    fn exit_observation(signal: Option<i32>) -> CaseResult {
        let mode = if signal.is_some() {
            "signaled-exit"
        } else {
            "normal-exit"
        };
        let case = spawn_observer(mode, disabled_signals(), move |mut waiter, _control| {
            let mut child = TargetChild::spawn()?;
            let identity = child.identity()?;
            let token = waiter.watch(identity).map_err(text)?;

            if let Some(signal) = signal {
                child.signal(signal)?;
            } else {
                child.release()?;
            }

            let deadline = deadline_after(WAIT_TIMEOUT)?;
            let mut observed = false;
            while !observed {
                for event in waiter.wait_until(Some(deadline)).map_err(text)?.as_slice() {
                    match event {
                        ProcessEvent::ProcessExited { watch, process }
                            if *watch == token && *process == identity =>
                        {
                            observed = true;
                        }
                        ProcessEvent::DeadlineReached => {
                            return Err("process exit observation reached its deadline".to_string());
                        }
                        other => return Err(format!("unexpected process event: {other:?}")),
                    }
                }
            }

            let status = child.wait(deadline_after(WAIT_TIMEOUT)?)?;
            match signal {
                None => ensure(
                    status.success(),
                    format!("normal child status was {status}"),
                ),
                Some(expected) => ensure(
                    status.signal() == Some(expected),
                    format!("signaled child status was {status}"),
                ),
            }
        })?;

        case.finish(CASE_TIMEOUT)
    }

    fn watch_lifecycle_errors() -> CaseResult {
        let case = spawn_observer(
            "watch-errors",
            disabled_signals(),
            |mut waiter, _control| {
                let mut child = TargetChild::spawn()?;
                let identity = child.identity()?;
                let stale_start = identity.start_token().wrapping_add(1);
                let stale = ProcessIdentity::from_start_token(identity.pid().get(), stale_start)
                    .map_err(text)?;

                match waiter.watch(stale) {
                    Err(ProcessEventError::StaleProcessIdentity {
                        expected,
                        actual: Some(actual),
                    }) if expected == stale && actual == identity => {}
                    other => return Err(format!("stale identity was not rejected: {other:?}")),
                }

                let first = waiter.watch(identity).map_err(text)?;
                match waiter.watch(identity) {
                    Err(ProcessEventError::AlreadyWatched(actual)) if actual == identity => {}
                    other => return Err(format!("duplicate watch was not rejected: {other:?}")),
                }

                waiter.unwatch(first).map_err(text)?;
                match waiter.unwatch(first) {
                    Err(ProcessEventError::StaleWatchToken) => {}
                    other => return Err(format!("removed watch token was not stale: {other:?}")),
                }

                let second = waiter.watch(identity).map_err(text)?;
                ensure(first != second, "watch token generation was reused")?;
                child.release()?;

                let deadline = deadline_after(WAIT_TIMEOUT)?;
                match waiter.wait_until(Some(deadline)).map_err(text)?.as_slice() {
                    [ProcessEvent::ProcessExited { watch, process }]
                        if *watch == second && *process == identity => {}
                    [ProcessEvent::DeadlineReached] => {
                        return Err("replacement watch reached its deadline".to_string());
                    }
                    events => {
                        return Err(format!("unexpected replacement watch batch: {events:?}"));
                    }
                }

                match waiter.unwatch(second) {
                    Err(ProcessEventError::StaleWatchToken) => {}
                    other => return Err(format!("completed watch token was not stale: {other:?}")),
                }
                ensure(
                    child.wait(deadline_after(WAIT_TIMEOUT)?)?.success(),
                    "watch target did not exit successfully",
                )
            },
        )?;

        case.finish(CASE_TIMEOUT)
    }

    fn wrong_process_rejection() -> CaseResult {
        let case = spawn_observer(
            "wrong-process",
            disabled_signals(),
            |mut waiter, _control| {
                // SAFETY: This fixture is single-threaded. The grandchild's first operation exercises
                // the inherited waiter's process guard, and both branches use only their own copy.
                let pid = unsafe { libc::fork() };
                if pid < 0 {
                    return Err(io::Error::last_os_error().to_string());
                }
                if pid == 0 {
                    let rejected = matches!(
                        waiter.wait_until(Some(Instant::now())),
                        Err(ProcessEventError::WrongProcess { owner, current })
                            if owner.pid() != current
                    );
                    // SAFETY: The checker must not run inherited Rust destructors or resume the matrix.
                    unsafe { libc::_exit(i32::from(!rejected)) }
                }

                ForkChild::new(pid).wait_success(CASE_TIMEOUT)
            },
        )?;

        case.finish(CASE_TIMEOUT)
    }

    fn deadline_behavior() -> CaseResult {
        let case = spawn_observer("deadlines", disabled_signals(), |mut waiter, _control| {
            let expired = waiter.wait_until(Some(Instant::now())).map_err(text)?;
            ensure(
                expired.as_slice() == [ProcessEvent::DeadlineReached],
                format!("expired deadline batch was {:?}", expired.as_slice()),
            )?;

            let started = Instant::now();
            let future = waiter
                .wait_until(Some(deadline_after(Duration::from_millis(80))?))
                .map_err(text)?;
            ensure(
                future.as_slice() == [ProcessEvent::DeadlineReached],
                format!("future deadline batch was {:?}", future.as_slice()),
            )?;
            ensure(
                started.elapsed() >= Duration::from_millis(60),
                "future deadline returned substantially early",
            )
        })?;

        case.finish(CASE_TIMEOUT)
    }

    fn idle_cpu_budget() -> CaseResult {
        let case = spawn_observer("idle-cpu", disabled_signals(), |mut waiter, _control| {
            for sample in 0..IDLE_SAMPLE_COUNT {
                let cpu_started = process_cpu_time()?;
                let batch = waiter
                    .wait_until(Some(deadline_after(IDLE_SAMPLE_WALL)?))
                    .map_err(text)?;
                let cpu = process_cpu_time()?.saturating_sub(cpu_started);
                ensure(
                    batch.as_slice() == [ProcessEvent::DeadlineReached],
                    format!("idle sample {sample} returned {:?}", batch.as_slice()),
                )?;
                ensure(
                    cpu < IDLE_CPU_LIMIT,
                    format!("idle sample {sample} used {cpu:?} of CPU"),
                )?;
            }
            Ok(())
        })?;

        case.finish(IDLE_CASE_TIMEOUT)
    }

    fn descriptor_stability() -> CaseResult {
        let baseline = open_descriptor_count();
        for _ in 0..DESCRIPTOR_REPETITIONS {
            let case = spawn_observer(
                "descriptor-drop",
                disabled_signals(),
                |_waiter, _control| Ok(()),
            )?;
            case.finish(CASE_TIMEOUT)?;
        }
        let final_count = open_descriptor_count();

        ensure(
            final_count == baseline,
            format!("descriptor count changed from {baseline} to {final_count}"),
        )
    }

    fn spawn_observer<F>(
        mode: &'static str,
        options: ProcessEventOptions,
        child_case: F,
    ) -> CaseResult<ObserverCase>
    where
        F: FnOnce(ProcessEventWait, UnixStream) -> CaseResult,
    {
        let (sender, receiver) = wake_channel().map_err(text)?;
        let (parent_control, child_control) = UnixStream::pair().map_err(text)?;
        parent_control
            .set_read_timeout(Some(CASE_TIMEOUT))
            .map_err(text)?;
        parent_control
            .set_write_timeout(Some(CASE_TIMEOUT))
            .map_err(text)?;
        child_control
            .set_read_timeout(Some(CASE_TIMEOUT))
            .map_err(text)?;
        child_control
            .set_write_timeout(Some(CASE_TIMEOUT))
            .map_err(text)?;

        // SAFETY: The harness is a single-threaded executable. The child immediately claims its
        // inherited receiver before any allocation, I/O, thread creation, or publication.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        if pid == 0 {
            let waiter = ProcessEventWait::after_fork(receiver, options);
            drop(sender);
            drop(parent_control);
            let result = match waiter {
                Ok(waiter) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    child_case(waiter, child_control)
                }))
                .map_err(panic_text)
                .and_then(|result| result),
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = &result {
                eprintln!("process_events child {mode}: {error}");
            }
            // SAFETY: The child must not run inherited Rust destructors or resume the parent matrix.
            unsafe { libc::_exit(i32::from(result.is_err())) }
        }

        drop(receiver);
        drop(child_control);
        drop(child_case);
        Ok(ObserverCase {
            sender: Some(sender),
            control: parent_control,
            child: ForkChild::new(pid),
        })
    }

    struct ObserverCase {
        sender: Option<WakeSender>,
        control: UnixStream,
        child: ForkChild,
    }

    impl ObserverCase {
        fn clone_sender(&self) -> CaseResult<WakeSender> {
            self.sender
                .as_ref()
                .ok_or_else(|| "wake sender is closed".to_string())?
                .try_clone()
                .map_err(text)
        }

        fn notify(&self) -> CaseResult<WakeStatus> {
            self.sender
                .as_ref()
                .ok_or_else(|| "wake sender is closed".to_string())?
                .notify()
                .map_err(text)
        }

        fn close_sender(&mut self) {
            self.sender.take();
        }

        fn signal(&self, signal: i32) -> CaseResult {
            signal_pid(self.child.pid, signal)
        }

        fn send_control(&mut self, byte: u8) -> CaseResult {
            send_control(&mut self.control, byte)
        }

        fn expect_control(&mut self, byte: u8) -> CaseResult {
            expect_control(&mut self.control, byte)
        }

        fn finish(self, timeout: Duration) -> CaseResult {
            self.child.wait_success(timeout)
        }
    }

    struct ForkChild {
        pid: libc::pid_t,
        reaped: bool,
    }

    impl ForkChild {
        fn new(pid: libc::pid_t) -> Self {
            Self { pid, reaped: false }
        }

        fn wait_success(mut self, timeout: Duration) -> CaseResult {
            let deadline = deadline_after(timeout)?;
            let status = loop {
                let mut status = 0;
                // SAFETY: `pid` is the exact positive PID returned to this process by `fork`.
                let waited = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
                if waited == self.pid {
                    self.reaped = true;
                    break status;
                }
                if waited < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error.to_string());
                    }
                }
                if Instant::now() >= deadline {
                    return Err(format!("child PID {} exceeded {timeout:?}", self.pid));
                }
                std::thread::sleep(Duration::from_millis(5));
            };

            ensure(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                format_child_status(self.pid, status),
            )
        }
    }

    impl Drop for ForkChild {
        fn drop(&mut self) {
            if self.reaped {
                return;
            }

            // SAFETY: Both operations target only the exact PID returned by this guard's fork.
            unsafe {
                libc::kill(self.pid, libc::SIGKILL);
                loop {
                    if libc::waitpid(self.pid, std::ptr::null_mut(), 0) >= 0
                        || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                    {
                        break;
                    }
                }
            }
            self.reaped = true;
        }
    }

    struct TargetChild {
        child: Child,
        stdin: Option<ChildStdin>,
    }

    impl TargetChild {
        fn spawn() -> CaseResult<Self> {
            Self::spawn_with_reset(false)
        }

        fn spawn_resetting_signals() -> CaseResult<Self> {
            Self::spawn_with_reset(true)
        }

        fn spawn_with_reset(reset_signals: bool) -> CaseResult<Self> {
            let mut command = Command::new(std::env::current_exe().map_err(text)?);
            command
                .arg("--exit-target")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if reset_signals {
                // SAFETY: The observer is single-threaded. The callback uses only async-signal-safe
                // libc operations to reset state inherited from the live process-event waiter.
                unsafe {
                    command.pre_exec(reset_inherited_shutdown_signals);
                }
            }
            let child = command.spawn().map_err(text)?;
            let mut this = Self { child, stdin: None };
            this.stdin = this.child.stdin.take();
            ensure(this.stdin.is_some(), "exit target stdin was not captured")?;
            Ok(this)
        }

        fn pid(&self) -> libc::pid_t {
            self.child.id() as libc::pid_t
        }

        fn identity(&self) -> CaseResult<ProcessIdentity> {
            ProcessIdentity::read(self.child.id())
                .map_err(text)?
                .ok_or_else(|| "exit target was not live".to_string())
        }

        fn release(&mut self) -> CaseResult {
            let mut stdin = self
                .stdin
                .take()
                .ok_or_else(|| "exit target was already released".to_string())?;
            stdin.write_all(&[1]).map_err(text)
        }

        fn signal(&mut self, signal: i32) -> CaseResult {
            signal_pid(self.child.id() as libc::pid_t, signal)
        }

        fn wait(&mut self, deadline: Instant) -> CaseResult<ExitStatus> {
            loop {
                if let Some(status) = self.child.try_wait().map_err(text)? {
                    return Ok(status);
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "exit target PID {} exceeded its deadline",
                        self.child.id()
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for TargetChild {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    struct SignalPipe {
        read: OwnedFd,
        write: OwnedFd,
    }

    impl SignalPipe {
        fn new() -> io::Result<Self> {
            let mut descriptors = [-1; 2];
            // SAFETY: `pipe` initializes both array entries on success; ownership is transferred
            // exactly once into `OwnedFd` below.
            if unsafe { libc::pipe(descriptors.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }

            // SAFETY: Both descriptors are newly returned, valid, and uniquely owned here.
            Ok(unsafe {
                Self {
                    read: OwnedFd::from_raw_fd(descriptors[0]),
                    write: OwnedFd::from_raw_fd(descriptors[1]),
                }
            })
        }

        fn read_two(&self, deadline: Instant) -> CaseResult<Vec<u8>> {
            self.read_count(2, deadline)
        }

        fn read_one(&self, deadline: Instant) -> CaseResult<u8> {
            self.read_count(1, deadline).map(|observed| observed[0])
        }

        fn read_count(&self, count: usize, deadline: Instant) -> CaseResult<Vec<u8>> {
            let mut observed = Vec::with_capacity(count);
            while observed.len() < count {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("signal handler pipe reached its deadline".to_string());
                }
                let timeout = i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX);
                let mut poll = libc::pollfd {
                    fd: self.read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `poll` borrows one valid descriptor for the bounded call.
                let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
                if ready < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error.to_string());
                }
                if ready == 0 {
                    return Err("signal handler pipe reached its deadline".to_string());
                }

                let mut byte = 0_u8;
                // SAFETY: The buffer is one writable byte and the descriptor is readable.
                let read = unsafe {
                    libc::read(
                        self.read.as_raw_fd(),
                        std::ptr::from_mut(&mut byte).cast(),
                        1,
                    )
                };
                if read == 1 {
                    observed.push(byte);
                } else if read < 0
                    && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                {
                    return Err(io::Error::last_os_error().to_string());
                }
            }
            Ok(observed)
        }
    }

    struct SignalDispositionGuard {
        interrupt: SigAction,
        terminate: SigAction,
        active: bool,
    }

    impl SignalDispositionGuard {
        fn install() -> Result<Self, nix::errno::Errno> {
            let action = SigAction::new(
                SigHandler::Handler(restored_signal_handler),
                SaFlags::SA_RESTART,
                SigSet::empty(),
            );
            // SAFETY: The handler performs only an async-signal-safe `write` to a preopened pipe.
            let interrupt = unsafe { sigaction(Signal::SIGINT, &action) }?;
            // SAFETY: The handler and pipe contract is identical for SIGTERM.
            let terminate = match unsafe { sigaction(Signal::SIGTERM, &action) } {
                Ok(previous) => previous,
                Err(error) => {
                    // SAFETY: This restores the exact action replaced above.
                    let _ = unsafe { sigaction(Signal::SIGINT, &interrupt) };
                    return Err(error);
                }
            };

            Ok(Self {
                interrupt,
                terminate,
                active: true,
            })
        }

        fn restore(&mut self) -> Result<(), nix::errno::Errno> {
            if !self.active {
                return Ok(());
            }
            // SAFETY: These are the exact actions returned by the successful installs.
            unsafe {
                sigaction(Signal::SIGINT, &self.interrupt)?;
                sigaction(Signal::SIGTERM, &self.terminate)?;
            }
            self.active = false;
            Ok(())
        }
    }

    impl Drop for SignalDispositionGuard {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }

    struct UserSignalDispositionGuard {
        previous: SigAction,
        active: bool,
    }

    impl UserSignalDispositionGuard {
        fn install() -> Result<Self, nix::errno::Errno> {
            let action = SigAction::new(
                SigHandler::Handler(restored_signal_handler),
                SaFlags::empty(),
                SigSet::empty(),
            );
            // SAFETY: The handler performs only an async-signal-safe `write` to a preopened pipe.
            let previous = unsafe { sigaction(Signal::SIGUSR1, &action) }?;
            Ok(Self {
                previous,
                active: true,
            })
        }

        fn restore(&mut self) -> Result<(), nix::errno::Errno> {
            if self.active {
                // SAFETY: This is the exact action returned by the successful install.
                unsafe { sigaction(Signal::SIGUSR1, &self.previous) }?;
                self.active = false;
            }
            Ok(())
        }
    }

    impl Drop for UserSignalDispositionGuard {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }

    extern "C" fn restored_signal_handler(signal: libc::c_int) {
        let descriptor = RESTORED_SIGNAL_FD.load(Ordering::Relaxed);
        if descriptor < 0 {
            return;
        }
        let byte = signal as u8;
        // SAFETY: `descriptor` names the preopened signal pipe, and `write` is async-signal-safe.
        unsafe {
            libc::write(descriptor, std::ptr::from_ref(&byte).cast(), 1);
        }
    }

    fn exit_target() -> Result<(), Box<dyn std::error::Error>> {
        // A parent-side exact-PID guard is primary; the alarm is an independent orphan bound if
        // that parent is itself forcibly terminated before its guard can run.
        // SAFETY: Installing the process-local alarm needs no borrowed memory.
        unsafe { libc::alarm(5) };
        let mut byte = [0_u8; 1];
        std::io::stdin().read_exact(&mut byte)?;
        Ok(())
    }

    fn only_work_token(events: &[ProcessEvent]) -> CaseResult<WorkToken> {
        match events {
            [ProcessEvent::WorkReady(token)] => Ok(*token),
            _ => Err(format!("expected only work readiness, got {events:?}")),
        }
    }

    fn send_control(control: &mut UnixStream, byte: u8) -> CaseResult {
        control.write_all(&[byte]).map_err(text)
    }

    fn expect_control(control: &mut UnixStream, expected: u8) -> CaseResult {
        let mut actual = [0_u8; 1];
        control.read_exact(&mut actual).map_err(text)?;
        ensure(
            actual[0] == expected,
            format!("expected control byte {expected}, got {}", actual[0]),
        )
    }

    fn signal_pid(pid: libc::pid_t, signal: i32) -> CaseResult {
        // SAFETY: Callers supply only exact positive PIDs owned by their cleanup guards.
        if unsafe { libc::kill(pid, signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().to_string())
        }
    }

    fn wait_without_reaping(pid: libc::pid_t) -> CaseResult {
        let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: `pid` is the exact child owned by `TargetChild`. WNOWAIT observes terminal state
        // without consuming it, and the outer observer guard bounds this otherwise blocking call.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                information.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().to_string())
        }
    }

    fn reset_inherited_shutdown_signals() -> io::Result<()> {
        // SAFETY: This function runs after fork and before exec in a single-threaded child. Every
        // operation below is async-signal-safe and touches only process-local signal state.
        unsafe {
            let mut action = std::mem::zeroed::<libc::sigaction>();
            action.sa_sigaction = libc::SIG_DFL;
            if libc::sigemptyset(&mut action.sa_mask) != 0
                || libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) != 0
                || libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) != 0
            {
                return Err(io::Error::last_os_error());
            }

            let mut signals = std::mem::zeroed::<libc::sigset_t>();
            if libc::sigemptyset(&mut signals) != 0
                || libc::sigaddset(&mut signals, libc::SIGINT) != 0
                || libc::sigaddset(&mut signals, libc::SIGTERM) != 0
            {
                return Err(io::Error::last_os_error());
            }
            let error = libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut());
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
        }
        Ok(())
    }

    fn deadline_after(duration: Duration) -> CaseResult<Instant> {
        Instant::now()
            .checked_add(duration)
            .ok_or_else(|| "test deadline overflowed".to_string())
    }

    fn process_cpu_time() -> CaseResult<Duration> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` points to writable storage for one process CPU clock sample.
        if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) } != 0 {
            return Err(io::Error::last_os_error().to_string());
        }

        let seconds = u64::try_from(time.tv_sec).map_err(|_| "negative CPU seconds".to_string())?;
        let nanos = u32::try_from(time.tv_nsec).map_err(|_| "invalid CPU nanos".to_string())?;
        Ok(Duration::new(seconds, nanos))
    }

    fn open_descriptor_count() -> usize {
        (0..1024)
            .filter(|descriptor| {
                // SAFETY: F_GETFD only inspects each integer descriptor candidate.
                (unsafe { libc::fcntl(*descriptor, libc::F_GETFD) }) >= 0
            })
            .count()
    }

    fn ensure(condition: bool, message: impl Into<String>) -> CaseResult {
        if condition {
            Ok(())
        } else {
            Err(message.into())
        }
    }

    fn text(error: impl std::fmt::Display) -> String {
        error.to_string()
    }

    fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_string();
        }
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        "child fixture panicked".to_string()
    }

    fn format_child_status(pid: libc::pid_t, status: i32) -> String {
        if libc::WIFSIGNALED(status) {
            return format!(
                "child PID {pid} terminated by signal {}",
                libc::WTERMSIG(status)
            );
        }
        if libc::WIFEXITED(status) {
            return format!("child PID {pid} exited with {}", libc::WEXITSTATUS(status));
        }
        format!("child PID {pid} returned wait status {status}")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::run()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {}
