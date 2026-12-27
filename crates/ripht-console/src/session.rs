//! PHP opens a duplex to this endpoint and speaks `[u32-BE len][body]` frames, each body one JSON
//! value. The first frame PHP sends is the session config — `{"v":3,"mode":"inline"|"alt","brand":…}`,
//! or `"capture"` with a size for a session that draws on no terminal (see `capture`) —
//! and every frame after it is a `{v, elements}` render wire ([`crate::wire::decode`]). This end answers with
//! one ready frame once the terminal is set up, then one event frame per terminal input event, and a
//! refusal frame if the session ends for a reason other than PHP closing it:
//!
//! ```text
//! PHP  -> config            {"v":3,"mode":"alt","brand":{…}}
//! PHP  <- ready             {"v":3,"ready":true}
//! PHP  -> render …          {"v":3,"elements":[…]}
//! PHP  <- event …           {"v":3,"event":{"kind":"key",…}}
//! PHP  <- refusal (maybe)   {"v":3,"refused":"<code>","detail":"<text>"}
//! ```
//!
//! The ready frame exists because the duplex may coalesce PHP's outbound frames latest-wins: a render
//! sent before the config landed could replace it. PHP sends nothing after the config until it reads
//! ready, so terminal control is fixed at open and never rides the coalescing lane.
//!
//! Three threads, one terminal owner. Crossterm state is thread-bound, so the thread that calls
//! [`session`](crate::session::session) is the only one that touches the terminal: it enters raw mode
//! (and the alternate screen), draws, reads input, and restores. It never writes the socket either —
//! frames for PHP go onto a bounded `Outbox` that a writer thread drains — so a PHP that stops reading
//! can never freeze the terminal. A reader thread only moves socket frames into a bounded channel. The
//! terminal side is a [`SessionTerminal`](crate::session::SessionTerminal) parameter so the whole
//! protocol runs headless in tests.
//!
//! Teardown is the terminal's `Drop`, never end-of-function cleanup, so ordinary return, error, and panic
//! unwinding all restore it — alternate screen first, then raw mode. Only then does the refusal go out,
//! with the writer's whole closing drain bounded in time, and the socket is shut down for both
//! directions, which is what lets PHP observe the close and ends the reader thread.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::{self, IsTerminal, Read, Write};
use std::net::Shutdown;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anstyle::RgbColor;
use ripht_terminal::{
    AltScreen, ForegroundStatus, TerminalEvent, TerminalInput, TerminalInputConfig,
    TerminalInputWait, TerminalKeyCode, TerminalKeyEventKind, TerminalKeyModifiers,
    TerminalNamedKey, TerminalOutput, inspect_terminal,
};
use serde_json::{Map, Value, json};

use crate::element::{Element, Tone};
use crate::facts::{ENV_NAMES, EnvSnapshot, Facts};
use crate::human;
use crate::terminal::Viewport;
use crate::theme::{Brand, Glyphs, MAX_BRAND_GLYPH_BYTES, brand_glyph_is_valid};
use crate::wire;

mod capture;
mod wait;

/// The session frame version, shared with the render wire's `v`.
pub const VERSION: u64 = wire::VERSION;

/// The largest frame body accepted. A larger length prefix means the stream is corrupt or hostile, and
/// no allocation is made for it. PHP's own encoder refuses a larger render before sending it.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// How often a shown spinner advances one frame. The engine owns the clock, so the spinner keeps
/// turning while PHP is busy and costs PHP nothing.
const SPINNER_TICK: Duration = Duration::from_millis(80);

/// Render frames queued between the reader and terminal threads. The terminal thread draws only the
/// newest of whatever is queued, so a small bound is enough; a full queue backs up into the socket.
const INBOUND_CAPACITY: usize = 8;

/// Frames waiting for PHP to read them. Past this, PHP has stopped draining and the session ends
/// [`RefusalCode::PeerStalled`]. The bound is on volume, not time: a PHP that is only slow keeps its
/// session.
const OUTBOUND_CAPACITY: usize = 1024;

/// How long the whole closing drain — whatever is still queued, then the refusal — may take once the
/// session is closing. After it the writer stops, however much is left.
const CLOSING_DRAIN: Duration = Duration::from_secs(1);

/// How many distinct brand glyphs the process keeps. Brand glyphs are interned for the life of the
/// process, so this bounds the leak.
const MAX_GLYPHS: usize = 256;

/// The longest value one environment variable may carry in the config.
const MAX_ENV_VALUE: usize = 256;

/// The longest refusal `detail`, in bytes.
const MAX_DETAIL: usize = 200;

/// Whether the session draws in place in the scrollback or on the alternate screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// Draw in place below the cursor, leaving the last frame in the scrollback.
    Inline,
    /// Draw on the alternate screen, restoring the original screen on close.
    Alt,
    /// Draw on no terminal: each flushed frame goes to PHP as text, at this size (see `capture`).
    Capture {
        /// The width every frame is drawn at.
        columns: u16,
        /// The height every frame is drawn at, one line of which is kept free as on a terminal.
        rows: u16,
    },
}

/// The session config PHP sends as its first frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    /// The screen the session draws on.
    pub mode: Mode,
    /// The brand every frame of this session renders with.
    pub brand: Brand,
    /// The environment values the session's terminal facts resolve from, read by PHP on its own
    /// thread. The handler never reads the process environment (see [`crate::facts`]).
    pub env: EnvSnapshot,
}

/// Why a session ended other than by PHP closing it.
///
/// Each variant maps to a stable snake_case string token via [`Self::token`]
/// that PHP matches on when handling a refusal frame.
///
/// # Examples
///
/// ```rust
/// use ripht_console::session::RefusalCode;
///
/// assert_eq!(RefusalCode::TerminalUnavailable.token(), "terminal_unavailable");
/// assert_eq!(RefusalCode::PeerStalled.token(), "peer_stalled");
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RefusalCode {
    /// The config frame was missing, malformed, or not understood.
    ConfigInvalid,
    /// The terminal could not be taken: no terminal attached, or it is owned elsewhere.
    TerminalUnavailable,
    /// Drawing or reading input failed mid-session.
    TerminalFailed,
    /// A length prefix past [`MAX_FRAME`], or the stream ended inside a frame.
    StreamCorrupt,
    /// PHP stopped reading event frames.
    PeerStalled,
    /// A press, resize or flush outside capture mode, or one that does not decode.
    ControlInvalid,
}

impl RefusalCode {
    /// The token sent as `refused`.
    pub const fn token(self) -> &'static str {
        match self {
            Self::ConfigInvalid => "config_invalid",
            Self::TerminalUnavailable => "terminal_unavailable",
            Self::TerminalFailed => "terminal_failed",
            Self::StreamCorrupt => "stream_corrupt",
            Self::PeerStalled => "peer_stalled",
            Self::ControlInvalid => "control_invalid",
        }
    }
}

/// A session's end reason: a stable code and bounded, structural detail that never echoes frame
/// content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Refusal {
    /// What PHP matches on.
    pub code: RefusalCode,
    /// Human text, at most 200 bytes; never matched on.
    pub detail: String,
}

impl Refusal {
    fn new(code: RefusalCode, detail: impl Into<String>) -> Self {
        let mut detail = detail.into();
        if detail.len() > MAX_DETAIL {
            let mut end = MAX_DETAIL;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
        }

        Self { code, detail }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.token(), self.detail)
    }
}

/// The terminal a session drives.
///
/// Every method is called on the one thread that runs [`session`]. Dropping the terminal restores
/// whatever [`Self::open`] entered, in reverse order; that `Drop` is the session's teardown.
pub trait SessionTerminal {
    /// Takes the terminal for `mode`: raw input always, the alternate screen for [`Mode::Alt`].
    ///
    /// # Errors
    ///
    /// Returns why the terminal cannot be taken; the session refuses `terminal_unavailable`.
    fn open(&mut self, mode: Mode) -> Result<(), String>;

    /// The terminal's width in columns, measured now, or `None` when it cannot be measured.
    fn width(&self) -> Option<usize>;

    /// The terminal's height in rows, measured now, or `None` when it cannot be measured.
    fn height(&self) -> Option<usize>;

    /// Replaces what the previous call drew with `rendered`.
    ///
    /// # Errors
    ///
    /// Returns why the frame could not be written; the session refuses `terminal_failed`.
    fn draw(&mut self, rendered: &str) -> Result<(), String>;

    /// Returns a thread-safe handle that wakes the current or next input wait.
    fn waker(&self) -> Result<SessionWaker, String>;

    /// Waits for one terminal event, an external wake, or the optional deadline.
    ///
    /// # Errors
    ///
    /// Returns why input could not be read; the session refuses `terminal_failed`.
    fn wait(&mut self, deadline: Option<Instant>) -> Result<TerminalInputWait, String>;
}

/// Thread-safe wake action for one session terminal.
pub type SessionWaker = Arc<dyn Fn() + Send + Sync>;

type SessionWakeSlot = Arc<Mutex<Option<SessionWaker>>>;

/// The socket a session is served over: the std stream a duplex endpoint's socket converts into, a Unix
/// stream socket on Unix.
#[cfg(unix)]
pub type SessionSocket = std::os::unix::net::UnixStream;

/// The socket a session is served over: the std stream a duplex endpoint's socket converts into, one
/// end of the loopback TCP pair on Windows.
#[cfg(windows)]
pub type SessionSocket = std::net::TcpStream;

/// The duplex endpoint handler: serves one console session on the real terminal over `socket`.
///
/// A panic inside the session is contained here, after the terminal guards have restored the terminal
/// and the socket has been shut down, so it never escapes the handler thread.
pub fn console_session(socket: SessionSocket) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| session(socket, Tty::new())));
}

