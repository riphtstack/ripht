//! Pool of pre-booted single-use PHP child processes for linked workers.
//!
//! Each child boots PHP, loads the autoloader and optional bootstrap script,
//! signals readiness with `'R'`, and blocks waiting for a `'L'` lease byte. Its
//! socket joins the request reactor only when leased to a PHP task.
use std::collections::VecDeque;
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::net::TcpStream as Stream;
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

use ripht_php_worker::WorkerReporter;

use super::super::sys;
use super::running::{self, Exit};
use super::{Child, PREAMBLE_TIMEOUT, discard};

/// The pause after a child failed to start. It doubles with every further failure.
const FIRST_PAUSE: Duration = Duration::from_millis(100);

/// The longest pause between two tries.
const LONGEST_PAUSE: Duration = Duration::from_secs(10);

/// How long a child that closed its socket may take to end by itself.
const ENDING_BOUND: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(super) struct Pool {
    target: usize,
    /// The process that starts the children, set when it first does.
    process: OnceLock<u32>,
    shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    ready: VecDeque<Child>,
    refilling: bool,
    starting: Option<u32>,
    /// The last child failed to start, so a task does not wait for the next.
    failing: bool,
    stopped: bool,
    /// Told once, when the pool is first full.
    reporter: Option<WorkerReporter>,
}

