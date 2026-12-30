//! The signals `AppServer::run` handles on macOS and Linux, also while its workers
//! start: `SIGHUP` replaces its workers, and stops it when its terminal closed.
//!
//! The binary is its own linked worker. `--run-server <root> <address>` serves
//! in a session of its own and logs to its terminal, which the test closes.

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    unix::main()
}

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
mod unix {
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::ffi::OsStr;
    use std::fs::{self, File};
    use std::io::{self, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command, ExitStatus};
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use ripht::{App, ProcessModel, ShutdownRequest};

    type Outcome<T = ()> = Result<T, Box<dyn Error>>;

    const LIMIT: Duration = Duration::from_secs(30);
    const RUN_SERVER: &str = "--run-server";
    /// Set for a server with the [`PRELOAD`] script, to how it starts its workers.
    const SLOW_START: &str = "RIPHT_TEST_SLOW_START";
    const FORK: &str = "fork";
    const EXEC: &str = "exec";
    /// Keeps the server from writing to its terminal, which would stop it in
    /// `tostop` mode, and waits for it.
    const LOG_TO_A_FILE: &str =
        r#"stty tostop; set -m; "$@" > "$0.log" 2>&1 & echo $! > "$0"; wait $!"#;
    /// What `server &` and `exit` do; the terminal's next line is the `exit`.
    const LEAVE_ON_ENTER: &str = r#"set -m; "$@" & echo $! > "$0"; read"#;

    const INDEX: &str = r#"<?php
$root = dirname(__DIR__);
if (isset($_GET['hold'])) {
    touch($root . '/held');
    while (!is_file($root . '/release')) {
        usleep(5000);
        clearstatcache();
    }
}
echo getmypid();
"#;

    /// A `opcache.preload` script. Every run adds a line to `preloads`, and those after
    /// the first `run-to-end` ones wait while that file exists.
    const PRELOAD: &str = r#"<?php
$root = __DIR__;
file_put_contents($root . '/preloads', getmypid() . "\n", FILE_APPEND | LOCK_EX);
$mine = count(file($root . '/preloads'));
while (is_file($root . '/run-to-end') && $mine > (int) file_get_contents($root . '/run-to-end')) {
    usleep(5000);
    clearstatcache();
}
"#;

    /// A page of its own: malware scanners refuse to open a script that calls
    /// `shell_exec` after reading `$_GET`.
    const PROGRAM: &str = "<?php echo shell_exec('kill -HUP $$; echo survived');";

    pub fn main() -> Outcome {
        let slow_start = std::env::var(SLOW_START).ok();
        if slow_start.is_some() && ripht::worker::dispatch_with(&app_with_preload()?)? {
            return Ok(());
        }
        let args = std::env::args().collect::<Vec<_>>();
        if args.get(1).is_some_and(|arg| arg == RUN_SERVER) {
            tracing_subscriber::fmt().with_writer(io::stderr).init();
            let app = match slow_start {
                Some(_) => app_with_preload()?,
                None => App::discover(&args[2])?,
            };
            let model = match slow_start.as_deref() {
                Some(EXEC) => ProcessModel::Exec,
                _ => ProcessModel::Fork,
            };
            app.serve(args[3].as_str())
                .workers(2)
                .process_model(model)
                .run()?;
            return Ok(());
        }
        if ripht::worker::dispatch()? {
            return Ok(());
        }

        let project = tempfile::tempdir()?;
        let root = project.path();
        fs::create_dir_all(root.join("public"))?;
        fs::write(root.join("composer.json"), "{}")?;
        fs::write(root.join("public/index.php"), INDEX)?;
        fs::write(root.join("public/program.php"), PROGRAM)?;
        fs::write(root.join("preload.php"), PRELOAD)?;
        fs::write(
            root.join("child.php"),
            "<?php touch(__DIR__ . '/spare'); class Child { static function main(): int { return 0; } }",
        )?;

        every_stop_ends_a_start(root)?;
        a_sighup_during_a_start_replaces_the_workers_after_it(root)?;
        sighup_replaces_the_workers_and_never_hastens_a_sigterm(root)?;
        a_closed_terminal_drains_the_server_once(root)?;
        a_terminal_that_closes_during_a_drain_changes_nothing(root)?;
        a_second_sigterm_ends_the_drain_of_a_closed_terminal(root)?;
        a_terminal_that_closes_after_sighup_stops_the_server(root)?;
        a_server_that_outlived_its_shell_and_terminal_reloads(root)?;
        a_server_started_with_hangups_ignored_outlives_its_terminal(root)?;
        sighup_replaces_the_workers_of_a_background_server(root)?;
        a_program_php_starts_treats_sighup_as_the_server_was_started(root)?;
        eprintln!("app_server_signals: passed");

        Ok(())
    }

