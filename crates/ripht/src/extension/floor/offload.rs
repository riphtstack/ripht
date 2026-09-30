//! Named offload jobs: what `ripht_offload_call(job, input)` does.
//!
//! ```text
//! ripht_offload_call(job, input)
//! -> look the job up in the installed set       unknown_job
//! -> reactor::open · offload_pair               PHP holds the read end's handle
//! -> copy the input · queue the task            offload_queue: …
//! pool worker
//! -> caller already closed? skip the task
//! -> catch_unwind(job(&input))
//! -> write one reply · drop the reply end       PHP reads the reply to EOF
//! ```
//!
//! The reply is one status byte and its body:
//!
//! ```text
//! [0x00][reply bytes]      the job returned Ok
//! [0x01][utf-8 message]    the job returned Err
//! [0x02]                   the job panicked
//! ```
//!
//! The job table is the one the extensions registered through
//! [`OffloadRegistry`](crate::extension::offload::OffloadRegistry) while their set
//! was built; until the engine entry installs it ([`super::install`]) every call is
//! refused `unknown_job`. The input is copied before the native returns, so no PHP
//! string outlives the call.
//!
//! Jobs run on a fixed pool of [`workers`] threads, started by the first call and
//! fed from one FIFO queue whose receiver sits in a static `Mutex`. Pool threads
//! never enter the PHP engine, so the occupancy model is untouched. A panicking job
//! is contained by `catch_unwind` on its pool thread, which keeps serving; the
//! process panic hook still reports it. That containment holds under
//! `panic = "unwind"`; a binary built with `panic = "abort"` loses it.
//!
//! A caller that stops waiting — a cancelled park, or a serve worker's per-request
//! reset — closes its end. A write to the closed end fails with `EPIPE` and is
//! ignored, which is how a cancelled caller's result is discarded; `SO_NOSIGPIPE`
//! on macOS (set by [`reactor::offload_pair`]) and `MSG_NOSIGNAL` on Linux keep that
//! write from raising `SIGPIPE`. As an optimization a worker also skips a queued
//! task whose caller already closed. It asks `poll` for `POLLIN` and reads
//! `POLLHUP`: on macOS an AF_UNIX stream socket whose peer closed reports
//! `POLLHUP` only when some event is requested — with `events = 0` `poll` reports
//! nothing at all (measured).

use std::io;
use std::num::NonZero;
use std::os::fd::{AsRawFd, OwnedFd};
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;

use super::reactor;
use crate::extension::offload::OffloadJob;

/// The reply status of a job that returned `Ok`.
pub(super) const REPLY_OK: u8 = 0;

/// The reply status of a job that returned `Err`.
pub(super) const REPLY_FAILED: u8 = 1;

/// The reply status of a job that panicked.
pub(super) const REPLY_PANICKED: u8 = 2;

/// The sending side of the pool's queue, created with the pool by the first call.
static QUEUE: Mutex<Option<Sender<Task>>> = Mutex::new(None);

/// The receiving side of the pool's queue, shared by every pool thread.
static TASKS: Mutex<Option<Receiver<Task>>> = Mutex::new(None);

/// One queued call: the job, its copied input, and the end its reply is written to.
struct Task {
    job: OffloadJob,
    input: Vec<u8>,
    reply: OwnedFd,
}

/// Queues `job` with a copy of `input` and returns the reactor handle PHP reads the
/// reply from, or a refusal reason: `unknown_job` when no set is installed or the
/// name is not a registered job, a reactor or socketpair reason, or
/// `offload_queue: …` when the pool cannot start.
pub(crate) fn call(job: &[u8], input: &[u8]) -> Result<u64, String> {
    let Some(job) = std::str::from_utf8(job)
        .ok()
        .and_then(|name| super::installed()?.offload_registrations().job(name))
    else {
        return Err("unknown_job".to_string());
    };

    reactor::open()?;
    let (handle, reply) = reactor::offload_pair()?;
    let task = Task {
        job,
        input: input.to_vec(),
        reply,
    };

    // A refused task has already dropped its reply end; closing the PHP end too
    // keeps the refused call from leaving a registered handle behind.
    if let Err(reason) = submit(task) {
        let _ = reactor::close(handle);

        return Err(reason);
    }

    Ok(handle)
}

