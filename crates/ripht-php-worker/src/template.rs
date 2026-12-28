//! Unix worker template process: starts PHP once and forks workers from it.
//!
//! When the host launches the executable with [`WORKER_TEMPLATE_ENV`] set to
//! `"1"` and a Unix socket on `stdin`, this module boots PHP once through the
//! caller's bootstrap closure and then loops waiting for fork commands from the
//! host. Every forked worker inherits PHP's already-initialized state—including
//! OPcache shared memory—so replacement workers start warm, just like PHP-FPM's
//! master process forking children.
//!
//! # Fork safety and descriptor cleanup
//!
//! - **Single-threaded check:** calling `fork()` while another thread holds a
//!   lock can deadlock the child, so the template spawns no threads and checks
//!   the OS thread count before every fork.
//! - **Pipe passing:** the host sends each new worker's request and response
//!   pipes over the control socket via `SCM_RIGHTS`.
//! - **Child hygiene:** each forked worker restores `SIGCHLD` to default,
//!   keeps only `fd 0..=2`, its two pipes, PHP's startup descriptors, and the
//!   read end of a lifeline pipe, and closes every other file descriptor.
//! - **Orphan protection:** the template holds the write end of the lifeline
//!   pipe without ever writing to it. If the template exits unexpectedly, the
//!   child's lifeline thread hits EOF and terminates the worker with `SIGKILL`.

use std::collections::{HashSet, VecDeque};
use std::error::Error as StdError;
use std::fs::File;
use std::io::{self, Read, Write as _};
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use ripht_php_protocol::{
    FORK_DESCRIPTORS, PROTOCOL_VERSION, ProtocolError, TemplateCommand, TemplateEvent,
    TemplateInit, WORKER_TEMPLATE_ENV, WorkerIdentity, WorkerRuntimeIdentity, read_frame,
    write_frame,
};
use serde::de::DeserializeOwned;

use crate::WorkerEngine;
use crate::threads::spawn_masked;
use crate::worker::{WorkerError, read_init_frame, request_stream};

/// A worker this template forked, with what its request loop needs.
pub(crate) struct ForkedWorker {
    pub(crate) requests: File,
    pub(crate) responses: File,
    pub(crate) identity: WorkerIdentity,
    pub(crate) runtime: WorkerRuntimeIdentity,
}

/// Reports whether the host started this process as a template, removing the
/// marker so that nothing this process starts inherits it.
pub(crate) fn requested() -> Result<bool, WorkerError> {
    if std::env::var_os(WORKER_TEMPLATE_ENV).is_none_or(|value| value != "1") {
        return Ok(false);
    }

    ensure_single_threaded().map_err(template_error)?;
    // SAFETY: the process runs this one thread, checked above.
    unsafe { std::env::remove_var(WORKER_TEMPLATE_ENV) };

    Ok(true)
}

/// Starts PHP through `bootstrap` and serves forks until the host closes the
/// socket, which returns `None`. Returns `Some` only in a forked worker.
pub(crate) fn serve<I, B, E>(bootstrap: B) -> Result<Option<ForkedWorker>, WorkerError>
where
    I: DeserializeOwned,
    B: FnOnce(I) -> Result<WorkerEngine, E>,
    E: StdError + Send + Sync + 'static,
{
    let socket = request_stream().map_err(WorkerError::RequestStream)?;
    let mut control = Control {
        socket: UnixStream::from(OwnedFd::from(socket)),
        received: VecDeque::new(),
    };
    let init: TemplateInit<I> = read_init_frame(&mut control)?;

    let engine = match bootstrap(init.payload) {
        Ok(engine) => engine,
        Err(error) => {
            // The template exits on the bootstrap error either way; the event
            // only lets the host name it.
            let _ = control.send(&TemplateEvent::StartupFailed {
                protocol: PROTOCOL_VERSION,
                startup_failure: error.to_string(),
            });
            return Err(WorkerError::Bootstrap(Box::new(error)));
        }
    };
    let template = Template::open(control, engine.runtime).map_err(template_error)?;

    template.control.send(&TemplateEvent::Ready {
        protocol: PROTOCOL_VERSION,
        pid: own_pid()?,
    })?;
    template.run()
}