/// Serves one session over `socket`, driving `terminal`.
///
/// Returns once PHP closes the socket, or with the reason the session ended otherwise — the same reason
/// already offered to PHP as a refusal frame.
///
/// # Errors
///
/// Returns the refusal: a bad config, a terminal that could not be taken or driven, a corrupt socket
/// stream, or a PHP that stopped reading.
pub fn session<T: SessionTerminal>(socket: SessionSocket, terminal: T) -> Result<(), Refusal> {
    let broken = |error: io::Error| Refusal::new(RefusalCode::StreamCorrupt, error.to_string());
    wait::prepare(&socket).map_err(broken)?;
    let reader = thread_socket(&socket).map_err(broken)?;
    let writer = thread_socket(&socket).map_err(broken)?;
    let (reader_wait, reader_wake) =
        wait::SocketWait::new(&reader, wait::Interest::Read).map_err(broken)?;
    let (writer_wait, writer_wake) =
        wait::SocketWait::new(&writer, wait::Interest::Write).map_err(broken)?;

    let (frames, queue) = mpsc::sync_channel(INBOUND_CAPACITY);
    let outbox = Arc::new(Outbox::default());
    let wake = SessionWakeSlot::default();
    let mut hangup = Hangup {
        socket,
        outbox: Arc::clone(&outbox),
        writer: Some(thread::spawn({
            let outbox = Arc::clone(&outbox);
            move || write_frames(writer, &outbox, writer_wait)
        })),
        reader: Some(thread::spawn({
            let wake = Arc::clone(&wake);
            move || read_frames(reader, frames, &wake, reader_wait)
        })),
        writer_wake,
        reader_wake,
    };

    // Rebound after `hangup` so the receiver drops first on every path, including unwinding: a reader
    // blocked sending into a full channel then fails its send and exits.
    let queue = queue;
    // Declared last so it drops first: the terminal is restored before anything reaches PHP.
    let mut terminal = terminal;

    let outcome = serve(&queue, &outbox, &wake, &mut terminal);
    drop(terminal);

    let refusal = outcome.as_ref().err().map(|refusal| {
        encode_frame(&json!({
            "v": VERSION,
            "refused": refusal.code.token(),
            "detail": refusal.detail,
        }))
    });
    outbox.close(refusal);
    drop(queue);
    hangup.finish();

    outcome
}

/// A clone of the session's socket for its reader or writer thread, set up to wait the same way as the
/// original. On Windows a clone is a separate socket handle with its own blocking mode.
fn thread_socket(socket: &SessionSocket) -> io::Result<SessionSocket> {
    let clone = socket.try_clone()?;
    wait::prepare(&clone)?;

    Ok(clone)
}

/// The session body: config, ready, then draw and forward until PHP closes.
fn serve<T: SessionTerminal>(
    queue: &Receiver<Inbound>,
    outbox: &Outbox,
    wake: &SessionWakeSlot,
    terminal: &mut T,
) -> Result<(), Refusal> {
    let config = match queue.recv() {
        Ok(Inbound::Frame(body)) => serde_json::from_slice(&body)
            .map_err(|_| "config frame is not JSON".to_string())
            .and_then(decode_config)
            .map_err(|detail| Refusal::new(RefusalCode::ConfigInvalid, detail))?,
        Ok(Inbound::Fault(detail)) => return Err(Refusal::new(RefusalCode::StreamCorrupt, detail)),
        Err(_) => return Ok(()),
    };

    let brand = config.brand;
    let ready = || encode_frame(&json!({"v": VERSION, "ready": true}));
    if let Mode::Capture { columns, rows } = config.mode {
        outbox.push(ready(), Kind::Other)?;
        return capture::serve(queue, outbox, brand, columns, rows);
    }

    // Resolved once, at open: the facts are a snapshot of the environment PHP read, never re-read.
    let facts = Facts::resolve(&config.env, true);

    terminal
        .open(config.mode)
        .map_err(|detail| Refusal::new(RefusalCode::TerminalUnavailable, detail))?;
    *wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(
        terminal
            .waker()
            .map_err(|detail| Refusal::new(RefusalCode::TerminalUnavailable, detail))?,
    );
    outbox.push(ready(), Kind::Other)?;

    let mut shown: Vec<Element> = Vec::new();
    // When the shown frame first held a spinner, and when it was last drawn. The clock keeps running
    // across renders that still show a spinner, so a changed message never restarts the rotation.
    let mut clock: Option<Instant> = None;
    let mut drawn_at = Instant::now();

    loop {
        let mut latest = None;
        let mut closed = false;

        // At most one channel's worth per pass: every frame is decoded, so a PHP rendering faster than
        // decoding could otherwise keep this loop from ever drawing or reading input.
        for _ in 0..INBOUND_CAPACITY {
            match queue.try_recv() {
                Ok(Inbound::Frame(body)) => match sent(&body)? {
                    Sent::Render(elements) => latest = Some(elements),
                    Sent::Control(_) => {
                        return Err(Refusal::new(
                            RefusalCode::ControlInvalid,
                            "press, resize and flush are capture-mode controls".to_string(),
                        ));
                    }
                },
                Ok(Inbound::Fault(detail)) => {
                    return Err(Refusal::new(RefusalCode::StreamCorrupt, detail));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }

        if let Some(elements) = latest {
            shown = elements;
            clock = shown
                .iter()
                .any(contains_spinner)
                .then(|| clock.unwrap_or_else(Instant::now));
            animate(&mut shown, clock);
            draw(terminal, &shown, facts, brand)?;
            drawn_at = Instant::now();
        }

        if closed {
            return Ok(());
        }

        if clock.is_some() && drawn_at.elapsed() >= SPINNER_TICK {
            animate(&mut shown, clock);
            draw(terminal, &shown, facts, brand)?;
            drawn_at = Instant::now();
        }

        let deadline = clock.map(|_| drawn_at + SPINNER_TICK);
        let event = match terminal
            .wait(deadline)
            .map_err(|detail| Refusal::new(RefusalCode::TerminalFailed, detail))?
        {
            TerminalInputWait::Event(event) => event,
            TerminalInputWait::Woken | TerminalInputWait::Deadline => continue,
            _ => continue,
        };

        let resize = matches!(event, TerminalEvent::Resize(_));
        if resize && !shown.is_empty() {
            draw(terminal, &shown, facts, brand)?;
            drawn_at = Instant::now();
        }

        if let Some(event) = encode_event(&event) {
            let kind = if resize { Kind::Resize } else { Kind::Other };
            outbox.push(encode_frame(&json!({"v": VERSION, "event": event})), kind)?;
        }
    }
}

fn draw<T: SessionTerminal>(
    terminal: &mut T,
    elements: &[Element],
    facts: Facts,
    brand: Brand,
) -> Result<(), Refusal> {
    let rendered = render_at(elements, facts, brand, terminal.width(), terminal.height());

    terminal
        .draw(&rendered)
        .map_err(|detail| Refusal::new(RefusalCode::TerminalFailed, detail))
}

/// Sets every spinner's frame from the session clock: one frame per [`SPINNER_TICK`] since the
/// first spinner appeared.
fn animate(elements: &mut [Element], clock: Option<Instant>) {
    let Some(start) = clock else {
        return;
    };
    let now = (start.elapsed().as_millis() / SPINNER_TICK.as_millis()) as usize;

    for element in elements {
        animate_element(element, now);
    }
}

fn contains_spinner(element: &Element) -> bool {
    match element {
        Element::Spinner { .. } => true,
        Element::Layout { children, .. } => {
            children.iter().any(|(_, child)| contains_spinner(child))
        }
        _ => false,
    }
}

fn animate_element(element: &mut Element, frame: usize) {
    match element {
        Element::Spinner { frame: current, .. } => *current = frame,
        Element::Layout { children, .. } => {
            for (_, child) in children {
                animate_element(child, frame);
            }
        }
        _ => {}
    }
}

/// `elements` drawn `width` columns wide on a screen `rows` tall. One line short of the screen: every
/// drawn line ends in a newline, so a frame of exactly the screen's height scrolls its first line away,
/// and the next repaint could not rewind to it.
fn render_at(
    elements: &[Element],
    facts: Facts,
    brand: Brand,
    width: Option<usize>,
    rows: Option<usize>,
) -> String {
    let height = rows.map(|rows| rows.saturating_sub(1).max(1));

    human::render(
        elements,
        Viewport::from_facts(facts, brand, width).with_height(height),
    )
}

/// What a frame after the config is: a render, or one of capture mode's controls.
enum Sent {
    Render(Vec<Element>),
    Control(capture::Control),
}

/// Reads one frame after the config. A render that does not decode becomes one error message, shown
/// rather than fatal, so the session keeps running for the next one; a control that does not decode is
/// refused.
fn sent(body: &[u8]) -> Result<Sent, Refusal> {
    let value = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(mut fields)) => match capture::control(&mut fields) {
            Some(control) => {
                return control
                    .map(Sent::Control)
                    .map_err(|detail| Refusal::new(RefusalCode::ControlInvalid, detail));
            }
            None => Ok(Value::Object(fields)),
        },
        Ok(value) => Ok(value),
        Err(error) => Err(format!("frame is not JSON: {error}")),
    };

    Ok(Sent::Render(match value.and_then(wire::decode) {
        Ok(elements) => elements,
        Err(reason) => vec![Element::message(
            Tone::Error,
            format!("render wire: {reason}"),
        )],
    }))
}

/// What the reader thread hands the terminal thread.
enum Inbound {
    Frame(Vec<u8>),
    Fault(String),
}

/// Whether a pending frame is a resize, which coalesces, or anything else, which never does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Resize,
    Other,
}

/// Frames for PHP, between the terminal thread (which only pushes, and never blocks on I/O) and the
/// writer thread (which does the blocking writes).
#[derive(Default)]
struct Outbox {
    pending: Mutex<Pending>,
    ready: Condvar,
}

#[derive(Default)]
struct Pending {
    frames: VecDeque<(Kind, Vec<u8>)>,
    /// When the session began closing; the writer stops [`CLOSING_DRAIN`] after it.
    closing: Option<Instant>,
}

impl Pending {
    /// Queues one frame. A resize replaces any resize still queued: the older one is dropped and the
    /// newest goes to the back, so it never overtakes a key typed before it.
    fn push(&mut self, frame: Vec<u8>, kind: Kind) -> Result<(), Refusal> {
        if kind == Kind::Resize {
            self.frames.retain(|(queued, _)| *queued != Kind::Resize);
        }
        if self.frames.len() >= OUTBOUND_CAPACITY {
            return Err(Refusal::new(
                RefusalCode::PeerStalled,
                format!("{OUTBOUND_CAPACITY} frames waiting for PHP to read"),
            ));
        }
        self.frames.push_back((kind, frame));

        Ok(())
    }

    fn expired(&self) -> bool {
        self.closing
            .is_some_and(|since| since.elapsed() >= CLOSING_DRAIN)
    }
}

