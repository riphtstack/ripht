#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native {
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    use ripht_host::process::events::{
        ObservedSignal, ProcessEvent, ProcessEventError, ProcessEventOptions, ProcessEventWait,
        WakeSender, WakeStatus, WorkToken, wake_channel,
    };
    use ripht_host::process::{
        OwnedProcessRegistry, ProcessIdentity, ProcessLaunchSpec, ProcessWait,
    };

    const CASE_TIMEOUT: Duration = Duration::from_secs(4);
    const CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
    const WAIT_TIMEOUT: Duration = Duration::from_secs(2);
    const CONTROL_READY: u8 = b'R';
    const CONTROL_GO: u8 = b'G';
    const CONTROL_CONSUMED: u8 = b'C';
    const CONTROL_DROPPED: u8 = b'D';
    const IDLE_SAMPLE_COUNT: usize = 5;
    const IDLE_SAMPLE_WALL: Duration = Duration::from_secs(1);
    const IDLE_CPU_LIMIT: Duration = Duration::from_millis(20);
    const IDLE_PROOF_SAMPLE_WALL: Duration = Duration::from_secs(20);
    const IDLE_PROOF_CPU_LIMIT: Duration = Duration::from_millis(50);
    const OBSERVER_ALARM_SECONDS: libc::c_uint = 10;
    const IDLE_PROOF_ALARM_SECONDS: libc::c_uint = 105;
    const INTERRUPTED_IO_LIMIT: usize = 8;
    const REGISTRY_TARGET_EXIT_CODE: i32 = 23;

    type CaseResult<T = ()> = Result<T, String>;
    type ManualCase = (&'static str, fn() -> CaseResult);

    static RESTORED_SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        match std::env::args_os().nth(1).as_deref() {
            Some(argument) if argument == std::ffi::OsStr::new("--exit-target") => {
                return exit_target();
            }
            Some(argument) if argument == std::ffi::OsStr::new("--registry-exit-target") => {
                registry_exit_target();
            }
            Some(argument) if argument == std::ffi::OsStr::new("--idle-smoke") => {
                idle_cpu_budget().map_err(io::Error::other)?;
                eprintln!("process_events: idle CPU smoke passed");
                return Ok(());
            }
            Some(argument) if argument == std::ffi::OsStr::new("--idle-proof") => {
                idle_cpu_proof().map_err(io::Error::other)?;
                eprintln!("process_events: five-window idle CPU proof passed");
                return Ok(());
            }
            _ => {}
        }

        let cases: [ManualCase; 25] = [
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
            ("active wake producer race", active_wake_producer_race),
            ("signals and restoration", signals_and_restoration),
            ("signal authority lifecycle", signal_authority_lifecycle),
            ("selective signal options", selective_signal_options),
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
            (
                "owned registry exit observation",
                owned_registry_exit_observation,
            ),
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
            .observe_interrupt(false)
            .observe_terminate(false)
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
                    .consume_work_notification(first_token.clone())
                    .map_err(text)?;
                send_control(&mut control, CONTROL_CONSUMED)?;

                let second = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let second_token = only_work_token(second.as_slice())?;
                if second_token == first_token {
                    return Err("work token generation was reused".to_string());
                }
                waiter.consume_work_notification(second_token).map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("initial wake notification was not enqueued".to_string());
        }
        case.send_control(CONTROL_GO)?;
        case.expect_control(CONTROL_CONSUMED)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("second wake notification was not enqueued".to_string());
        }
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
                if batch.as_slice() != [ProcessEvent::WorkSourceClosed] {
                    return Err(format!("unexpected closure batch: {:?}", batch.as_slice()));
                }
                Ok(())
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
                if open.as_slice() != [ProcessEvent::DeadlineReached] {
                    return Err(format!(
                        "a retained sender clone did not keep the source open: {open:?}"
                    ));
                }
                send_control(&mut control, CONTROL_CONSUMED)?;

                let closed = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                if closed.as_slice() != [ProcessEvent::WorkSourceClosed] {
                    return Err(format!("final sender clone closure returned {closed:?}"));
                }
                Ok(())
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
                    ] => token.clone(),
                    events => return Err(format!("data and EOF were not coalesced: {events:?}")),
                };
                waiter.consume_work_notification(token).map_err(text)?;

                let deadline = waiter.wait_until(Some(Instant::now())).map_err(text)?;
                if deadline.as_slice() != [ProcessEvent::DeadlineReached] {
                    return Err(format!(
                        "work closure repeated after consumption: {:?}",
                        deadline.as_slice()
                    ));
                }
                Ok(())
            })?;

        case.expect_control(CONTROL_READY)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("data notification was already pending".to_string());
        }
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

                if !matches!(
                    second_waiter.consume_work_notification(first_token.clone()),
                    Err(ProcessEventError::ForeignWorkToken)
                ) {
                    return Err(
                        "first waiter's token was accepted by the second waiter".to_string()
                    );
                }
                if !matches!(
                    first_waiter.consume_work_notification(second_token.clone()),
                    Err(ProcessEventError::ForeignWorkToken)
                ) {
                    return Err(
                        "second waiter's token was accepted by the first waiter".to_string()
                    );
                }
                first_waiter
                    .consume_work_notification(first_token.clone())
                    .map_err(text)?;
                match first_waiter.consume_work_notification(first_token) {
                    Err(ProcessEventError::StaleWorkToken) => {}
                    other => {
                        return Err(format!(
                            "consumed work token was not stale on reuse: {other:?}"
                        ));
                    }
                }
                second_waiter
                    .consume_work_notification(second_token)
                    .map_err(text)?;

                let mut child = TargetChild::spawn()?;
                let identity = child.identity()?;
                let watch = first_waiter.watch(identity).map_err(text)?;
                match second_waiter.unwatch(watch.clone()) {
                    Err(ProcessEventError::ForeignWatchToken) => {}
                    other => {
                        return Err(format!(
                            "first waiter's watch token was not foreign to the second: {other:?}"
                        ));
                    }
                }
                first_waiter.unwatch(watch).map_err(text)?;
                child.release()?;
                let status = child.wait(deadline_after(WAIT_TIMEOUT)?)?;
                if !status.success() {
                    return Err(format!("foreign-token target exited with {status}"));
                }
                Ok(())
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("first waiter notification was already pending".to_string());
        }
        if second_sender.notify().map_err(text)? != WakeStatus::Signaled {
            return Err("second waiter notification was already pending".to_string());
        }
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
        if case.notify()? != WakeStatus::Signaled {
            return Err("absent-deadline notification was already pending".to_string());
        }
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
                let mut interrupted_reads = 0_usize;
                loop {
                    let mut buffer = [0_u8; 16];
                    match durable_source.read(&mut buffer) {
                        Ok(0) => return Err("durable work source closed".to_string()),
                        Ok(count) => durable.extend_from_slice(&buffer[..count]),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                            interrupted_reads += 1;
                            if interrupted_reads >= INTERRUPTED_IO_LIMIT {
                                return Err(format!(
                                    "durable work drain remained interrupted after {interrupted_reads} attempts"
                                ));
                            }
                        }
                        Err(error) => return Err(error.to_string()),
                    }
                }
                if durable != b"AB" {
                    return Err(format!("durable drain returned {durable:?}"));
                }

                let raced = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let raced_token = only_work_token(raced.as_slice())?;
                waiter.consume_work_notification(raced_token).map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        publisher.write_all(b"A").map_err(text)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("first durable notification was already pending".to_string());
        }
        case.expect_control(CONTROL_CONSUMED)?;
        publisher.write_all(b"B").map_err(text)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("raced durable notification was already pending".to_string());
        }
        case.send_control(CONTROL_GO)?;
        case.finish(CASE_TIMEOUT)
    }

    fn active_wake_producer_race() -> CaseResult {
        let mut case = spawn_observer(
            "active-wake-producer",
            disabled_signals(),
            |mut waiter, mut control| {
                let first = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let first_token = only_work_token(first.as_slice())?;
                send_control(&mut control, CONTROL_READY)?;
                expect_control(&mut control, CONTROL_GO)?;

                waiter
                    .consume_work_notification(first_token)
                    .map_err(text)?;
                let second = waiter
                    .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                    .map_err(text)?;
                let second_token = only_work_token(second.as_slice())?;
                waiter
                    .consume_work_notification(second_token)
                    .map_err(text)?;
                send_control(&mut control, CONTROL_CONSUMED)?;
                expect_control(&mut control, CONTROL_GO)
            },
        )?;

        if case.notify()? != WakeStatus::Signaled {
            return Err("initial active-producer notification was not enqueued".to_string());
        }
        case.expect_control(CONTROL_READY)?;

        let producer_sender = case.clone_sender()?;
        let mut producer = WakeProducer::start(producer_sender);
        producer.wait_until_saturated()?;
        case.send_control(CONTROL_GO)?;
        case.expect_control(CONTROL_CONSUMED)?;
        let (signaled, already_pending) = producer.finish()?;
        case.send_control(CONTROL_GO)?;
        if signaled == 0 || already_pending == 0 {
            return Err(format!(
                "active producer returned {signaled} enqueued and {already_pending} saturated notifications"
            ));
        }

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
                if !restored.contains(&(libc::SIGINT as u8))
                    || !restored.contains(&(libc::SIGTERM as u8))
                {
                    return Err(format!(
                        "restored handlers did not receive both signals: {restored:?}"
                    ));
                }
                Ok(())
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

    fn signal_authority_lifecycle() -> CaseResult {
        let (_conflict_sender, conflict_receiver) = wake_channel().map_err(text)?;
        let (_replacement_sender, replacement_receiver) = wake_channel().map_err(text)?;
        let case = spawn_observer(
            "signal-authority-lifecycle",
            ProcessEventOptions::default(),
            move |waiter, _control| {
                match ProcessEventWait::after_fork(
                    conflict_receiver,
                    ProcessEventOptions::default(),
                ) {
                    Err(ProcessEventError::SignalAuthorityInUse) => {}
                    Ok(_) => {
                        return Err(
                            "a second live waiter acquired the same signal authority".to_string()
                        );
                    }
                    Err(error) => {
                        return Err(format!("signal-authority conflict returned {error}"));
                    }
                }

                drop(waiter);
                let replacement = ProcessEventWait::after_fork(
                    replacement_receiver,
                    ProcessEventOptions::default(),
                )
                .map_err(text)?;
                drop(replacement);
                Ok(())
            },
        )?;

        case.finish(CASE_TIMEOUT)
    }

    fn selective_signal_options() -> CaseResult {
        selective_signal_case(
            "interrupt-only",
            ProcessEventOptions::default().observe_terminate(false),
            ObservedSignal::Interrupt,
            libc::SIGINT,
            libc::SIGTERM,
        )?;
        selective_signal_case(
            "terminate-only",
            ProcessEventOptions::default().observe_interrupt(false),
            ObservedSignal::Terminate,
            libc::SIGTERM,
            libc::SIGINT,
        )
    }

    fn selective_signal_case(
        mode: &'static str,
        options: ProcessEventOptions,
        expected: ObservedSignal,
        selected: i32,
        unselected: i32,
    ) -> CaseResult {
        let signal_pipe = SignalPipe::new().map_err(text)?;
        RESTORED_SIGNAL_FD.store(signal_pipe.write.as_raw_fd(), Ordering::Release);
        let mut dispositions = SignalDispositionGuard::install().map_err(text)?;
        let mut case = spawn_observer(mode, options, move |mut waiter, mut control| {
            send_control(&mut control, CONTROL_READY)?;
            let observed = signal_pipe.read_one(deadline_after(WAIT_TIMEOUT)?)?;
            if observed != unselected as u8 {
                return Err(format!(
                    "unselected signal handler recorded {observed}, expected {unselected}"
                ));
            }
            send_control(&mut control, CONTROL_CONSUMED)?;

            match waiter
                .wait_until(Some(deadline_after(WAIT_TIMEOUT)?))
                .map_err(text)?
                .as_slice()
            {
                [ProcessEvent::SignalObserved(actual)] if *actual == expected => Ok(()),
                [ProcessEvent::DeadlineReached] => {
                    Err(format!("selected signal {selected} reached its deadline"))
                }
                events => Err(format!("selective signal batch was {events:?}")),
            }
        })?;

        dispositions.restore().map_err(text)?;
        RESTORED_SIGNAL_FD.store(-1, Ordering::Release);
        case.expect_control(CONTROL_READY)?;
        case.signal(unselected)?;
        case.expect_control(CONTROL_CONSUMED)?;
        case.signal(selected)?;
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
                if batch.as_slice() != [ProcessEvent::SignalObserved(ObservedSignal::Interrupt)] {
                    return Err(format!(
                        "repeated signal batch was not coalesced: {batch:?}"
                    ));
                }
                let next = waiter.wait_until(Some(Instant::now())).map_err(text)?;
                if next.as_slice() != [ProcessEvent::DeadlineReached] {
                    return Err(format!(
                        "coalesced signal repeated on the next turn: {next:?}"
                    ));
                }
                Ok(())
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

        let case = spawn_observer(
            "unrelated-signal-eintr",
            disabled_signals(),
            move |mut waiter, _control| {
                // SAFETY: pthread_self only names the calling thread.
                let waiting = unsafe { libc::pthread_self() } as usize;
                let deadline = deadline_after(Duration::from_millis(600))?;
                let returned = Arc::new(AtomicBool::new(false));
                let interruptions = std::thread::spawn({
                    let returned = Arc::clone(&returned);

                    move || {
                        while !returned.load(Ordering::Acquire) {
                            // SAFETY: the waiting thread joins this one before it ends.
                            unsafe {
                                libc::pthread_kill(waiting as libc::pthread_t, libc::SIGUSR1)
                            };

                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                });
                // A wait that started over after each signal would never return.
                let waited = waiter.wait_until(Some(deadline));
                let early = Instant::now() < deadline;

                returned.store(true, Ordering::Release);
                interruptions.join().map_err(panic_text)?;

                let batch = waited.map_err(text)?;

                if batch.as_slice() != [ProcessEvent::DeadlineReached] {
                    return Err(format!(
                        "unrelated signal changed the deadline batch: {batch:?}"
                    ));
                }
                if early {
                    return Err("an interrupted wait returned before its deadline".to_string());
                }
                let observed = signal_pipe.read_one(deadline_after(Duration::from_millis(100))?)?;
                if observed != libc::SIGUSR1 as u8 {
                    return Err(format!("unrelated handler recorded signal {observed}"));
                }
                Ok(())
            },
        )?;

        disposition.restore().map_err(text)?;
        RESTORED_SIGNAL_FD.store(-1, Ordering::Release);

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
                    ] => token.clone(),
                    events => return Err(format!("mixed batch was not canonical: {events:?}")),
                };
                waiter.consume_work_notification(token).map_err(text)
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("mixed notification was already pending".to_string());
        }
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
                wait_without_reaping(child.pid(), deadline_after(WAIT_TIMEOUT)?)?;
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
                    ] if *actual == watch && *process == identity => work.clone(),
                    events => return Err(format!("mixed work/exit batch was {events:?}")),
                };
                waiter.consume_work_notification(work).map_err(text)?;
                if !child.wait(deadline_after(WAIT_TIMEOUT)?)?.success() {
                    return Err("mixed-batch child did not exit successfully".to_string());
                }
                Ok(())
            },
        )?;

        case.expect_control(CONTROL_READY)?;
        if case.notify()? != WakeStatus::Signaled {
            return Err("mixed work/exit notification was already pending".to_string());
        }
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
                if status.signal() != Some(libc::SIGTERM) {
                    return Err(format!("reset child did not honor SIGTERM: {status}"));
                }
                Ok(())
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
                None if !status.success() => Err(format!("normal child status was {status}")),
                Some(expected) if status.signal() != Some(expected) => {
                    Err(format!("signaled child status was {status}"))
                }
                _ => Ok(()),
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
                    Err(ProcessEventError::StaleProcessIdentity { expected, actual })
                        if expected == stale && actual == identity => {}
                    other => return Err(format!("stale identity was not rejected: {other:?}")),
                }

                let first = waiter.watch(identity).map_err(text)?;
                match waiter.watch(identity) {
                    Err(ProcessEventError::AlreadyWatched(actual)) if actual == identity => {}
                    other => return Err(format!("duplicate watch was not rejected: {other:?}")),
                }

                waiter.unwatch(first.clone()).map_err(text)?;
                match waiter.unwatch(first.clone()) {
                    Err(ProcessEventError::StaleWatchToken) => {}
                    other => return Err(format!("removed watch token was not stale: {other:?}")),
                }

                let second = waiter.watch(identity).map_err(text)?;
                if first == second {
                    return Err("watch token generation was reused".to_string());
                }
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
                if !child.wait(deadline_after(WAIT_TIMEOUT)?)?.success() {
                    return Err("watch target did not exit successfully".to_string());
                }
                Ok(())
            },
        )?;

        case.finish(CASE_TIMEOUT)
    }

    fn owned_registry_exit_observation() -> CaseResult {
        let case = spawn_observer(
            "owned-registry-exit",
            disabled_signals(),
            |mut waiter, _control| {
                let registry = OwnedProcessRegistry::default();
                let executable = std::env::current_exe().map_err(text)?;
                let launch = registry
                    .launch(
                        ProcessLaunchSpec::new(executable).arguments(["--registry-exit-target"]),
                    )
                    .map_err(text)?;
                let identity = launch.identity();
                let watch = waiter.watch(identity).map_err(text)?;
                let deadline = deadline_after(WAIT_TIMEOUT)?;

                match waiter.wait_until(Some(deadline)).map_err(text)?.as_slice() {
                    [
                        ProcessEvent::ProcessExited {
                            watch: actual_watch,
                            process,
                        },
                    ] if *actual_watch == watch && *process == identity => {}
                    [ProcessEvent::DeadlineReached] => {
                        return Err("owned registry target reached its deadline".to_string());
                    }
                    events => return Err(format!("owned registry exit batch was {events:?}")),
                }

                match registry.poll(identity).map_err(text)? {
                    ProcessWait::Exited {
                        code: Some(REGISTRY_TARGET_EXIT_CODE),
                        signal: None,
                    } => Ok(()),
                    status => Err(format!(
                        "registry did not retain the target's exit status: {status:?}"
                    )),
                }
            },
        )?;

        case.finish(CASE_TIMEOUT)
    }

    fn wrong_process_rejection() -> CaseResult {
        let signal_pipe = SignalPipe::new().map_err(text)?;
        RESTORED_SIGNAL_FD.store(signal_pipe.write.as_raw_fd(), Ordering::Release);
        let mut dispositions = SignalDispositionGuard::install().map_err(text)?;
        let case = spawn_observer(
            "wrong-process",
            ProcessEventOptions::default(),
            move |waiter, _control| {
                // SAFETY: This fixture is single-threaded. The grandchild's first operation exercises
                // the inherited waiter's process guard, and both branches use only their own copy.
                let pid = unsafe { libc::fork() };
                if pid < 0 {
                    return Err(io::Error::last_os_error().to_string());
                }
                if pid == 0 {
                    // SAFETY: The exact-PID parent guard is primary; this local alarm bounds the
                    // grandchild independently if the observer dies before collecting it.
                    unsafe { libc::alarm(3) };
                    let result = wrong_process_drop_probe(waiter);
                    // SAFETY: The bounded grandchild case is complete.
                    unsafe { libc::alarm(0) };
                    if let Err(error) = &result {
                        eprintln!("process_events wrong-process grandchild: {error}");
                    }
                    // SAFETY: The checker must not run inherited Rust destructors or resume the matrix.
                    unsafe { libc::_exit(i32::from(result.is_err())) }
                }

                ForkChild::new(pid).wait_success(CASE_TIMEOUT)
            },
        )?;

        dispositions.restore().map_err(text)?;
        RESTORED_SIGNAL_FD.store(-1, Ordering::Release);

        case.finish(CASE_TIMEOUT)
    }

    fn wrong_process_drop_probe(mut waiter: ProcessEventWait) -> CaseResult {
        match waiter.wait_until(Some(Instant::now())) {
            Err(ProcessEventError::WrongProcess { owner, current }) if owner.pid() != current => {}
            other => return Err(format!("inherited waiter use returned {other:?}")),
        }

        let before = selected_signal_state()?;
        #[cfg(target_os = "macos")]
        let reused_descriptors = open_reuse_candidates()?;
        let descriptors_before_drop = open_descriptor_count()?;

        drop(waiter);

        let descriptors_after_drop = open_descriptor_count()?;
        let expected_closed = inherited_waiter_descriptor_count();
        if descriptors_before_drop.checked_sub(descriptors_after_drop) != Some(expected_closed) {
            return Err(format!(
                "inherited waiter Drop closed {} descriptors, expected {expected_closed}",
                descriptors_before_drop.saturating_sub(descriptors_after_drop)
            ));
        }

        let after = selected_signal_state()?;
        if after != before {
            return Err(format!(
                "inherited waiter Drop changed descendant signal state from {before:?} to {after:?}"
            ));
        }

        #[cfg(target_os = "macos")]
        for descriptor in &reused_descriptors {
            // SAFETY: F_GETFD only inspects the descriptor owned by this exact File.
            if unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_GETFD) } == -1 {
                return Err(format!(
                    "inherited waiter Drop closed reused descriptor {}: {}",
                    descriptor.as_raw_fd(),
                    io::Error::last_os_error()
                ));
            }
        }

        Ok(())
    }

    #[derive(Debug, Eq, PartialEq)]
    struct SelectedSignalState {
        interrupt_handler: usize,
        terminate_handler: usize,
        interrupt_blocked: bool,
        terminate_blocked: bool,
    }

    fn selected_signal_state() -> CaseResult<SelectedSignalState> {
        let mask = SigSet::thread_get_mask().map_err(text)?;

        Ok(SelectedSignalState {
            interrupt_handler: signal_handler(libc::SIGINT)?,
            terminate_handler: signal_handler(libc::SIGTERM)?,
            interrupt_blocked: mask.contains(Signal::SIGINT),
            terminate_blocked: mask.contains(Signal::SIGTERM),
        })
    }

    fn signal_handler(signal: libc::c_int) -> CaseResult<usize> {
        let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        // SAFETY: A null replacement action performs a read-only query into writable storage.
        if unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error().to_string());
        }

        // SAFETY: A successful sigaction query initialized the complete action.
        Ok(unsafe { action.assume_init() }.sa_sigaction)
    }

    #[cfg(target_os = "macos")]
    fn open_reuse_candidates() -> CaseResult<Vec<std::fs::File>> {
        (0..32)
            .map(|_| std::fs::File::open("/dev/null").map_err(text))
            .collect()
    }

    fn deadline_behavior() -> CaseResult {
        let case = spawn_observer("deadlines", disabled_signals(), |mut waiter, _control| {
            let expired = waiter.wait_until(Some(Instant::now())).map_err(text)?;
            if expired.as_slice() != [ProcessEvent::DeadlineReached] {
                return Err(format!(
                    "expired deadline batch was {:?}",
                    expired.as_slice()
                ));
            }

            let started = Instant::now();
            let future = waiter
                .wait_until(Some(deadline_after(Duration::from_millis(80))?))
                .map_err(text)?;
            if future.as_slice() != [ProcessEvent::DeadlineReached] {
                return Err(format!("future deadline batch was {:?}", future.as_slice()));
            }
            if started.elapsed() < Duration::from_millis(60) {
                return Err("future deadline returned substantially early".to_string());
            }
            Ok(())
        })?;

        case.finish(CASE_TIMEOUT)
    }

    fn idle_cpu_budget() -> CaseResult {
        idle_cpu_case(
            "idle-cpu-smoke",
            IDLE_SAMPLE_WALL,
            IDLE_CPU_LIMIT,
            OBSERVER_ALARM_SECONDS,
            false,
        )
    }

    fn idle_cpu_proof() -> CaseResult {
        idle_cpu_case(
            "idle-cpu-proof",
            IDLE_PROOF_SAMPLE_WALL,
            IDLE_PROOF_CPU_LIMIT,
            IDLE_PROOF_ALARM_SECONDS,
            true,
        )
    }

    fn idle_cpu_case(
        mode: &'static str,
        sample_wall: Duration,
        cpu_limit: Duration,
        alarm_seconds: libc::c_uint,
        inclusive_limit: bool,
    ) -> CaseResult {
        let case = spawn_observer_with_alarm(
            mode,
            disabled_signals(),
            alarm_seconds,
            move |mut waiter, _control| {
                // This observer launches no descendants. Its process CPU is therefore its complete
                // process-tree CPU during every measured window.
                for sample in 0..IDLE_SAMPLE_COUNT {
                    let cpu_started = process_cpu_time()?;
                    let batch = waiter
                        .wait_until(Some(deadline_after(sample_wall)?))
                        .map_err(text)?;
                    let cpu = process_cpu_time()?.saturating_sub(cpu_started);
                    if batch.as_slice() != [ProcessEvent::DeadlineReached] {
                        return Err(format!(
                            "idle sample {sample} returned {:?}",
                            batch.as_slice()
                        ));
                    }
                    eprintln!(
                        "process_events: {mode} window {} used {cpu:?} CPU over {sample_wall:?}",
                        sample + 1
                    );
                    let exceeded = if inclusive_limit {
                        cpu > cpu_limit
                    } else {
                        cpu >= cpu_limit
                    };
                    if exceeded {
                        return Err(format!(
                            "idle sample {sample} used {cpu:?} of CPU; limit is {cpu_limit:?}"
                        ));
                    }
                }
                Ok(())
            },
        )?;

        case.finish_with_child_alarm()
    }

    fn descriptor_stability() -> CaseResult {
        let waiter_drop = spawn_observer(
            "descriptor-waiter-drop",
            ProcessEventOptions::default(),
            |waiter, _control| {
                let before_drop = open_descriptor_count()?;
                drop(waiter);
                let after_drop = open_descriptor_count()?;
                let expected = signal_waiter_descriptor_count();
                if before_drop.checked_sub(after_drop) != Some(expected) {
                    return Err(format!(
                        "dropping a waiter closed {} descriptors, expected {expected}",
                        before_drop.saturating_sub(after_drop)
                    ));
                }
                Ok(())
            },
        )?;
        waiter_drop.finish(CASE_TIMEOUT)?;

        let watched_drop = spawn_observer(
            "descriptor-watch-drop",
            disabled_signals(),
            |mut waiter, _control| {
                let mut child = TargetChild::spawn()?;
                let identity = child.identity()?;
                let before_watch = open_descriptor_count()?;
                let first = waiter.watch(identity).map_err(text)?;
                let after_watch = open_descriptor_count()?;
                let expected_watch = watch_descriptor_count();
                if after_watch.checked_sub(before_watch) != Some(expected_watch) {
                    return Err(format!(
                        "registering a watch opened {} descriptors, expected {expected_watch}",
                        after_watch.saturating_sub(before_watch)
                    ));
                }

                waiter.unwatch(first).map_err(text)?;
                let after_unwatch = open_descriptor_count()?;
                if after_unwatch != before_watch {
                    return Err(format!(
                        "unwatch left {after_unwatch} descriptors open; baseline was {before_watch}"
                    ));
                }

                waiter.watch(identity).map_err(text)?;
                drop(waiter);
                let after_waiter_drop = open_descriptor_count()?;
                let expected_after_drop = before_watch
                    .checked_sub(plain_waiter_descriptor_count())
                    .ok_or_else(|| "waiter descriptor expectation underflowed".to_string())?;
                if after_waiter_drop != expected_after_drop {
                    return Err(format!(
                        "dropping a watched waiter left {after_waiter_drop} descriptors; expected {expected_after_drop}"
                    ));
                }
                if ProcessIdentity::read(child.child.id()).map_err(text)? != Some(identity) {
                    return Err("dropping the waiter changed its live watched child".to_string());
                }

                child.release()?;
                let status = child.wait(deadline_after(WAIT_TIMEOUT)?)?;
                if !status.success() {
                    return Err(format!("watched child exited with {status}"));
                }
                Ok(())
            },
        )?;
        watched_drop.finish(CASE_TIMEOUT)
    }

    #[cfg(target_os = "macos")]
    const fn signal_waiter_descriptor_count() -> usize {
        2
    }

    #[cfg(target_os = "linux")]
    const fn signal_waiter_descriptor_count() -> usize {
        3
    }

    const fn plain_waiter_descriptor_count() -> usize {
        2
    }

    #[cfg(target_os = "macos")]
    const fn inherited_waiter_descriptor_count() -> usize {
        1
    }

    #[cfg(target_os = "linux")]
    const fn inherited_waiter_descriptor_count() -> usize {
        3
    }

    #[cfg(target_os = "macos")]
    const fn watch_descriptor_count() -> usize {
        0
    }

    #[cfg(target_os = "linux")]
    const fn watch_descriptor_count() -> usize {
        1
    }

    fn spawn_observer<F>(
        mode: &'static str,
        options: ProcessEventOptions,
        child_case: F,
    ) -> CaseResult<ObserverCase>
    where
        F: FnOnce(ProcessEventWait, UnixStream) -> CaseResult,
    {
        spawn_observer_with_alarm(mode, options, OBSERVER_ALARM_SECONDS, child_case)
    }

    fn spawn_observer_with_alarm<F>(
        mode: &'static str,
        options: ProcessEventOptions,
        alarm_seconds: libc::c_uint,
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
            // SAFETY: This process-local alarm bounds waiter construction and every later fixture
            // operation if the parent disappears before its exact-PID guard can run.
            unsafe { libc::alarm(alarm_seconds) };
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
            // SAFETY: The bounded child case is complete, so no orphan alarm is still needed.
            unsafe { libc::alarm(0) };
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
            alarm_seconds,
        })
    }

    struct ObserverCase {
        sender: Option<WakeSender>,
        control: UnixStream,
        child: ForkChild,
        alarm_seconds: libc::c_uint,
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

        fn finish_with_child_alarm(self) -> CaseResult {
            let timeout = Duration::from_secs(u64::from(self.alarm_seconds) + 1);
            self.child.wait_success_blocking(timeout)
        }
    }

    struct WakeProducer {
        stop: Arc<AtomicBool>,
        ready: mpsc::Receiver<CaseResult>,
        thread: Option<JoinHandle<CaseResult<(usize, usize)>>>,
    }

    impl WakeProducer {
        fn start(sender: WakeSender) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let producer_stop = Arc::clone(&stop);
            let (ready_sender, ready) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                let deadline = deadline_after(CASE_TIMEOUT)?;
                let mut signaled = 0_usize;
                let mut already_pending = 0_usize;
                let mut reported_saturation = false;

                while !producer_stop.load(Ordering::Acquire) && Instant::now() < deadline {
                    match sender.notify() {
                        Ok(WakeStatus::Signaled) => signaled += 1,
                        Ok(WakeStatus::AlreadyPending) => {
                            already_pending += 1;
                            if !reported_saturation {
                                let _ = ready_sender.send(Ok(()));
                                reported_saturation = true;
                            }
                        }
                        Err(error) => {
                            let error = error.to_string();
                            if !reported_saturation {
                                let _ = ready_sender.send(Err(error.clone()));
                            }
                            return Err(error);
                        }
                    }
                    std::thread::yield_now();
                }

                if !reported_saturation {
                    let error = "active wake producer did not saturate before its deadline";
                    let _ = ready_sender.send(Err(error.to_string()));
                    return Err(error.to_string());
                }

                Ok((signaled, already_pending))
            });

            Self {
                stop,
                ready,
                thread: Some(thread),
            }
        }

        fn wait_until_saturated(&mut self) -> CaseResult {
            self.ready
                .recv_timeout(WAIT_TIMEOUT)
                .map_err(|error| format!("active wake producer readiness failed: {error}"))?
        }

        fn finish(mut self) -> CaseResult<(usize, usize)> {
            self.stop.store(true, Ordering::Release);
            self.join()
        }

        fn join(&mut self) -> CaseResult<(usize, usize)> {
            let thread = self
                .thread
                .take()
                .ok_or_else(|| "active wake producer was already joined".to_string())?;
            thread.join().map_err(panic_text)?
        }
    }

    impl Drop for WakeProducer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if self.thread.is_some()
                && let Err(error) = self.join()
            {
                eprintln!("process_events: emergency wake producer cleanup failed: {error}");
            }
        }
    }

    struct ExactPidWatchdog {
        cancel: Option<mpsc::Sender<()>>,
        thread: Option<JoinHandle<CaseResult<bool>>>,
    }

    impl ExactPidWatchdog {
        fn start(pid: libc::pid_t, timeout: Duration) -> Self {
            let (cancel, cancellation) = mpsc::channel();
            let thread = std::thread::spawn(move || match cancellation.recv_timeout(timeout) {
                Ok(()) => Ok(false),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // SAFETY: The parent retains this exact child as unreaped until after this
                    // watchdog joins, so the PID cannot be reused while this signal is possible.
                    if unsafe { libc::kill(pid, libc::SIGKILL) } == -1 {
                        let error = io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(format!("could not kill child PID {pid}: {error}"));
                        }
                    }
                    Ok(true)
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err("exact-PID watchdog cancellation channel disconnected".to_string())
                }
            });

            Self {
                cancel: Some(cancel),
                thread: Some(thread),
            }
        }

        fn cancel_and_join(mut self) -> CaseResult<bool> {
            self.cancel();
            self.join()
        }

        fn cancel(&mut self) {
            if let Some(cancel) = self.cancel.take() {
                let _ = cancel.send(());
            }
        }

        fn join(&mut self) -> CaseResult<bool> {
            let thread = self
                .thread
                .take()
                .ok_or_else(|| "exact-PID watchdog was already joined".to_string())?;
            thread.join().map_err(panic_text)?
        }
    }

    impl Drop for ExactPidWatchdog {
        fn drop(&mut self) {
            self.cancel();
            if self.thread.is_some()
                && let Err(error) = self.join()
            {
                eprintln!("process_events: exact-PID watchdog cleanup failed: {error}");
            }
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
                if let Some(status) = self.try_reap()? {
                    break status;
                }
                if Instant::now() >= deadline {
                    let timeout_error = format!("child PID {} exceeded {timeout:?}", self.pid);
                    return match self.terminate_and_reap(CLEANUP_TIMEOUT) {
                        Ok(()) => Err(timeout_error),
                        Err(cleanup) => Err(format!("{timeout_error}; cleanup failed: {cleanup}")),
                    };
                }
                std::thread::sleep(Duration::from_millis(5));
            };

            if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                Ok(())
            } else {
                Err(format_child_status(self.pid, status))
            }
        }

        fn wait_success_blocking(mut self, timeout: Duration) -> CaseResult {
            let watchdog = ExactPidWatchdog::start(self.pid, timeout);
            observe_exit_without_reaping(self.pid)?;
            let timed_out = watchdog.cancel_and_join()?;
            let status = self.reap_waitable()?;

            if timed_out {
                return Err(format!("child PID {} exceeded {timeout:?}", self.pid));
            }

            if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                Ok(())
            } else {
                Err(format_child_status(self.pid, status))
            }
        }

        fn reap_waitable(&mut self) -> CaseResult<i32> {
            let mut interrupted = 0_usize;

            loop {
                let mut status = 0;
                // SAFETY: The watchdog is joined, the child remains unreaped, and `pid` is the
                // exact positive PID returned to this process by `fork`.
                let waited = unsafe { libc::waitpid(self.pid, &raw mut status, 0) };
                if waited == self.pid {
                    self.reaped = true;
                    return Ok(status);
                }

                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(format!("could not reap child PID {}: {error}", self.pid));
                }
                interrupted += 1;
                if interrupted >= INTERRUPTED_IO_LIMIT {
                    return Err(format!(
                        "could not reap child PID {} after {interrupted} interrupted attempts",
                        self.pid
                    ));
                }
            }
        }

        fn try_reap(&mut self) -> CaseResult<Option<i32>> {
            let mut interrupted = 0_usize;

            loop {
                let mut status = 0;
                // SAFETY: `pid` is the exact positive PID returned to this process by `fork`.
                let waited = unsafe { libc::waitpid(self.pid, &raw mut status, libc::WNOHANG) };
                if waited == self.pid {
                    self.reaped = true;
                    return Ok(Some(status));
                }
                if waited == 0 {
                    return Ok(None);
                }

                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(format!("could not poll child PID {}: {error}", self.pid));
                }
                interrupted += 1;
                if interrupted >= INTERRUPTED_IO_LIMIT {
                    return Err(format!(
                        "could not poll child PID {} after {interrupted} interrupted attempts",
                        self.pid
                    ));
                }
            }
        }

        fn terminate_and_reap(&mut self, timeout: Duration) -> CaseResult {
            if self.reaped {
                return Ok(());
            }

            // SAFETY: `pid` is the exact positive PID returned to this process by `fork`.
            if unsafe { libc::kill(self.pid, libc::SIGKILL) } == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(format!("could not kill child PID {}: {error}", self.pid));
                }
            }

            let deadline = deadline_after(timeout)?;
            loop {
                if self.try_reap()?.is_some() {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "child PID {} did not reap within {timeout:?} after SIGKILL",
                        self.pid
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for ForkChild {
        fn drop(&mut self) {
            if self.reaped {
                return;
            }

            if let Err(error) = self.terminate_and_reap(CLEANUP_TIMEOUT) {
                eprintln!("process_events: emergency observer cleanup failed: {error}");
            }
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
            if this.stdin.is_none() {
                return Err("exit target stdin was not captured".to_string());
            }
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
                    let timeout_error =
                        format!("exit target PID {} exceeded its deadline", self.child.id());
                    return match self.terminate_and_reap(CLEANUP_TIMEOUT) {
                        Ok(()) => Err(timeout_error),
                        Err(cleanup) => Err(format!("{timeout_error}; cleanup failed: {cleanup}")),
                    };
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn terminate_and_reap(&mut self, timeout: Duration) -> CaseResult {
            if self.child.try_wait().map_err(text)?.is_some() {
                return Ok(());
            }

            let pid = self.child.id();
            if let Err(error) = self.child.kill() {
                if self.child.try_wait().map_err(text)?.is_some() {
                    return Ok(());
                }
                return Err(format!("could not kill exit target PID {pid}: {error}"));
            }
            let deadline = deadline_after(timeout)?;
            loop {
                if self.child.try_wait().map_err(text)?.is_some() {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "exit target PID {pid} did not reap within {timeout:?} after SIGKILL"
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for TargetChild {
        fn drop(&mut self) {
            if let Err(error) = self.terminate_and_reap(CLEANUP_TIMEOUT) {
                eprintln!("process_events: emergency target cleanup failed: {error}");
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

    fn registry_exit_target() -> ! {
        // SAFETY: The alarm independently bounds this single-purpose local child if its owning
        // registry disappears before collecting it.
        unsafe { libc::alarm(5) };
        std::thread::sleep(Duration::from_millis(250));
        std::process::exit(REGISTRY_TARGET_EXIT_CODE)
    }

    fn only_work_token(events: &[ProcessEvent]) -> CaseResult<WorkToken> {
        match events {
            [ProcessEvent::WorkReady(token)] => Ok(token.clone()),
            _ => Err(format!("expected only work readiness, got {events:?}")),
        }
    }

    fn send_control(control: &mut UnixStream, byte: u8) -> CaseResult {
        control.write_all(&[byte]).map_err(text)
    }

    fn expect_control(control: &mut UnixStream, expected: u8) -> CaseResult {
        let mut actual = [0_u8; 1];
        control.read_exact(&mut actual).map_err(text)?;
        if actual[0] != expected {
            return Err(format!(
                "expected control byte {expected}, got {}",
                actual[0]
            ));
        }
        Ok(())
    }

    fn signal_pid(pid: libc::pid_t, signal: i32) -> CaseResult {
        // SAFETY: Callers supply only exact positive PIDs owned by their cleanup guards.
        if unsafe { libc::kill(pid, signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().to_string())
        }
    }

    fn observe_exit_without_reaping(pid: libc::pid_t) -> CaseResult {
        let mut interrupted = 0_usize;

        loop {
            let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            // SAFETY: The watchdog owns the finite parent deadline. WNOWAIT keeps this exact child
            // unreaped, preventing PID reuse until the watchdog has been canceled and joined.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    information.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0 {
                // SAFETY: A successful blocking waitid call initialized the complete record.
                let observed = unsafe { information.assume_init().si_pid() };
                if observed == pid {
                    return Ok(());
                }
                return Err(format!(
                    "waitid observed child PID {observed}, expected {pid}"
                ));
            }

            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(format!(
                    "could not observe child PID {pid} without reaping: {error}"
                ));
            }
            interrupted += 1;
            if interrupted >= INTERRUPTED_IO_LIMIT {
                return Err(format!(
                    "could not observe child PID {pid} after {interrupted} interrupted attempts"
                ));
            }
        }
    }

    fn wait_without_reaping(pid: libc::pid_t, deadline: Instant) -> CaseResult {
        loop {
            let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            // SAFETY: `pid` is the exact child owned by `TargetChild`. WNOHANG bounds each call,
            // while WNOWAIT preserves status collection for that owner.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    information.as_mut_ptr(),
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                // SAFETY: A successful waitid call initialized the zeroed record. With WNOHANG,
                // si_pid remains zero until the requested child has a reportable terminal state.
                if unsafe { information.assume_init().si_pid() } == pid {
                    return Ok(());
                }
            } else {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(format!(
                        "could not observe child PID {pid} without reaping: {error}"
                    ));
                }
            }

            if Instant::now() >= deadline {
                return Err(format!(
                    "child PID {pid} did not become waitable before its deadline"
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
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

    fn open_descriptor_count() -> CaseResult<usize> {
        #[cfg(target_os = "macos")]
        let directory = "/dev/fd";
        #[cfg(target_os = "linux")]
        let directory = "/proc/self/fd";

        let entries = std::fs::read_dir(directory)
            .map_err(|error| format!("could not enumerate {directory}: {error}"))?;
        let mut count = 0_usize;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!("could not read a descriptor entry from {directory}: {error}")
            })?;
            if entry.file_name().to_string_lossy().parse::<i32>().is_ok() {
                count += 1;
            }
        }
        Ok(count)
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
