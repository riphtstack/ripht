//! Forked workers: one template process per worker command starts PHP once
//! and forks every worker from it.
//!
//! The template is the worker command run with `WORKER_TEMPLATE_ENV` set and
//! one end of a Unix socket on its stdin. A forked worker is the template's
//! child, not the host's, so the host neither waits for nor signals it: the
//! template reports each exit and kills on request, and only a worker it has
//! not yet reaped, so a PID the system reused is never signaled. When the
//! template is lost, every worker it forked ends with it, and the next fork
//! starts a new template. One that sends no response for [`RESPONSE_WAIT`] is
//! killed and counts as lost. A roll starts a new template and publishes it;
//! the one it replaces lives until the last worker forked from it exits.

use std::collections::HashMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncWriteExt, Interest};
use tokio::net::unix::pipe;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::Child;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::process::inheritance::{
    ChildDescriptors, restore_ignored_hangup, restore_open_file_limit,
};
use crate::runtime::{
    EXIT_STATUS_WAIT, FrameParts, PartialFrame, RuntimeError, WorkerCommand, exit_fields,
    exited_before_ready, read_versioned_json, write_versioned_frame,
};
use ripht_php_protocol::{
    DEFAULT_FRAME_LIMIT, FORK_DESCRIPTORS, ProtocolError, TemplateCommand, TemplateEvent,
    TemplateInit, WORKER_TEMPLATE_ENV, encode_frame_start,
};

/// How long a template may leave a fork or a kill without a response while it
/// sends nothing else either. It responds to both within milliseconds.
const RESPONSE_WAIT: Duration = Duration::from_secs(2);

/// How much longer a template may take once [`RESPONSE_WAIT`] is over. When a
/// paused container or virtual machine resumes, that wait can be over before
/// the template has had a chance to run.
const RESUME_WAIT: Duration = Duration::from_millis(100);

/// The template one worker command's slots fork from, started on first use.
#[derive(Default)]
pub(crate) struct WorkerTemplate {
    current: Mutex<Current>,
    /// Held while a fork starts a template, so concurrent forks start one.
    starting: tokio::sync::Mutex<()>,
    /// Templates that ended while workers or forks still depended on them.
    losses: Arc<AtomicU64>,
}

#[derive(Default)]
struct Current {
    process: Option<Arc<TemplateProcess>>,
    /// Roll epoch of the last published template, which a template started
    /// after a loss inherits.
    epoch: u64,
}

/// A template that started and reported ready but is not yet published.
/// Dropping it ends the template.
pub(crate) struct PreparedTemplate(Arc<TemplateProcess>);

/// A forked worker's process handle and the host ends of its streams.
pub(crate) struct ForkedLaunch {
    pub(crate) process: ForkedWorker,
    pub(crate) stdin: pipe::Sender,
    pub(crate) stdout: pipe::Receiver,
}

impl WorkerTemplate {
    /// Forks one worker, first starting the template when none is running.
    ///
    /// The template starts from the payload of the fork that starts it; a pool
    /// hands every worker the same payload.
    pub(crate) async fn fork<T: Serialize>(
        &self,
        command: &WorkerCommand,
        slot_id: u32,
        generation: NonZeroU64,
        payload: &T,
    ) -> Result<ForkedLaunch, RuntimeError> {
        let template = match self.running() {
            Some(template) => template,
            None => {
                let _starting = self.starting.lock().await;
                match self.running() {
                    Some(template) => template,
                    None => self.start_lost(command, payload).await?,
                }
            }
        };

        template.fork(slot_id, generation).await
    }

    fn running(&self) -> Option<Arc<TemplateProcess>> {
        lock(&self.current)
            .process
            .as_ref()
            .filter(|template| !template.is_lost())
            .cloned()
    }

    /// Starts a template in place of a lost one, in the epoch of the last
    /// published template. A roll that publishes meanwhile wins.
    async fn start_lost<T: Serialize>(
        &self,
        command: &WorkerCommand,
        payload: &T,
    ) -> Result<Arc<TemplateProcess>, RuntimeError> {
        let epoch = lock(&self.current).epoch;
        let started = TemplateProcess::start(command, payload, epoch, &self.losses).await?;
        let mut current = lock(&self.current);
        if current.epoch == epoch {
            current.process = Some(Arc::clone(&started));
            return Ok(started);
        }

        current
            .process
            .clone()
            .ok_or(RuntimeError::WorkerTemplateLost)
    }