impl Outbox {
    /// The pending state. A poisoned lock means a thread panicked holding it; the session is going
    /// down, so the state is still used — to close — rather than panicking again.
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, frame: Vec<u8>, kind: Kind) -> Result<(), Refusal> {
        self.lock().push(frame, kind)?;
        self.ready.notify_one();

        Ok(())
    }

    /// Starts the closing drain, queueing `last` (the refusal) after whatever is pending. Only the first
    /// call starts the clock.
    fn close(&self, last: Option<Vec<u8>>) {
        let mut pending = self.lock();
        if let Some(frame) = last {
            pending.frames.push_back((Kind::Other, frame));
        }
        pending.closing.get_or_insert_with(Instant::now);
        drop(pending);

        self.ready.notify_one();
    }

    /// The next frame to write, or `None` once the drain is over.
    fn next(&self) -> Option<Vec<u8>> {
        let mut pending = self.lock();

        loop {
            if pending.expired() {
                return None;
            }
            if let Some((_, frame)) = pending.frames.pop_front() {
                return Some(frame);
            }
            if pending.closing.is_some() {
                return None;
            }
            pending = self
                .ready
                .wait(pending)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn expired(&self) -> bool {
        self.lock().expired()
    }

    fn close_deadline(&self) -> Option<Instant> {
        self.lock().closing.map(|since| since + CLOSING_DRAIN)
    }
}

/// Ends the session's socket and threads when dropped: starts the closing drain, waits for the writer,
/// shuts the socket down, waits for the reader.
///
/// Shutting down both directions is what wakes a reader waiting on the socket and what PHP observes as
/// the close; dropping this end's handles alone would not, because the threads hold clones. Both I/O
/// owners receive explicit wakes and are joined on ordinary and unwinding paths. On Unix a peer-close
/// write failure is `EPIPE`, not a fatal `SIGPIPE`, because a Rust host ignores `SIGPIPE` from startup.
struct Hangup {
    socket: SessionSocket,
    outbox: Arc<Outbox>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    writer_wake: wait::SocketWaker,
    reader_wake: wait::SocketWaker,
}

impl Hangup {
    fn finish(&mut self) {
        self.outbox.close(None);
        self.writer_wake.wake();

        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }

        let _ = self.socket.shutdown(Shutdown::Both);
        self.reader_wake.wake();

        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Hangup {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The writer thread: queued frames onto the socket until the closing drain ends.
fn write_frames(mut socket: SessionSocket, outbox: &Outbox, mut wait: wait::SocketWait) {
    while let Some(frame) = outbox.next() {
        if write_resuming(
            &mut socket,
            &frame,
            || outbox.expired(),
            |socket| wait.wait(socket, outbox.close_deadline()),
        )
        .is_err()
        {
            return;
        }
    }
}

/// Writes all of `frame`. A write that takes nothing — a send timeout on Unix, `WouldBlock` on Windows —
/// waits with `idle` and resumes from the byte it reached, never from the start, which would corrupt
/// the length-delimited stream, until `give_up` says the drain is over.
fn write_resuming<W: Write>(
    writer: &mut W,
    frame: &[u8],
    give_up: impl Fn() -> bool,
    mut idle: impl FnMut(&W) -> io::Result<()>,
) -> io::Result<()> {
    let mut offset = 0;

    while offset < frame.len() {
        match writer.write(&frame[offset..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => offset += written,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if give_up() {
                    return Err(error);
                }
                idle(&*writer)?;
            }
            Err(error) => return Err(error),
        }
    }

    writer.flush()
}

/// The reader thread: frames off the socket into the queue until EOF, a fault, or the terminal thread
/// stops listening.
fn read_frames(
    mut socket: SessionSocket,
    frames: SyncSender<Inbound>,
    wake: &SessionWakeSlot,
    mut wait: wait::SocketWait,
) {
    loop {
        let inbound = match read_frame(&mut socket, |socket| wait.wait(socket, None)) {
            Ok(Some(body)) => Inbound::Frame(body),
            Ok(None) => {
                drop(frames);
                wake_session(wake);
                return;
            }
            Err(error) => Inbound::Fault(error.to_string()),
        };
        let fault = matches!(inbound, Inbound::Fault(_));

        if frames.send(inbound).is_err() {
            return;
        }
        wake_session(wake);
        if fault {
            return;
        }
    }
}

fn wake_session(wake: &SessionWakeSlot) {
    let waker = wake.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(waker) = waker {
        waker();
    }
}

/// Reads one frame body, or `None` at a clean EOF between frames. `idle` waits on a quiet reader (see
/// [`fill`]).
fn read_frame<R: Read>(
    reader: &mut R,
    mut idle: impl FnMut(&R) -> io::Result<()>,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0_u8; 4];
    if !fill(reader, &mut header, &mut idle)? {
        return Ok(None);
    }

    let length = u32::from_be_bytes(header) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length exceeds the {MAX_FRAME}-byte limit"),
        ));
    }

    let mut body = vec![0_u8; length];
    if !fill(reader, &mut body, &mut idle)? && length > 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }

    Ok(Some(body))
}

/// Fills `buffer`, returning `false` when EOF arrives before the first byte. EOF part-way through is an
/// error: the stream ended inside a frame. A read that finds nothing — a receive timeout on Unix,
/// `WouldBlock` on Windows — waits with `idle` and is read again from the byte it reached.
fn fill<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    idle: &mut impl FnMut(&R) -> io::Result<()>,
) -> io::Result<bool> {
    let mut filled = 0;

    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => filled += read,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                idle(&*reader)?;
            }
            Err(error) => return Err(error),
        }
    }

    Ok(true)
}

/// One frame: the body's length as a big-endian `u32`, then the body.
fn encode_frame(body: &Value) -> Vec<u8> {
    let body = body.to_string();
    // Every frame this end sends is a fixed-shape JSON value, and a capture frame's text is refused
    // past `MAX_FRAME` before it is encoded, so every body is far below `u32::MAX`.
    let length = body.len() as u32;

    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(body.as_bytes());

    frame
}

/// Decodes the session config frame. Every field is required and any unknown field is refused, the
/// same discipline as the render wire. Errors name only fields this decoder knows, never a value or an
/// unknown key, because they travel back to PHP as refusal detail.
///
/// # Errors
///
/// Returns why the config is refused.
pub fn decode_config(value: Value) -> Result<Config, String> {
    let mut fields = object(value, "config")?;

    match take(&mut fields, "v")?.as_u64() {
        Some(VERSION) => {}
        _ => return Err(format!("config.v must be {VERSION}")),
    }

    let mode = match take(&mut fields, "mode")?.as_str() {
        Some("inline") => Mode::Inline,
        Some("alt") => Mode::Alt,
        Some("capture") => Mode::Capture {
            columns: capture::size(fields.remove("columns"), "config.columns")?,
            rows: capture::size(fields.remove("rows"), "config.rows")?,
        },
        _ => {
            return Err("config.mode must be \"inline\", \"alt\" or \"capture\"".to_string());
        }
    };
    let brand = decode_brand(take(&mut fields, "brand")?)?;
    let env = decode_env(take(&mut fields, "env")?)?;
    finish(fields, "config")?;

    Ok(Config { mode, brand, env })
}

/// Decodes `config.env`: exactly the names in [`ENV_NAMES`], each `null` or a string of at most 256
/// bytes. Errors name only the known variable, never a value or an extra key.
fn decode_env(value: Value) -> Result<EnvSnapshot, String> {
    let mut env = object(value, "config.env")?;
    let mut values = BTreeMap::new();

    for name in ENV_NAMES {
        let value = match take(&mut env, name)? {
            Value::Null => None,
            Value::String(text) if text.len() <= MAX_ENV_VALUE => Some(text),
            _ => {
                return Err(format!(
                    "config.env.{name} must be null or a string of at most {MAX_ENV_VALUE} bytes"
                ));
            }
        };
        values.insert(name, value);
    }
    finish(env, "config.env")?;

    Ok(EnvSnapshot::from_lookup(|name| {
        values.remove(name).flatten()
    }))
}

/// Decodes a brand in the shape of PHP `Ripht\Console\Theme\Brand`: `{accent: {dark, light}, marks}`,
/// each ground a `{rule, mark, accent}` ramp of `{rgb, indexed}` swatches, each mark a
/// `{unicode, ascii}` glyph.
fn decode_brand(value: Value) -> Result<Brand, String> {
    let mut brand = object(value, "brand")?;

    let mut accent = object(take(&mut brand, "accent")?, "brand.accent")?;
    let (dark_rgb, dark_indexed) = decode_ramp(take(&mut accent, "dark")?, "brand.accent.dark")?;
    let (light_rgb, light_indexed) =
        decode_ramp(take(&mut accent, "light")?, "brand.accent.light")?;
    finish(accent, "brand.accent")?;

    let mut marks = object(take(&mut brand, "marks")?, "brand.marks")?;
    let mut glyph = |name: &'static str| decode_glyph(take(&mut marks, name)?, name);
    let decoded = Brand {
        dark_rgb,
        light_rgb,
        dark_indexed,
        light_indexed,
        wedge: glyph("wedge")?,
        chevron: glyph("chevron")?,
        star: glyph("star")?,
        success: glyph("success")?,
        error: glyph("error")?,
        warn: glyph("warn")?,
        info: glyph("info")?,
        prompt: glyph("prompt")?,
        cursor: glyph("cursor")?,
    };
    finish(marks, "brand.marks")?;
    finish(brand, "brand")?;

    Ok(decoded)
}

fn decode_ramp(value: Value, field: &str) -> Result<([RgbColor; 3], [u8; 3]), String> {
    let mut ramp = object(value, field)?;
    let mut rgb = [RgbColor(0, 0, 0); 3];
    let mut indexed = [0_u8; 3];

    for (slot, rung) in ["rule", "mark", "accent"].into_iter().enumerate() {
        let path = format!("{field}.{rung}");
        let mut swatch = object(take(&mut ramp, rung)?, &path)?;

        let color = take(&mut swatch, "rgb")?
            .as_u64()
            .filter(|color| *color <= 0x00FF_FFFF)
            .ok_or_else(|| format!("{path}.rgb must be an integer from 0 to 0xFFFFFF"))?;
        let [_, red, green, blue] = (color as u32).to_be_bytes();
        rgb[slot] = RgbColor(red, green, blue);

        indexed[slot] = take(&mut swatch, "indexed")?
            .as_u64()
            .and_then(|index| u8::try_from(index).ok())
            .ok_or_else(|| format!("{path}.indexed must be an integer from 0 to 255"))?;
        finish(swatch, &path)?;
    }
    finish(ramp, field)?;

    Ok((rgb, indexed))
}

