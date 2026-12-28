//! Pool of pre-booted single-use PHP child processes for linked workers.
//!
//! Each spare boots PHP, loads the autoloader and optional bootstrap script,
//! signals readiness with `'R'`, and blocks waiting for a `'L'` lease byte. Its
//! socket joins the request reactor only when leased to a PHP task.
use std::collections::VecDeque;
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::net::TcpStream as Stream;
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use super::super::children::{self, Exit};
use super::super::sys;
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
    /// The last child failed to start, so a task doesn't wait for the next.
    failing: bool,
    stopped: bool,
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
            shared: Arc::default(),
        }
    }

    /// Takes a ready spare. With none ready but one booting, waits for that one:
    /// it started first, so it is ready no later than a child launched now. `None`
    /// asks the caller to launch its own, also while spares fail to start.
    pub(super) fn take(&self) -> Option<Child> {
        let (mut state, _) = self
            .shared
            .changed
            .wait_timeout_while(self.shared.lock(), PREAMBLE_TIMEOUT, |state| {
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

    /// Starts children with `launch` on a thread of its own until enough are ready.
    pub(super) fn refill(&self, launch: impl Fn() -> Result<Child, String> + Send + 'static) {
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
        "a ready PHP child did not start: {reason}. Ripht tries again after a pause, and starts a new child for each ripht_process_run() meanwhile"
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
                log(&format!(
                    "a ready PHP child started after {failures} failed"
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
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
        }
    }
}

fn start_one(shared: &Shared, target: usize, launch: impl Fn() -> Result<Child, String>) -> Step {
    let mut state = shared.lock();
    if state.stopped || state.ready.len() >= target {
        state.refilling = false;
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
            children::wait_for_end(pid, ENDING_BOUND);
        }
        let ended = discard(pid);

        match self {
            Self::Late => format!(
                "it was not ready within {} seconds",
                PREAMBLE_TIMEOUT.as_secs()
            ),
            Self::Wrote => "its bootstrap file wrote to RIPHT_CHILD_HANDLE".to_owned(),
            Self::Ending => match ended {
                Some(Exit::Exited(status)) => format!("it exited with status {status}"),
                Some(Exit::Signaled(signal)) => format!("signal {signal} ended it"),
                Some(Exit::TimedOut | Exit::Unobserved) | None => "it ended".to_owned(),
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
    use crate::extension::floor::test_globals;

    /// A child that is ready at once, and the end its PHP would hold.
    fn ready_child() -> (Child, Stream) {
        let (ours, mut theirs) = Stream::pair().expect("pair");
        theirs.write_all(b"R").expect("ready byte");
        let pid = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep")
            .id();
        children::record(pid, true);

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
                let (child, theirs) = ready_child();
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
                "a ready PHP child started after 3 failed".to_owned(),
            ]
        );
        let child = pool.take().expect("the ready child");
        let mut byte = [0];
        let mut peer = peer.into_inner().expect("the child's end");
        peer.read_exact(&mut byte).expect("lease");
        assert_eq!(&byte, b"L");
        assert_eq!(discard(child.pid), Some(Exit::Signaled(libc::SIGKILL)));
    }

    #[test]
    fn a_shutdown_ends_the_pause_after_a_failure() {
        let pool = Pool::new(1);
        let (tried, tries) = mpsc::channel();
        pool.refill(move || {
            tried.send(()).expect("the test listens");
            Err("no processes left".to_owned())
        });
        for _ in 0..5 {
            tries.recv().expect("a try");
        }
        assert!(pool.take().is_none(), "a task waited for a failing child");

        let stopped = Instant::now();
        pool.shutdown();
        assert!(tries.recv().is_err(), "tried after the shutdown");
        assert!(stopped.elapsed() < Duration::from_secs(1));
    }
}
