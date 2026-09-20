//! The reply mailbox a blocked native waits on, and the stdin demux that
//! feeds it.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ripht_php_protocol::DEFAULT_FRAME_LIMIT;
use ripht_php_sapi::ExecutionControl;

use crate::frames::{SpikeHostFrame, WaitOutcome, frame_kind};

/// Backstop poll interval for a blocked wait.
///
/// The production reader applies `Control` frames to `ExecutionControl`
/// atomics and has no notifier, so a blocked native has to look. This is the
/// interval when nothing hints that a control frame is on its way.
pub const TICK: Duration = Duration::from_millis(5);

/// Poll interval while a control frame is known to be in flight.
///
/// The demux nudges the wait right after forwarding a control frame, which is
/// usually before the production reader thread has applied it. Waking at
/// [`TICK`] then would add up to a full tick of latency, so a nudge switches
/// the wait to this interval for [`SETTLE`]. A production reader that notified
/// after applying would need neither.
pub const SETTLE_TICK: Duration = Duration::from_micros(100);

/// How long a nudge keeps the wait on [`SETTLE_TICK`].
pub const SETTLE: Duration = Duration::from_millis(5);

#[derive(Default)]
struct State {
    current: u64,
    reply: Option<String>,
    closed: bool,
    nudges: u64,
}

/// What a blocked native saw, and the host's decision when it was a reply.
#[derive(Debug)]
pub struct Wait {
    /// How the wait ended.
    pub outcome: WaitOutcome,
    /// The host's decision, present only for [`WaitOutcome::Reply`].
    pub decision: Option<String>,
}

/// One reply slot for the one native call that can be in flight.
#[derive(Default)]
pub struct Mailbox {
    state: Mutex<State>,
    changed: Condvar,
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic inside a native while it held this lock must not turn every
        // later call into a second panic: the state is plain data and always
        // readable, the same reasoning as the engine's occupancy lock.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts call `call_id`, discarding any reply left over from an earlier one.
    pub fn begin(&self, call_id: u64) {
        let mut state = self.lock();

        state.current = call_id;
        state.reply = None;
    }

    /// Stores the host's reply when it answers the call in flight.
    ///
    /// A reply for any other call id is dropped and reported as `false`. That
    /// is how a late reply for a call whose native already panicked or timed
    /// out cannot be handed to the next call.
    pub fn deliver(&self, call_id: u64, decision: String) -> bool {
        let mut state = self.lock();

        if call_id != state.current {
            return false;
        }

        state.reply = Some(decision);
        self.changed.notify_all();

        true
    }

    /// Marks the input stream ended and wakes a blocked native.
    pub fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    /// Wakes a blocked native so it re-reads `ExecutionControl`.
    pub fn nudge(&self) {
        self.lock().nudges += 1;
        self.changed.notify_all();
    }

    /// Blocks until a reply, the end of input, a control signal, or `timeout`.
    ///
    /// Precedence, highest first: a delivered reply, end of input, deadline,
    /// client close, host abort, timeout. A reply that is already here wins
    /// over a signal that arrived after it.
    pub fn wait(&self, call_id: u64, timeout: Duration, control: &ExecutionControl) -> Wait {
        let limit = Instant::now() + timeout;
        let mut state = self.lock();
        let mut seen_nudges = state.nudges;
        let mut settle_until = None;

        loop {
            if call_id == state.current
                && let Some(decision) = state.reply.take()
            {
                return Wait {
                    outcome: WaitOutcome::Reply,
                    decision: Some(decision),
                };
            }

            let outcome = if state.closed {
                Some(WaitOutcome::Shutdown)
            } else {
                signalled(control)
            };

            if let Some(outcome) = outcome {
                return Wait {
                    outcome,
                    decision: None,
                };
            }

            let now = Instant::now();

            if now >= limit {
                return Wait {
                    outcome: WaitOutcome::Timeout,
                    decision: None,
                };
            }

            if state.nudges != seen_nudges {
                seen_nudges = state.nudges;
                settle_until = Some(now + SETTLE);
            }

            let step = match settle_until {
                Some(until) if now < until => SETTLE_TICK,
                _ => TICK,
            };

            state = self
                .changed
                .wait_timeout(state, step.min(limit - now))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Panics while holding the state lock, poisoning it.
    ///
    /// Exists so the panic-containment case can prove a poisoned mailbox does
    /// not wedge the next call.
    pub fn panic_while_locked(&self) -> ! {
        let _state = self.lock();

        panic!("spike: panic while holding the mailbox lock");
    }
}

fn signalled(control: &ExecutionControl) -> Option<WaitOutcome> {
    if control.deadline_exceeded(Instant::now()) {
        Some(WaitOutcome::DeadlineExceeded)
    } else if control.is_client_closed() {
        Some(WaitOutcome::ClientClosed)
    } else if control.is_cancelled() {
        Some(WaitOutcome::HostAbort)
    } else {
        None
    }
}

/// Reads one length-prefixed frame and returns its JSON payload, `None` on a
/// clean end of stream.
fn read_payload(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = [0_u8; 4];

    match reader.read(&mut prefix[..1])? {
        0 => return Ok(None),
        _ => reader.read_exact(&mut prefix[1..])?,
    }

    let length = u32::from_be_bytes(prefix) as usize;

    if length > DEFAULT_FRAME_LIMIT {
        return Err(io::Error::other("frame exceeds the frame limit"));
    }

    let mut payload = vec![0_u8; length];

    reader.read_exact(&mut payload)?;

    Ok(Some(payload))
}

/// Frame kind that makes the demux thread panic, so a case can prove a panic
/// on the reply path ends a blocked wait instead of stranding it.
pub const PANIC_KIND: &str = "spike_demux_panic";

/// Closes the mailbox when the demux thread ends for any reason, including a
/// panic, so a blocked native is never left waiting on a reader that is gone.
struct CloseOnDrop(Arc<Mailbox>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Starts the thread that owns the worker's stdin after the init frame.
///
/// It delivers `host_reply` frames to `mailbox` and forwards every other frame
/// unchanged to the returned stream, which the production `WorkerInput` reads.
/// When stdin ends it closes the mailbox first and then drops the forwarding
/// end, so a blocked native sees the shutdown before the production reader
/// cancels the request.
///
/// # Errors
///
/// The socket pair or the thread could not be created.
pub fn spawn_demux<R>(
    mut stdin: R,
    mailbox: Arc<Mailbox>,
) -> io::Result<(UnixStream, JoinHandle<()>)>
where
    R: Read + Send + 'static,
{
    let (reader_end, mut forward) = UnixStream::pair()?;
    let handle = thread::Builder::new()
        .name("spike-demux".to_string())
        .spawn(move || {
            let _closes_on_exit = CloseOnDrop(Arc::clone(&mailbox));

            while let Ok(Some(payload)) = read_payload(&mut stdin) {
                match frame_kind(&payload).as_deref() {
                    Some(PANIC_KIND) => panic!("spike: demux told to panic"),
                    Some("host_reply") => {
                        if let Ok(SpikeHostFrame::HostReply {
                            call_id, decision, ..
                        }) = serde_json::from_slice(&payload)
                        {
                            mailbox.deliver(call_id, decision);
                        }
                    }
                    kind => {
                        let is_control = kind == Some("control");
                        let mut framed = Vec::with_capacity(4 + payload.len());

                        framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                        framed.extend_from_slice(&payload);

                        if forward.write_all(&framed).is_err() {
                            break;
                        }

                        if is_control {
                            mailbox.nudge();
                        }
                    }
                }
            }

            drop(forward);
        })?;

    Ok((reader_end, handle))
}
