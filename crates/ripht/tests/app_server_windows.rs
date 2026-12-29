//! `AppServer::run` on Windows. Ctrl-Break to its process group and Ctrl-C on
//! its own console drain the request in flight, a second one stops at once, and
//! a script cannot send console events. Closing the console drains the request
//! in flight too, or lets the drain go on, and leaves the program time for the
//! code after `run`. Ctrl-C also stops a server whose workers are still
//! starting. The workers of one server share one OPcache, and a server whose
//! executable is a copy at another path starts beside it.
//!
//! The binary is its own host and linked worker: `--serve <root> <address>`
//! serves through `AppServer::run`, and `--send <pid> ctrl-c|close` attaches
//! to that host's console to press Ctrl-C or close its window. Console events
//! go only to a process group or console this test created.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    windows::main()?;
    Ok(())
}

#[cfg(windows)]
mod windows {
    use std::error::Error;
    use std::fs::{self, File};
    use std::io::{self, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Console::{
        AttachConsole, CTRL_BREAK_EVENT, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
        GetConsoleProcessList, GetConsoleWindow, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClassNameW, PostMessageW, WM_CLOSE};

    type Outcome<T = ()> = Result<T, Box<dyn Error>>;

    /// The bound on every wait.
    const DEADLINE: Duration = Duration::from_secs(30);
    /// Below the 5 s that one Ctrl-Break leaves running requests.
    const FORCED_BOUND: Duration = Duration::from_secs(4);
    /// By then a host has heard that its console closed.
    const CLOSE_ARRIVES: Duration = Duration::from_millis(500);
    /// What the served program does after `run` returns takes this long.
    const AFTER_RUN: Duration = Duration::from_millis(300);
    /// The status of a process Windows ended for a console event.
    const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
    /// The helper's exit code when the host's console has no window to close:
    /// a pseudo console's window ignores `WM_CLOSE`.
    const NO_WINDOW_TO_CLOSE: i32 = 3;

    const INDEX: &str = r#"<?php
$root = dirname(__DIR__);
$others = [];
if (isset($_GET['seen'])) {
    $mine = __DIR__ . DIRECTORY_SEPARATOR . 'seen-' . getmypid() . '.php';
    if (!is_file($mine)) {
        file_put_contents($mine, '<?php return 1;');
    }
    require $mine;
    foreach (scandir(__DIR__) as $name) {
        $seen = __DIR__ . DIRECTORY_SEPARATOR . $name;
        if (str_starts_with($name, 'seen-') && $seen !== $mine) {
            $others[] = var_export(opcache_is_script_cached($seen), true);
        }
    }
}
if (isset($_GET['hold'])) {
    touch($root . '/held');
    $until = microtime(true) + 20;
    while (!is_file($root . '/release') && microtime(true) < $until) {
        usleep(5000);
        clearstatcache();
    }
    echo 'held';
    return;
}
if (isset($_GET['ctrl'])) {
    echo var_export(ini_set('disable_functions', ''), true), '|';
    echo var_export(function_exists('shell_exec'), true), '|';
    try {
        sapi_windows_generate_ctrl_event(1);
        echo 'sent';
    } catch (Error $error) {
        echo $error->getMessage();
    }
    return;
}
echo isset($_GET['seen']) ? implode(',', $others) : 'ready';
"#;

    pub(super) fn main() -> Outcome {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("--serve") => {
                tracing_subscriber::fmt()
                    .with_writer(io::stderr)
                    .with_ansi(false)
                    .with_env_filter("debug,hyper=info,h2=info,mio=info,tokio=info")
                    .init();
                let worker = ripht::advanced::serve::php_worker::is_worker_process();
                if worker {
                    wait_while_slow_start(Path::new(&args[2]))?;
                }
                ripht::App::discover(&args[2])?
                    .serve(args[3].as_str())
                    .workers(2)
                    .run()?;
                if !worker {
                    thread::sleep(AFTER_RUN);
                    fs::write(Path::new(&args[2]).join("finished"), "")?;
                }
                return Ok(());
            }
            Some("--send") => return send(args[2].parse()?, &args[3]),
            _ => {}
        }

        let project = tempfile::tempdir()?;
        let root = project.path().join("app");
        fs::create_dir_all(root.join("public"))?;
        fs::write(root.join("composer.json"), "{}")?;
        fs::write(root.join("public/index.php"), INDEX)?;
        fs::write(
            project.path().join("php.ini"),
            "disable_functions=shell_exec\nopcache.file_update_protection=0\n",
        )?;

        let project = project.path();
        scenario(
            "the_workers_of_one_server_share_one_opcache",
            the_workers_of_one_server_share_one_opcache,
            project,
        )?;
        scenario(
            "a_server_from_a_copy_of_the_binary_starts_beside_it",
            a_server_from_a_copy_of_the_binary_starts_beside_it,
            project,
        )?;
        if runner_has_console() {
            scenario(
                "ctrl_break_to_the_group_drains",
                ctrl_break_to_the_group_drains,
                project,
            )?;
            scenario(
                "a_second_ctrl_break_stops_at_once",
                a_second_ctrl_break_stops_at_once,
                project,
            )?;
        } else if std::env::var_os("CI").is_some() {
            return Err("CI runs these tests in a console".into());
        } else {
            eprintln!("app_server_windows: skipped Ctrl-Break: these tests have no console");
        }
        scenario(
            "ctrl_c_on_its_console_drains_and_scripts_send_no_event",
            ctrl_c_on_its_console_drains_and_scripts_send_no_event,
            project,
        )?;
        scenario(
            "ctrl_c_on_its_console_stops_a_start",
            ctrl_c_on_its_console_stops_a_start,
            project,
        )?;
        scenario(
            "closing_the_console_responds_to_the_request_in_flight",
            closing_the_console_responds_to_the_request_in_flight,
            project,
        )?;
        scenario(
            "closing_the_console_after_ctrl_c_lets_the_drain_go_on",
            closing_the_console_after_ctrl_c_lets_the_drain_go_on,
            project,
        )?;
        scenario(
            "closing_the_console_stops_inside_the_bound",
            closing_the_console_stops_inside_the_bound,
            project,
        )
    }