    /// The project this process runs in, with the [`PRELOAD`] script. Each of its workers
    /// keeps one PHP child ready.
    fn app_with_preload() -> Outcome<App> {
        let root = std::env::current_dir()?;
        let app = App::discover(&root)?.php_ini(
            "opcache.preload",
            root.join("preload.php").display().to_string(),
        );
        #[cfg(feature = "native")]
        let app = {
            use ripht::advanced::extension::{ChildBoot, RuntimeFloorExtension};
            use ripht::extension::ExtensionSet;

            app.extensions(|| ExtensionSet::default().add(RuntimeFloorExtension).build())
                .children(ChildBoot::new("child.php", "Child::main").prespawn(1))
        };
        Ok(app)
    }

    /// The process that forks the workers runs the preload script, or each worker does.
    /// Of those, the first is ready, with a PHP child of its own, and the other waits.
    fn every_stop_ends_a_start(root: &Path) -> Outcome {
        for (model, ready) in [(FORK, 0), (EXEC, 1)] {
            for stop in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                let (window, terminal) = open_terminal()?;
                let mut server = Server::start_slowly(root, terminal, model, ready)?;

                let asked = Instant::now();
                match stop {
                    // Ctrl-C reaches every process, and so does what a closed terminal sends.
                    libc::SIGINT => server.signal_group(stop)?,
                    libc::SIGTERM => server.signal(stop)?,
                    _ => {
                        drop(window);
                        server.signal_group(stop)?;
                    }
                }
                server.assert_stopped_cleanly()?;
                assert!(
                    asked.elapsed() < Duration::from_secs(5),
                    "signal {stop} stopped a {model} start after {:?}",
                    asked.elapsed()
                );
                wait_until("its processes end", || Ok(server.is_gone()))?;
            }
        }
        Ok(())
    }

    fn a_sighup_during_a_start_replaces_the_workers_after_it(root: &Path) -> Outcome {
        let (_window, terminal) = open_terminal()?;
        let mut server = Server::start_slowly(root, terminal, FORK, 0)?;

        server.signal(libc::SIGHUP)?;
        thread::sleep(Duration::from_millis(300));
        fs::remove_file(root.join("run-to-end"))?;
        server.wait_until_responding()?;
        wait_until("new workers start", || Ok(preloads(root) == 2))?;

        server.signal(libc::SIGTERM)?;
        server.assert_stopped_cleanly()
    }

    fn sighup_replaces_the_workers_and_never_hastens_a_sigterm(root: &Path) -> Outcome {
        let (_window, terminal) = open_terminal()?;
        let mut server = Server::start(root, terminal, libc::SIG_DFL)?;
        let old = server.workers()?;

        server.signal(libc::SIGHUP)?;
        server.wait_until_replaced(&old)?;

        let held = server.hold(root)?;
        server.signal(libc::SIGHUP)?;
        thread::sleep(Duration::from_millis(300));
        server.signal(libc::SIGTERM)?;
        server.signal(libc::SIGHUP)?;
        thread::sleep(Duration::from_millis(300));
        release(root, held)?;
        server.assert_stopped_cleanly()
    }

    /// The system and the shell each send a `SIGHUP`, and the shell's reaches
    /// the workers as well.
    fn a_closed_terminal_drains_the_server_once(root: &Path) -> Outcome {
        let (window, terminal) = open_terminal()?;
        let mut server = Server::start(root, terminal, libc::SIG_DFL)?;
        let held = server.hold(root)?;

        drop(window);
        server.signal_group(libc::SIGHUP)?;
        server.wait_until_draining()?;
        server.signal_group(libc::SIGHUP)?;
        thread::sleep(Duration::from_millis(300));
        release(root, held)?;
        server.assert_stopped_cleanly()?;

        // The process that forked the workers ends right after the server.
        wait_until("its processes end", || Ok(server.is_gone()))
    }

    /// People press Ctrl-C and close the window right away.
    fn a_terminal_that_closes_during_a_drain_changes_nothing(root: &Path) -> Outcome {
        for stop in [libc::SIGINT, libc::SIGTERM] {
            let (window, terminal) = open_terminal()?;
            let mut server = Server::start(root, terminal, libc::SIG_DFL)?;
            let held = server.hold(root)?;

            server.signal_group(stop)?;
            server.wait_until_draining()?;
            drop(window);
            server.signal_group(libc::SIGHUP)?;
            thread::sleep(Duration::from_millis(300));
            release(root, held)?;
            server.assert_stopped_cleanly()?;
        }
        Ok(())
    }

    fn a_second_sigterm_ends_the_drain_of_a_closed_terminal(root: &Path) -> Outcome {
        let (window, terminal) = open_terminal()?;
        let mut server = Server::start(root, terminal, libc::SIG_DFL)?;
        let held = server.hold(root)?;

        drop(window);
        server.wait_until_draining()?;
        server.signal(libc::SIGTERM)?;
        thread::sleep(Duration::from_millis(300));
        assert!(server.leader.try_wait()?.is_none(), "one SIGTERM drains");
        let second = Instant::now();
        server.signal(libc::SIGTERM)?;
        wait_until("the server exits", || {
            Ok(server.leader.try_wait()?.is_some())
        })?;

        assert!(
            second.elapsed() < Duration::from_secs(2),
            "the drain went on"
        );
        assert!(held.join().expect("the client thread").is_err());
        fs::remove_file(root.join("held"))?;
        Ok(())
    }

    /// A shell passes `SIGHUP` on to its jobs before it ends and its terminal
    /// closes, and nothing signals a background job again.
    fn a_terminal_that_closes_after_sighup_stops_the_server(root: &Path) -> Outcome {
        let (window, terminal) = open_terminal()?;
        let server = Server::start_in_background(root, terminal, LOG_TO_A_FILE)?;

        server.signal_group(libc::SIGHUP)?;
        // A sleep can take 100 ms longer on macOS, and by then the server reloads.
        let signaled = Instant::now();
        while signaled.elapsed() < Duration::from_millis(5) {
            std::hint::spin_loop();
        }
        drop(window);

        wait_until("the server exits", || Ok(server.is_gone()))?;
        let log = fs::read_to_string(root.join("job.log"))?;
        assert!(log.contains("stopping on TerminalClosed"), "{log}");
        Ok(())
    }

    /// The system sends no `SIGHUP` when a terminal closes whose shell has left.
    fn a_server_that_outlived_its_shell_and_terminal_reloads(root: &Path) -> Outcome {
        let (mut window, terminal) = open_terminal()?;
        let mut server = Server::start_in_background(root, terminal, LEAVE_ON_ENTER)?;
        let old = server.workers()?;

        window.end.write_all(b"\n")?;
        server.leader.wait()?;
        drop(window);
        thread::sleep(Duration::from_millis(2_500));
        server.signal(libc::SIGHUP)?;
        server.wait_until_replaced(&old)?;

        server.signal(libc::SIGTERM)?;
        wait_until("the server exits", || Ok(server.is_gone()))
    }

    /// `nohup` starts a program this way.
    fn a_server_started_with_hangups_ignored_outlives_its_terminal(root: &Path) -> Outcome {
        let (window, terminal) = open_terminal()?;
        let mut server = Server::start(root, terminal, libc::SIG_IGN)?;
        let old = server.workers()?;

        drop(window);
        server.signal_group(libc::SIGHUP)?;
        server.wait_until_replaced(&old)?;

        server.signal(libc::SIGTERM)?;
        server.assert_stopped_cleanly()
    }

    /// The terminal's `tostop` mode stops a background program that writes to it.
    fn sighup_replaces_the_workers_of_a_background_server(root: &Path) -> Outcome {
        let (_window, terminal) = open_terminal()?;
        let mut server = Server::start_in_background(root, terminal, LOG_TO_A_FILE)?;
        let old = server.workers()?;

        server.signal_group(libc::SIGHUP)?;
        server.wait_until_replaced(&old)?;

        server.signal_group(libc::SIGTERM)?;
        server.assert_stopped_cleanly()
    }

    fn a_program_php_starts_treats_sighup_as_the_server_was_started(root: &Path) -> Outcome {
        for (hangup, expected) in [(libc::SIG_DFL, ""), (libc::SIG_IGN, "survived\n")] {
            let (_window, terminal) = open_terminal()?;
            let server = Server::start(root, terminal, hangup)?;
            assert_eq!(get(server.address, "/program.php")?, expected);
            drop(server);

            // SAFETY: neither value is a handler, and no other thread runs yet.
            let previous = unsafe { libc::signal(libc::SIGHUP, hangup) };
            tokio::runtime::Runtime::new()?.block_on(async {
                let server = App::discover(root)?.serve("127.0.0.1:0").start().await?;
                let address = server.local_address();
                let reply = tokio::task::spawn_blocking(move || {
                    get(address, "/program.php").map_err(|error| error.to_string())
                })
                .await??;
                server.shutdown(ShutdownRequest::forced(None)).await?;
                assert_eq!(reply, expected);
                Ok::<_, Box<dyn Error>>(())
            })?;
            // SAFETY: as above.
            unsafe { libc::signal(libc::SIGHUP, previous) };
        }
        Ok(())
    }

    /// `AppServer::run` in a child process that leads its own session. What is
    /// left of its process group is killed when the test ends.
    struct Server {
        leader: Child,
        group: libc::pid_t,
        address: SocketAddr,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.signal_group(libc::SIGKILL);
            let _ = self.leader.kill();
            let _ = self.leader.wait();
        }
    }

    impl Server {
        fn start(root: &Path, terminal: OwnedFd, hangup: libc::sighandler_t) -> Outcome<Self> {
            let server = Self::spawn(
                Command::new(std::env::current_exe()?),
                root,
                terminal,
                hangup,
            )?;
            server.wait_until_responding()?;
            Ok(server)
        }

        /// Starts a server whose PHP waits in its preload script, once `ready` processes
        /// have run it to its end.
        fn start_slowly(
            root: &Path,
            terminal: OwnedFd,
            model: &str,
            ready: usize,
        ) -> Outcome<Self> {
            for file in ["preloads", "spare"] {
                let _ = fs::remove_file(root.join(file));
            }
            fs::write(root.join("run-to-end"), ready.to_string())?;
            let mut command = Command::new(std::env::current_exe()?);
            command.env(SLOW_START, model).current_dir(root);
            let server = Self::spawn(command, root, terminal, libc::SIG_DFL)?;
            wait_until("a worker waits in its preload script", || {
                let child_is_ready =
                    ready == 0 || cfg!(not(feature = "native")) || root.join("spare").is_file();
                Ok(preloads(root) > ready && child_is_ready)
            })?;
            Ok(server)
        }

        /// Starts the server as a background job, which has a process group of
        /// its own, with a `script` that writes the job's process ID to `$0`.
        fn start_in_background(root: &Path, terminal: OwnedFd, script: &str) -> Outcome<Self> {
            let job = root.join("job");
            let mut shell = Command::new("/bin/bash");
            shell
                .args(["--noprofile", "--norc", "-c", script])
                .arg(&job)
                .arg(std::env::current_exe()?);
            let mut server = Self::spawn(shell, root, terminal, libc::SIG_DFL)?;
            wait_until("the shell starts the server", || {
                let Ok(group) = fs::read_to_string(&job).unwrap_or_default().trim().parse() else {
                    return Ok(false);
                };
                server.group = group;
                Ok(true)
            })?;
            fs::remove_file(&job)?;
            server.wait_until_responding()?;
            Ok(server)
        }

        fn spawn(
            mut command: Command,
            root: &Path,
            terminal: OwnedFd,
            hangup: libc::sighandler_t,
        ) -> Outcome<Self> {
            let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
            command
                .args([OsStr::new(RUN_SERVER), root.as_os_str()])
                .arg(address.to_string())
                .stdin(terminal.try_clone()?)
                .stdout(terminal.try_clone()?)
                .stderr(terminal);
            // SAFETY: the closure makes only async-signal-safe system calls.
            unsafe {
                command.pre_exec(move || {
                    if libc::setsid() == -1
                        || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1
                        || libc::signal(libc::SIGHUP, hangup) == libc::SIG_ERR
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let leader = command.spawn()?;
            Ok(Self {
                group: libc::pid_t::try_from(leader.id())?,
                leader,
                address,
            })
        }

        fn wait_until_responding(&self) -> Outcome {
            wait_until("the server responds", || Ok(get(self.address, "/").is_ok()))
        }

        fn signal(&self, signal: libc::c_int) -> io::Result<()> {
            send(self.group, signal)
        }

        fn signal_group(&self, signal: libc::c_int) -> io::Result<()> {
            send(-self.group, signal)
        }

        fn is_gone(&self) -> bool {
            self.signal_group(0)
                .is_err_and(|error| error.raw_os_error() == Some(libc::ESRCH))
        }

        fn workers(&self) -> Outcome<BTreeSet<u32>> {
            (0..10)
                .map(|_| Ok(get(self.address, "/")?.parse()?))
                .collect()
        }

        fn wait_until_replaced(&self, old: &BTreeSet<u32>) -> Outcome {
            wait_until("every worker is replaced", || {
                Ok(self.workers()?.is_disjoint(old))
            })
        }

        fn wait_until_draining(&self) -> Outcome {
            wait_until("the server closes its port", || {
                Ok(TcpStream::connect(self.address).is_err())
            })
        }

        /// Starts a request that a worker responds to after [`release`].
        fn hold(&self, root: &Path) -> Outcome<thread::JoinHandle<Result<String, String>>> {
            let address = self.address;
            let held =
                thread::spawn(move || get(address, "/?hold=1").map_err(|error| error.to_string()));
            wait_until("a worker holds the request", || {
                Ok(root.join("held").is_file())
            })?;
            Ok(held)
        }

        /// The server's exit reports requests it abandoned.
        fn assert_stopped_cleanly(&mut self) -> Outcome {
            let mut stopped: Option<ExitStatus> = None;
            wait_until("the server exits", || {
                stopped = self.leader.try_wait()?;
                Ok(stopped.is_some())
            })?;
            let status = stopped.expect("the server exited");
            assert!(status.success(), "{status}");
            Ok(())
        }
    }

    /// How often the [`PRELOAD`] script ran.
    fn preloads(root: &Path) -> usize {
        fs::read_to_string(root.join("preloads")).map_or(0, |runs| runs.lines().count())
    }

    fn send(target: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: `target` is a process this test started and still owns, or
        // the group of one.
        match unsafe { libc::kill(target, signal) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn release(root: &Path, held: thread::JoinHandle<Result<String, String>>) -> Outcome {
        fs::write(root.join("release"), "")?;
        held.join().expect("the client thread")?;
        fs::remove_file(root.join("held"))?;
        fs::remove_file(root.join("release"))?;
        Ok(())
    }

    /// The end of a pseudo-terminal that a terminal program holds. It reads what
    /// the programs there write, and dropping it closes the terminal.
    struct Window {
        end: File,
        closed: Arc<AtomicBool>,
        reader: Option<thread::JoinHandle<()>>,
    }

    impl Window {
        fn open(end: OwnedFd) -> io::Result<Self> {
            let end = File::from(end);
            let closed = Arc::new(AtomicBool::new(false));
            let mut shown = end.try_clone()?;
            let reader = thread::spawn({
                let closed = Arc::clone(&closed);
                move || {
                    while !closed.load(Ordering::Relaxed) {
                        if !matches!(shown.read(&mut [0; 4096]), Ok(1..)) {
                            thread::sleep(Duration::from_millis(2));
                        }
                    }
                }
            });
            Ok(Self {
                end,
                closed,
                reader: Some(reader),
            })
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::Relaxed);
            let _ = self.reader.take().map(thread::JoinHandle::join);
        }
    }

    /// A new pseudo-terminal: its window, and the end its programs run on.
    fn open_terminal() -> io::Result<(Window, OwnedFd)> {
        let (mut window, mut terminal) = (0, 0);
        // SAFETY: openpty writes the two descriptors and takes null for its
        // defaults.
        let opened = unsafe {
            libc::openpty(
                &raw mut window,
                &raw mut terminal,
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if opened != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty has just opened both, and nothing else owns them.
        let (window, terminal) =
            unsafe { (OwnedFd::from_raw_fd(window), OwnedFd::from_raw_fd(terminal)) };
        // SAFETY: fcntl changes only this descriptor's flags. A copy in the
        // server would keep the terminal open.
        let kept = unsafe {
            libc::fcntl(window.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) == 0
                && libc::fcntl(window.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) == 0
        };
        if !kept {
            return Err(io::Error::last_os_error());
        }
        Ok((Window::open(window)?, terminal))
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> Outcome<bool>) -> Outcome {
        let until = Instant::now() + LIMIT;
        while !done()? {
            if Instant::now() > until {
                return Err(format!("timed out waiting until {what}").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn get(address: SocketAddr, target: &str) -> Outcome<String> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(LIMIT))?;
        stream.write_all(format!("GET {target} HTTP/1.0\r\nHost: localhost\r\n\r\n").as_bytes())?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        let (head, body) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| format!("{target}: no end of headers: {response}"))?;
        if !head.contains(" 200 ") {
            return Err(format!("{target}: {response}").into());
        }
        Ok(body.to_owned())
    }
}
