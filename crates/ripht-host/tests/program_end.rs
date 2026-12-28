//! A program that ends takes the process groups it launched with it.
//!
//! Every process of a group holds this test's pipe, so the pipe closes when
//! the last one has ended.

#[cfg(unix)]
mod native {
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::num::NonZeroU64;
    use std::process::{Child, Command, ExitCode, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    use ripht_host::managed_service::{Config, Service};
    use ripht_host::process::{OwnedProcessRegistry, ProcessLaunchSpec};

    const HANG_LIMIT: Duration = Duration::from_secs(10);

    /// A leader with a second process in its group.
    const TREE: &str = "sleep 60 & echo ready; exec sleep 60";

    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Return,
        Panic,
        Service,
    }

    impl Ending {
        const ALL: &[Self] = &[Self::Return, Self::Panic, Self::Service];

        fn run(self) {
            let registry = OwnedProcessRegistry::default();

            match self {
                Self::Return => launch(&registry, TREE),
                Self::Panic => {
                    launch(&registry, TREE);

                    panic!("the program fails");
                }
                Self::Service => launch_service(),
            }
        }
    }

    pub fn run() -> ExitCode {
        let mut arguments = std::env::args().skip(1);

        if arguments.next().as_deref() == Some("--end-by") {
            let name = arguments.next().expect("ending");

            Ending::ALL
                .iter()
                .find(|ending| format!("{ending:?}") == name)
                .expect("known ending")
                .run();

            return ExitCode::SUCCESS;
        }

        let mut failed = false;

        for ending in Ending::ALL {
            match leaves_nothing_behind(*ending) {
                Ok(()) => println!("program_end: {ending:?} ok"),
                Err(error) => {
                    println!("program_end: {ending:?} FAILED: {error}");

                    failed = true;
                }
            }
        }

        ExitCode::from(u8::from(failed))
    }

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