    /// Keeps a worker from its start while the file `slow-start` exists. Ctrl-C reaches
    /// every process of the console, and this one ignores it, as a started worker does.
    fn wait_while_slow_start(root: &Path) -> Outcome {
        let slow_start = root.join("slow-start");
        if !slow_start.is_file() {
            return Ok(());
        }
        // SAFETY: a null handler with `TRUE` only has this process ignore Ctrl-C.
        if unsafe { SetConsoleCtrlHandler(None, 1) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        fs::write(root.join("starting"), "")?;
        let deadline = Instant::now() + DEADLINE;
        while slow_start.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// Runs one scenario, naming it as it starts and in its failure.
    fn scenario(name: &str, run: fn(&Path) -> Outcome, project: &Path) -> Outcome {
        eprintln!("app_server_windows: {name}");
        run(project).map_err(|error| format!("{name}: {error}").into())
    }

    fn ctrl_break_to_the_group_drains(project: &Path) -> Outcome {
        let mut host = Host::start(project, CREATE_NEW_PROCESS_GROUP)?;
        host.wait_until_ready()?;
        let held = host.hold("/?hold")?;
        let sent = Instant::now();
        host.ctrl_break()?;
        host.wait_until_draining()?;
        eprintln!(
            "app_server_windows: the host stopped accepting {:?} after Ctrl-Break",
            sent.elapsed()
        );
        host.release()?;

        let response = join(held)?;
        host.ensure(
            response == "held",
            &format!("in-flight request: {response}"),
        )?;
        let status = host.exit_within(DEADLINE)?;
        host.ensure(status.code() == Some(0), &format!("exit: {status:?}"))
    }

    fn a_second_ctrl_break_stops_at_once(project: &Path) -> Outcome {
        let mut host = Host::start(project, CREATE_NEW_PROCESS_GROUP)?;
        host.wait_until_ready()?;
        let held = host.hold("/?hold")?;
        host.ctrl_break()?;
        host.wait_until_draining()?;
        host.ctrl_break()?;

        host.exit_within(FORCED_BOUND)?;
        let response = join(held)?;
        host.ensure(response != "held", "the request outlived a forced stop")
    }

    fn ctrl_c_on_its_console_drains_and_scripts_send_no_event(project: &Path) -> Outcome {
        let mut host = Host::start(project, CREATE_NEW_CONSOLE)?;
        host.wait_until_ready()?;
        let refused = host.get("/?ctrl")?;
        host.ensure(
            refused == "false|false|Call to undefined function sapi_windows_generate_ctrl_event()",
            &format!("console event from a script: {refused}"),
        )?;
        host.ensure(host.get("/")? == "ready", "serving after the script's call")?;

        let held = host.hold("/?hold")?;
        host.send("ctrl-c")?;
        host.wait_until_draining()?;
        host.release()?;

        let response = join(held)?;
        host.ensure(
            response == "held",
            &format!("in-flight request: {response}"),
        )?;
        let status = host.exit_within(DEADLINE)?;
        host.ensure(status.code() == Some(0), &format!("exit: {status:?}"))
    }

    fn ctrl_c_on_its_console_stops_a_start(project: &Path) -> Outcome {
        let slow_start = project.join("app").join("slow-start");
        fs::write(&slow_start, "")?;
        let mut host = Host::start(project, CREATE_NEW_CONSOLE)?;
        let deadline = Instant::now() + DEADLINE;
        while !host.root.join("starting").is_file() {
            if Instant::now() >= deadline {
                return host.fail("no worker started");
            }
            thread::sleep(Duration::from_millis(10));
        }

        host.send("ctrl-c")?;
        let status = host.exit_within(FORCED_BOUND)?;
        fs::remove_file(slow_start)?;
        host.ensure(status.code() == Some(0), &format!("exit: {status:?}"))
    }

    fn closing_the_console_responds_to_the_request_in_flight(project: &Path) -> Outcome {
        let mut host = Host::start(project, CREATE_NEW_CONSOLE)?;
        host.wait_until_ready()?;
        let held = host.hold("/?hold")?;
        if !host.close_console()? {
            return Ok(());
        }
        host.wait_until_draining()?;
        host.release()?;

        let response = join(held)?;
        host.ensure(
            response == "held",
            &format!("in-flight request: {response}"),
        )?;
        let status = host.exit_within(DEADLINE)?;
        host.ensure(
            status.code() == Some(0) && host.root.join("finished").is_file(),
            &format!("exit before the code after run finished: {status:?}"),
        )
    }

    /// People press Ctrl-C and close the window right away.
    fn closing_the_console_after_ctrl_c_lets_the_drain_go_on(project: &Path) -> Outcome {
        let mut host = Host::start(project, CREATE_NEW_CONSOLE)?;
        host.wait_until_ready()?;
        let held = host.hold("/?hold")?;
        host.send("ctrl-c")?;
        host.wait_until_draining()?;
        if !host.close_console()? {
            return Ok(());
        }
        thread::sleep(CLOSE_ARRIVES);
        host.release()?;

        let response = join(held)?;
        host.ensure(
            response == "held",
            &format!("in-flight request: {response}"),
        )?;
        let status = host.exit_within(DEADLINE)?;
        host.ensure(
            status.code() == Some(0) && host.root.join("finished").is_file(),
            &format!("exit before the code after run finished: {status:?}"),
        )
    }

    /// Windows ends a process 5 s after its console closes.
    fn closing_the_console_stops_inside_the_bound(project: &Path) -> Outcome {
        let mut host = Host::start(project, CREATE_NEW_CONSOLE)?;
        host.wait_until_ready()?;
        let held = host.hold("/?hold")?;
        let closed = Instant::now();
        if !host.close_console()? {
            return Ok(());
        }

        let status = host.exit_within(DEADLINE)?;
        eprintln!(
            "app_server_windows: the host stopped {:?} after its console closed",
            closed.elapsed()
        );
        let response = join(held)?;
        host.ensure(response != "held", "the request outlived the console")?;
        host.ensure(
            status.code().map(i32::cast_unsigned) != Some(STATUS_CONTROL_C_EXIT),
            "Windows ended the host before it stopped",
        )
    }

    fn the_workers_of_one_server_share_one_opcache(project: &Path) -> Outcome {
        let mut host = Host::start(project, 0)?;
        host.wait_until_ready()?;
        let held = host.hold("/?seen&hold")?;
        let seen = host.get("/?seen")?;
        host.release()?;

        join(held)?;
        host.ensure(
            seen == "true",
            &format!("the other worker's script: {seen}"),
        )
    }

    fn a_server_from_a_copy_of_the_binary_starts_beside_it(project: &Path) -> Outcome {
        let original = std::env::current_exe()?;
        let copy = project
            .join("copy")
            .join(original.file_name().ok_or("no file name")?);
        fs::create_dir_all(copy.parent().ok_or("no directory")?)?;
        fs::copy(&original, &copy)?;

        let mut first = Host::start(project, 0)?;
        first.wait_until_ready()?;
        first.get("/?seen")?;
        let mut second = Host::start_program(&copy, project, 0)?;
        second.wait_until_ready()?;
        let seen = second.get("/?seen")?;
        second.ensure(
            !seen.is_empty() && !seen.contains("true"),
            &format!("the other server's scripts: {seen}"),
        )
    }

    fn runner_has_console() -> bool {
        let mut processes = [0u32; 1];
        // SAFETY: the buffer holds the one entry the call is told it may write.
        unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 1) != 0 }
    }