/// How many threads the pool runs: the parallelism the platform reports, or one.
fn workers() -> usize {
    thread::available_parallelism().map_or(1, NonZero::get)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Queues `task`, starting the pool first when this is the first task.
fn submit(task: Task) -> Result<(), String> {
    let mut queue = lock(&QUEUE);
    let sender = match &mut *queue {
        Some(sender) => sender,
        empty @ None => empty.insert(start()?),
    };

    sender
        .send(task)
        .map_err(|_| "offload_queue: closed".to_string())
}

/// Starts the pool's threads over a fresh queue and returns its sending side. A
/// pool that started some threads before a spawn failed serves with those; one
/// that started none is refused.
fn start() -> Result<Sender<Task>, String> {
    let (sender, receiver) = mpsc::channel();

    *lock(&TASKS) = Some(receiver);

    let mut started = 0;

    for index in 0..workers() {
        let spawned = thread::Builder::new()
            .name(format!("ripht-offload-{index}"))
            .spawn(serve);

        match spawned {
            Ok(_) => started += 1,
            Err(error) if started == 0 => return Err(format!("offload_queue: {error}")),
            Err(_) => break,
        }
    }

    Ok(sender)
}

/// A pool thread's body: run tasks in queue order until the queue closes.
fn serve() {
    while let Some(task) = next_task() {
        run(task);
    }
}

/// Takes the next task, waiting for one. The lock is held while this thread waits,
/// so exactly one idle thread waits in `recv` and the others wait for the lock.
fn next_task() -> Option<Task> {
    lock(&TASKS).as_ref()?.recv().ok()
}

/// Runs one task and writes its reply, unless its caller already closed.
fn run(task: Task) {
    if caller_closed(&task.reply) {
        return;
    }

    let Task { job, input, reply } = task;

    // `AssertUnwindSafe` is sound here: the closure borrows only `input`, which this
    // thread owns and drops right after, so nothing observes a half-updated value.
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| job(&input)));

    // A failed write is a caller that closed while the job ran; its result is
    // discarded by design.
    let _ = match outcome {
        Ok(Ok(body)) => send_reply(&reply, REPLY_OK, &body),
        Ok(Err(message)) => send_reply(&reply, REPLY_FAILED, message.as_bytes()),
        Err(_) => send_reply(&reply, REPLY_PANICKED, &[]),
    };
}

/// Reports whether the caller's end of `reply` is closed.
fn caller_closed(reply: &OwnedFd) -> bool {
    let mut probe = libc::pollfd {
        fd: reply.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };

    // SAFETY: `probe` is one valid `pollfd` naming a descriptor `reply` keeps open
    // for the call, and a zero timeout never blocks.
    let ready = unsafe { libc::poll(&raw mut probe, 1, 0) };

    ready > 0 && probe.revents & libc::POLLHUP != 0
}

fn send_reply(reply: &OwnedFd, status: u8, body: &[u8]) -> io::Result<()> {
    send_all(reply, &[status])?;
    send_all(reply, body)
}