/// The host socket, read with `recvmsg` so descriptors a fork carries are kept.
struct Control {
    socket: UnixStream,
    received: VecDeque<OwnedFd>,
}

impl Control {
    fn send(&self, event: &TemplateEvent) -> Result<(), WorkerError> {
        write_frame(&mut &self.socket, event).map_err(WorkerError::Template)
    }

    fn fork_descriptors(&mut self) -> Result<[OwnedFd; FORK_DESCRIPTORS], WorkerError> {
        if self.received.len() != FORK_DESCRIPTORS {
            return Err(template_error(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "a fork carried {} descriptors instead of {FORK_DESCRIPTORS}",
                    self.received.len()
                ),
            )));
        }

        let requests = self.received.pop_front().expect("counted above");
        let responses = self.received.pop_front().expect("counted above");

        Ok([requests, responses])
    }
}

impl Read for Control {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Room for eight descriptors, aligned for `cmsghdr`.
        let mut space = [0_u64; 8];
        let mut iov = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        // SAFETY: `msghdr` is plain data; zero is a valid empty value.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &raw mut iov;
        message.msg_iovlen = 1;
        message.msg_control = space.as_mut_ptr().cast();
        message.msg_controllen = std::mem::size_of_val(&space) as _;

        let read = loop {
            // SAFETY: `message` points at `iov` and `space`, both live and
            // writable for the lengths it names.
            let read = unsafe { libc::recvmsg(self.socket.as_raw_fd(), &raw mut message, RECEIVE) };
            if read >= 0 {
                break read as usize;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        };

        // SAFETY: `recvmsg` filled `message`; the header macros walk only the
        // control bytes it reported.
        let mut header = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
        while !header.is_null() {
            // SAFETY: a non-null header lies inside `space`.
            let entry = unsafe { &*header };
            if entry.cmsg_level == libc::SOL_SOCKET && entry.cmsg_type == libc::SCM_RIGHTS {
                // SAFETY: `CMSG_LEN(0)` is a size computation.
                let data_length = entry.cmsg_len as usize - unsafe { libc::CMSG_LEN(0) } as usize;
                // SAFETY: an `SCM_RIGHTS` header's data holds that many descriptors.
                let data = unsafe { libc::CMSG_DATA(header) }.cast::<RawFd>();
                for index in 0..data_length / std::mem::size_of::<RawFd>() {
                    // SAFETY: `index` is inside the data counted above; the
                    // kernel installed each descriptor in this process for the
                    // caller to own.
                    let descriptor =
                        unsafe { OwnedFd::from_raw_fd(data.add(index).read_unaligned()) };
                    #[cfg(not(target_os = "linux"))]
                    close_on_exec(descriptor.as_raw_fd());
                    self.received.push_back(descriptor);
                }
            }
            // SAFETY: as for `CMSG_FIRSTHDR`.
            header = unsafe { libc::CMSG_NXTHDR(&raw const message, header) };
        }

        if message.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a fork carried more descriptors than one read accepts",
            ));
        }

        Ok(read)
    }
}

#[cfg(target_os = "linux")]
const RECEIVE: libc::c_int = libc::MSG_CMSG_CLOEXEC;

/// macOS has no flag that installs received descriptors close-on-exec; the
/// template runs one thread, so none can cross an exec before
/// [`close_on_exec`] marks it.
#[cfg(not(target_os = "linux"))]
const RECEIVE: libc::c_int = 0;

#[cfg(not(target_os = "linux"))]
fn close_on_exec(descriptor: RawFd) {
    // SAFETY: fcntl changes only this descriptor's flags.
    unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
}