    /// Attaches to `pid`'s console and presses Ctrl-C on it, or closes its
    /// window, as a user would. Exits [`NO_WINDOW_TO_CLOSE`] when that console
    /// has no console host window.
    fn send(pid: u32, event: &str) -> Outcome {
        // SAFETY: console calls on this process's own console attachment;
        // Ctrl-C goes to the console it attached to, which it ignores itself.
        let sent = unsafe {
            FreeConsole();
            if AttachConsole(pid) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            let sent = if event == "ctrl-c" {
                SetConsoleCtrlHandler(None, 1);
                GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0)
            } else {
                let window = GetConsoleWindow();
                let mut class = [0u16; 64];
                let length = GetClassNameW(window, class.as_mut_ptr(), 64);
                FreeConsole();
                let class =
                    String::from_utf16_lossy(&class[..usize::try_from(length).unwrap_or(0)]);
                if class != "ConsoleWindowClass" {
                    std::process::exit(NO_WINDOW_TO_CLOSE);
                }
                PostMessageW(window, WM_CLOSE, 0, 0)
            };
            FreeConsole();
            sent
        };
        if sent == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// A server started by this test, killed by its exact PID when dropped
    /// while still running; its workers end with it, in their jobs.
    struct Host {
        child: Child,
        address: SocketAddr,
        root: PathBuf,
        log: PathBuf,
    }