fn decode_glyph(value: Value, name: &str) -> Result<(&'static str, &'static str), String> {
    let path = format!("brand.marks.{name}");
    let mut glyph = object(value, &path)?;
    let mut text = |form: &str, glyphs: Glyphs| match take(&mut glyph, form)? {
        Value::String(text) if brand_glyph_is_valid(&text, glyphs) => intern(text)
            .ok_or_else(|| format!("more than {MAX_GLYPHS} distinct brand glyphs in this process")),
        _ if glyphs == Glyphs::Unicode => Err(format!(
            "{path}.{form} must be one printable, one-column grapheme of 1 to {MAX_BRAND_GLYPH_BYTES} bytes"
        )),
        _ => Err(format!("{path}.{form} must be one printable ASCII byte")),
    };
    let pair = (
        text("unicode", Glyphs::Unicode)?,
        text("ascii", Glyphs::Ascii)?,
    );
    finish(glyph, &path)?;

    Ok(pair)
}

/// A process-lifetime copy of a brand glyph, or `None` once [`MAX_GLYPHS`] distinct glyphs are held.
/// [`Brand`] holds `&'static str` glyphs; interning keeps the leak to one copy per distinct glyph,
/// however many sessions open.
fn intern(text: String) -> Option<&'static str> {
    // The process-lifetime glyph copies: the leak is per process, so its index is too.
    static GLYPHS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

    let mut glyphs = GLYPHS.lock().unwrap_or_else(PoisonError::into_inner);
    intern_into(&mut glyphs, text, MAX_GLYPHS)
}

fn intern_into(
    glyphs: &mut BTreeSet<&'static str>,
    text: String,
    capacity: usize,
) -> Option<&'static str> {
    if let Some(existing) = glyphs.get(text.as_str()) {
        return Some(existing);
    }
    if glyphs.len() >= capacity {
        return None;
    }

    let leaked: &'static str = Box::leak(text.into_boxed_str());
    glyphs.insert(leaked);

    Some(leaked)
}

fn object(value: Value, field: &str) -> Result<Map<String, Value>, String> {
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(format!("{field} must be an object")),
    }
}

fn take(fields: &mut Map<String, Value>, name: &str) -> Result<Value, String> {
    fields
        .remove(name)
        .ok_or_else(|| format!("missing field: {name}"))
}

/// Refuses any key left after the known ones were taken, without naming it: the name came from the
/// frame.
fn finish(fields: Map<String, Value>, field: &str) -> Result<(), String> {
    if fields.is_empty() {
        Ok(())
    } else {
        Err(format!("unknown field in {field}"))
    }
}

/// Encodes a terminal event in the shape of the PHP `Ripht\Console\Terminal` event classes, or `None`
/// for an event PHP has no shape for. The session requests no mouse, focus, or paste reporting, so only
/// keys and resizes arrive; a key release (reported only with keyboard enhancements) is dropped.
fn encode_event(event: &TerminalEvent) -> Option<Value> {
    match event {
        TerminalEvent::Key(key) if key.kind() != TerminalKeyEventKind::Release => {
            let (code, char) = match key.code() {
                TerminalKeyCode::Character(character) => (None, Some(character.to_string())),
                TerminalKeyCode::Function(number @ 1..=12) => (Some(format!("f{number}")), None),
                TerminalKeyCode::Named(named) => (Some(named_key(named)?.to_string()), None),
                _ => return None,
            };
            let modifiers = key.modifiers();

            Some(json!({
                "kind": "key",
                "code": code,
                "char": char,
                "ctrl": modifiers.contains(TerminalKeyModifiers::CONTROL),
                "alt": modifiers.contains(TerminalKeyModifiers::ALT),
                "shift": modifiers.contains(TerminalKeyModifiers::SHIFT),
                "meta": modifiers.contains(TerminalKeyModifiers::META),
            }))
        }
        TerminalEvent::Resize(size) => Some(json!({
            "kind": "resize",
            "columns": size.columns(),
            "rows": size.rows(),
        })),
        _ => None,
    }
}

/// The PHP `KeyCode` case for a named key, lowercased, or `None` when PHP has no case for it.
fn named_key(key: TerminalNamedKey) -> Option<&'static str> {
    Some(match key {
        TerminalNamedKey::Enter => "enter",
        TerminalNamedKey::Escape => "escape",
        TerminalNamedKey::Tab => "tab",
        TerminalNamedKey::BackTab => "backtab",
        TerminalNamedKey::Backspace => "backspace",
        TerminalNamedKey::Delete => "delete",
        TerminalNamedKey::Insert => "insert",
        TerminalNamedKey::Up => "up",
        TerminalNamedKey::Down => "down",
        TerminalNamedKey::Left => "left",
        TerminalNamedKey::Right => "right",
        TerminalNamedKey::Home => "home",
        TerminalNamedKey::End => "end",
        TerminalNamedKey::PageUp => "pageup",
        TerminalNamedKey::PageDown => "pagedown",
        _ => return None,
    })
}

/// The index of the first line that differs between two frames; every line before it is already on
/// screen and is left alone.
fn first_change(previous: &[String], next: &[&str]) -> usize {
    previous
        .iter()
        .zip(next)
        .take_while(|(shown, line)| shown.as_str() == **line)
        .count()
}

/// The process terminal: fd 0 for input, fd 1 for drawing.
///
/// Field order is the teardown order. `alt` drops before `input`, so the alternate screen is left before
/// raw mode (owned by the input session) is restored.
///
/// Every byte goes out through [`TerminalOutput`], never a plain `write_all`: fd 1's open file
/// description is shared with PHP, which may have set it non-blocking, and a repaint or a restoring
/// sequence cut short by `WouldBlock` would corrupt the screen or strand the terminal.
struct Tty {
    alt: Option<AltScreen>,
    input: Option<TerminalInput>,
    output: TerminalOutput,
    cursor_hidden: bool,
    lines: Vec<String>,
}

impl Tty {
    fn new() -> Self {
        Self {
            alt: None,
            input: None,
            output: TerminalOutput::default(),
            cursor_hidden: false,
            lines: Vec::new(),
        }
    }
}

/// Refuses a process that isn't in its terminal's foreground: a background job (`ripht run x.php &`)
/// must not take raw mode away from the shell that owns the terminal. A status that failed to measure
/// refuses too. A Windows console has no foreground process group, so there the platform's
/// `Unsupported` answer is accepted.
fn require_foreground(status: Option<ForegroundStatus>) -> Result<(), String> {
    match status {
        Some(ForegroundStatus::Foreground { .. }) => Ok(()),
        #[cfg(not(unix))]
        Some(ForegroundStatus::Unsupported) => Ok(()),
        Some(ForegroundStatus::Background { .. }) => {
            Err("the process is not in its terminal's foreground".to_string())
        }
        _ => Err("the terminal's foreground process group cannot be measured".to_string()),
    }
}

impl SessionTerminal for Tty {
    /// Checks both descriptors before a single terminal byte is written. In a serving worker fd 1 is
    /// the host's response transport, and anything written there corrupts it.
    fn open(&mut self, mode: Mode) -> Result<(), String> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err("stdin and stdout must both be terminals".to_string());
        }
        // The same two descriptors the session reads and draws on, not a controlling-terminal lookup.
        require_foreground(inspect_terminal(io::stdin(), None, None, false).foreground())?;
        require_foreground(inspect_terminal(io::stdout(), None, None, false).foreground())?;

        let input = TerminalInput::open(TerminalInputConfig::default(), io::stdout())
            .map_err(|error| format!("terminal input: {error}"))?;
        self.input = Some(input);

        if mode == Mode::Alt {
            let alt = AltScreen::enter().map_err(|error| format!("alternate screen: {error}"))?;
            self.alt = Some(alt);
            self.output
                .clear_screen()
                .map_err(|error| error.to_string())?;
        }

        self.output
            .hide_cursor()
            .map_err(|error| error.to_string())?;
        self.cursor_hidden = true;

        Ok(())
    }

    /// Measured on fd 1 with no environment policy: every environment input is `None`.
    fn width(&self) -> Option<usize> {
        inspect_terminal(io::stdout(), None, None, false)
            .size()
            .map(|size| usize::from(size.columns()))
    }

    /// Measured on fd 1, the same way as [`Self::width`].
    fn height(&self) -> Option<usize> {
        inspect_terminal(io::stdout(), None, None, false)
            .size()
            .map(|size| usize::from(size.rows()))
    }

    /// Rewrites from the first changed line down. Raw mode turns off the terminal's newline translation,
    /// so each line ends in an explicit carriage return.
    fn draw(&mut self, rendered: &str) -> Result<(), String> {
        let next: Vec<&str> = rendered.lines().collect();
        let keep = first_change(&self.lines, &next);

        let mut bytes = String::new();
        for line in &next[keep..] {
            bytes.push_str(line);
            bytes.push_str("\r\n");
        }

        self.output
            .repaint(self.lines.len() - keep, &bytes)
            .map_err(|error| error.to_string())?;
        self.lines = next.into_iter().map(str::to_string).collect();

        Ok(())
    }

    fn waker(&self) -> Result<SessionWaker, String> {
        let waker = self
            .input
            .as_ref()
            .ok_or_else(|| "terminal input is not open".to_string())?
            .waker();

        Ok(Arc::new(move || {
            let _ = waker.wake();
        }))
    }

    fn wait(&mut self, deadline: Option<Instant>) -> Result<TerminalInputWait, String> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| "terminal input is not open".to_string())?;

        input.wait(deadline).map_err(|error| error.to_string())
    }
}

