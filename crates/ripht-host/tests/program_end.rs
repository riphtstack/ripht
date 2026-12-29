//! A program that ends takes the process groups it launched with it, and a
//! forked copy of it leaves them alone.

#[cfg(unix)]
mod native {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::num::NonZeroU64;
    use std::process::{Child, ChildStdout, Command, ExitCode, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use ripht_host::managed_service::{Config, Service};
    #[cfg(target_os = "linux")]
    use ripht_host::managed_service::{Phase, Stop};
    #[cfg(target_os = "macos")]
    use ripht_host::process::ProcessRegistryError;
    use ripht_host::process::{
        OwnedProcessRegistry, ProcessLaunchSpec, ProcessSignal, ProcessWait,
    };

    const HANG_LIMIT: Duration = Duration::from_secs(10);

    /// A leader with a second process in its group.
    const TREE: &str = "sleep 60 & echo ready; exec sleep 60";

    /// A leader with a second process that reports the signal that ends it.
    const REPORTING_TREE: &str = "sh -c 'trap \"echo stopped; exit\" TERM; echo ready; \
        while :; do sleep 0.01; done' & exec sleep 60";

    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;

    static REFUSES_ALLOCATIONS: AtomicBool = AtomicBool::new(false);

    /// The system's allocator, until [`refuse_allocations`] runs. From then on
    /// using it ends the program with a failure.
    struct Allocator;

    impl Allocator {
        fn ensure_allowed() {
            if REFUSES_ALLOCATIONS.load(Ordering::Relaxed) {
                // SAFETY: ends this program without running any more code.
                unsafe { libc::_exit(1) };
            }
        }
    }

    // SAFETY: every call goes to the system's allocator unchanged.
    unsafe impl GlobalAlloc for Allocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            Self::ensure_allowed();

            // SAFETY: the caller keeps `alloc`'s contract.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
            Self::ensure_allowed();

            // SAFETY: the caller keeps `dealloc`'s contract.
            unsafe { System.dealloc(memory, layout) }
        }
    }

    extern "C" fn refuse_allocations() {
        REFUSES_ALLOCATIONS.store(true, Ordering::Relaxed);
    }

    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Return,
        Panic,
        /// `exit` runs no destructor.
        Exit,
        /// `exit` in a signal handler that interrupted the allocator, whose lock
        /// is never released then.
        ExitWithoutAllocator,
        /// `exit` while another thread is launching.
        ExitDuringLaunches,
        /// `exit` with a handler that launches after the groups were killed.
        ExitThenLaunch,
        /// `_exit` right after the registry is dropped.
        Dropped,
        Service,
        /// A registry and a service end when no thread can start.
        #[cfg(target_os = "linux")]
        NoThreadLeft,
        /// Linux ends the child itself, and nothing below it.
        #[cfg(target_os = "linux")]
        Killed,
    }

    impl Ending {
        const ALL: &[Self] = &[
            Self::Return,
            Self::Panic,
            Self::Exit,
            Self::ExitWithoutAllocator,
            Self::ExitDuringLaunches,
            Self::ExitThenLaunch,
            Self::Dropped,
            Self::Service,
            #[cfg(target_os = "linux")]
            Self::NoThreadLeft,
            #[cfg(target_os = "linux")]
            Self::Killed,
        ];

        fn is_success(self) -> bool {
            match self {
                Self::Return
                | Self::Exit
                | Self::ExitWithoutAllocator
                | Self::ExitDuringLaunches
                | Self::ExitThenLaunch
                | Self::Dropped
                | Self::Service => true,
                Self::Panic => false,
                #[cfg(target_os = "linux")]
                Self::NoThreadLeft => true,
                #[cfg(target_os = "linux")]
                Self::Killed => false,
            }
        }

        fn run(self) {
            let registry = OwnedProcessRegistry::default();

            match self {
                Self::Return => {
                    launch(&registry, TREE);
                }
                Self::Panic => {
                    launch(&registry, TREE);

                    panic!("the program fails");
                }
                Self::Exit => {
                    launch(&registry, TREE);

                    std::process::exit(0);
                }
                Self::ExitWithoutAllocator => {
                    launch(&registry, TREE);

                    // SAFETY: handlers run in reverse order, so this one runs
                    // right before the one that the launch registered.
                    assert_eq!(unsafe { libc::atexit(refuse_allocations) }, 0);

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
                Self::ExitThenLaunch => {
                    // SAFETY: handlers run in reverse order, so this one runs
                    // after the one that the first launch registers.
                    assert_eq!(unsafe { libc::atexit(launch_at_exit) }, 0);

                    launch(&registry, TREE);

                    std::process::exit(0);
                }
                Self::Dropped => {
                    launch(&registry, TREE);
                    drop(registry);

                    // SAFETY: ends this program without running any more code.
                    unsafe { libc::_exit(0) };
                }
                Self::Service => launch_service(),
                #[cfg(target_os = "linux")]
                Self::NoThreadLeft => {
                    let leader = launch(&registry, TREE);

                    refuse_threads();
                    drop(registry);

                    // SAFETY: only asks whether `leader` still is a child.
                    assert_eq!(
                        unsafe { libc::waitpid(leader, std::ptr::null_mut(), libc::WNOHANG) },
                        -1,
                        "the leader was not reaped"
                    );

                    stop_service();
                }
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
            Some("--forked-copy") => return end_a_forked_copy(),
            Some("--reaped-leader") => return end_after_reaping_the_leader(),
            _ => {}
        }

        let mut results = vec![
            ("a forked copy".to_string(), leaves_its_parent_the_group()),
            ("a reaped leader".to_string(), leaves_a_reaped_group_alone()),
        ];

        #[cfg(target_os = "macos")]
        results.push((
            "a refused child".to_string(),
            leaves_no_refused_child_behind(),
        ));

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
    fn end_a_forked_copy() -> ExitCode {
        let registry = OwnedProcessRegistry::default();
        let child = registry
            .launch(ProcessLaunchSpec::new("sleep").arguments(["60"]))
            .expect("launch the child")
            .identity();

        // SAFETY: the copy only drops its registry and exits.
        let copy = unsafe { libc::fork() };

        if copy == 0 {
            drop(registry);

            std::process::exit(0);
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

    /// Nothing reserves the group's number once the program itself has reaped
    /// the leader, so `exit` must not signal it.
    fn leaves_a_reaped_group_alone() -> io::Result<()> {
        let (mut program, mut group, leader) = start(&["--reaped-leader"])?;
        let mut rest = String::new();

        end(&mut program)?;

        // SAFETY: the group's second process runs until this signal ends it.
        unsafe { libc::kill(-leader, libc::SIGTERM) };

        group.read_to_string(&mut rest)?;

        if rest.contains("stopped") {
            return Ok(());
        }

        Err(io::Error::other(format!(
            "`exit` killed process group {leader}"
        )))
    }

    fn end_after_reaping_the_leader() -> ExitCode {
        let registry = OwnedProcessRegistry::default();
        let leader = launch(&registry, REPORTING_TREE);

        // SAFETY: `leader` is this program's own child.
        unsafe {
            assert_eq!(libc::kill(leader, libc::SIGKILL), 0);
            assert_eq!(libc::waitpid(leader, std::ptr::null_mut(), 0), leader);
        }

        std::process::exit(0);
    }

    /// macOS does not tell when a set-user-ID program such as `top` started.
    #[cfg(target_os = "macos")]
    fn leaves_no_refused_child_behind() -> io::Result<()> {
        let (launched, launch) = mpsc::channel();

        std::thread::spawn(move || {
            let endless = ProcessLaunchSpec::new("/usr/bin/top")
                .arguments(["-l", "0"])
                .capture_output(true);

            launched.send(OwnedProcessRegistry::default().launch(endless))
        });

        let refused = launch.recv_timeout(HANG_LIMIT).map_err(io::Error::other)?;

        if !matches!(refused, Err(ProcessRegistryError::Spawn { .. })) {
            return Err(io::Error::other(format!("the launch gave {refused:?}")));
        }

        // SAFETY: only asks whether this program has a child.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            -1 => Ok(()),
            _ => Err(io::Error::other("the refused child is left")),
        }
    }

    extern "C" fn launch_at_exit() {
        let registry = OwnedProcessRegistry::default();

        if registry.launch(ProcessLaunchSpec::new("true")).is_ok() {
            // SAFETY: ends this program without running any more code.
            unsafe { libc::_exit(1) };
        }
    }

    /// Every process of the group holds the program's output pipe, so the pipe
    /// closes when the last one has ended.
    fn leaves_nothing_behind(ending: Ending) -> io::Result<()> {
        let (mut program, mut group, leader) = start(&["--end-by", &format!("{ending:?}")])?;

        let status = end(&mut program)?;

        if status.success() != ending.is_success() {
            return Err(io::Error::other(format!("the program ended with {status}")));
        }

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

    /// Starts this program with `arguments` and waits until its group runs.
    fn start(arguments: &[&str]) -> io::Result<(Child, BufReader<ChildStdout>, libc::pid_t)> {
        let mut program = Command::new(std::env::current_exe()?)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut group = BufReader::new(program.stdout.take().expect("piped stdout"));
        let leader = started_leader(&mut group)?;

        Ok((program, group, leader))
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

    fn end(program: &mut Child) -> io::Result<ExitStatus> {
        drop(program.stdin.take());

        program.wait()
    }

    fn launch(registry: &OwnedProcessRegistry, script: &str) -> libc::pid_t {
        let launched = registry
            .launch(ProcessLaunchSpec::new("/bin/sh").arguments(["-c", script]))
            .expect("launch the group");

        let leader = launched.identity().pid().get();

        wait_for_the_end(leader);

        leader as libc::pid_t
    }

    /// Ends the runtime, and the service with it, while its handles are alive.
    fn launch_service() {
        let (runtime, service) = started_service();
        let leader = service.status.borrow().root.pid().get();

        wait_for_the_end(leader);
        drop(runtime);
    }

    fn started_service() -> (tokio::runtime::Runtime, Service) {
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

        (runtime, service)
    }

    #[cfg(target_os = "linux")]
    fn stop_service() {
        let (runtime, service) = started_service();
        let completion = runtime.block_on(async {
            service
                .control
                .request_stop(Stop::Forced)
                .await
                .expect("stop the service");
            service.completion.await.expect("the service completes")
        });

        assert_eq!(completion.status.phase, Phase::Stopped);
    }

    /// Leaves this program less memory than the stack of one more thread needs.
    #[cfg(target_os = "linux")]
    fn refuse_threads() {
        let used = std::fs::read_to_string("/proc/self/statm")
            .expect("read the memory in use")
            .split(' ')
            .next()
            .and_then(|pages| pages.parse::<libc::rlim_t>().ok())
            .expect("pages in use");
        // SAFETY: only reads a constant of the system.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as libc::rlim_t;
        let limit = libc::rlimit {
            rlim_cur: used * page + (1 << 20),
            rlim_max: libc::RLIM_INFINITY,
        };

        // SAFETY: `limit` is a live `rlimit`.
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const limit) },
            0
        );
        assert!(std::thread::Builder::new().spawn(|| {}).is_err());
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