    impl Host {
        fn start(project: &Path, flags: u32) -> Outcome<Self> {
            Self::start_program(&std::env::current_exe()?, project, flags)
        }

        fn start_program(program: &Path, project: &Path, flags: u32) -> Outcome<Self> {
            let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
            let root = project.join("app");
            let log = project.join(format!("host-{}.log", address.port()));
            for marker in ["held", "release", "finished"] {
                let _ = fs::remove_file(root.join(marker));
            }
            let child = Command::new(program)
                .arg("--serve")
                .arg(&root)
                .arg(address.to_string())
                .env("PHPRC", project.join("php.ini"))
                .creation_flags(flags)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(File::create(&log)?)
                .spawn()?;
            Ok(Self {
                child,
                address,
                root,
                log,
            })
        }

        fn wait_until_ready(&mut self) -> Outcome {
            let deadline = Instant::now() + DEADLINE;
            loop {
                let response = self.get("/");
                if response.as_deref().is_ok_and(|body| body == "ready") {
                    return Ok(());
                }
                if self.child.try_wait()?.is_some() || Instant::now() >= deadline {
                    return self.fail(&format!("the host never served: {response:?}"));
                }
                thread::sleep(Duration::from_millis(50));
            }
        }

        fn get(&self, target: &str) -> Outcome<String> {
            get(self.address, target)
        }