    /// Starts a template for roll `epoch` and waits for it to report ready,
    /// without publishing it.
    pub(crate) async fn prepare<T: Serialize>(
        &self,
        command: &WorkerCommand,
        payload: &T,
        epoch: u64,
    ) -> Result<PreparedTemplate, RuntimeError> {
        command.ensure_executable_unchanged()?;
        TemplateProcess::start(command, payload, epoch, &self.losses)
            .await
            .map(PreparedTemplate)
    }

    /// Publishes `prepared`, so later forks start from it, unless a template
    /// of the same or a later epoch is already published.
    pub(crate) fn renew(&self, prepared: PreparedTemplate) {
        let mut current = lock(&self.current);
        if prepared.0.epoch > current.epoch {
            current.epoch = prepared.0.epoch;
            current.process = Some(prepared.0);
        }
    }

    /// How many of this command's templates ended while workers or forks
    /// still depended on them.
    pub(crate) fn losses(&self) -> u64 {
        self.losses.load(Ordering::SeqCst)
    }
}

/// Outcome of one fork, delivered by the event reader.
type ForkReply = Result<(NonZeroU32, watch::Receiver<Option<ExitStatus>>), RuntimeError>;

struct TemplateProcess {
    commands: mpsc::UnboundedSender<Outgoing>,
    state: Arc<Mutex<TemplateState>>,
    /// Tells the event reader that the template hangs.
    hung: Arc<Notify>,
    /// Roll epoch every worker forked from this template belongs to.
    epoch: u64,
}

struct TemplateState {
    pending: HashMap<(u32, NonZeroU64), PendingFork>,
    last_event: Instant,
    lost: bool,
}

impl TemplateState {
    /// Since when the template owes a response and sends nothing. A fork whose
    /// caller gave up counts until the template responds to it.
    fn silent_since(&self) -> Instant {
        self.pending
            .values()
            .map(|fork| fork.asked_at.max(self.last_event))
            .min()
            .unwrap_or_else(Instant::now)
    }
}

struct PendingFork {
    asked_at: Instant,
    reply: oneshot::Sender<ForkReply>,
}

struct Outgoing {
    command: TemplateCommand,
    descriptors: Vec<OwnedFd>,
}

impl TemplateProcess {
    async fn start<T: Serialize>(
        command: &WorkerCommand,
        payload: &T,
        epoch: u64,
        losses: &Arc<AtomicU64>,
    ) -> Result<Arc<Self>, RuntimeError> {
        let (host, template) = std::os::unix::net::UnixStream::pair()?;
        let mut process = command.process();
        let mut descriptors = ChildDescriptors::prepare();

        process
            .env(WORKER_TEMPLATE_ENV, "1")
            .stdin(Stdio::from(OwnedFd::from(template)))
            .stdout(Stdio::inherit());
        // SAFETY: the callback runs after fork and before exec, using a buffer
        // allocated before fork and only system calls that do not allocate.
        unsafe {
            process.pre_exec(move || {
                descriptors.close_on_exec_above(2);
                restore_ignored_hangup();
                restore_open_file_limit();
                Ok(())
            });
        }
        let spawned = std::time::Instant::now();
        let mut child = process
            .spawn()
            .map_err(|error| command.not_started(error))?;
        drop(process);
        let pid = child.id();

        host.set_nonblocking(true)?;
        let (mut events, mut writer) = tokio::net::UnixStream::from_std(host)?.into_split();

        let response = async {
            write_versioned_frame(&mut writer, &TemplateInit::new(payload)).await?;
            read_versioned_json(&mut events).await
        };
        let response = match response.await {
            Ok(response) => response,
            Err(error) => return Err(exited_before_ready(error, child.wait()).await),
        };
        match ripht_php_protocol::decode_versioned_frame::<TemplateEvent>(&response)
            .map_err(RuntimeError::from_wire_protocol)?
        {
            TemplateEvent::Ready { .. } => {}
            TemplateEvent::StartupFailed {
                startup_failure, ..
            } => {
                let _ = child.wait().await;
                return Err(RuntimeError::WorkerStartupFailed(startup_failure));
            }
            _ => return Err(unexpected_event()),
        }

        let (commands, outgoing) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(TemplateState {
            pending: HashMap::new(),
            last_event: Instant::now(),
            lost: false,
        }));
        let hung = Arc::new(Notify::new());