impl Drop for Tty {
    /// Shows the cursor only if `open` hid it, so a session that never took the terminal writes nothing.
    fn drop(&mut self) {
        if self.cursor_hidden {
            let _ = self.output.show_cursor();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::RecvTimeoutError;

    use ripht_terminal::{ProcessGroupId, TerminalKeyEvent, TerminalKeyEventState, TerminalSize};

    use super::*;

    type Log = Arc<Mutex<Vec<String>>>;
    type Outcome = thread::Result<Result<(), Refusal>>;

    /// A headless terminal that records every call, including its own teardown. Scripted events are
    /// delivered only after the first draw.
    struct Scripted {
        log: Log,
        events: VecDeque<TerminalEvent>,
        mode: Option<Mode>,
        drawn: bool,
        panic_on_draw: bool,
        /// Unmeasured unless a test sets it; a scripted resize sets it to the new row count.
        rows: Option<usize>,
        wake: Arc<(Mutex<u64>, Condvar)>,
        observed_wake: u64,
    }

    impl Scripted {
        fn new(log: &Log, events: Vec<TerminalEvent>) -> Self {
            Self {
                log: Arc::clone(log),
                events: events.into(),
                mode: None,
                drawn: false,
                panic_on_draw: false,
                rows: None,
                wake: Arc::new((Mutex::new(0), Condvar::new())),
                observed_wake: 0,
            }
        }

        fn record(&self, entry: impl Into<String>) {
            self.log.lock().unwrap().push(entry.into());
        }
    }

    impl SessionTerminal for Scripted {
        fn open(&mut self, mode: Mode) -> Result<(), String> {
            self.mode = Some(mode);
            self.record("enter raw");
            if mode == Mode::Alt {
                self.record("enter alt");
            }
            Ok(())
        }

        fn width(&self) -> Option<usize> {
            Some(80)
        }

        fn height(&self) -> Option<usize> {
            self.rows
        }

        fn draw(&mut self, rendered: &str) -> Result<(), String> {
            assert!(!self.panic_on_draw, "scripted draw panic");
            self.record(format!("draw {rendered}"));
            self.drawn = true;
            Ok(())
        }

        fn waker(&self) -> Result<SessionWaker, String> {
            let wake = Arc::clone(&self.wake);

            Ok(Arc::new(move || {
                let (generation, ready) = &*wake;
                let mut generation = generation.lock().unwrap_or_else(PoisonError::into_inner);
                *generation = generation.wrapping_add(1);
                ready.notify_one();
            }))
        }

        fn wait(&mut self, deadline: Option<Instant>) -> Result<TerminalInputWait, String> {
            // Input starts once something is on screen, so a resize always has a frame to redraw.
            match self.drawn.then(|| self.events.pop_front()).flatten() {
                Some(event) => {
                    if let TerminalEvent::Resize(size) = &event {
                        self.rows = Some(usize::from(size.rows()));
                    }
                    Ok(TerminalInputWait::Event(event))
                }
                None => {
                    let (generation, ready) = &*self.wake;
                    let mut current = generation.lock().unwrap_or_else(PoisonError::into_inner);
                    loop {
                        if *current != self.observed_wake {
                            self.observed_wake = *current;
                            return Ok(TerminalInputWait::Woken);
                        }
                        match deadline {
                            Some(deadline) => {
                                let remaining = deadline.saturating_duration_since(Instant::now());
                                if remaining.is_zero() {
                                    return Ok(TerminalInputWait::Deadline);
                                }
                                let (next, timeout) = ready
                                    .wait_timeout(current, remaining)
                                    .unwrap_or_else(PoisonError::into_inner);
                                current = next;
                                if timeout.timed_out() && *current == self.observed_wake {
                                    return Ok(TerminalInputWait::Deadline);
                                }
                            }
                            None => {
                                current =
                                    ready.wait(current).unwrap_or_else(PoisonError::into_inner);
                            }
                        }
                    }
                }
            }
        }
    }

    impl Drop for Scripted {
        fn drop(&mut self) {
            if self.mode == Some(Mode::Alt) {
                self.record("leave alt");
            }
            if self.mode.is_some() {
                self.record("restore raw");
            }
        }
    }

    /// A connected pair: the PHP end, then the endpoint end. On Windows, two ends of a loopback TCP
    /// connection, the shape a duplex endpoint is handed there.
    fn test_pair() -> (SessionSocket, SessionSocket) {
        #[cfg(unix)]
        {
            SessionSocket::pair().expect("socketpair")
        }
        #[cfg(windows)]
        {
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .expect("loopback listener");
            let php = SessionSocket::connect(listener.local_addr().expect("listener address"))
                .expect("connect");
            let (endpoint, _) = listener.accept().expect("accept");

            (php, endpoint)
        }
    }

    /// The PHP end of the pair.
    struct Php(SessionSocket);

    /// A socket read that gives up at `until`. `read_frame` reads again after a receive timeout, so the
    /// socket's own short timeout keeps it retrying; this turns the retries into a failure once the
    /// test's bound has passed, so a stuck session fails the test instead of hanging it.
    struct Deadline<'a> {
        socket: &'a mut SessionSocket,
        until: Instant,
    }

    impl Read for Deadline<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.socket.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) && Instant::now() >= self.until =>
                {
                    Err(io::Error::other("no frame before the test's deadline"))
                }
                other => other,
            }
        }
    }

    impl Php {
        fn send(&mut self, body: &Value) {
            self.0
                .write_all(&encode_frame(body))
                .expect("PHP end writes");
        }

        fn send_raw(&mut self, body: &[u8]) {
            let mut frame = (body.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(body);
            self.0.write_all(&frame).expect("PHP end writes");
        }

        fn receive(&mut self) -> Option<Value> {
            self.receive_body()
                .expect("PHP end reads within the timeout")
                .map(|body| serde_json::from_slice(&body).expect("endpoint frames are JSON"))
        }

        fn receive_body(&mut self) -> io::Result<Option<Vec<u8>>> {
            let mut reader = Deadline {
                socket: &mut self.0,
                until: Instant::now() + Duration::from_secs(5),
            };
            read_frame(&mut reader, |_| Ok(()))
        }

        fn close(&self) {
            self.0
                .shutdown(Shutdown::Write)
                .expect("PHP end half-closes");
        }
    }

    /// Runs a session on its own thread. The outcome arrives on a channel so a test can bound how long
    /// it waits: a hang is a failure, not a stuck suite.
    fn start(terminal: Scripted) -> (Php, Receiver<Outcome>) {
        let (php, endpoint) = test_pair();
        php.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let (done, outcome) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(panic::catch_unwind(AssertUnwindSafe(|| {
                session(endpoint, terminal)
            })));
        });

        (Php(php), outcome)
    }

    fn finished(outcome: &Receiver<Outcome>) -> Outcome {
        match outcome.recv_timeout(Duration::from_secs(10)) {
            Ok(outcome) => outcome,
            Err(RecvTimeoutError::Timeout) => panic!("the session did not end within 10 s"),
            Err(RecvTimeoutError::Disconnected) => panic!("the session thread vanished"),
        }
    }

    fn brand() -> Value {
        let swatch = |rgb: u32, indexed: u8| json!({"rgb": rgb, "indexed": indexed});
        let ramp = json!({
            "rule": swatch(0x2F6E78, 30),
            "mark": swatch(0x3C9AA8, 37),
            "accent": swatch(0x5FC8D6, 80),
        });
        let glyph = |unicode: &str, ascii: &str| json!({"unicode": unicode, "ascii": ascii});

        json!({
            "accent": {"dark": ramp, "light": ramp},
            "marks": {
                "wedge": glyph("\u{25bc}", "v"),
                "chevron": glyph("\u{25b8}", ">"),
                "star": glyph("\u{2726}", "*"),
                "success": glyph("\u{2714}", "+"),
                "error": glyph("\u{2715}", "x"),
                "warn": glyph("\u{25b2}", "!"),
                "info": glyph("\u{2022}", "-"),
                "prompt": glyph("?", "?"),
                "cursor": glyph("\u{2588}", "_"),
            },
        })
    }

    /// Every allowlisted name, unset except the given ones.
    fn env(pairs: &[(&str, &str)]) -> Value {
        let mut env = serde_json::Map::new();
        for name in ENV_NAMES {
            let value = pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| *value);
            env.insert(name.to_string(), json!(value));
        }
        Value::Object(env)
    }

    /// A colorless, ascii terminal, so drawn text is plain and predictable.
    fn config(mode: &str) -> Value {
        json!({"v": 3, "mode": mode, "brand": brand(), "env": env(&[("TERM", "dumb"), ("LANG", "C")])})
    }

    fn render(text: &str) -> Value {
        json!({"v": 3, "elements": [{"kind": "message", "tone": "success", "text": text, "hint": null}]})
    }

    fn key(code: TerminalKeyCode, modifiers: TerminalKeyModifiers) -> TerminalEvent {
        TerminalEvent::Key(TerminalKeyEvent::new(
            code,
            modifiers,
            TerminalKeyEventKind::Press,
            TerminalKeyEventState::empty(),
        ))
    }

    fn log_of(log: &Log) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    fn capture_config(columns: u16, rows: u16, env_pairs: &[(&str, &str)]) -> Value {
        json!({
            "v": 3,
            "mode": "capture",
            "columns": columns,
            "rows": rows,
            "brand": brand(),
            "env": env(env_pairs),
        })
    }

    /// A capture session past its ready frame.
    fn captured(columns: u16, rows: u16) -> (Php, Receiver<Outcome>, Log) {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));
        php.send(&capture_config(
            columns,
            rows,
            &[("TERM", "dumb"), ("LANG", "C")],
        ));
        assert_eq!(php.receive().expect("ready")["ready"], true);

        (php, outcome, log)
    }

    fn flushed(php: &mut Php, id: u64) -> String {
        php.send(&json!({"v": 3, "flush": {"id": id}}));
        let frame = php.receive().expect("a frame event");
        assert_eq!(frame["event"]["kind"], "frame", "{frame}");
        assert_eq!(frame["event"]["seq"], id, "{frame}");

        frame["event"]["text"]
            .as_str()
            .expect("frame text")
            .to_string()
    }

    /// A hint line, a 50-item listing that grows, and a footer line, in one column.
    fn screen() -> Value {
        let items: Vec<Value> = (0..50)
            .map(|index| json!({"text": format!("item-{index}"), "muted": false}))
            .collect();
        let line = |text: &str| json!({"kind": "line", "text": {"text": text, "muted": false}});

        json!({"v": 3, "elements": [{
            "kind": "layout",
            "direction": "column",
            "gap": 0,
            "children": [
                {"size": {"fit": true}, "element": line("HINT q quit")},
                {"size": {"grow": 1}, "element": {"kind": "listing", "title": "open", "items": items, "hidden": 0}},
                {"size": {"fit": true}, "element": line("FOOT 50 open")},
            ],
        }]})
    }

    #[test]
    fn a_capture_session_takes_no_terminal_and_draws_only_on_flush() {
        let (mut php, outcome, log) = captured(40, 10);
        php.send(&render("one"));
        php.send(&render("two"));

        let text = flushed(&mut php, 7);

        assert!(text.contains("two") && !text.contains("one"), "{text}");
        php.close();
        assert!(php.receive().is_none(), "no frame without a flush");
        assert!(finished(&outcome).expect("no panic").is_ok());
        assert!(log_of(&log).is_empty(), "{:?}", log_of(&log));
    }

    #[test]
    fn a_press_comes_back_as_the_key_event_it_stands_for_with_its_seq() {
        let (mut php, outcome, _) = captured(40, 10);
        php.send(&json!({"v": 3, "press": {"id": 3, "code": "down", "char": null, "ctrl": false, "alt": false, "shift": false, "meta": false}}));
        php.send(&json!({"v": 3, "press": {"id": 4, "char": "\u{e9}", "ctrl": true}}));

        assert_eq!(
            php.receive().expect("first key")["event"],
            json!({"kind": "key", "code": "down", "char": null, "ctrl": false, "alt": false, "shift": false, "meta": false, "seq": 3}),
        );
        assert_eq!(
            php.receive().expect("second key")["event"],
            json!({"kind": "key", "code": null, "char": "\u{e9}", "ctrl": true, "alt": false, "shift": false, "meta": false, "seq": 4}),
        );
        php.close();
        assert!(finished(&outcome).expect("no panic").is_ok());
    }

    #[test]
    fn a_resize_re_lays_out_the_next_frame_at_the_new_size() {
        let (mut php, outcome, _) = captured(80, 30);
        php.send(&screen());

        let tall = flushed(&mut php, 1);
        php.send(&json!({"v": 3, "resize": {"id": 2, "columns": 60, "rows": 12}}));
        let resized = php.receive().expect("a resize event");
        let short = flushed(&mut php, 3);

        // One line short of each screen: 29 lines, then 11, the fit lines one each at the edges.
        for (text, lines) in [(&tall, 29), (&short, 11)] {
            let drawn: Vec<&str> = text.lines().collect();
            assert_eq!(drawn.len(), lines, "{text}");
            assert!(drawn[0].starts_with("HINT q quit"), "{text}");
            assert!(drawn[lines - 1].starts_with("FOOT 50 open"), "{text}");
        }
        assert_eq!(
            resized["event"],
            json!({"kind": "resize", "columns": 60, "rows": 12, "seq": 2})
        );
        assert!(
            short.lines().all(|line| line.chars().count() <= 60),
            "{short}"
        );
        php.close();
        assert!(finished(&outcome).expect("no panic").is_ok());
    }

    #[test]
    fn a_capture_session_draws_on_no_clock() {
        let (mut php, outcome, _) = captured(40, 10);
        php.send(&json!({"v": 3, "elements": [{"kind": "spinner", "message": "working"}]}));

        let first = flushed(&mut php, 1);
        thread::sleep(SPINNER_TICK * 3);
        let later = flushed(&mut php, 2);

        assert_eq!(first, later);
        php.close();
        assert!(finished(&outcome).expect("no panic").is_ok());
    }

    #[test]
    fn a_capture_session_answers_a_mixed_stream_in_the_order_it_was_sent() {
        let (mut php, outcome, _) = captured(80, 10);
        php.send(&render("first render"));
        php.send(&json!({"v": 3, "press": {"id": 1, "code": "up"}}));
        php.send(&render("second render"));
        php.send(&json!({"v": 3, "resize": {"id": 2, "columns": 20, "rows": 5}}));
        php.send(&json!({"v": 3, "flush": {"id": 3}}));

        let replies: Vec<Value> = (0..3).map(|_| php.receive().expect("a reply")).collect();

        assert_eq!(
            replies
                .iter()
                .map(|reply| (
                    reply["event"]["kind"].clone(),
                    reply["event"]["seq"].clone()
                ))
                .collect::<Vec<_>>(),
            [
                (json!("key"), json!(1)),
                (json!("resize"), json!(2)),
                (json!("frame"), json!(3)),
            ],
        );
        let text = replies[2]["event"]["text"].as_str().expect("frame text");
        assert!(text.contains("second") && !text.contains("first"), "{text}");
        assert!(
            text.lines().all(|line| line.chars().count() <= 20),
            "{text}"
        );
        php.close();
        assert!(finished(&outcome).expect("no panic").is_ok());
    }

    #[test]
    fn a_control_in_a_burst_of_renders_on_a_live_session_is_refused() {
        let (mut php, outcome) = start(Scripted::new(&Log::default(), Vec::new()));
        php.send(&config("inline"));
        php.receive().expect("ready");
        php.send(&render("one"));
        php.send(&json!({"v": 3, "press": {"id": 1, "code": "up"}}));
        php.send(&render("two"));

        let refusal = loop {
            let frame = php.receive().expect("a frame");
            if frame.get("refused").is_some() {
                break frame;
            }
        };
        assert_eq!(refusal["refused"], "control_invalid");
        assert_eq!(
            finished(&outcome).expect("no panic").unwrap_err().code,
            RefusalCode::ControlInvalid,
        );
    }

    #[test]
    fn a_capture_frame_ignores_the_environment_and_draws_plain_ascii() {
        let frame = |env_pairs: &[(&str, &str)]| {
            let (mut php, outcome) = start(Scripted::new(&Log::default(), Vec::new()));
            php.send(&capture_config(50, 20, env_pairs));
            php.receive().expect("ready");
            php.send(&screen());
            let text = flushed(&mut php, 1);
            php.close();
            assert!(finished(&outcome).expect("no panic").is_ok());
            text
        };

        let plain = frame(&[("TERM", "dumb"), ("LANG", "C")]);
        let hostile = frame(&[
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
            ("CLICOLOR_FORCE", "1"),
            ("COLUMNS", "7"),
            ("LANG", "en_US.UTF-8"),
            ("RIPHT_THEME", "light"),
        ]);

        assert_eq!(plain, hostile);
        assert!(plain.is_ascii(), "{plain}");
        assert!(!plain.contains('\u{1b}'), "{plain}");
    }

    #[test]
    fn controls_outside_capture_mode_are_refused_in_each_live_mode() {
        for mode in ["inline", "alt"] {
            for control in [
                json!({"v": 3, "press": {"id": 1, "code": "up"}}),
                json!({"v": 3, "resize": {"id": 1, "columns": 10, "rows": 10}}),
                json!({"v": 3, "flush": {"id": 1}}),
            ] {
                let (mut php, outcome) = start(Scripted::new(&Log::default(), Vec::new()));
                php.send(&config(mode));
                php.receive().expect("ready");
                php.send(&control);

                let refusal = php.receive().expect("a refusal");
                assert_eq!(refusal["refused"], "control_invalid", "{mode} {control}");
                assert_eq!(
                    finished(&outcome).expect("no panic").unwrap_err().code,
                    RefusalCode::ControlInvalid,
                );
            }
        }
    }

    #[test]
    fn a_malformed_control_in_capture_mode_is_refused() {
        for (control, detail) in [
            (
                json!({"v": 3, "press": {"id": 1, "code": "nope"}}),
                "not a key",
            ),
            (
                json!({"v": 3, "press": {"id": 1, "char": "ab"}}),
                "exactly one character",
            ),
            (
                json!({"v": 3, "press": {"id": 1, "code": "up", "char": "a"}}),
                "exactly one of",
            ),
            (json!({"v": 3, "press": {"code": "up"}}), "press.id"),
            (
                json!({"v": 3, "press": {"id": 1, "code": "up", "ctrl": "yes"}}),
                "press.ctrl",
            ),
            (json!({"v": 3, "flush": {"id": "x"}}), "flush.id"),
            (
                json!({"v": 3, "flush": {"id": 1}, "press": {"id": 2, "code": "up"}}),
                "one control",
            ),
            (json!({"v": 2, "flush": {"id": 1}}), "\"v\": 3"),
            (
                json!({"v": 3, "flush": {"id": 1, "extra": true}}),
                "unknown field",
            ),
            (
                json!({"v": 3, "resize": {"id": 1, "columns": 0, "rows": 10}}),
                "resize.columns",
            ),
            (
                json!({"v": 3, "resize": {"id": 1, "columns": 10, "rows": 1001}}),
                "resize.rows",
            ),
        ] {
            let (mut php, outcome, _) = captured(40, 10);
            php.send(&control);

            let refusal = php.receive().expect("a refusal");
            assert_eq!(refusal["refused"], "control_invalid", "{control}");
            assert!(
                refusal["detail"]
                    .as_str()
                    .is_some_and(|text| text.contains(detail)),
                "{control}: {refusal}"
            );
            assert!(finished(&outcome).expect("no panic").is_err());
        }
    }

    #[test]
    fn a_capture_size_is_one_to_the_cap_and_only_capture_takes_one() {
        let sized = |columns: Value, rows: Value| {
            decode_config(json!({
                "v": 3, "mode": "capture", "columns": columns, "rows": rows,
                "brand": brand(), "env": env(&[]),
            }))
        };

        assert_eq!(
            sized(json!(1), json!(1)).expect("the smallest").mode,
            Mode::Capture {
                columns: 1,
                rows: 1
            },
        );
        assert!(sized(json!(1000), json!(1000)).is_ok());
        for (columns, rows) in [(0, 10), (10, 0), (1001, 10), (10, 1001)] {
            let detail = sized(json!(columns), json!(rows)).unwrap_err();
            assert!(
                detail.contains("from 1 to 1000"),
                "{columns}x{rows}: {detail}"
            );
        }
        assert!(sized(json!(-1), json!(10)).is_err());
        assert!(
            decode_config(json!({"v": 3, "mode": "inline", "columns": 10, "rows": 10, "brand": brand(), "env": env(&[])}))
                .is_err()
        );
    }

    fn draws(log: &Log) -> Vec<String> {
        log_of(log)
            .into_iter()
            .filter(|entry| entry.starts_with("draw "))
            .collect()
    }

    #[test]
    fn a_session_opens_draws_and_tears_down_in_reverse_order() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("alt"));
        assert_eq!(php.receive(), Some(json!({"v": 3, "ready": true})));
        php.send(&render("hello"));
        php.close();

        assert_eq!(php.receive(), None, "the endpoint closes after PHP does");
        assert_eq!(finished(&outcome).unwrap(), Ok(()));

        let log = log_of(&log);
        assert_eq!(log[..2], ["enter raw", "enter alt"]);
        assert!(log[2].starts_with("draw ") && log[2].contains("hello"));
        assert_eq!(log[3..], ["leave alt", "restore raw"]);
    }

    #[test]
    fn a_panic_still_restores_the_terminal_and_closes_the_socket() {
        let log = Log::default();
        let mut terminal = Scripted::new(&log, Vec::new());
        terminal.panic_on_draw = true;
        let (mut php, outcome) = start(terminal);

        php.send(&config("alt"));
        php.receive();
        php.send(&render("boom"));

        assert_eq!(
            php.receive(),
            None,
            "PHP observes the close instead of hanging"
        );
        assert!(finished(&outcome).is_err(), "the panic reached the caller");
        assert_eq!(
            log_of(&log),
            ["enter raw", "enter alt", "leave alt", "restore raw"]
        );
    }

    #[test]
    fn a_config_without_a_brand_is_refused_before_the_terminal_is_touched() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&json!({"v": 3, "mode": "inline"}));

        let refusal = php.receive().expect("a refusal frame");
        assert_eq!(refusal["refused"], "config_invalid");
        assert_eq!(refusal["detail"], "missing field: brand");
        assert_eq!(php.receive(), None);
        assert!(finished(&outcome).unwrap().is_err());
        assert!(log_of(&log).is_empty(), "the terminal was never opened");
    }

    #[test]
    fn config_refuses_invalid_brand_marks_before_interning() {
        for invalid in ["\n", "two", "界"] {
            let mut value = config("inline");
            value["brand"]["marks"]["wedge"]["unicode"] = json!(invalid);
            assert_eq!(
                decode_config(value).unwrap_err(),
                format!(
                    "brand.marks.wedge.unicode must be one printable, one-column grapheme of 1 to {MAX_BRAND_GLYPH_BYTES} bytes"
                )
            );
        }

        let mut ascii = config("inline");
        ascii["brand"]["marks"]["wedge"]["ascii"] = json!("OK");
        assert_eq!(
            decode_config(ascii).unwrap_err(),
            "brand.marks.wedge.ascii must be one printable ASCII byte"
        );

        let mut combining = config("inline");
        combining["brand"]["marks"]["wedge"]["unicode"] = json!("e\u{301}");
        assert!(decode_config(combining).is_ok());
    }

    #[test]
    fn a_config_with_an_unknown_field_is_refused() {
        let mut value = config("inline");
        value["color"] = json!(true);

        assert_eq!(
            decode_config(value),
            Err("unknown field in config".to_string())
        );
    }

    #[test]
    fn the_session_draws_with_the_config_brand() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.send(&render("done"));
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        // The config brand's ascii success glyph is `+`; the default brand's is `*`.
        let drawn = &draws(&log)[0];
        assert!(
            drawn.contains('+') && !drawn.contains('*') && drawn.contains("done"),
            "drawn with the config brand: {drawn:?}"
        );
    }

    #[test]
    fn a_bad_render_frame_is_drawn_as_a_diagnostic_and_the_session_continues() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.send(&json!({"v": 9, "elements": []}));
        thread::sleep(Duration::from_millis(60));
        php.send(&render("recovered"));
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        let draws = draws(&log);
        assert_eq!(draws.len(), 2);
        assert!(draws[0].contains("unsupported render wire version 9"));
        assert!(draws[1].contains("recovered"));
    }

    #[test]
    fn a_frame_that_is_not_json_is_drawn_as_a_diagnostic() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.send_raw(b"not json");
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        assert!(
            draws(&log)
                .iter()
                .any(|entry| entry.contains("frame is not JSON"))
        );
    }

    #[test]
    fn the_last_frame_before_close_is_drawn() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.send(&render("first"));
        php.send(&render("last"));
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        assert!(draws(&log).last().unwrap().contains("last"));
    }

    fn nested_spinner(message: &str) -> Value {
        json!({
            "v": 3,
            "elements": [
                {"kind": "line", "text": {"text": "top", "muted": false}},
                {
                    "kind": "layout",
                    "direction": "column",
                    "gap": 0,
                    "children": [{
                        "size": {"fit": true},
                        "element": {"kind": "spinner", "message": message}
                    }]
                }
            ]
        })
    }

    fn spinner(message: &str) -> Value {
        json!({"v": 3, "elements": [{"kind": "spinner", "message": message}]})
    }

    #[test]
    fn one_spinner_frame_animates_until_the_session_closes() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.send(&nested_spinner("waiting"));
        thread::sleep(Duration::from_millis(500));
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        let drawn = draws(&log);
        let glyphs: BTreeSet<&String> = drawn.iter().collect();
        assert!(
            drawn.len() >= 5 && drawn.iter().all(|draw| draw.contains("waiting")),
            "one inbound frame animates at the engine's clock: {drawn:?}"
        );
        assert!(
            glyphs.len() >= 3,
            "successive draws show successive frames: {drawn:?}"
        );
    }

    #[test]
    fn without_a_spinner_nothing_redraws() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.send(&render("still"));
        thread::sleep(Duration::from_millis(300));
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        assert_eq!(
            draws(&log).len(),
            1,
            "no clock runs without an animated element"
        );
    }

    #[test]
    fn the_spinner_clock_stops_when_the_session_closes() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.send(&spinner("closing"));
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();
        let at_close = draws(&log).len();
        thread::sleep(Duration::from_millis(200));

        assert_eq!(at_close, 1, "the close lands before the first tick is due");
        assert_eq!(
            draws(&log).len(),
            at_close,
            "nothing draws after the session ends"
        );
    }

    #[test]
    fn a_previous_version_config_is_refused() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));
        let mut value = config("inline");
        value["v"] = json!(2);

        php.send(&value);

        let refusal = php.receive().expect("a refusal frame");
        assert_eq!(refusal["refused"], "config_invalid");
        assert_eq!(refusal["detail"], "config.v must be 3");
        assert_eq!(php.receive(), None);
        assert!(finished(&outcome).unwrap().is_err());
        assert!(log_of(&log).is_empty(), "the terminal was never opened");
    }

    #[test]
    fn terminal_events_are_forwarded_and_a_resize_redraws() {
        let log = Log::default();
        let events = vec![
            key(
                TerminalKeyCode::Character('a'),
                TerminalKeyModifiers::CONTROL,
            ),
            key(
                TerminalKeyCode::Named(TerminalNamedKey::Enter),
                TerminalKeyModifiers::empty(),
            ),
            TerminalEvent::Resize(TerminalSize::new(24, 100)),
        ];
        let (mut php, outcome) = start(Scripted::new(&log, events));

        php.send(&config("inline"));
        php.receive();
        php.send(&render("shown"));

        let events: Vec<Value> = (0..3)
            .map(|_| php.receive().unwrap()["event"].clone())
            .collect();
        assert_eq!(
            events[0],
            json!({"kind": "key", "code": null, "char": "a", "ctrl": true, "alt": false, "shift": false, "meta": false})
        );
        assert_eq!(events[1]["code"], "enter");
        assert_eq!(
            events[2],
            json!({"kind": "resize", "columns": 100, "rows": 24})
        );

        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        assert_eq!(draws(&log).len(), 2, "the resize redrew the shown frame");
    }

    fn choices(count: usize, active: usize) -> Value {
        let items: Vec<String> = (0..count).map(|index| format!("item-{index}")).collect();
        json!({"v": 3, "elements": [
            {"kind": "choice_list", "label": "Pick", "items": items, "active": active, "filter": null},
        ]})
    }

    #[test]
    fn a_frame_taller_than_the_terminal_is_fitted_and_refitted_on_resize() {
        let log = Log::default();
        let mut terminal =
            Scripted::new(&log, vec![TerminalEvent::Resize(TerminalSize::new(10, 80))]);
        terminal.rows = Some(24);
        let (mut php, outcome) = start(terminal);

        php.send(&config("inline"));
        php.receive();
        php.send(&choices(200, 150));
        assert_eq!(php.receive().unwrap()["event"]["rows"], 10);
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        let drawn = draws(&log);
        let lines = |draw: &String| draw.lines().count();
        assert_eq!(drawn.len(), 2, "the resize redrew without a frame from PHP");
        assert!(
            lines(&drawn[0]) <= 23 && drawn[0].contains("item-150"),
            "one line short of 24 rows, so an inline repaint can always rewind: {}",
            drawn[0]
        );
        assert!(
            lines(&drawn[1]) <= 9 && drawn[1].contains("item-150"),
            "refitted to 10 rows: {}",
            drawn[1]
        );
    }

    #[test]
    fn an_oversized_frame_ends_the_session_with_a_refusal() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.send(&config("inline"));
        php.receive();
        php.0.write_all(&u32::MAX.to_be_bytes()).unwrap();

        let refusal = php.receive().expect("a refusal frame");
        assert_eq!(refusal["refused"], "stream_corrupt");
        assert_eq!(php.receive(), None);
        assert!(finished(&outcome).unwrap().is_err());
        assert_eq!(log_of(&log), ["enter raw", "restore raw"]);
    }

    #[test]
    fn a_close_before_the_config_ends_quietly() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        php.close();

        assert_eq!(php.receive(), None);
        assert_eq!(finished(&outcome).unwrap(), Ok(()));
        assert!(log_of(&log).is_empty());
    }

    #[test]
    fn a_redraw_keeps_the_unchanged_leading_lines() {
        let shown = vec!["a".to_string(), "b".to_string(), "c".to_string()];

        assert_eq!(first_change(&shown, &["a", "b", "x"]), 2);
        assert_eq!(first_change(&shown, &["a", "b"]), 2);
        assert_eq!(first_change(&shown, &["z"]), 0);
        assert_eq!(first_change(&[], &["a"]), 0);
    }

    #[test]
    fn glyphs_are_interned_once_and_capped() {
        let mut glyphs = BTreeSet::new();

        let first = intern_into(&mut glyphs, "a".to_string(), 2).unwrap();
        let again = intern_into(&mut glyphs, "a".to_string(), 2).unwrap();
        assert!(std::ptr::eq(first, again), "one copy per distinct glyph");

        intern_into(&mut glyphs, "b".to_string(), 2).unwrap();
        assert_eq!(
            intern_into(&mut glyphs, "c".to_string(), 2),
            None,
            "past the cap"
        );
        assert!(
            intern_into(&mut glyphs, "b".to_string(), 2).is_some(),
            "held glyphs still resolve"
        );
    }

    // Shared fixture: the PHP console tests send this file verbatim, so this crate keeps it valid.
    #[test]
    fn the_shared_config_fixture_decodes_to_the_default_brand() {
        let fixture = include_str!("../tests/fixtures/session-config.json");
        let config = decode_config(serde_json::from_str(fixture).expect("the fixture is JSON"))
            .expect("the fixture is a valid session config");

        assert_eq!(config.mode, Mode::Inline);
        assert_eq!(config.brand, Brand::default());
    }

    #[test]
    fn the_session_draw_path_reads_no_environment() {
        let source = include_str!("session.rs");
        let handler = source
            .split("#[cfg(test)]")
            .next()
            .expect("the handler source precedes its tests");

        for forbidden in [
            "env::var",
            "var_os",
            "Viewport::of",
            "Theme::detect",
            "AutoStream",
            "anstyle_query",
        ] {
            assert!(
                !handler.contains(forbidden),
                "the handler reaches `{forbidden}`"
            );
        }
        assert!(
            handler.contains("Viewport::from_facts"),
            "the handler draws through the snapshot path"
        );
    }

    // The session half: `facts::tests` covers how these facts resolve.
    #[test]
    fn config_env_facts_reach_the_drawn_frame() {
        let log = Log::default();
        let (mut php, outcome) = start(Scripted::new(&log, Vec::new()));

        let colorful = env(&[("TERM", "xterm-256color"), ("LANG", "en_US.UTF-8")]);
        php.send(&json!({"v": 3, "mode": "inline", "brand": brand(), "env": colorful}));
        php.receive();
        php.send(&render("done"));
        php.close();
        php.receive();
        finished(&outcome).unwrap().unwrap();

        let drawn = &draws(&log)[0];
        assert!(
            drawn.contains('\u{2714}'),
            "unicode glyph from LANG: {drawn:?}"
        );
        assert!(drawn.contains("\u{1b}["), "color from TERM: {drawn:?}");
    }

    #[test]
    fn an_env_map_that_is_not_exactly_the_allowlist_is_refused() {
        let mut extra = config("inline");
        extra["env"]["SECRET_EXTRA_NAME"] = json!("x");
        let mut missing = config("inline");
        missing["env"].as_object_mut().unwrap().remove("LANG");
        let mut long = config("inline");
        long["env"]["TERM"] = json!("SECRET_VALUE_".repeat(30));

        let details: Vec<String> = [extra, missing, long]
            .into_iter()
            .map(|value| decode_config(value).expect_err("refused"))
            .collect();

        assert_eq!(details[0], "unknown field in config.env");
        assert_eq!(details[1], "missing field: LANG");
        assert!(details[2].starts_with("config.env.TERM must be null or a string"));
        assert!(details.iter().all(|detail| !detail.contains("SECRET")));
    }

    #[test]
    fn a_background_process_is_refused_the_terminal() {
        let own = ProcessGroupId::new(100).unwrap();
        let shell = ProcessGroupId::new(200).unwrap();

        assert_eq!(
            require_foreground(Some(ForegroundStatus::Foreground { process_group: own })),
            Ok(())
        );
        assert!(
            require_foreground(Some(ForegroundStatus::Background {
                process_group: own,
                foreground_process_group: shell,
            }))
            .is_err()
        );
        assert_eq!(
            require_foreground(Some(ForegroundStatus::Unsupported)).is_ok(),
            cfg!(not(unix)),
            "only a platform without process groups may skip the foreground check"
        );
        assert!(require_foreground(Some(ForegroundStatus::Unavailable)).is_err());
        assert!(require_foreground(None).is_err());
    }

    #[test]
    fn frames_match_the_duplex_byte_layout() {
        // Key order is serde_json's choice, and a build with `preserve_order` keeps insertion order,
        // so the encoded side is checked by its length prefix and its parsed body, not by its bytes.
        let value = json!({"v": 3, "ready": true});
        let encoded = encode_frame(&value);
        let (prefix, body) = encoded.split_at(4);

        assert_eq!(
            u32::from_be_bytes(prefix.try_into().unwrap()) as usize,
            body.len()
        );
        assert_eq!(serde_json::from_slice::<Value>(body).unwrap(), value);

        let fixture = b"\x00\x00\x00\x14{\"ready\":true,\"v\":3}";
        assert_eq!(
            read_frame(&mut &fixture[..], |_| Ok(())).unwrap(),
            Some(br#"{"ready":true,"v":3}"#.to_vec())
        );
    }

    #[test]
    fn a_peer_that_stops_reading_cannot_freeze_the_terminal() {
        let log = Log::default();
        let events = (0..20_000)
            .map(|_| {
                key(
                    TerminalKeyCode::Character('x'),
                    TerminalKeyModifiers::empty(),
                )
            })
            .collect();
        let (mut php, outcome) = start(Scripted::new(&log, events));

        // PHP sends, then never reads again: not the ready frame, not an event, not the refusal.
        php.send(&config("alt"));
        php.send(&render("typing"));

        let refusal = finished(&outcome).unwrap().expect_err("the session ends");
        assert_eq!(refusal.code, RefusalCode::PeerStalled);
        assert_eq!(
            log_of(&log).last().map(String::as_str),
            Some("restore raw"),
            "the terminal is restored although PHP never drained a frame"
        );
    }

    #[test]
    fn pending_resizes_coalesce_latest_wins_and_keys_stay_lossless() {
        let mut pending = Pending::default();

        pending.push(b"key 1".to_vec(), Kind::Other).unwrap();
        pending.push(b"resize A".to_vec(), Kind::Resize).unwrap();
        pending.push(b"key 2".to_vec(), Kind::Other).unwrap();
        pending.push(b"resize B".to_vec(), Kind::Resize).unwrap();
        pending.push(b"key 3".to_vec(), Kind::Other).unwrap();

        let order: Vec<&[u8]> = pending
            .frames
            .iter()
            .map(|(_, frame)| frame.as_slice())
            .collect();
        assert_eq!(
            order,
            [&b"key 1"[..], b"key 2", b"resize B", b"key 3"],
            "the older resize is dropped and the newest keeps its arrival position"
        );
    }

    #[test]
    fn a_detail_never_echoes_frame_content() {
        let mut unknown = config("inline");
        unknown["SECRET_KEY_NAME"] = json!("SECRET_VALUE");
        let mut long_glyph = config("inline");
        long_glyph["brand"]["marks"]["star"]["unicode"] = json!("SECRET_GLYPH_".repeat(4));

        for value in [unknown, long_glyph] {
            let detail = decode_config(value).expect_err("refused");
            assert!(
                !detail.contains("SECRET"),
                "detail echoes frame content: {detail}"
            );
        }

        let long = Refusal::new(RefusalCode::TerminalFailed, "é".repeat(400));
        assert!(long.detail.len() <= MAX_DETAIL);
    }

    #[test]
    fn a_timed_out_write_resumes_mid_frame() {
        /// Accepts at most three bytes per call and times out on every other call. A writer that never
        /// finishes the frame is cut off instead of spinning forever.
        struct Choppy {
            written: Vec<u8>,
            calls: usize,
        }

        impl Write for Choppy {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                assert!(self.calls < 1_000, "the writer never finished the frame");
                if self.calls.is_multiple_of(2) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let accepted = bytes.len().min(3);
                self.written.extend_from_slice(&bytes[..accepted]);
                Ok(accepted)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let frame =
            encode_frame(&json!({"v": 3, "event": {"kind": "resize", "columns": 80, "rows": 24}}));
        let mut writer = Choppy {
            written: Vec::new(),
            calls: 0,
        };

        write_resuming(&mut writer, &frame, || false, |_| Ok(())).unwrap();

        assert_eq!(
            writer.written, frame,
            "byte-exact, with no restarted prefix"
        );
    }

    #[test]
    fn a_write_stalled_past_the_socket_buffer_delivers_every_frame_once() {
        // Each body alone is larger than any socket send buffer, so the writer meets a full socket
        // inside a frame while PHP is not reading. Every body is distinct at every offset, so a byte
        // sent twice shows up as a corrupt length or a mismatched body.
        const BODY: usize = 2 * 1024 * 1024;
        let bodies: Vec<Vec<u8>> = (0..4_u8)
            .map(|frame| (0..BODY).map(|at| (at % 251) as u8 ^ frame).collect())
            .collect();

        let (php, endpoint) = test_pair();
        php.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        wait::prepare(&endpoint).expect("the endpoint is prepared");
        let writer = thread_socket(&endpoint).expect("the writer's socket");
        let (writer_wait, _writer_wake) =
            wait::SocketWait::new(&writer, wait::Interest::Write).expect("writer wait");
        let outbox = Arc::new(Outbox::default());
        for body in &bodies {
            let mut frame = (body.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(body);
            outbox.push(frame, Kind::Other).unwrap();
        }
        let writing = thread::spawn({
            let outbox = Arc::clone(&outbox);
            move || write_frames(writer, &outbox, writer_wait)
        });

        // PHP reads nothing long enough to fill the socket, then drains.
        thread::sleep(Duration::from_millis(600));
        let mut php = Php(php);
        for (index, expected) in bodies.iter().enumerate() {
            let received = php
                .receive_body()
                .unwrap_or_else(|error| panic!("frame {index} decodes: {error}"))
                .unwrap_or_else(|| panic!("frame {index} arrives before EOF"));
            assert!(
                received == *expected,
                "frame {index} arrives byte-exact ({} bytes, expected {})",
                received.len(),
                expected.len()
            );
        }

        outbox.close(None);
        writing.join().expect("the writer exits");
        endpoint.shutdown(Shutdown::Both).unwrap();
        assert!(
            php.receive_body()
                .expect("the stream ends cleanly")
                .is_none(),
            "no byte follows the last frame"
        );
    }

    #[test]
    fn a_timed_out_read_resumes_mid_frame_and_still_reaches_eof() {
        /// Hands out at most three bytes per call and times out on every other call, then reports EOF
        /// once the stream is spent: a reader woken only by its receive timeout.
        struct Choppy {
            stream: Vec<u8>,
            offset: usize,
            calls: usize,
        }

        impl Read for Choppy {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.calls += 1;
                assert!(self.calls < 1_000, "the reader never finished the stream");
                if self.calls.is_multiple_of(2) {
                    let kind = if self.calls.is_multiple_of(4) {
                        io::ErrorKind::TimedOut
                    } else {
                        io::ErrorKind::WouldBlock
                    };
                    return Err(kind.into());
                }
                let rest = &self.stream[self.offset..];
                let handed = rest.len().min(buffer.len()).min(3);
                buffer[..handed].copy_from_slice(&rest[..handed]);
                self.offset += handed;
                Ok(handed)
            }
        }

        let body = json!({"v": 3, "elements": []});
        let mut reader = Choppy {
            stream: encode_frame(&body),
            offset: 0,
            calls: 0,
        };

        let read = read_frame(&mut reader, |_| Ok(()))
            .unwrap()
            .expect("one whole frame");
        assert_eq!(
            read,
            body.to_string().into_bytes(),
            "byte-exact, with no restarted prefix"
        );
        assert!(
            read_frame(&mut reader, |_| Ok(())).unwrap().is_none(),
            "a clean EOF between frames"
        );
    }
}