/// Write end of the pipe the child-exit handler writes to. It mirrors the
/// process's one SIGCHLD disposition.
static CHILD_EXITED: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_child_exit(_signal: libc::c_int) {
    let saved = io::Error::last_os_error().raw_os_error();
    let byte = 1_u8;

    // SAFETY: write is async-signal-safe, and the pipe is nonblocking, so a
    // full pipe drops the byte instead of blocking; one byte is enough to wake
    // the loop.
    unsafe {
        libc::write(
            CHILD_EXITED.load(Ordering::Relaxed),
            (&raw const byte).cast(),
            1,
        )
    };

    if let Some(saved) = saved {
        // SAFETY: errno is this thread's; restoring it keeps the handler from
        // changing what the interrupted code reads.
        unsafe { *errno() = saved };
    }
}

#[cfg(target_os = "linux")]
fn errno() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno location.
    unsafe { libc::__errno_location() }
}

#[cfg(not(target_os = "linux"))]
fn errno() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno location.
    unsafe { libc::__error() }
}

struct Template {
    control: Control,
    runtime: WorkerRuntimeIdentity,
    /// Read end each worker keeps; the template holds the write end until it exits.
    lifeline: [OwnedFd; 2],
    /// Read end the loop polls; the child-exit handler writes the other.
    child_exited: [OwnedFd; 2],
    /// Descriptors open once PHP started, apart from the template's own.
    engine_descriptors: Vec<RawFd>,
    children: HashSet<libc::pid_t>,
}

