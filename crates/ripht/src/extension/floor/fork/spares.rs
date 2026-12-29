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
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;

use ripht_php_worker::WorkerReporter;

use super::super::sys;
use super::{Child, Environment, PREAMBLE_TIMEOUT, discard, launch};

#[derive(Debug)]
pub(super) struct Pool {
    target: usize,
    state: Arc<Mutex<State>>,
    booted: Arc<Condvar>,
}

#[derive(Debug, Default)]
struct State {
    ready: VecDeque<Child>,
    refilling: bool,
    starting: Option<u32>,
    failures: usize,
    stopped: bool,
    /// Told once, when the pool is first full.
    reporter: Option<WorkerReporter>,
}

const MAX_FAILURES: usize = 3;

impl Pool {
    pub(super) fn new(target: usize) -> Self {
        Self {
            target,
            state: Arc::default(),
            booted: Arc::default(),
        }
    }

    /// Has the pool tell the host when it is first full.
    pub(super) fn report_to(&self, reporter: WorkerReporter) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.reporter = Some(reporter);
    }

    /// Takes a ready spare. With none ready but one booting, waits for that one:
    /// it started first, so it is ready no later than a child launched now.
    pub(super) fn take(&self) -> Result<Option<Child>, String> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut state, _) = self
            .booted
            .wait_timeout_while(state, PREAMBLE_TIMEOUT, |state| {
                state.ready.is_empty() && state.starting.is_some() && !state.stopped
            })
            .unwrap_or_else(PoisonError::into_inner);
        while let Some(child) = state.ready.pop_front() {
            let mut stream = Stream::from(child.socket);
            let mut byte = [0];
            let idle = stream.set_nonblocking(true).is_ok()
                && matches!(stream.read(&mut byte), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                && stream.set_nonblocking(false).is_ok();
            if idle && stream.write_all(b"L").is_ok() {
                return Ok(Some(Child {
                    socket: stream.into(),
                    pid: child.pid,
                }));
            }
            discard(child.pid);
        }
        if state.failures >= MAX_FAILURES {
            return Err("child_boot_failed".into());
        }
        Ok(None)
    }

    pub(super) fn refill(&self, preamble: Vec<u8>, env: &Arc<Environment>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.refilling
            || state.stopped
            || state.failures >= MAX_FAILURES
            || state.ready.len() >= self.target
        {
            return;
        }
        state.refilling = true;
        let shared = Arc::clone(&self.state);
        let booted = Arc::clone(&self.booted);
        let target = self.target;
        let inherited = Arc::clone(env);
        let builder = thread::Builder::new().name("ripht-child-refill".into());
        if sys::spawn_masked(builder, move || {
            refill(&shared, &booted, target, &preamble, &inherited)
        })
        .is_err()
        {
            state.refilling = false;
            state.failures += 1;
        }
    }

    pub(super) fn shutdown(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.stopped = true;
        self.booted.notify_all();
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

fn refill(
    shared: &Mutex<State>,
    booted: &Condvar,
    target: usize,
    preamble: &[u8],
    inherited: &Environment,
) {
    loop {
        let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
        if state.stopped {
            return;
        }
        if let Ok(child) = launch(preamble, super::Launch::Spare, inherited) {
            let pid = child.pid;
            state.starting = Some(pid);
            drop(state);
            let ready = wait_for_boot(child);
            state = shared.lock().unwrap_or_else(PoisonError::into_inner);
            if state.stopped {
                return;
            }
            state.starting = None;
            if let Some(child) = ready {
                state.ready.push_back(child);
                state.failures = 0;
            } else {
                state.failures += 1;
                discard(pid);
            }
            booted.notify_all();
        } else {
            state.failures += 1;
        }
        let ready = state.ready.len();
        if state.failures >= MAX_FAILURES || ready >= target {
            state.refilling = false;
            let reporter = state.reporter.take_if(|_| ready >= target);
            drop(state);
            if let Some(reporter) = reporter {
                // A closed pipe means the host is stopping this worker.
                let _ = reporter.children_ready(u32::try_from(ready).unwrap_or(u32::MAX));
            }
            return;
        }
    }
}

fn wait_for_boot(child: Child) -> Option<Child> {
    let mut stream = Stream::from(child.socket);
    let mut byte = [0];
    if stream.set_read_timeout(Some(PREAMBLE_TIMEOUT)).is_ok()
        && stream.read_exact(&mut byte).is_ok()
        && byte == *b"R"
        && stream.set_read_timeout(None).is_ok()
    {
        return Some(Child {
            pid: child.pid,
            socket: stream.into(),
        });
    }
    None
}
