//! A served app beside programs its executable started: `main` starts a program
//! and a service before it dispatches, and PHP starts programs from the
//! workers.
//!
//! The binary is its own worker, so the host, the worker template and every
//! executed worker run `main` and start their own program and service.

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

    const INDEX: &str = r"<?php
echo implode(' ', [
    getmypid(),
    Ripht\Test\Native\stop_a_program(),
    Ripht\Test\Native\leave_a_program_running(),
    Ripht\Test\Native\programs_from_main_run() ? 'running' : 'ended',
]);
";

    pub fn main() -> Outcome {
        let programs = Programs::start()?;

        if let Some(root) = std::env::var_os(ROOT_ENV) {
            let dispatched = ripht::worker::dispatch_with(&app(&PathBuf::from(root), &programs)?)?;

            assert!(dispatched, "only a worker finds the root");

            return Ok(());
        }

        let project = tempfile::tempdir()?;

        fs::create_dir(project.path().join("public"))?;
        fs::write(project.path().join("composer.json"), "{}")?;
        fs::write(project.path().join("public/index.php"), INDEX)?;

        // SAFETY: this process runs one thread. The workers inherit the name.
        unsafe { std::env::set_var(ROOT_ENV, project.path()) };

        Runtime::new()?.block_on(async {
            for model in [ProcessModel::Fork, ProcessModel::Exec] {
                a_worker_ends_only_the_programs_it_started(project.path(), &programs, model)
                    .await?;
            }

            Ok(())
        })
    }

    /// A program and a service that run as long as the process that started
    /// them.
    struct Programs {
        _registry: OwnedProcessRegistry,
        _service: Service,
        /// Runs the service's supervisor.
        _runtime: Runtime,
        pids: [u32; 2],
    }

    impl Programs {
        fn start() -> Outcome<Self> {
            let registry = OwnedProcessRegistry::default();
            let program = registry.launch(sleeping())?.identity().pid().get();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let service =
                runtime.block_on(Service::launch(Config::new(sleeping(), NonZeroU64::MIN)))?;
            let supervised = service.status.borrow().root.pid().get();

            Ok(Self {
                _registry: registry,
                _service: service,
                _runtime: runtime,
                pids: [program, supervised],
            })
        }
    }

    fn sleeping() -> ProcessLaunchSpec {
        ProcessLaunchSpec::new("sleep").arguments(["60"])
    }

    fn app(root: &Path, programs: &Programs) -> Outcome<App> {
        let native = PhpNamespace::new("Ripht\\Test\\Native")?;
        let pids = programs.pids;

        Ok(App::discover(root)?.functions([
            native.function("stop_a_program", [], stop_a_program)?,
            native.function("leave_a_program_running", [], leave_a_program_running)?,
            native.function("programs_from_main_run", [], move || {
                pids.into_iter().all(is_alive)
            })?,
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
        programs: &Programs,
        model: ProcessModel,
    ) -> Outcome {
        let server = app(root, programs)?
            .serve("127.0.0.1:0")
            .workers(1)
            .max_requests(1)
            .process_model(model)
            .start()
            .await?;

        for _ in 0..3 {
            let (worker, left_running) = serve_one(server.local_address()).await?;

            wait_for_end(worker).await?;
            wait_for_end(left_running).await?;
        }

        server.shutdown(ShutdownRequest::forced(None)).await?;

        assert!(programs.pids.into_iter().all(is_alive));

        Ok(())
    }

    /// The worker that answered, and the program it left running.
    async fn serve_one(address: SocketAddr) -> Outcome<(u32, u32)> {
        let body = String::from_utf8(response_body(&request(address, "/").await?)?)?;
        let [worker, stopped, left_running, from_main] = body
            .split(' ')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| body.clone())?;

        assert_eq!((stopped, from_main), ("9", "running"), "{body}");

        Ok((worker.parse()?, left_running.parse()?))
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