        /// Starts a request that holds its worker until [`Self::release`],
        /// and returns once PHP is running it.
        fn hold(&self, target: &str) -> Outcome<JoinHandle<Result<String, String>>> {
            let address = self.address;
            let target = target.to_owned();
            let held =
                thread::spawn(move || get(address, &target).map_err(|error| error.to_string()));
            let deadline = Instant::now() + DEADLINE;
            while !self.root.join("held").is_file() {
                if Instant::now() >= deadline {
                    return self.fail("the held request never started");
                }
                thread::sleep(Duration::from_millis(10));
            }
            Ok(held)
        }

        /// Waits until the host stops accepting, as it does once it begins to stop.
        fn wait_until_draining(&self) -> Outcome {
            let deadline = Instant::now() + DEADLINE;
            while TcpStream::connect_timeout(&self.address, Duration::from_millis(200)).is_ok() {
                if Instant::now() >= deadline {
                    return self.fail("the host kept accepting after the event");
                }
                thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        }

        fn release(&self) -> Outcome {
            Ok(fs::write(self.root.join("release"), "")?)
        }

        fn ctrl_break(&self) -> Outcome {
            // SAFETY: the group is the host's, started with
            // CREATE_NEW_PROCESS_GROUP; this process is not in it.
            if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.child.id()) } == 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }

        /// Sends `event` to the host's console through `--send`; `false` when
        /// the console has no window to close.
        fn send(&mut self, event: &str) -> Outcome<bool> {
            let mut helper = Command::new(std::env::current_exe()?)
                .args(["--send", &self.child.id().to_string(), event])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()?;
            let status = wait_within(&mut helper, DEADLINE)?;
            let mut error = String::new();
            if let Some(mut stderr) = helper.stderr.take() {
                stderr.read_to_string(&mut error)?;
            }
            if status.code() == Some(NO_WINDOW_TO_CLOSE) {
                return Ok(false);
            }
            self.ensure(status.success(), &format!("--send {event}: {error}"))?;
            Ok(true)
        }

        /// `false` when this console has no window to close, which CI's always has.
        fn close_console(&mut self) -> Outcome<bool> {
            let closed = self.send("close")?;
            if !closed {
                self.ensure(
                    std::env::var_os("CI").is_none(),
                    "CI opens closable consoles",
                )?;
                eprintln!(
                    "app_server_windows: skipped closing: the host's console has no window to close"
                );
            }
            Ok(closed)
        }

        fn exit_within(&mut self, bound: Duration) -> Outcome<ExitStatus> {
            match wait_within(&mut self.child, bound) {
                Ok(status) => Ok(status),
                Err(error) => self.fail(&error.to_string()),
            }
        }

        /// Fails with `message` and the host's log unless `condition` holds.
        fn ensure(&self, condition: bool, message: &str) -> Outcome {
            if condition {
                Ok(())
            } else {
                self.fail(message)
            }
        }

        fn fail<T>(&self, message: &str) -> Outcome<T> {
            let log = fs::read_to_string(&self.log).unwrap_or_default();
            Err(format!("{message}\n--- host log ---\n{log}").into())
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    fn wait_within(child: &mut Child, bound: Duration) -> Outcome<ExitStatus> {
        let deadline = Instant::now() + bound;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("still running after {bound:?}; killed").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn join(request: JoinHandle<Result<String, String>>) -> Outcome<String> {
        match request.join() {
            Ok(Ok(body)) => Ok(body),
            Ok(Err(error)) => Ok(format!("failed: {error}")),
            Err(_) => Err("the request thread panicked".into()),
        }
    }

    /// The body of a `200` response to `target`; anything else is an error.
    fn get(address: SocketAddr, target: &str) -> Outcome<String> {
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
        stream.set_read_timeout(Some(DEADLINE))?;
        write!(stream, "GET {target} HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        if !head.starts_with("HTTP/1.0 200 ") && !head.starts_with("HTTP/1.1 200 ") {
            return Err(format!("not a 200: {head}").into());
        }
        Ok(body.to_owned())
    }
}