        tokio::spawn(write_commands(writer, outgoing));
        tokio::spawn(read_events(
            events,
            child,
            Arc::clone(&state),
            Arc::clone(&hung),
            Arc::clone(losses),
        ));
        tracing::info!(
            target: "ripht::worker",
            event = "worker.template_ready",
            pid,
            epoch,
            duration_ms = u64::try_from(spawned.elapsed().as_millis()).unwrap_or(u64::MAX),
            "worker template ready"
        );

        Ok(Arc::new(Self {
            commands,
            state,
            hung,
            epoch,
        }))
    }

    fn is_lost(&self) -> bool {
        lock(&self.state).lost
    }

    async fn fork(
        self: &Arc<Self>,
        slot_id: u32,
        generation: NonZeroU64,
    ) -> Result<ForkedLaunch, RuntimeError> {
        let (request_read, request_write) = std::io::pipe()?;
        let (response_read, response_write) = std::io::pipe()?;
        let stdin = pipe::Sender::from_owned_fd(request_write.into())?;
        let stdout = pipe::Receiver::from_owned_fd(response_read.into())?;
        let (reply, forked) = oneshot::channel();

        {
            let mut state = lock(&self.state);
            if state.lost {
                return Err(RuntimeError::WorkerTemplateLost);
            }
            state.pending.insert(
                (slot_id, generation),
                PendingFork {
                    asked_at: Instant::now(),
                    reply,
                },
            );
        }
        self.commands
            .send(Outgoing {
                command: TemplateCommand::Fork {
                    slot_id,
                    generation,
                },
                descriptors: vec![request_read.into(), response_write.into()],
            })
            .map_err(|_| RuntimeError::WorkerTemplateLost)?;
        let (pid, exit) = self
            .wait_for_response(forked)
            .await
            .map_err(|_| RuntimeError::WorkerTemplateLost)??;

        Ok(ForkedLaunch {
            process: ForkedWorker {
                pid,
                exit,
                template: Arc::clone(self),
            },
            stdin,
            stdout,
        })
    }

    /// Waits for the template to respond. One that hangs is killed, which
    /// resolves every caller as for any lost template.
    async fn wait_for_response<T>(&self, response: impl Future<Output = T>) -> T {
        tokio::pin!(response);
        let mut silent_since = lock(&self.state).silent_since();
        loop {
            let limit = silent_since + RESPONSE_WAIT;
            if let Ok(response) = tokio::time::timeout_at(limit, &mut response).await {
                return response;
            }
            if let Ok(response) = tokio::time::timeout(RESUME_WAIT, &mut response).await {
                return response;
            }
            let last_event = lock(&self.state).last_event;
            if last_event <= silent_since {
                self.hung.notify_one();

                return response.await;
            }
            silent_since = last_event;
        }
    }

    /// Asks the template to kill `pid`. A template that is gone has already
    /// taken its workers with it, so a refused send needs no response.
    fn kill(&self, pid: NonZeroU32) {
        let _ = self.commands.send(Outgoing {
            command: TemplateCommand::Kill { pid },
            descriptors: Vec::new(),
        });
    }
}

/// A worker the template forked.
pub(crate) struct ForkedWorker {
    pid: NonZeroU32,
    exit: watch::Receiver<Option<ExitStatus>>,
    template: Arc<TemplateProcess>,
}

impl ForkedWorker {
    pub(crate) fn id(&self) -> u32 {
        self.pid.get()
    }

    /// Roll epoch of the template this worker was forked from.
    pub(crate) fn epoch(&self) -> u64 {
        self.template.epoch
    }

    /// Whether the template is gone, which ends every worker it forked.
    pub(crate) fn has_lost_template(&self) -> bool {
        self.template.is_lost()
    }

    pub(crate) fn try_wait(&self) -> Option<ExitStatus> {
        *self.exit.borrow()
    }

    pub(crate) async fn wait(&mut self) -> ExitStatus {
        match self.exit.wait_for(Option::is_some).await {
            Ok(status) => status.expect("waited for a status"),
            // The event reader is gone, and the template with it.
            Err(_) => template_lost_status(),
        }
    }

    pub(crate) async fn kill(&mut self) {
        if self.try_wait().is_some() {
            return;
        }
        let template = Arc::clone(&self.template);
        template.kill(self.pid);
        template.wait_for_response(self.wait()).await;
    }
}

