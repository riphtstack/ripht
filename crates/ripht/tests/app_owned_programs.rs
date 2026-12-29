//! A served app beside programs its executable started: `main` starts a program
//! before it dispatches, the host starts a service, and PHP starts programs from
//! the workers.
//!
//! The binary is its own worker, so the host, the worker template and every
//! executed worker run `main` and start their own program.

#[cfg(unix)]
mod native {
    use std::error::Error;
    use std::fs;
    use std::net::SocketAddr;
    use std::num::NonZeroU64;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use ripht::advanced::process::{OwnedProcessRegistry, ProcessLaunchSpec, ProcessWait};
    use ripht::advanced::serve::managed_service::{Config, Service};
    use ripht::process::ProcessSignal;
    use ripht::{App, PhpNamespace, ProcessModel, ShutdownRequest};
    use tokio::runtime::Runtime;

    use crate::support::serve_fixture::{request, response_body};

    type Outcome<T = ()> = Result<T, Box<dyn Error>>;

    /// Names the application root for the workers.
    const ROOT_ENV: &str = "RIPHT_TEST_OWNED_PROGRAMS_ROOT";

    const LIMIT: Duration = Duration::from_secs(20);

    /// How many files the server may open when it starts, which it raises.
    const OPEN_FILES: libc::rlim_t = 300;

    const INDEX: &str = r"<?php
echo implode(' ', [
    getmypid(),
    Ripht\Test\Native\stop_a_program(),
    Ripht\Test\Native\leave_a_program_running(),
    Ripht\Test\Native\program_from_main_runs() ? 'running' : 'ended',
    posix_getrlimit(POSIX_RLIMIT_NOFILE)[0],
    trim(shell_exec('ulimit -n')),
]);
";

    pub fn main() -> Outcome {
        let registry = OwnedProcessRegistry::default();
        let program = registry.launch(sleeping())?.identity().pid().get();

        if let Some(root) = std::env::var_os(ROOT_ENV) {
            let dispatched = ripht::worker::dispatch_with(&app(&PathBuf::from(root), program)?)?;

            assert!(dispatched, "only a worker finds the root");

            return Ok(());
        }

        let project = tempfile::tempdir()?;

        fs::create_dir(project.path().join("public"))?;
        fs::write(project.path().join("composer.json"), "{}")?;
        fs::write(project.path().join("public/index.php"), INDEX)?;

        // SAFETY: this process runs one thread. The workers inherit the name.
        unsafe { std::env::set_var(ROOT_ENV, project.path()) };
        set_open_file_limit(OPEN_FILES)?;

        Runtime::new()?.block_on(async {
            let service = Service::launch(Config::new(sleeping(), NonZeroU64::MIN)).await?;
            let supervised = service.status.borrow().root.pid().get();

            for model in [ProcessModel::Fork, ProcessModel::Exec] {
                a_worker_ends_only_the_programs_it_started(project.path(), program, model).await?;

                assert!(is_alive(program) && is_alive(supervised));
            }

            Ok(())
        })
    }

    fn sleeping() -> ProcessLaunchSpec {
        ProcessLaunchSpec::new("sleep").arguments(["60"])
    }

    fn app(root: &Path, program: u32) -> Outcome<App> {
        let native = PhpNamespace::new("Ripht\\Test\\Native")?;

        Ok(App::discover(root)?.functions([
            native.function("stop_a_program", [], stop_a_program)?,
            native.function("leave_a_program_running", [], leave_a_program_running)?,
            native.function("program_from_main_runs", [], move || is_alive(program))?,
        ])?)
    }

    /// Starts a program, kills it and returns the signal that ended it.
    fn stop_a_program() -> i64 {
        let registry = OwnedProcessRegistry::default();
        let program = registry.launch(sleeping()).unwrap().identity();

        registry.signal(program, ProcessSignal::Kill).unwrap();

        loop {
            match registry.poll(program).unwrap() {
                ProcessWait::Running => std::thread::sleep(Duration::from_millis(1)),
                ProcessWait::Exited { signal, .. } => return signal.unwrap().into(),
                ProcessWait::Unknown => unreachable!("this registry launched the program"),
            }
        }
    }

    /// Starts a program that only the end of this worker stops.
    fn leave_a_program_running() -> i64 {
        let registry = OwnedProcessRegistry::default();
        let program = registry.launch(sleeping()).unwrap().identity();

        std::mem::forget(registry);

        program.pid().get().into()
    }

    async fn a_worker_ends_only_the_programs_it_started(
        root: &Path,
        program: u32,
        model: ProcessModel,
    ) -> Outcome {
        let server = app(root, program)?
            .serve("127.0.0.1:0")
            .workers(1)
            .max_requests(1)
            .process_model(model)
            .start()
            .await?;

        assert!(open_file_limit()?.rlim_cur > OPEN_FILES);
        assert_eq!(limit_of_a_program(root).await?, OPEN_FILES.to_string());

        for _ in 0..3 {
            let (worker, left_running) = serve_one(server.local_address()).await?;

            wait_for_end(worker).await?;
            wait_for_end(left_running).await?;
        }

        server.shutdown(ShutdownRequest::forced(None)).await?;

        Ok(())
    }

    /// The worker that responded, and the program it left running.
    async fn serve_one(address: SocketAddr) -> Outcome<(u32, u32)> {
        let body = String::from_utf8(response_body(&request(address, "/").await?)?)?;
        let [
            worker,
            stopped,
            left_running,
            from_main,
            limit,
            program_limit,
        ] = body
            .split(' ')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| body.clone())?;

        assert_eq!((stopped, from_main), ("9", "running"), "{body}");

        let open_files = OPEN_FILES.to_string();

        assert_eq!((limit, program_limit), (&*open_files, &*open_files));

        Ok((worker.parse()?, left_running.parse()?))
    }

    /// How many files a program may open that the host starts while it serves.
    async fn limit_of_a_program(root: &Path) -> Outcome<String> {
        let reported = root.join("limit");
        let registry = OwnedProcessRegistry::default();
        let program = registry
            .launch(ProcessLaunchSpec::new("sh").arguments([
                "-c",
                "ulimit -n > \"$0\"",
                &reported.to_string_lossy(),
            ]))?
            .identity();

        while let ProcessWait::Running = registry.poll(program)? {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        Ok(fs::read_to_string(reported)?.trim().to_owned())
    }

    fn open_file_limit() -> Outcome<libc::rlimit> {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };

        // SAFETY: `limit` is a live, writable `rlimit`.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }

        Ok(limit)
    }

    fn set_open_file_limit(open_files: libc::rlim_t) -> Outcome {
        let limit = libc::rlimit {
            rlim_cur: open_files,
            ..open_file_limit()?
        };

        // SAFETY: `limit` is a live `rlimit`.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }

        Ok(())
    }

    fn is_alive(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    async fn wait_for_end(pid: u32) -> Outcome {
        let deadline = Instant::now() + LIMIT;

        while is_alive(pid) {
            if Instant::now() > deadline {
                return Err(format!("process {pid} still runs").into());
            }

            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        Ok(())
    }
}

#[cfg(unix)]
mod support;

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::main()
}

#[cfg(not(unix))]
fn main() {}