/// What one try to start a child did.
enum Step {
    Started,
    /// The reason, for the log.
    Failed(String),
    /// Enough children are ready, or the worker is stopping.
    Done,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Pool {
    pub(super) fn new(target: usize) -> Self {
        Self {
            target,
            process: OnceLock::new(),
            shared: Arc::default(),
        }
    }

    /// Has the pool tell the host when it is first full.
    pub(super) fn report_to(&self, reporter: WorkerReporter) {
        self.shared.lock().reporter = Some(reporter);
    }

    /// Takes a ready child. With none ready but one booting, waits for that one for
    /// up to `time_left`: it started first, so it is ready no later than a child
    /// launched now. `None` asks the caller to launch its own, also while ready
    /// children fail to start, and in a copy of the process that `pcntl_fork` made.
    pub(super) fn take(&self, time_left: Option<Duration>) -> Option<Child> {
        if self.is_inherited() {
            return None;
        }

        let longest = time_left.map_or(PREAMBLE_TIMEOUT, |left| left.min(PREAMBLE_TIMEOUT));
        let (mut state, _) = self
            .shared
            .changed
            .wait_timeout_while(self.shared.lock(), longest, |state| {
                state.ready.is_empty()
                    && state.starting.is_some()
                    && !state.failing
                    && !state.stopped
            })
            .unwrap_or_else(PoisonError::into_inner);
        while let Some(child) = state.ready.pop_front() {
            let mut stream = Stream::from(child.socket);
            let mut byte = [0];
            let idle = stream.set_nonblocking(true).is_ok()
                && matches!(stream.read(&mut byte), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                && stream.set_nonblocking(false).is_ok();
            if idle && stream.write_all(b"L").is_ok() {
                return Some(Child {
                    socket: stream.into(),
                    pid: child.pid,
                });
            }
            discard(child.pid);
        }

        None
    }

    /// Whether this process is a copy of the one that starts the children. Asked before
    /// the lock, which a thread the copy does not have can hold.
    fn is_inherited(&self) -> bool {
        self.process
            .get()
            .is_some_and(|process| *process != std::process::id())
    }

    /// Starts children with `launch` on a thread of its own until enough are ready. Does
    /// nothing in a copy of the process that `pcntl_fork` made.
    pub(super) fn refill(&self, launch: impl Fn() -> Result<Child, String> + Send + 'static) {
        if self.is_inherited() {
            return;
        }
        let _ = self.process.set(std::process::id());

        let mut state = self.shared.lock();
        if state.refilling || state.stopped || state.ready.len() >= self.target {
            return;
        }
        state.refilling = true;
        let shared = Arc::clone(&self.shared);
        let target = self.target;
        let builder = thread::Builder::new().name("ripht-child-refill".into());
        if let Err(error) = sys::spawn_masked(builder, move || refill(&shared, target, launch, log))
        {
            state.refilling = false;
            if !std::mem::replace(&mut state.failing, true) {
                drop(state);
                log(&not_started(&error.to_string()));
            }
        }
    }

    pub(super) fn shutdown(&self) {
        let mut state = self.shared.lock();
        state.stopped = true;
        self.shared.changed.notify_all();
        if let Some(pid) = state.starting.take() {
            discard(pid);
        }
        let ready = std::mem::take(&mut state.ready);
        drop(state);
        for child in ready {
            discard(child.pid);
        }
    }
}

/// Writes `line` to the worker's stderr, where its PHP errors go.
fn log(line: &str) {
    let _ = writeln!(io::stderr(), "ripht worker: {line}");
}

fn not_started(reason: &str) -> String {
    format!(
        "a ready PHP child failed to start: {reason}. Ripht will retry after a pause and start a new child for each ripht_process_run() meanwhile."
    )
}

/// Starts children until `target` are ready, and pauses after each failure. A
/// failure is logged when its reason differs from the one before, and so is the
/// first start after it.
fn refill(
    shared: &Shared,
    target: usize,
    launch: impl Fn() -> Result<Child, String>,
    log: impl Fn(&str),
) {
    let mut failures = 0_u64;
    let mut pause = FIRST_PAUSE;
    let mut logged = String::new();

    loop {
        match start_one(shared, target, &launch) {
            Step::Done => return,
            Step::Started if failures == 0 => {}
            Step::Started => {
                let plural = if failures == 1 { "" } else { "s" };
                log(&format!(
                    "a ready PHP child started after {failures} failure{plural}"
                ));
                failures = 0;
                pause = FIRST_PAUSE;
                logged.clear();
            }
            Step::Failed(reason) => {
                if reason != logged {
                    log(&not_started(&reason));
                    logged = reason;
                }
                failures += 1;
                drop(
                    shared
                        .changed
                        .wait_timeout_while(shared.lock(), pause, |state| !state.stopped),
                );
                pause = longer(pause);
            }
        }
    }
}

fn longer(pause: Duration) -> Duration {
    (pause * 2).min(LONGEST_PAUSE)
}

fn start_one(shared: &Shared, target: usize, launch: impl Fn() -> Result<Child, String>) -> Step {
    let mut state = shared.lock();
    let ready = state.ready.len();
    if state.stopped || ready >= target {
        state.refilling = false;
        let reporter = state.reporter.take_if(|_| ready >= target);
        drop(state);
        if let Some(reporter) = reporter {
            // A closed pipe means the host is stopping this worker.
            let _ = reporter.children_ready(u32::try_from(ready).unwrap_or(u32::MAX));
        }
        return Step::Done;
    }
    // Under the lock, so `shutdown` finds every child that was started.
    let child = match launch() {
        Ok(child) => child,
        Err(reason) => {
            state.failing = true;
            return Step::Failed(reason);
        }
    };
    let pid = child.pid;
    state.starting = Some(pid);
    drop(state);

    let booted = wait_for_boot(child).map_err(|why| why.end(pid));
    let mut state = shared.lock();
    if state.stopped {
        return Step::Done;
    }
    state.starting = None;
    state.failing = booted.is_err();
    let step = match booted {
        Ok(child) => {
            state.ready.push_back(child);
            Step::Started
        }
        Err(reason) => Step::Failed(reason),
    };
    shared.changed.notify_all();

    step
}

/// Why a child that was started is not ready.
enum NotReady {
    /// It still boots after [`PREAMBLE_TIMEOUT`].
    Late,
    /// Its bootstrap file wrote to the handle its task arrives on.
    Wrote,
    /// Its socket is closed, so it is ending.
    Ending,
}

impl NotReady {
    /// Ends the child and says why it was not ready.
    fn end(self, pid: u32) -> String {
        if matches!(self, Self::Ending) {
            // A kill now would replace the child's own exit status.
            running::wait_for_end(pid, ENDING_BOUND);
        }
        let ended = discard(pid);

        match self {
            Self::Late => format!("not ready within {} seconds", PREAMBLE_TIMEOUT.as_secs()),
            Self::Wrote => "bootstrap file wrote to RIPHT_CHILD_HANDLE".to_owned(),
            Self::Ending => match ended {
                Some(Exit::Exited(status)) => format!("exited with status {status}"),
                Some(Exit::Signaled(signal)) => format!("killed by signal {signal}"),
                Some(Exit::TimedOut | Exit::Unobserved) | None => "exited unexpectedly".to_owned(),
            },
        }
    }
}

fn wait_for_boot(child: Child) -> Result<Child, NotReady> {
    let mut stream = Stream::from(child.socket);
    let mut byte = [0];
    let read = stream
        .set_read_timeout(Some(PREAMBLE_TIMEOUT))
        .and_then(|()| stream.read_exact(&mut byte));

    match read {
        Ok(()) if byte != *b"R" => return Err(NotReady::Wrote),
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            return Err(NotReady::Late);
        }
        Err(_) => return Err(NotReady::Ending),
    }
    stream
        .set_read_timeout(None)
        .map_err(|_| NotReady::Ending)?;

    Ok(Child {
        pid: child.pid,
        socket: stream.into(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;
    use crate::extension::floor::{holds_in_a_forked_copy, test_globals};

    /// A child that boots, and the end its PHP would hold.
    fn booting_child() -> (Child, Stream) {
        let (ours, theirs) = Stream::pair().expect("pair");
        let pid = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep")
            .id();
        running::record(pid, true);

        (
            Child {
                socket: ours.into(),
                pid,
            },
            theirs,
        )
    }

    #[test]
    fn a_child_that_fails_to_start_is_tried_again_until_it_is_ready() {
        let _globals = test_globals();
        let pool = Pool::new(1);
        let failures = ["no processes left", "no processes left", "no memory left"];
        let tries = Cell::new(0);
        let peer = RefCell::new(None);
        let lines = RefCell::new(Vec::new());

        refill(
            &pool.shared,
            pool.target,
            || {
                assert!(pool.shared.state.try_lock().is_err(), "launched unlocked");
                let failure = failures.get(tries.replace(tries.get() + 1));
                if let Some(reason) = failure {
                    return Err((*reason).to_owned());
                }
                let (child, mut theirs) = booting_child();
                theirs.write_all(b"R").expect("ready byte");
                *peer.borrow_mut() = Some(theirs);
                Ok(child)
            },
            |line| lines.borrow_mut().push(line.to_owned()),
        );

        assert_eq!(tries.get(), 4);
        assert_eq!(
            *lines.borrow(),
            [
                not_started("no processes left"),
                not_started("no memory left"),
                "a ready PHP child started after 3 failures".to_owned(),
            ]
        );
        let child = pool.take(None).expect("the ready child");
        let mut byte = [0];
        let mut peer = peer.into_inner().expect("the child's end");
        peer.read_exact(&mut byte).expect("lease");
        assert_eq!(&byte, b"L");
        assert_eq!(discard(child.pid), Some(Exit::Signaled(libc::SIGKILL)));
    }

    /// Refills `pool` with one child that boots, after `failures` failed tries, and
    /// returns the end its PHP would hold.
    fn refill_with_a_booting_child(pool: &Pool, failures: usize) -> Stream {
        let (launched, booting) = mpsc::channel();
        let tries = Cell::new(0);
        pool.refill(move || {
            if tries.replace(tries.get() + 1) != failures {
                return Err("no processes left".to_owned());
            }
            let (child, theirs) = booting_child();
            launched.send(theirs).expect("the test listens");
            Ok(child)
        });

        booting.recv().expect("a booting child")
    }

    #[test]
    fn a_task_waits_for_a_booting_child_while_it_has_time() {
        let _globals = test_globals();
        let pool = Pool::new(1);
        let mut booting = refill_with_a_booting_child(&pool, 0);
        let limit = Duration::from_millis(200);
        let asked = Instant::now();

        assert!(pool.take(Some(limit)).is_none());
        assert!((limit..PREAMBLE_TIMEOUT).contains(&asked.elapsed()));

        booting.write_all(b"R").expect("ready byte");
        let child = pool.take(None).expect("the child that got ready");
        pool.shutdown();
        discard(child.pid);
    }

    /// The thread that starts the children can hold the lock while PHP forks.
    #[test]
    fn a_forked_copy_takes_no_child_of_its_parent() {
        let _globals = test_globals();
        let pool = Pool::new(1);
        let mut booting = refill_with_a_booting_child(&pool, 0);
        booting.write_all(b"R").expect("ready byte");
        while pool.shared.lock().refilling {
            thread::sleep(Duration::from_millis(1));
        }

        let locked = pool.shared.lock();
        assert!(holds_in_a_forked_copy(|| pool.take(None).is_none()));
        drop(locked);

        let child = pool.take(None).expect("the child is still ready");
        discard(child.pid);
    }

    #[test]
    fn a_task_does_not_wait_for_a_child_started_after_a_failure() {
        let _globals = test_globals();
        let pool = Pool::new(1);
        let _booting = refill_with_a_booting_child(&pool, 1);
        let asked = Instant::now();

        assert!(pool.take(None).is_none());
        assert!(asked.elapsed() < PREAMBLE_TIMEOUT);

        pool.shutdown();
    }

    #[test]
    fn the_pause_doubles_up_to_ten_seconds() {
        let pauses = std::iter::successors(Some(FIRST_PAUSE), |pause| Some(longer(*pause)))
            .take(9)
            .map(|pause| pause.as_millis())
            .collect::<Vec<_>>();

        assert_eq!(
            pauses,
            [100, 200, 400, 800, 1600, 3200, 6400, 10_000, 10_000]
        );
    }

    #[test]
    fn a_shutdown_ends_the_pause_after_a_failure() {
        let pool = Pool::new(1);
        let (tried, tries) = mpsc::channel();
        pool.refill(move || {
            tried.send(()).expect("the test listens");
            Err("no processes left".to_owned())
        });
        for _ in 0..6 {
            tries.recv().expect("a try");
        }
        assert!(
            pool.take(None).is_none(),
            "a task waited for a failing child"
        );

        let stopped = Instant::now();
        pool.shutdown();
        assert!(tries.recv().is_err(), "tried after the shutdown");
        assert!(stopped.elapsed() < FIRST_PAUSE * 30, "waited out the pause");
    }
}
