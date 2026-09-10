#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use ripht_host::process::ProcessIdentity;
    use ripht_host::process::capabilities::{self as capabilities, CapabilityScope, Event};
    use ripht_host::process::events::ProcessEventOptions;

    fn options() -> ProcessEventOptions {
        ProcessEventOptions::default()
            .with_interrupt(false)
            .with_terminate(false)
    }

    struct Child(libc::pid_t);

    impl Child {
        fn poll_status(&mut self) -> std::io::Result<Option<i32>> {
            if self.0 == 0 {
                return Err(std::io::Error::from_raw_os_error(libc::ECHILD));
            }
            let mut status = 0;
            // SAFETY: This guard owns this exact fixture child and is its sole reaper.
            let result = unsafe { libc::waitpid(self.0, &mut status, libc::WNOHANG) };
            if result == self.0 {
                self.0 = 0;
                return Ok(Some(status));
            }
            if result == 0 {
                return Ok(None);
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) {
                // Another reaper would end our authority to signal this numerical PID.
                self.0 = 0;
            }
            Err(error)
        }

        fn wait_status(&mut self) -> i32 {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                assert!(Instant::now() < deadline, "fixture child exceeded deadline");
                match self.poll_status() {
                    Ok(Some(status)) => {
                        return status;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                    Err(error) => panic!("fixture waitpid failed: {error}"),
                }
            }
        }
    }

    impl Child {
        fn wait(&mut self) -> i32 {
            let status = self.wait_status();
            assert!(
                libc::WIFEXITED(status),
                "fixture child terminated abnormally: {status}"
            );
            libc::WEXITSTATUS(status)
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            if self.0 == 0 {
                return;
            }
            for (signal, grace) in [
                (libc::SIGTERM, Duration::from_millis(100)),
                (libc::SIGKILL, Duration::from_secs(1)),
            ] {
                let deadline = Instant::now() + grace;
                let mut signaled = false;
                while Instant::now() < deadline {
                    match self.poll_status() {
                        Ok(Some(_)) => return,
                        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return,
                        Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                        Err(error) => {
                            let _ = writeln!(
                                std::io::stderr(),
                                "fixture cleanup waitpid failed for PID {}: {error}",
                                self.0
                            );
                            return;
                        }
                        Ok(None) => {}
                    }
                    if !signaled {
                        // SAFETY: The successful poll confirms this child remains ours and unreaped.
                        if unsafe { libc::kill(self.0, signal) } == -1 {
                            let error = std::io::Error::last_os_error();
                            if error.raw_os_error() != Some(libc::ESRCH) {
                                let _ = writeln!(
                                    std::io::stderr(),
                                    "fixture cleanup signal {signal} failed for PID {}: {error}",
                                    self.0
                                );
                            }
                        }
                        signaled = true;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let _ = writeln!(
                std::io::stderr(),
                "fixture cleanup exceeded the SIGKILL reap deadline for PID {}",
                self.0
            );
        }
    }

    fn fork(case: impl FnOnce() -> i32) -> Child {
        // SAFETY: The harness-free fixture executes on one thread and holds no registry borrow.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // SAFETY: Child-local bounded alarm; no asynchronous Rust callback is installed.
            unsafe {
                libc::alarm(5);
            }
            let status = std::panic::catch_unwind(std::panic::AssertUnwindSafe(case)).unwrap_or(99);
            // SAFETY: Exit only this fixture child without unwinding the copied parent stack.
            unsafe {
                libc::_exit(status);
            }
        }
        Child(pid)
    }

    fn sender_inheritance_and_work_tokens() {
        let _scope = CapabilityScope::enter().unwrap();
        let (sender, receiver) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter = capabilities::after_fork(&receiver, options()).unwrap();
            assert_eq!(
                capabilities::after_fork(&receiver, options())
                    .unwrap_err()
                    .reason(),
                "receiver_consumed"
            );
            let duplicate = capabilities::clone_sender(&sender).unwrap();
            capabilities::notify(&duplicate).unwrap();
            let events = capabilities::wait(&waiter, None).unwrap();
            let Event::WorkReady { token } = &events[0] else {
                panic!("expected work");
            };
            assert_eq!(
                capabilities::wait(&waiter, Some(0)).unwrap_err().reason(),
                "work_notification_pending"
            );
            capabilities::consume_work(&waiter, token).unwrap();
            assert_eq!(
                capabilities::consume_work(&waiter, token)
                    .unwrap_err()
                    .reason(),
                "stale_token"
            );
            capabilities::close(&sender).unwrap();
            capabilities::close(&duplicate).unwrap();
            assert!(matches!(
                capabilities::wait(&waiter, Some(0)).unwrap().last(),
                Some(Event::DeadlineReached)
            ));
            capabilities::close(&waiter).unwrap();
            0
        });
        assert_eq!(child.wait(), 0);
    }

    fn siblings_cannot_claim_the_same_receiver() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, receiver) = capabilities::create_channel().unwrap();
        let run = || match capabilities::after_fork(&receiver, options()) {
            Ok(waiter) => {
                capabilities::close(&waiter).unwrap();
                0
            }
            Err(error) => {
                assert_eq!(error.reason(), "receiver_already_claimed");
                assert!(error.receiver_consumed());
                1
            }
        };
        let mut first = fork(run);
        let mut second = fork(run);
        assert_eq!(first.wait() + second.wait(), 1);
    }

    fn failed_constructor_consumes_receiver() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, first) = capabilities::create_channel().unwrap();
        let (_, second) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter = capabilities::after_fork(&first, ProcessEventOptions::default()).unwrap();
            let error =
                capabilities::after_fork(&second, ProcessEventOptions::default()).unwrap_err();
            assert_eq!(error.reason(), "signal_authority_in_use");
            assert!(error.receiver_consumed());
            capabilities::close(&waiter).unwrap();
            assert_eq!(
                capabilities::after_fork(&second, options())
                    .unwrap_err()
                    .reason(),
                "receiver_consumed"
            );
            0
        });
        assert_eq!(child.wait(), 0);
    }

    fn refork_rejects_waiter_and_preserves_parent_waiter() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, receiver) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter = capabilities::after_fork(&receiver, options()).unwrap();
            let mut descendant = fork(|| {
                assert_eq!(
                    capabilities::wait(&waiter, Some(0)).unwrap_err().reason(),
                    "wrong_process"
                );
                assert_eq!(
                    capabilities::close(&waiter).unwrap_err().reason(),
                    "wrong_process"
                );
                0
            });
            assert_eq!(descendant.wait(), 0);
            assert!(matches!(
                capabilities::wait(&waiter, Some(0)).unwrap()[0],
                Event::DeadlineReached
            ));
            capabilities::close(&waiter).unwrap();
            0
        });
        assert_eq!(child.wait(), 0);
    }

    fn watch_tokens_are_bound_and_retired() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, first) = capabilities::create_channel().unwrap();
        let (_, second) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter = capabilities::after_fork(&first, options()).unwrap();
            let other = capabilities::after_fork(&second, options()).unwrap();
            let process = ProcessIdentity::current().unwrap();
            let token = capabilities::watch(&waiter, process).unwrap();
            assert_eq!(
                capabilities::watch(&waiter, process).unwrap_err().reason(),
                "already_watched"
            );
            assert_eq!(
                capabilities::unwatch(&other, &token).unwrap_err().reason(),
                "foreign_token"
            );
            capabilities::unwatch(&waiter, &token).unwrap();
            assert_eq!(
                capabilities::unwatch(&waiter, &token).unwrap_err().reason(),
                "stale_token"
            );
            let next = capabilities::watch(&waiter, process).unwrap();
            assert_ne!(token, next);
            assert_eq!(
                capabilities::unwatch(&waiter, &token).unwrap_err().reason(),
                "stale_token"
            );
            capabilities::close(&waiter).unwrap();
            capabilities::close(&other).unwrap();
            0
        });
        assert_eq!(child.wait(), 0);
    }

    fn final_sender_closure_is_observed() {
        let _scope = CapabilityScope::enter().unwrap();
        let (sender, receiver) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter = capabilities::after_fork(&receiver, options()).unwrap();
            capabilities::close(&sender).unwrap();
            let events = capabilities::wait(&waiter, Some(1_000_000_000)).unwrap();
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::WorkSourceClosed))
            );
            capabilities::close(&waiter).unwrap();
            0
        });
        capabilities::close(&sender).unwrap();
        capabilities::close(&receiver).unwrap();
        assert_eq!(child.wait(), 0);
    }

    fn process_exit_returns_the_exact_watch_token() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, receiver) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter = capabilities::after_fork(&receiver, options()).unwrap();
            let (mut release, mut target) = UnixStream::pair().unwrap();
            let mut watched = fork(|| {
                let mut byte = [0];
                target.read_exact(&mut byte).unwrap();
                0
            });
            drop(target);
            let identity = ProcessIdentity::read(watched.0 as u32).unwrap().unwrap();
            let token = capabilities::watch(&waiter, identity).unwrap();
            release.write_all(&[1]).unwrap();
            let events = capabilities::wait(&waiter, Some(1_000_000_000)).unwrap();
            assert!(events.iter().any(|event| matches!(event, Event::ProcessExited { watch, process } if *watch == token && *process == identity)));
            assert_eq!(
                capabilities::unwatch(&waiter, &token).unwrap_err().reason(),
                "stale_token"
            );
            assert_eq!(watched.wait(), 0);
            capabilities::close(&waiter).unwrap();
            0
        });
        assert_eq!(child.wait(), 0);
    }

    fn abandoned_scopes_release_descriptors() {
        let count = || {
            let directory = if cfg!(target_os = "linux") {
                "/proc/self/fd"
            } else {
                "/dev/fd"
            };
            std::fs::read_dir(directory).unwrap().count()
        };
        drop(CapabilityScope::enter().unwrap());
        let before = count();
        for _ in 0..64 {
            let _scope = CapabilityScope::enter().unwrap();
            let (sender, _) = capabilities::create_channel().unwrap();
            let _duplicate = capabilities::clone_sender(&sender).unwrap();
            let (recoverable, _) = capabilities::create_recoverable_channel().unwrap();
            std::thread::spawn(move || capabilities::clone_sender(&recoverable).unwrap())
                .join()
                .unwrap();
        }
        assert_eq!(count(), before, "abandoned scopes leaked descriptors");
    }

    fn selected_signals_return_typed_facts() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, receiver) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter =
                capabilities::after_fork(&receiver, ProcessEventOptions::default()).unwrap();
            // SAFETY: This signal targets only the fixture process owning the waiter.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
            let events = capabilities::wait(&waiter, Some(1_000_000_000)).unwrap();
            assert!(events.iter().any(|event| matches!(
                event,
                Event::SignalObserved(ripht_host::process::events::ObservedSignal::Interrupt)
            )));
            capabilities::close(&waiter).unwrap();
            0
        });
        assert_eq!(child.wait(), 0);
    }

    fn simultaneous_work_precedes_signal() {
        let _scope = CapabilityScope::enter().unwrap();
        let (sender, receiver) = capabilities::create_channel().unwrap();
        let mut child = fork(|| {
            let waiter =
                capabilities::after_fork(&receiver, ProcessEventOptions::default()).unwrap();
            capabilities::notify(&sender).unwrap();
            // SAFETY: Only the fixture process owning the waiter receives this signal.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
            let events = capabilities::wait(&waiter, Some(0)).unwrap();
            let Event::WorkReady { token } = &events[0] else {
                panic!("work must precede signals");
            };
            assert!(matches!(
                events[1],
                Event::SignalObserved(ripht_host::process::events::ObservedSignal::Interrupt)
            ));
            capabilities::consume_work(&waiter, token).unwrap();
            capabilities::close(&waiter).unwrap();
            0
        });
        assert_eq!(child.wait(), 0);
    }

    fn channel() -> (UnixStream, UnixStream) {
        let pair = UnixStream::pair().unwrap();
        for socket in [&pair.0, &pair.1] {
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
        }
        pair
    }

    fn sibling_sender_ids_cannot_alias_matching_slots() {
        let _scope = CapabilityScope::enter().unwrap();
        let (sender, _) = capabilities::create_channel().unwrap();
        let (mut parent, mut child_control) = channel();
        let mut first = fork(|| {
            let duplicate = capabilities::clone_sender(&sender).unwrap();
            child_control
                .write_all(&(duplicate.len() as u16).to_be_bytes())
                .unwrap();
            child_control.write_all(duplicate.as_bytes()).unwrap();
            0
        });
        let mut length = [0; 2];
        parent.read_exact(&mut length).unwrap();
        let mut bytes = vec![0; usize::from(u16::from_be_bytes(length))];
        parent.read_exact(&mut bytes).unwrap();
        let sibling_id = String::from_utf8(bytes).unwrap();
        assert_eq!(first.wait(), 0);
        let mut second = fork(|| {
            let local = capabilities::clone_sender(&sender).unwrap();
            assert_eq!(
                capabilities::notify(&sibling_id).unwrap_err().reason(),
                "wrong_process"
            );
            assert_eq!(
                capabilities::close(&sibling_id).unwrap_err().reason(),
                "wrong_process"
            );
            assert!(capabilities::notify(&local).is_ok());
            capabilities::close(&local).unwrap();
            0
        });
        assert_eq!(second.wait(), 0);
    }

    fn recoverable_claim_excludes_live_owner_and_allows_retry() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, receiver) = capabilities::create_recoverable_channel().unwrap();
        let (mut parent, mut owner_control) = channel();
        let mut owner = fork(|| {
            let waiter = capabilities::after_fork(&receiver, options()).unwrap();
            assert_eq!(
                capabilities::after_fork(&receiver, options())
                    .unwrap_err()
                    .reason(),
                "receiver_consumed"
            );
            owner_control.write_all(&[1]).unwrap();
            owner_control.read_exact(&mut [0]).unwrap();
            capabilities::close(&waiter).unwrap();
            0
        });
        parent.read_exact(&mut [0]).unwrap();
        // Closing a sibling's copy must not release the owner's process lock.
        let mut closer = fork(|| {
            capabilities::close(&receiver).unwrap();
            0
        });
        assert_eq!(closer.wait(), 0);
        let (mut parent_retry, mut retry_control) = channel();
        let mut contender = fork(|| {
            let error = capabilities::after_fork(&receiver, options()).unwrap_err();
            assert_eq!(error.reason(), "receiver_in_use");
            assert!(!error.receiver_consumed());
            retry_control.write_all(&[1]).unwrap();
            retry_control.read_exact(&mut [0]).unwrap();
            let waiter = capabilities::after_fork(&receiver, options()).unwrap();
            capabilities::close(&waiter).unwrap();
            0
        });
        parent_retry.read_exact(&mut [0]).unwrap();
        parent.write_all(&[1]).unwrap();
        assert_eq!(owner.wait(), 0);
        parent_retry.write_all(&[1]).unwrap();
        assert_eq!(contender.wait(), 0);
    }

    fn killed_owner_preserves_pending_work_and_consumed_work_recovery() {
        use std::os::unix::fs::FileExt;
        let _scope = CapabilityScope::enter().unwrap();
        let (sender, receiver) = capabilities::create_recoverable_channel().unwrap();
        let durable = tempfile::tempfile().unwrap();
        for consume in [false, true] {
            durable.write_all_at(&[1], 0).unwrap();
            capabilities::notify(&sender).unwrap();
            let (mut parent, mut child_control) = channel();
            let mut owner = fork(|| {
                let waiter = capabilities::after_fork(&receiver, options()).unwrap();
                if consume {
                    let events = capabilities::wait(&waiter, Some(0)).unwrap();
                    let Event::WorkReady { token } = &events[0] else {
                        panic!("expected durable wake")
                    };
                    capabilities::consume_work(&waiter, token).unwrap();
                }
                child_control.write_all(&[1]).unwrap();
                child_control.read_exact(&mut [0]).unwrap();
                0
            });
            parent.read_exact(&mut [0]).unwrap();
            // SAFETY: This unreaped fixture child is owned by `owner` and confirmed ready.
            assert_eq!(unsafe { libc::kill(owner.0, libc::SIGKILL) }, 0);
            let status = owner.wait_status();
            assert!(libc::WIFSIGNALED(status));
            assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
            let mut replacement = fork(|| {
                let waiter = capabilities::after_fork(&receiver, options()).unwrap();
                let events = capabilities::wait(&waiter, Some(0)).unwrap();
                let work = events.iter().find_map(|event| match event {
                    Event::WorkReady { token } => Some(token),
                    _ => None,
                });
                assert_eq!(work.is_some(), !consume);
                if let Some(token) = work {
                    capabilities::consume_work(&waiter, token).unwrap();
                }
                // Recovery reconciles durable state even when its predecessor consumed
                // the hint immediately before crashing.
                let mut pending = [0];
                durable.read_exact_at(&mut pending, 0).unwrap();
                assert_eq!(pending, [1]);
                durable.write_all_at(&[0], 0).unwrap();
                capabilities::close(&waiter).unwrap();
                0
            });
            assert_eq!(replacement.wait(), 0);
        }
    }

    fn recoverable_constructor_failure_releases_lease() {
        let _scope = CapabilityScope::enter().unwrap();
        let (_, first) = capabilities::create_channel().unwrap();
        let (_, receiver) = capabilities::create_recoverable_channel().unwrap();
        let mut failing = fork(|| {
            let waiter = capabilities::after_fork(&first, ProcessEventOptions::default()).unwrap();
            let error =
                capabilities::after_fork(&receiver, ProcessEventOptions::default()).unwrap_err();
            assert_eq!(error.reason(), "signal_authority_in_use");
            assert!(error.receiver_consumed());
            capabilities::close(&waiter).unwrap();
            0
        });
        assert_eq!(failing.wait(), 0);
        let mut replacement = fork(|| {
            let waiter =
                capabilities::after_fork(&receiver, ProcessEventOptions::default()).unwrap();
            capabilities::close(&waiter).unwrap();
            0
        });
        assert_eq!(replacement.wait(), 0);
    }

    fn refork_cleanup_cannot_release_live_ancestor_lease() {
        let _scope = CapabilityScope::enter().unwrap();
        let (sender, receiver) = capabilities::create_recoverable_channel().unwrap();
        let (mut parent, mut owner_control) = channel();
        let mut owner = fork(|| {
            let waiter = capabilities::after_fork(&receiver, options()).unwrap();
            let mut descendant = fork(|| {
                // A sender callback also retires inherited waiter state on this thread.
                capabilities::notify(&sender).unwrap();
                assert_eq!(
                    capabilities::wait(&waiter, Some(0)).unwrap_err().reason(),
                    "wrong_process"
                );
                0
            });
            assert_eq!(descendant.wait(), 0);
            owner_control.write_all(&[1]).unwrap();
            owner_control.read_exact(&mut [0]).unwrap();
            capabilities::close(&waiter).unwrap();
            0
        });
        parent.read_exact(&mut [0]).unwrap();
        let mut contender = fork(|| {
            assert_eq!(
                capabilities::after_fork(&receiver, options())
                    .unwrap_err()
                    .reason(),
                "receiver_in_use"
            );
            0
        });
        assert_eq!(contender.wait(), 0);
        parent.write_all(&[1]).unwrap();
        assert_eq!(owner.wait(), 0);
    }

    type Case = (&'static str, fn());

    pub fn run() {
        let cases: [Case; 15] = [
            (
                "sibling sender provenance",
                sibling_sender_ids_cannot_alias_matching_slots,
            ),
            (
                "recoverable claim contention and retry",
                recoverable_claim_excludes_live_owner_and_allows_retry,
            ),
            (
                "killed owner durable wake recovery",
                killed_owner_preserves_pending_work_and_consumed_work_recovery,
            ),
            (
                "recoverable construction failure",
                recoverable_constructor_failure_releases_lease,
            ),
            (
                "refork retains ancestor lease",
                refork_cleanup_cannot_release_live_ancestor_lease,
            ),
            (
                "sender inheritance and work tokens",
                sender_inheritance_and_work_tokens,
            ),
            (
                "sibling sole receiver claim",
                siblings_cannot_claim_the_same_receiver,
            ),
            (
                "failed constructor consumes receiver",
                failed_constructor_consumes_receiver,
            ),
            (
                "refork waiter invalidation",
                refork_rejects_waiter_and_preserves_parent_waiter,
            ),
            ("watch token ownership", watch_tokens_are_bound_and_retired),
            ("final sender closure", final_sender_closure_is_observed),
            (
                "abandoned scope descriptor cleanup",
                abandoned_scopes_release_descriptors,
            ),
            (
                "typed signal observations",
                selected_signals_return_typed_facts,
            ),
            (
                "simultaneous work and signal",
                simultaneous_work_precedes_signal,
            ),
            (
                "exact process exit",
                process_exit_returns_the_exact_watch_token,
            ),
        ];
        for (name, case) in cases {
            case();
            eprintln!("process_capabilities: {name} passed");
        }
    }
}

fn main() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    native::run();
}