/// Sends every byte of `bytes` on the blocking socket `fd`, retrying an
/// interrupted send.
fn send_all(fd: &OwnedFd, mut bytes: &[u8]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    while !bytes.is_empty() {
        // SAFETY: `fd` is open for the call and `bytes` is a valid slice of its length.
        let sent = unsafe { libc::send(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), flags) };

        match usize::try_from(sent) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(sent) => bytes = &bytes[sent..],
            Err(_) => {
                let error = io::Error::last_os_error();

                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::{REPLY_FAILED, REPLY_OK, REPLY_PANICKED, Task, call, submit, workers};
    use crate::extension::floor::{reactor, test_globals};
    use crate::extension::offload::OffloadJob;

    /// How long any reply or barrier may take before the test fails instead of hanging.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// Pool workers inside [`every_worker_at_once`].
    static ARRIVED: AtomicUsize = AtomicUsize::new(0);

    /// Runs of [`counts_runs`].
    static RUNS: AtomicUsize = AtomicUsize::new(0);

    /// Callers [`closes_its_caller`] closed.
    static CLOSED: AtomicUsize = AtomicUsize::new(0);

    fn reverse(input: &[u8]) -> Result<Vec<u8>, String> {
        Ok(input.iter().rev().copied().collect())
    }

    fn fails(_input: &[u8]) -> Result<Vec<u8>, String> {
        Err("refused on purpose".to_string())
    }

    fn panics(_input: &[u8]) -> Result<Vec<u8>, String> {
        panic!("an offload job panicked");
    }

    fn counts_runs(_input: &[u8]) -> Result<Vec<u8>, String> {
        RUNS.fetch_add(1, Ordering::SeqCst);

        Ok(Vec::new())
    }

    /// Holds its worker until every pool worker holds one of these, so it answers only
    /// when the whole pool is alive and free at once.
    fn every_worker_at_once(_input: &[u8]) -> Result<Vec<u8>, String> {
        ARRIVED.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();

        while ARRIVED.load(Ordering::SeqCst) < workers() {
            if started.elapsed() > PATIENCE {
                return Err("the pool never filled".to_string());
            }

            std::thread::sleep(Duration::from_millis(1));
        }

        Ok(b"all".to_vec())
    }

    /// Closes the reactor handle its input names, the caller's end of its own reply
    /// socket, then answers 64 KiB into the closed socket.
    fn closes_its_caller(input: &[u8]) -> Result<Vec<u8>, String> {
        let id = u64::from_le_bytes(input.try_into().map_err(|_| "not a handle")?);

        reactor::close(id)?;
        CLOSED.fetch_add(1, Ordering::SeqCst);

        Ok(vec![0; 1 << 16])
    }

    /// Queues `job` over a fresh socketpair and returns the caller's end.
    /// The read timeout is set before the task is queued: macOS refuses
    /// `SO_RCVTIMEO` with `EINVAL` once the socket's peer has closed.
    fn submitted(job: OffloadJob, input: &[u8]) -> UnixStream {
        let (caller, reply) = UnixStream::pair().expect("socketpair");

        caller
            .set_read_timeout(Some(PATIENCE))
            .expect("read timeout");
        submit(Task {
            job,
            input: input.to_vec(),
            reply: OwnedFd::from(reply),
        })
        .expect("the task is queued");

        caller
    }

    fn reply_of(mut caller: UnixStream) -> Vec<u8> {
        let mut reply = Vec::new();

        caller.read_to_end(&mut reply).expect("the reply arrives");

        reply
    }

    /// Gives `SIGPIPE` its default action, which ends the process, until dropped;
    /// the drop, a failed assertion's unwind included, restores what it replaced.
    struct DefaultSigpipe(libc::sighandler_t);

    impl DefaultSigpipe {
        fn install() -> Self {
            // SAFETY: `signal` only swaps this process's SIGPIPE disposition.
            Self(unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) })
        }
    }

    impl Drop for DefaultSigpipe {
        fn drop(&mut self) {
            // SAFETY: restores the disposition `install` replaced.
            unsafe { libc::signal(libc::SIGPIPE, self.0) };
        }
    }

    /// Occupies every pool worker at once and waits for all of them to answer.
    fn assert_the_whole_pool_answers() {
        ARRIVED.store(0, Ordering::SeqCst);

        let callers: Vec<UnixStream> = (0..workers())
            .map(|_| submitted(every_worker_at_once, b""))
            .collect();

        for caller in callers {
            assert_eq!(reply_of(caller), b"\x00all");
        }
    }

    #[test]
    fn a_call_before_any_install_is_an_unknown_job() {
        assert_eq!(call(b"anything", b"").err().as_deref(), Some("unknown_job"));
    }

    #[test]
    fn a_result_and_an_error_become_status_framed_replies() {
        let _globals = test_globals();

        assert_eq!(REPLY_OK, 0);
        assert_eq!(REPLY_FAILED, 1);
        assert_eq!(reply_of(submitted(reverse, b"a\0c")), b"\x00c\0a");
        assert_eq!(reply_of(submitted(fails, b"")), b"\x01refused on purpose");
    }

    #[test]
    fn a_panicking_job_replies_panicked_and_the_pool_survives() {
        let _globals = test_globals();
        let hook = std::panic::take_hook();

        std::panic::set_hook(Box::new(|_| {}));

        let callers: Vec<UnixStream> = (0..=workers()).map(|_| submitted(panics, b"")).collect();
        let replies: Vec<Vec<u8>> = callers.into_iter().map(reply_of).collect();

        std::panic::set_hook(hook);

        for reply in replies {
            assert_eq!(reply, [REPLY_PANICKED]);
        }

        assert_the_whole_pool_answers();
    }

    /// The reply socket is the real one `ripht_offload_call` mints, and `SIGPIPE`
    /// keeps its default action for the whole test, so a write that raised it
    /// would end the test process.
    #[test]
    fn a_reply_to_a_closed_caller_leaves_the_worker_and_the_process_running() {
        let _globals = test_globals();

        reactor::open().expect("the reactor opens");
        CLOSED.store(0, Ordering::SeqCst);

        let _sigpipe = DefaultSigpipe::install();

        for _ in 0..workers() {
            let (read_id, write_fd) = reactor::offload_pair().expect("an offload pair");

            submit(Task {
                job: closes_its_caller,
                input: read_id.to_le_bytes().to_vec(),
                reply: write_fd,
            })
            .expect("the task is queued");
        }

        let started = Instant::now();

        while CLOSED.load(Ordering::SeqCst) < workers() && started.elapsed() < PATIENCE {
            std::thread::sleep(Duration::from_millis(1));
        }

        assert_the_whole_pool_answers();
        assert_eq!(CLOSED.load(Ordering::SeqCst), workers());
    }

    /// A caller that closed before its task ran is skipped; the whole-pool barrier
    /// queued behind it proves the queue moved past the task.
    #[test]
    fn a_task_whose_caller_already_closed_is_skipped() {
        let _globals = test_globals();

        RUNS.store(0, Ordering::SeqCst);

        let (caller, reply) = UnixStream::pair().expect("socketpair");

        drop(caller);
        submit(Task {
            job: counts_runs,
            input: Vec::new(),
            reply: OwnedFd::from(reply),
        })
        .expect("the task is queued");

        assert_the_whole_pool_answers();
        assert_eq!(RUNS.load(Ordering::SeqCst), 0);
    }
}