/// Widens `kill_on_drop` to a forked worker.
impl Drop for ForkedWorker {
    fn drop(&mut self) {
        if self.try_wait().is_none() {
            self.template.kill(self.pid);
        }
    }
}

/// What a worker reports once its template is gone: it ends itself with
/// SIGKILL as soon as its template exits.
fn template_lost_status() -> ExitStatus {
    ExitStatus::from_raw(libc::SIGKILL)
}

fn unexpected_event() -> RuntimeError {
    RuntimeError::from_wire_protocol(ProtocolError::UnsupportedFrame {
        kind: "template_event",
    })
}

fn lock<T>(state: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes commands in order until every sender is gone, then closes the
/// socket, which ends the template.
async fn write_commands(
    mut writer: OwnedWriteHalf,
    mut outgoing: mpsc::UnboundedReceiver<Outgoing>,
) {
    while let Some(Outgoing {
        command,
        descriptors,
    }) = outgoing.recv().await
    {
        if send_command(&mut writer, &command, &descriptors)
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn send_command(
    writer: &mut OwnedWriteHalf,
    command: &TemplateCommand,
    descriptors: &[OwnedFd],
) -> Result<(), RuntimeError> {
    let frame = encode_frame_start(command, 0, DEFAULT_FRAME_LIMIT)
        .map_err(RuntimeError::from_wire_protocol)?;

    let mut sent = 0;
    if !descriptors.is_empty() {
        let raw: Vec<RawFd> = descriptors.iter().map(AsRawFd::as_raw_fd).collect();
        let socket = writer.as_ref();
        sent = socket
            .async_io(Interest::WRITABLE, || {
                send_with_descriptors(socket.as_raw_fd(), &frame, &raw)
            })
            .await?;
    }
    writer.write_all(&frame[sent..]).await?;

    Ok(())
}

/// Sends the first bytes of `frame` with `descriptors` attached, returning how
/// many bytes went.
fn send_with_descriptors(
    socket: RawFd,
    frame: &[u8],
    descriptors: &[RawFd],
) -> std::io::Result<usize> {
    debug_assert!(descriptors.len() <= FORK_DESCRIPTORS);
    let data_length = std::mem::size_of_val(descriptors);
    // Room for the descriptors a fork carries, aligned for `cmsghdr`.
    let mut space = [0_u64; 8];
    // SAFETY: `CMSG_SPACE` is a size computation.
    let control_length = unsafe { libc::CMSG_SPACE(data_length as u32) } as usize;
    assert!(control_length <= std::mem::size_of_val(&space));

    let mut iov = libc::iovec {
        iov_base: frame.as_ptr().cast_mut().cast(),
        iov_len: frame.len(),
    };
    // SAFETY: `msghdr` is plain data; zero is a valid empty value.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = space.as_mut_ptr().cast();
    message.msg_controllen = control_length as _;

    // SAFETY: `message` names `space`, which holds `control_length` bytes, so
    // the first header and its data lie inside it; `sendmsg` only reads
    // `frame` through `iov`.
    let sent = unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(data_length as u32) as _;
        std::ptr::copy_nonoverlapping(
            descriptors.as_ptr(),
            libc::CMSG_DATA(header).cast::<RawFd>(),
            descriptors.len(),
        );
        libc::sendmsg(socket, &raw const message, SEND)
    };

    usize::try_from(sent).map_err(|_| std::io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
const SEND: libc::c_int = libc::MSG_NOSIGNAL;

/// A Rust binary ignores SIGPIPE from startup, which covers this socket the
/// way it covers every worker pipe.
#[cfg(not(target_os = "linux"))]
const SEND: libc::c_int = 0;

/// Delivers fork outcomes and exits until the template is gone, then ends
/// every fork still waiting and every worker it forked.
async fn read_events(
    mut events: OwnedReadHalf,
    mut child: Child,
    state: Arc<Mutex<TemplateState>>,
    hung: Arc<Notify>,
    losses: Arc<AtomicU64>,
) {
    let pid = child.id();
    let mut exits: HashMap<NonZeroU32, watch::Sender<Option<ExitStatus>>> = HashMap::new();
    let mut hangs = false;

    loop {
        let mut frame = PartialFrame::default();
        let parts = tokio::select! {
            () = hung.notified() => {
                hangs = true;
                break;
            }
            parts = frame.read(&mut events) => parts,
        };
        let Ok(event) = parts.and_then(FrameParts::decode::<TemplateEvent>) else {
            break;
        };
        lock(&state).last_event = Instant::now();

        match event {
            TemplateEvent::Forked {
                slot_id,
                generation,
                pid,
            } => {
                let (status, exit) = watch::channel(None);
                let fork = lock(&state).pending.remove(&(slot_id, generation));

                // A fork whose caller gave up finds its streams closed and exits.
                if fork.is_some_and(|fork| fork.reply.send(Ok((pid, exit))).is_ok()) {
                    exits.insert(pid, status);
                }
            }
            TemplateEvent::ForkFailed {
                slot_id,
                generation,
                error,
            } => {
                if let Some(fork) = lock(&state).pending.remove(&(slot_id, generation)) {
                    let _ = fork
                        .reply
                        .send(Err(RuntimeError::WorkerStartupFailed(error)));
                }
            }
            TemplateEvent::Exited { pid, status } => {
                if let Some(exit) = exits.remove(&pid) {
                    exit.send_replace(Some(ExitStatus::from_raw(status)));
                }
            }
            TemplateEvent::Ready { .. } | TemplateEvent::StartupFailed { .. } => break,
        }
    }

    let pending = {
        let mut state = lock(&state);
        state.lost = true;
        std::mem::take(&mut state.pending)
    };
    // A template that closed its socket is exiting; one that hangs or broke
    // the protocol is still running and is killed.
    if hangs
        || tokio::time::timeout(EXIT_STATUS_WAIT, child.wait())
            .await
            .is_err()
    {
        let _ = child.start_kill();
    }
    let ended = child.wait().await;
    if !exits.is_empty() || !pending.is_empty() {
        losses.fetch_add(1, Ordering::SeqCst);
        let (exit_code, signal) = ended.map_or((None, None), exit_fields);
        tracing::warn!(
            target: "ripht::worker",
            event = "worker.template_lost",
            pid,
            exit_code,
            signal,
            workers = exits.len(),
            "the worker template {}; its workers end with it and are replaced",
            if hangs { "hung and was killed" } else { "exited" }
        );
    }
    for fork in pending.into_values() {
        let _ = fork.reply.send(Err(RuntimeError::WorkerTemplateLost));
    }
    for exit in exits.into_values() {
        exit.send_replace(Some(template_lost_status()));
    }
}

/// Gives every command a template, one per distinct process the commands start.
pub(crate) fn fork_from_templates(commands: Vec<WorkerCommand>) -> Vec<WorkerCommand> {
    let mut templates: Vec<(WorkerCommand, Arc<WorkerTemplate>)> = Vec::new();

    commands
        .into_iter()
        .map(|command| {
            let shared = templates
                .iter()
                .find(|(started, _)| started.starts_like(&command))
                .map(|(_, template)| Arc::clone(template));
            let template = shared.unwrap_or_else(|| {
                let template = Arc::new(WorkerTemplate::default());
                templates.push((command.clone(), Arc::clone(&template)));
                template
            });

            command.fork_from(template)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template() -> TemplateProcess {
        TemplateProcess {
            commands: mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(TemplateState {
                pending: HashMap::new(),
                last_event: Instant::now(),
                lost: false,
            })),
            hung: Arc::new(Notify::new()),
            epoch: 0,
        }
    }

    async fn assert_kept(template: &TemplateProcess) {
        assert!(
            tokio::time::timeout(Duration::ZERO, template.hung.notified())
                .await
                .is_err(),
            "the template was reported as hung"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_template_that_responds_as_a_pause_of_the_machine_ends_is_kept() {
        let template = template();
        let (reply, response) = oneshot::channel();

        let (response, ()) = tokio::join!(template.wait_for_response(response), async {
            tokio::time::advance(RESPONSE_WAIT * 2).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            reply.send(()).expect("a waiting caller");
        });

        assert_eq!(response, Ok(()));
        assert_kept(&template).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_template_that_responds_to_other_requests_is_kept() {
        let template = template();
        let (reply, response) = oneshot::channel();

        let (response, ()) = tokio::join!(template.wait_for_response(response), async {
            for _ in 0..3 {
                tokio::time::sleep(RESPONSE_WAIT).await;
                lock(&template.state).last_event = Instant::now();
            }
            reply.send(()).expect("a waiting caller");
        });

        assert_eq!(response, Ok(()));
        assert_kept(&template).await;
    }
}
