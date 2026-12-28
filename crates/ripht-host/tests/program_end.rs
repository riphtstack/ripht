//! A program that ends takes the process groups it launched with it, and a
//! forked copy of it leaves them alone.

#[cfg(unix)]
mod native {
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::num::NonZeroU64;
    use std::process::{Child, Command, ExitCode, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    use ripht_host::managed_service::{Config, Service};
    use ripht_host::process::{
        OwnedProcessRegistry, ProcessLaunchSpec, ProcessSignal, ProcessWait,
    };

    const HANG_LIMIT: Duration = Duration::from_secs(10);

    /// A leader with a second process in its group.
    const TREE: &str = "sleep 60 & echo ready; exec sleep 60";

    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Return,
        Panic,
        /// `exit` runs no destructor.
        Exit,
        /// `exit` while another thread is launching.
        ExitDuringLaunches,
        Service,
        /// Linux ends the child itself, and nothing below it.
        #[cfg(target_os = "linux")]
        Killed,
    }

    impl Ending {
        const ALL: &[Self] = &[
            Self::Return,
            Self::Panic,
            Self::Exit,
            Self::ExitDuringLaunches,
            Self::Service,
            #[cfg(target_os = "linux")]
            Self::Killed,
        ];

        fn run(self) {
            let registry = OwnedProcessRegistry::default();

            match self {
                Self::Return => launch(&registry, TREE),
                Self::Panic => {
                    launch(&registry, TREE);

                    panic!("the program fails");
                }
                Self::Exit => {
                    launch(&registry, TREE);

                    std::process::exit(0);
                }
                Self::ExitDuringLaunches => {
                    launch(&registry, TREE);

                    std::thread::spawn(move || {
                        loop {
                            let _ =
                                registry.launch(ProcessLaunchSpec::new("sleep").arguments(["20"]));
                        }
                    });
                    std::thread::sleep(Duration::from_millis(20));
                    std::process::exit(0);
                }
                Self::Service => launch_service(),
                #[cfg(target_os = "linux")]
                Self::Killed => {
                    launch(&registry, "echo ready; exec sleep 60");

                    // SAFETY: the signal ends this program.
                    unsafe { libc::raise(libc::SIGKILL) };
                }
            }
        }
    }

    pub fn run() -> ExitCode {
        let mut arguments = std::env::args().skip(1);

        match arguments.next().as_deref() {
            Some("--end-by") => {
                let name = arguments.next().expect("ending");

                Ending::ALL
                    .iter()
                    .find(|ending| format!("{ending:?}") == name)
                    .expect("known ending")
                    .run();

                return ExitCode::SUCCESS;
            }
            Some("--forked-copy") => return drop_a_forked_copy(),
            _ => {}
        }

        let mut results = vec![("a forked copy".to_string(), leaves_its_parent_the_group())];

        for ending in Ending::ALL {
            results.push((format!("{ending:?}"), leaves_nothing_behind(*ending)));
        }

        let mut code = ExitCode::SUCCESS;

        for (case, result) in results {
            match result {
                Ok(()) => println!("program_end: {case} ok"),
                Err(error) => {
                    println!("program_end: {case} FAILED: {error}");

                    code = ExitCode::FAILURE;
                }
            }
        }

        code
    }

    fn leaves_its_parent_the_group() -> io::Result<()> {
        let output = Command::new(std::env::current_exe()?)
            .arg("--forked-copy")
            .stdin(Stdio::null())
            .output()?;

        if output.status.success() {
            return Ok(());
        }

        Err(io::Error::other(
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ))
    }

    /// Drops the registry in a forked copy, then ends the child with `SIGTERM`
    /// to see that no signal came first.
    fn drop_a_forked_copy() -> ExitCode {
        let registry = OwnedProcessRegistry::default();
        let child = registry
            .launch(ProcessLaunchSpec::new("sleep").arguments(["60"]))
            .expect("launch the child")
            .identity();

        // SAFETY: the copy only drops its registry and leaves without running
        // anything else of this program.
        let copy = unsafe { libc::fork() };

        if copy == 0 {
            drop(registry);

            // SAFETY: ends the copy at once.
            unsafe { libc::_exit(0) };
        }

        // SAFETY: `copy` is this program's own child.
        assert_eq!(
            unsafe { libc::waitpid(copy, std::ptr::null_mut(), 0) },
            copy
        );

        registry
            .signal(child, ProcessSignal::Terminate)
            .expect("signal the child");

        let ended = loop {
            match registry.poll(child).expect("poll the child") {
                ProcessWait::Running => std::thread::sleep(Duration::from_millis(1)),
                ended => break ended,
            }
        };

        println!("{ended:?}");

        ExitCode::from(u8::from(
            !matches!(ended, ProcessWait::Exited { signal: Some(signal), .. } if signal == libc::SIGTERM),
        ))
    }

    /// Every process of the group holds the program's output pipe, so the pipe
    /// closes when the last one has ended.
    fn leaves_nothing_behind(ending: Ending) -> io::Result<()> {
        let mut program = Command::new(std::env::current_exe()?)
            .args(["--end-by", &format!("{ending:?}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut group = BufReader::new(program.stdout.take().expect("piped stdout"));
        let leader = started_leader(&mut group)?;

        end(&mut program)?;

        let (closed, all_ended) = mpsc::channel();

        std::thread::spawn(move || closed.send(group.read_to_end(&mut Vec::new())));

        if let Ok(read) = all_ended.recv_timeout(HANG_LIMIT) {
            return read.map(|_| ());
        }

        // SAFETY: the open pipe shows that the group still has a member, which
        // keeps its number from naming another group.
        unsafe { libc::kill(-leader, libc::SIGKILL) };

        Err(io::Error::other(format!(
            "process group {leader} outlived the program"
        )))
    }

    /// Reads the leader's PID from the program and `ready` from its group.
    fn started_leader(group: &mut impl BufRead) -> io::Result<libc::pid_t> {
        let mut leader = None;
        let mut ready = false;

        while leader.is_none() || !ready {
            let mut line = String::new();

            if group.read_line(&mut line)? == 0 {
                return Err(io::Error::other("the program ended before its child ran"));
            }

            match line.trim_end().strip_prefix("leader ") {
                Some(pid) => leader = Some(pid.parse().map_err(io::Error::other)?),
                None => ready = true,
            }
        }

        Ok(leader.expect("read above"))
    }

    fn end(program: &mut Child) -> io::Result<()> {
        drop(program.stdin.take());

        program.wait().map(|_| ())
    }

    fn launch(registry: &OwnedProcessRegistry, script: &str) {
        let launched = registry
            .launch(ProcessLaunchSpec::new("/bin/sh").arguments(["-c", script]))
            .expect("launch the group");

        wait_for_the_end(launched.identity().pid().get());
    }

    /// Ends the runtime, and the service with it, while its handles are alive.
    fn launch_service() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let configuration = Config::new(
            ProcessLaunchSpec::new("/bin/sh").arguments(["-c", TREE]),
            NonZeroU64::MIN,
        );
        let service = runtime
            .block_on(Service::launch(configuration))
            .expect("launch the service");
        let leader = service.status.borrow().root.pid().get();

        wait_for_the_end(leader);
        drop(runtime);
    }

    fn wait_for_the_end(leader: u32) {
        println!("leader {leader}");
        io::stdout().flush().expect("publish the leader");
        io::stdin()
            .read_to_end(&mut Vec::new())
            .expect("wait for the test");
    }
}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    native::run()
}

#[cfg(not(unix))]
fn main() {}