impl Template {
    /// Records PHP's descriptors and installs the child-exit handler.
    fn open(control: Control, runtime: WorkerRuntimeIdentity) -> io::Result<Self> {
        let lifeline = pipe()?;
        let child_exited = pipe()?;
        for end in &child_exited {
            // SAFETY: fcntl changes only this descriptor's status flags.
            if unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let own = [
            control.socket.as_raw_fd(),
            lifeline[0].as_raw_fd(),
            lifeline[1].as_raw_fd(),
            child_exited[0].as_raw_fd(),
            child_exited[1].as_raw_fd(),
        ];
        let engine_descriptors = open_descriptors()?
            .into_iter()
            .filter(|descriptor| !own.contains(descriptor))
            .collect();

        CHILD_EXITED.store(child_exited[1].as_raw_fd(), Ordering::Relaxed);
        // SAFETY: the handler only writes to a pipe and restores errno.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigemptyset(&raw mut action.sa_mask);
            action.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
            action.sa_sigaction = on_child_exit as *const () as usize;
            if libc::sigaction(libc::SIGCHLD, &raw const action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }

        Ok(Self {
            control,
            runtime,
            lifeline,
            child_exited,
            engine_descriptors,
            children: HashSet::new(),
        })
    }

    fn run(mut self) -> Result<Option<ForkedWorker>, WorkerError> {
        loop {
            let mut polls = [
                libc::pollfd {
                    fd: self.control.socket.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.child_exited[0].as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `polls` is a live array of two `pollfd`.
            if unsafe { libc::poll(polls.as_mut_ptr(), 2, -1) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(template_error(error));
            }

            if polls[1].revents != 0 {
                self.reap()?;
            }
            if polls[0].revents == 0 {
                continue;
            }

            let command = read_frame(&mut self.control).map_err(WorkerError::Template)?;
            match command {
                None => return Ok(None),
                Some(TemplateCommand::Kill { pid }) => self.kill(pid),
                Some(TemplateCommand::Fork {
                    slot_id,
                    generation,
                }) => {
                    let descriptors = self.control.fork_descriptors()?;
                    let identity = WorkerIdentity::new(slot_id, generation, NonZeroU32::MIN);

                    match self.fork(identity, descriptors) {
                        Ok(Some(descriptors)) => {
                            return Ok(Some(self.into_worker(identity, descriptors)));
                        }
                        Ok(None) => {}
                        Err(error) => self.control.send(&TemplateEvent::ForkFailed {
                            slot_id,
                            generation,
                            error: error.to_string(),
                        })?,
                    }
                }
            }
        }
    }

    /// Kills `pid` only while it is an unreaped child, so its number cannot
    /// have passed to another process.
    fn kill(&self, pid: NonZeroU32) {
        let Ok(pid) = libc::pid_t::try_from(pid.get()) else {
            return;
        };

        if self.children.contains(&pid) {
            // SAFETY: `pid` is a child this process has not reaped.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }

    fn reap(&mut self) -> Result<(), WorkerError> {
        let mut drained = [0_u8; 64];
        // SAFETY: a nonblocking read into a local buffer.
        while unsafe {
            libc::read(
                self.child_exited[0].as_raw_fd(),
                drained.as_mut_ptr().cast(),
                drained.len(),
            )
        } > 0
        {}

        let mut exited = Vec::new();
        for &pid in &self.children {
            let mut status = 0;
            // SAFETY: a nonblocking wait for one exact child.
            if unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) } == pid {
                exited.push((pid, status));
            }
        }

        for (pid, status) in exited {
            self.children.remove(&pid);
            let pid = u32::try_from(pid)
                .ok()
                .and_then(NonZeroU32::new)
                .expect("a reaped child has a positive pid");
            self.control.send(&TemplateEvent::Exited { pid, status })?;
        }

        Ok(())
    }

    /// Forks one worker. Returns the worker's descriptors in the worker, and
    /// `None` here once the host knows its pid.
    fn fork(
        &mut self,
        identity: WorkerIdentity,
        descriptors: [OwnedFd; FORK_DESCRIPTORS],
    ) -> io::Result<Option<[OwnedFd; FORK_DESCRIPTORS]>> {
        ensure_single_threaded()?;

        // SAFETY: this process runs one thread, checked above, so the child
        // starts holding no lock that another thread owned.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            return Ok(Some(descriptors));
        }

        drop(descriptors);
        self.children.insert(pid);
        let pid = u32::try_from(pid)
            .ok()
            .and_then(NonZeroU32::new)
            .expect("fork returned a positive pid");
        self.control
            .send(&TemplateEvent::Forked {
                slot_id: identity.slot_id(),
                generation: identity.generation(),
                pid,
            })
            .map_err(io::Error::other)?;

        Ok(None)
    }

    /// Turns the forked child into a worker. A worker that cannot set itself
    /// up exits before its handshake, which the host reports as a failed start.
    fn into_worker(
        self,
        identity: WorkerIdentity,
        descriptors: [OwnedFd; FORK_DESCRIPTORS],
    ) -> ForkedWorker {
        match self.worker_setup(identity, descriptors) {
            Ok(worker) => worker,
            Err(error) => {
                // `eprintln!` panics where stderr has no reader.
                let _ = writeln!(
                    io::stderr(),
                    "ripht worker: forked worker setup failed: {error}"
                );
                // SAFETY: ends this forked process without running the
                // template's exit handlers.
                unsafe { libc::_exit(1) }
            }
        }
    }

    fn worker_setup(
        self,
        identity: WorkerIdentity,
        [requests, responses]: [OwnedFd; FORK_DESCRIPTORS],
    ) -> io::Result<ForkedWorker> {
        let Self {
            control,
            runtime,
            lifeline: [lifeline, lifeline_write],
            child_exited,
            engine_descriptors,
            ..
        } = self;

        // SAFETY: restores the default disposition the template replaced.
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };

        let mut kept = vec![0, 1, 2, requests.as_raw_fd(), responses.as_raw_fd()];
        kept.push(lifeline.as_raw_fd());
        kept.extend_from_slice(&engine_descriptors);

        // The template's own descriptors close below with everything else not
        // kept, so their owners are given up rather than dropped.
        let _ = control.socket.into_raw_fd();
        let _ = lifeline_write.into_raw_fd();
        for end in child_exited {
            let _ = end.into_raw_fd();
        }
        for descriptor in open_descriptors()? {
            if !kept.contains(&descriptor) {
                // SAFETY: closes a descriptor nothing in this process owns.
                unsafe { libc::close(descriptor) };
            }
        }

        watch_lifeline(File::from(lifeline))?;

        Ok(ForkedWorker {
            requests: File::from(requests),
            responses: File::from(responses),
            identity: WorkerIdentity::new(
                identity.slot_id(),
                identity.generation(),
                own_pid().map_err(io::Error::other)?,
            ),
            runtime,
        })
    }
}

/// Ends this worker once the template has exited.
fn watch_lifeline(lifeline: File) -> io::Result<()> {
    spawn_masked(
        std::thread::Builder::new().name("ripht-template-lifeline".to_string()),
        move || {
            let mut byte = [0_u8; 1];
            while let Err(error) = (&lifeline).read(&mut byte) {
                if error.kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
            // SAFETY: signals this process only.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        },
    )?;

    Ok(())
}

fn pipe() -> io::Result<[OwnedFd; 2]> {
    let mut ends = [0; 2];
    // SAFETY: pipe writes two descriptors into the array.
    if unsafe { libc::pipe(ends.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and nothing else owns them.
    let ends = unsafe { [OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])] };
    for end in &ends {
        // SAFETY: fcntl changes only this descriptor's flags.
        if unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(ends)
}

/// Every descriptor open in this process.
fn open_descriptors() -> io::Result<Vec<RawFd>> {
    let listed: Vec<RawFd> = std::fs::read_dir("/dev/fd")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();

    // The listing's own descriptor is listed too, and closed by now.
    Ok(listed
        .into_iter()
        // SAFETY: fcntl only reads this descriptor's flags.
        .filter(|&descriptor| unsafe { libc::fcntl(descriptor, libc::F_GETFD) } >= 0)
        .collect())
}

fn own_pid() -> Result<NonZeroU32, WorkerError> {
    NonZeroU32::new(std::process::id()).ok_or(WorkerError::ProcessIdentity)
}

fn template_error(error: io::Error) -> WorkerError {
    WorkerError::Template(ProtocolError::Io(error))
}

/// A thread that just ended is still counted until the kernel releases it, so
/// a count above one is read again for a short while before it refuses.
fn ensure_single_threaded() -> io::Result<()> {
    const SETTLE: Duration = Duration::from_millis(100);

    let started = Instant::now();
    loop {
        match thread_count() {
            Some(1) => return Ok(()),
            Some(_) if started.elapsed() < SETTLE => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Some(threads) => {
                return Err(io::Error::other(format!(
                    "the worker template runs {threads} threads; forking a worker needs exactly one"
                )));
            }
            None => {
                return Err(io::Error::other(
                    "the worker template's thread count could not be read",
                ));
            }
        }
    }
}

/// `num_threads`, field 20 of `/proc/self/stat` (proc(5)), counted after the
/// parenthesized command name, which may hold spaces or `)`.
#[cfg(target_os = "linux")]
fn thread_count() -> Option<usize> {
    let stat = std::fs::read("/proc/self/stat").ok()?;
    let close = stat.iter().rposition(|&byte| byte == b')')?;
    let fields = std::str::from_utf8(&stat[close + 1..]).ok()?;
    fields.split_ascii_whitespace().nth(17)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn thread_count() -> Option<usize> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` is a writable `proc_taskinfo`, the buffer
    // `PROC_PIDTASKINFO` fills, and `size` is its length.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the call filled all `size` bytes.
    let info = unsafe { info.assume_init() };
    usize::try_from(info.pti_threadnum).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn thread_count() -> Option<usize> {
    None
}
