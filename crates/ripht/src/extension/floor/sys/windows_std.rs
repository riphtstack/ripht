//! The Windows standard streams as reactor handles: a relay thread per stream
//! bridges one end of a loopback pair to the process's real stdin, stdout, or
//! stderr, and PHP holds the other end.
//!
//! ```text
//! PHP end ══ loopback TCP ══ relay end ── relay thread ── GetStdHandle(which)
//! ```
//!
//! A standard handle on Windows is a console, a pipe, or a file, and none of them
//! can join the reactor's IOCP poller, so the handle PHP polls is a socket and a
//! thread does the blocking half.
//!
//! - **stdout, stderr.** One writer thread per stream owns a FIFO of relay ends
//!   and drains each to EOF before taking the next, so bytes keep their order
//!   across re-adoptions. A console takes `WriteConsoleW` (UTF-8 converted to
//!   UTF-16, an incomplete sequence carried to the next chunk, invalid bytes as
//!   U+FFFD); a pipe or a file takes `WriteFile`, bytes unchanged. The console
//!   output code page is never changed.
//! - **Backpressure.** Every pair buffer is [`CHUNK`] bytes, the relay reads
//!   [`CHUNK`] at a time, and one `send` on a standard-stream handle writes at most
//!   [`CHUNK`] ([`capped`]). Windows accepts a whole 256 KiB send into a 16 KiB
//!   send buffer, so the cap is what makes a large write fill up and park.
//! - **stdin.** One reader thread, started by the first adoption and never
//!   joined, reads with `ReadConsoleW` (UTF-16 converted to UTF-8) or `ReadFile`
//!   and writes into the relay end currently attached, holding a chunk while none
//!   is. At EOF, or at a console line starting with Ctrl+Z, it half-closes that
//!   end and latches EOF, so every later adoption reads EOF at once.
//! - **Ordering.** Each output stream counts the bytes its PHP ends accepted and
//!   the bytes its relay delivered; [`std_barrier`] waits for the two to meet, so
//!   a direct write to the same stream lands after them.
//! - **Reset.** [`std_reset`] runs after the reactor closed every PHP end: it
//!   detaches stdin and waits a bounded time for each output relay to drain its
//!   ends and exit.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::windows::io::{AsRawSocket, OwnedSocket, RawSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::{SockRef, Socket};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, ReadConsoleW, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, WriteConsoleW,
};

use super::super::reactor::lock;
use super::windows::pair;

/// The pair buffer size, the most one relay read takes, and the most one `send`
/// on a standard-stream handle writes.
pub(super) const CHUNK: usize = 16 * 1024;

/// How long [`std_reset`] waits for the output relays to drain and exit.
const JOIN_BOUND: Duration = Duration::from_secs(2);

/// Ctrl+Z, which ends console input when a read starts with it.
const CONSOLE_EOF: u16 = 0x1a;

/// The standard-stream relays; each mirrors one of the process's standard handles.
static STDIN: Input = Input::new(Source::Std(STD_INPUT_HANDLE));
/// It mirrors the process's one set of standard handles.
static STDOUT: Output = Output::new(Source::Std(STD_OUTPUT_HANDLE));
/// It mirrors the process's one set of standard handles.
static STDERR: Output = Output::new(Source::Std(STD_ERROR_HANDLE));

/// The PHP end of every adopted output stream, by raw socket, so a `send` on it
/// is counted against its stream.
/// It mirrors the process's one set of standard handles.
static PHP_ENDS: Mutex<Vec<(RawSocket, &'static Output)>> = Mutex::new(Vec::new());

/// Adopts stdin (`0`), stdout (`1`), or stderr (`2`): mints a pair, gives the
/// relay end to that stream's relay, and returns the non-blocking PHP end.
///
/// # Errors
///
/// Returns `bad_which` for any other `which`, `std_socketpair: <os error>` when
/// the pair or its buffer sizes fail, and `relay_thread: <os error>` when the
/// relay thread cannot start.
pub(crate) fn adopt_std(which: i32) -> Result<OwnedSocket, String> {
    match which {
        0 => adopt_input(&STDIN),
        1 => adopt_output(&STDOUT),
        2 => adopt_output(&STDERR),
        _ => Err("bad_which".to_string()),
    }
}

/// Detaches stdin from its relay end and waits up to 2 s in all for the stdout
/// and stderr relays to drain every end they hold and exit. The reactor closes
/// the PHP ends first, so each relay reads EOF once its bytes are delivered. A
/// relay still writing when the bound passes keeps running and is waited on by
/// the next reset.
pub(crate) fn std_reset() {
    lock(&PHP_ENDS).clear();
    STDIN.detach();

    let deadline = Instant::now() + JOIN_BOUND;

    STDOUT.close(deadline);
    STDERR.close(deadline);
}

/// Waits up to `bound` for stdout (`1`) or stderr (`2`) to deliver every byte its
/// PHP ends accepted. Returns whether it did; any other `which` returns `true`.
pub(crate) fn std_barrier(which: i32, bound: Duration) -> bool {
    match which {
        1 => STDOUT.barrier(bound),
        2 => STDERR.barrier(bound),
        _ => true,
    }
}

/// The part of `bytes` one `send` on a standard-stream handle writes.
pub(super) fn capped(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(CHUNK)]
}

/// Counts `written` bytes a `send` on `php_end` accepted against its stream. A
/// stdin end is not counted.
pub(super) fn accepted(php_end: &OwnedSocket, written: usize) {
    let raw = php_end.as_raw_socket();

    if let Some((_, relay)) = lock(&PHP_ENDS).iter().find(|(known, _)| *known == raw) {
        relay.accepted.fetch_add(written as u64, Ordering::AcqRel);
    }
}

fn adopt_output(relay: &'static Output) -> Result<OwnedSocket, String> {
    let (php_end, relay_end) = std_pair()?;
    let raw = php_end.as_raw_socket();

    relay.attach(relay_end)?;

    let mut ends = lock(&PHP_ENDS);
    ends.retain(|(known, _)| *known != raw);
    ends.push((raw, relay));

    Ok(php_end)
}

fn adopt_input(input: &'static Input) -> Result<OwnedSocket, String> {
    let (php_end, relay_end) = std_pair()?;

    input.attach(relay_end)?;

    Ok(php_end)
}

/// A loopback pair whose first end, PHP's, is non-blocking; every send and
/// receive buffer is [`CHUNK`] bytes.
fn std_pair() -> Result<(OwnedSocket, Socket), String> {
    let (php_end, relay_end) = pair("std_socketpair", true)?;
    let relay_end = Socket::from(relay_end);

    for end in [SockRef::from(&php_end), SockRef::from(&relay_end)] {
        end.set_send_buffer_size(CHUNK)
            .and_then(|()| end.set_recv_buffer_size(CHUNK))
            .map_err(|error| format!("std_socketpair: {error}"))?;
    }

    Ok((php_end, relay_end))
}

fn wait<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condvar.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

/// Where a relay reads or writes: a standard handle, looked up when the relay
/// starts, or a fixed handle a test supplies.
#[derive(Clone, Copy)]
enum Source {
    Std(STD_HANDLE),
    #[cfg(test)]
    Raw(usize),
}

impl Source {
    /// The handle, or `None` when the process has no such stream.
    fn handle(self) -> Option<Stream> {
        let handle = match self {
            // SAFETY: `GetStdHandle` only reads the process's standard-handle table.
            Source::Std(which) => unsafe { GetStdHandle(which) },
            #[cfg(test)]
            Source::Raw(raw) => raw as HANDLE,
        };

        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }

        let mut mode = 0;

        // SAFETY: `handle` is a handle the process holds for its lifetime (a
        // standard handle, or one a test keeps open), and `mode` outlives the
        // call. A handle that is not a console fails the call.
        if unsafe { GetConsoleMode(handle, &raw mut mode) } != 0 {
            Some(Stream::Console(handle))
        } else {
            Some(Stream::File(handle))
        }
    }
}

/// A standard handle, classified by whether `GetConsoleMode` accepts it. The
/// handle is borrowed: the process owns it and nothing here closes it.
#[derive(Clone, Copy)]
enum Stream {
    Console(HANDLE),
    File(HANDLE),
}

impl Stream {
    /// Writes `bytes` in full, or until the handle fails; a failure discards the
    /// rest, as a write to a closed stdout does.
    fn write(self, bytes: &[u8], encoder: &mut Utf16Encoder, units: &mut Vec<u16>) {
        match self {
            Stream::Console(handle) => {
                units.clear();
                encoder.encode(bytes, units);
                write_console(handle, units);
            }
            Stream::File(handle) => write_file(handle, bytes),
        }
    }

    /// Ends one relay end's bytes: a sequence still incomplete becomes U+FFFD.
    fn finish(self, encoder: &mut Utf16Encoder, units: &mut Vec<u16>) {
        if let Stream::Console(handle) = self {
            units.clear();
            encoder.finish(units);
            write_console(handle, units);
        }
    }

    /// Reads the next chunk. Returns `None` at EOF: a failed or empty read, or a
    /// console read that starts with Ctrl+Z.
    fn read(self, decoder: &mut Utf8Decoder) -> Option<Vec<u8>> {
        match self {
            Stream::Console(handle) => read_console(handle, decoder),
            Stream::File(handle) => read_file(handle),
        }
    }
}

fn write_console(handle: HANDLE, units: &[u16]) {
    let mut rest = units;

    while !rest.is_empty() {
        let count = u32::try_from(rest.len()).unwrap_or(u32::MAX);
        let mut written = 0_u32;

        // SAFETY: `rest` holds at least `count` UTF-16 units for the call,
        // `written` outlives it, and the reserved argument is null.
        let ok = unsafe {
            WriteConsoleW(
                handle,
                rest.as_ptr(),
                count,
                &raw mut written,
                std::ptr::null(),
            )
        };

        if ok == 0 || written == 0 {
            return;
        }

        rest = &rest[(written as usize).min(rest.len())..];
    }
}

fn write_file(handle: HANDLE, bytes: &[u8]) {
    let mut rest = bytes;

    while !rest.is_empty() {
        let count = u32::try_from(rest.len()).unwrap_or(u32::MAX);
        let mut written = 0_u32;

        // SAFETY: `rest` holds at least `count` bytes for the call, `written`
        // outlives it, and a null OVERLAPPED makes it a synchronous write.
        let ok = unsafe {
            WriteFile(
                handle,
                rest.as_ptr(),
                count,
                &raw mut written,
                std::ptr::null_mut(),
            )
        };

        if ok == 0 || written == 0 {
            return;
        }

        rest = &rest[(written as usize).min(rest.len())..];
    }
}

fn read_console(handle: HANDLE, decoder: &mut Utf8Decoder) -> Option<Vec<u8>> {
    let mut units = [0_u16; CHUNK / 4];
    let mut read = 0_u32;

    // SAFETY: `units` has room for the count passed, `read` outlives the call, and
    // a null control block keeps the default line-input behavior.
    let ok = unsafe {
        ReadConsoleW(
            handle,
            units.as_mut_ptr().cast(),
            units.len() as u32,
            &raw mut read,
            std::ptr::null(),
        )
    };
    let units = &units[..(read as usize).min(units.len())];

    if ok == 0 || units.is_empty() || units[0] == CONSOLE_EOF {
        return None;
    }

    Some(decoder.decode(units))
}

fn read_file(handle: HANDLE) -> Option<Vec<u8>> {
    let mut buffer = vec![0_u8; CHUNK];
    let mut read = 0_u32;

    // SAFETY: `buffer` has room for the count passed, `read` outlives the call,
    // and a null OVERLAPPED makes it a synchronous read.
    let ok = unsafe {
        ReadFile(
            handle,
            buffer.as_mut_ptr(),
            CHUNK as u32,
            &raw mut read,
            std::ptr::null_mut(),
        )
    };

    if ok == 0 || read == 0 {
        return None;
    }

    buffer.truncate(read as usize);

    Some(buffer)
}

/// UTF-8 to UTF-16 for a console, one chunk at a time. An incomplete sequence at
/// the end of a chunk (at most 3 bytes) waits for the next; an invalid byte
/// becomes U+FFFD.
#[derive(Default)]
struct Utf16Encoder {
    carry: Vec<u8>,
}

impl Utf16Encoder {
    fn encode(&mut self, bytes: &[u8], units: &mut Vec<u16>) {
        let joined;
        let mut input = if self.carry.is_empty() {
            bytes
        } else {
            self.carry.extend_from_slice(bytes);
            joined = std::mem::take(&mut self.carry);
            joined.as_slice()
        };

        loop {
            match std::str::from_utf8(input) {
                Ok(text) => {
                    units.extend(text.encode_utf16());

                    return;
                }
                Err(error) => {
                    let (valid, rest) = input.split_at(error.valid_up_to());

                    units.extend(String::from_utf8_lossy(valid).encode_utf16());

                    match error.error_len() {
                        Some(invalid) => {
                            units.push(REPLACEMENT);
                            input = &rest[invalid..];
                        }
                        None => {
                            self.carry.extend_from_slice(rest);

                            return;
                        }
                    }
                }
            }
        }
    }

    fn finish(&mut self, units: &mut Vec<u16>) {
        if !self.carry.is_empty() {
            self.carry.clear();
            units.push(REPLACEMENT);
        }
    }
}

/// UTF-16 to UTF-8 for console input. A high surrogate ending one read waits
/// for its pair in the next; an unpaired surrogate becomes U+FFFD.
#[derive(Default)]
struct Utf8Decoder {
    high: Option<u16>,
}

impl Utf8Decoder {
    fn decode(&mut self, units: &[u16]) -> Vec<u8> {
        let mut all: Vec<u16> = self
            .high
            .take()
            .into_iter()
            .chain(units.iter().copied())
            .collect();

        if all
            .last()
            .is_some_and(|unit| (0xd800..=0xdbff).contains(unit))
        {
            self.high = all.pop();
        }

        char::decode_utf16(all)
            .map(|decoded| decoded.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect::<String>()
            .into_bytes()
    }
}

/// U+FFFD as one UTF-16 unit.
const REPLACEMENT: u16 = 0xfffd;

/// One output stream's relay.
struct Output {
    source: Source,
    queue: Mutex<Queue>,
    queued: Condvar,
    /// Bytes the stream's PHP ends accepted.
    accepted: AtomicU64,
    /// Bytes the relay delivered to the handle, or discarded when it failed.
    delivered: AtomicU64,
    progress: Mutex<()>,
    advanced: Condvar,
}

struct Queue {
    ends: VecDeque<Socket>,
    /// Set by a reset: the relay exits once the queue is empty.
    closing: bool,
    running: bool,
    thread: Option<JoinHandle<()>>,
}

impl Output {
    const fn new(source: Source) -> Self {
        Self {
            source,
            queue: Mutex::new(Queue {
                ends: VecDeque::new(),
                closing: false,
                running: false,
                thread: None,
            }),
            queued: Condvar::new(),
            accepted: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            progress: Mutex::new(()),
            advanced: Condvar::new(),
        }
    }

    /// Queues `end` behind every end already held, starting the relay thread
    /// when none runs.
    fn attach(&'static self, end: Socket) -> Result<(), String> {
        let mut queue = lock(&self.queue);

        queue.ends.push_back(end);
        queue.closing = false;

        if queue.running {
            self.queued.notify_one();

            return Ok(());
        }

        // A relay that is not running has returned from its loop; joining it
        // only waits for its thread to end.
        if let Some(exited) = queue.thread.take() {
            let _ = exited.join();
        }

        match thread::Builder::new()
            .name("ripht-std-relay".to_string())
            .spawn(move || self.relay())
        {
            Ok(thread) => {
                queue.running = true;
                queue.thread = Some(thread);

                Ok(())
            }
            Err(error) => {
                queue.ends.pop_back();

                Err(format!("relay_thread: {error}"))
            }
        }
    }

    /// The relay thread: drains each queued end to EOF, in order, into the
    /// handle, and returns once a reset left the queue empty.
    fn relay(&'static self) {
        let _panic = StopOnPanic(self);
        let stream = self.source.handle();
        let mut encoder = Utf16Encoder::default();
        let mut units = Vec::new();
        let mut buffer = vec![0_u8; CHUNK];

        while let Some(end) = self.next_end() {
            loop {
                let read = match (&end).read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };

                if let Some(stream) = stream {
                    stream.write(&buffer[..read], &mut encoder, &mut units);
                }
                self.delivered(read);
            }

            if let Some(stream) = stream {
                stream.finish(&mut encoder, &mut units);
            }
        }
    }

    fn next_end(&self) -> Option<Socket> {
        let mut queue = lock(&self.queue);

        loop {
            if let Some(end) = queue.ends.pop_front() {
                return Some(end);
            }
            if queue.closing {
                queue.running = false;

                return None;
            }

            queue = wait(&self.queued, queue);
        }
    }

    fn delivered(&self, bytes: usize) {
        self.delivered.fetch_add(bytes as u64, Ordering::AcqRel);

        let _progress = lock(&self.progress);
        self.advanced.notify_all();
    }

    /// Waits up to `bound` for every accepted byte to be delivered.
    fn barrier(&self, bound: Duration) -> bool {
        let target = self.accepted.load(Ordering::Acquire);
        let deadline = Instant::now() + bound;
        let mut progress = lock(&self.progress);

        while self.delivered.load(Ordering::Acquire) < target {
            let now = Instant::now();

            if now >= deadline {
                return false;
            }

            progress = self
                .advanced
                .wait_timeout(progress, deadline - now)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(guard, _)| guard);
        }

        true
    }

    /// Tells the relay to exit once its queue is drained, and waits until
    /// `deadline` for it to. Returns whether it exited.
    fn close(&self, deadline: Instant) -> bool {
        let thread = {
            let mut queue = lock(&self.queue);

            queue.closing = true;
            self.queued.notify_all();
            queue.thread.take()
        };
        let Some(thread) = thread else {
            return true;
        };

        while !thread.is_finished() {
            if Instant::now() >= deadline {
                let mut queue = lock(&self.queue);

                if queue.thread.is_none() {
                    queue.thread = Some(thread);
                }

                return false;
            }

            thread::sleep(Duration::from_millis(1));
        }

        let _ = thread.join();

        true
    }
}

/// Marks a relay stopped when its thread unwinds, so the next adoption starts a
/// new one instead of queueing behind a dead thread.
struct StopOnPanic(&'static Output);

impl Drop for StopOnPanic {
    fn drop(&mut self) {
        if thread::panicking() {
            lock(&self.0.queue).running = false;
        }
    }
}

/// The stdin relay.
struct Input {
    source: Source,
    state: Mutex<InputState>,
    attached: Condvar,
}

struct InputState {
    /// The relay end the reader writes into; `None` while no adoption holds one.
    sink: Option<Arc<Socket>>,
    /// Bumped whenever `sink` changes, so a failed write drops only the end it
    /// was written to.
    generation: u64,
    eof: bool,
    reading: bool,
}

impl Input {
    const fn new(source: Source) -> Self {
        Self {
            source,
            state: Mutex::new(InputState {
                sink: None,
                generation: 0,
                eof: false,
                reading: false,
            }),
            attached: Condvar::new(),
        }
    }

    /// Makes `end` the reader's sink, replacing any earlier one, and starts the
    /// reader on first use. After EOF the end is half-closed at once.
    fn attach(&'static self, end: Socket) -> Result<(), String> {
        let mut state = lock(&self.state);

        if state.eof {
            let _ = end.shutdown(Shutdown::Write);
        }

        state.sink = Some(Arc::new(end));
        state.generation += 1;
        self.attached.notify_all();

        if state.reading || state.eof {
            return Ok(());
        }

        // The reader is never joined: it may be blocked in a console or pipe
        // read when the process exits.
        thread::Builder::new()
            .name("ripht-std-reader".to_string())
            .spawn(move || self.read())
            .map_err(|error| format!("relay_thread: {error}"))?;
        state.reading = true;

        Ok(())
    }

    /// Drops the sink; the reader holds its next chunk until an adoption.
    fn detach(&self) {
        let mut state = lock(&self.state);

        state.sink = None;
        state.generation += 1;
    }

    /// The reader thread: every chunk goes to the current sink, then EOF is
    /// latched.
    fn read(&'static self) {
        if let Some(stream) = self.source.handle() {
            let mut decoder = Utf8Decoder::default();

            while let Some(chunk) = stream.read(&mut decoder) {
                self.deliver(&chunk);
            }
        }

        let mut state = lock(&self.state);

        state.eof = true;
        if let Some(sink) = &state.sink {
            let _ = sink.shutdown(Shutdown::Write);
        }
    }

    fn deliver(&self, chunk: &[u8]) {
        let mut rest = chunk;

        while !rest.is_empty() {
            let (sink, generation) = self.sink();

            match (&*sink).write(rest) {
                Ok(written) if written > 0 => rest = &rest[written..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                _ => self.drop_sink(generation),
            }
        }
    }

    /// The current sink, waiting for an adoption while there is none.
    fn sink(&self) -> (Arc<Socket>, u64) {
        let mut state = lock(&self.state);

        loop {
            if let Some(sink) = &state.sink {
                return (Arc::clone(sink), state.generation);
            }

            state = wait(&self.attached, state);
        }
    }

    fn drop_sink(&self, generation: u64) {
        let mut state = lock(&self.state);

        if state.generation == generation {
            state.sink = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::windows::io::{AsRawHandle, OwnedSocket};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use socket2::SockRef;

    use super::super::windows::send;
    use super::{
        CHUNK, Input, Output, Source, Utf8Decoder, Utf16Encoder, adopt_input, adopt_output,
    };

    fn output(target: &impl AsRawHandle) -> &'static Output {
        Box::leak(Box::new(Output::new(Source::Raw(
            target.as_raw_handle() as usize
        ))))
    }

    fn input(source: &impl AsRawHandle) -> &'static Input {
        Box::leak(Box::new(Input::new(Source::Raw(
            source.as_raw_handle() as usize
        ))))
    }

    /// Writes all of `bytes` through the PHP end the way `Io::writeAll` does:
    /// one capped `send` at a time, retrying on `WouldBlock`. Returns how many
    /// sends met `WouldBlock`.
    fn write_all(php_end: &OwnedSocket, bytes: &[u8]) -> usize {
        let mut rest = bytes;
        let mut parked = 0;

        while !rest.is_empty() {
            match send(php_end, rest, true) {
                Ok(written) => rest = &rest[written..],
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    parked += 1;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("send: {error}"),
            }
        }

        parked
    }

    fn read_to_end(php_end: &OwnedSocket) -> Vec<u8> {
        let socket = SockRef::from(php_end);
        let mut bytes = Vec::new();

        socket.set_nonblocking(false).expect("blocking");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        (&*socket).read_to_end(&mut bytes).expect("read to EOF");

        bytes
    }

    #[test]
    fn the_relay_delivers_bytes_unchanged_to_a_pipe() {
        let (mut reader, writer) = std::io::pipe().expect("pipe");
        let relay = output(&writer);
        let php_end = adopt_output(relay).expect("adopt");
        let bytes = b"a\x00b\r\nc\xff\xfe\x80d\n";

        write_all(&php_end, bytes);
        drop(php_end);
        assert!(relay.close(Instant::now() + Duration::from_secs(5)));
        drop(writer);

        let mut delivered = Vec::new();
        reader.read_to_end(&mut delivered).expect("read");

        assert_eq!(delivered, bytes);
    }

    #[test]
    fn one_send_writes_at_most_one_chunk() {
        let (reader, writer) = std::io::pipe().expect("pipe");
        let relay = output(&writer);
        let php_end = adopt_output(relay).expect("adopt");

        let written = send(&php_end, &vec![7_u8; 4 * CHUNK], true).expect("send");

        assert!(written <= CHUNK, "{written} bytes in one send");
        drop(php_end);
        drop(reader);
        assert!(relay.close(Instant::now() + Duration::from_secs(5)));
    }

    /// With the pipe unread, a 256 KiB write must park at least once, and then
    /// arrives whole once the pipe is drained.
    #[test]
    fn a_large_write_parks_while_the_pipe_is_full() {
        let (mut reader, writer) = std::io::pipe().expect("pipe");
        let relay = output(&writer);
        let php_end = adopt_output(relay).expect("adopt");
        let payload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let (started, drain) = mpsc::channel::<()>();

        let drained = thread::spawn(move || {
            drain.recv().expect("start draining");

            let mut delivered = vec![0_u8; 256 * 1024];
            reader.read_exact(&mut delivered).expect("read");

            delivered
        });

        let mut rest = payload.as_slice();
        let mut parked = 0;

        while !rest.is_empty() {
            match send(&php_end, rest, true) {
                Ok(written) => rest = &rest[written..],
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if parked == 0 {
                        started.send(()).expect("drain");
                    }
                    parked += 1;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("send: {error}"),
            }
        }
        if parked == 0 {
            started.send(()).expect("drain");
        }

        assert!(parked > 0, "a 256 KiB write never met WouldBlock");
        assert_eq!(drained.join().expect("drain thread"), payload);
        drop(php_end);
        assert!(relay.close(Instant::now() + Duration::from_secs(5)));
    }

    /// Bytes a relay accepted reach the pipe before a direct write made after
    /// the barrier.
    #[test]
    fn the_barrier_orders_relay_bytes_before_a_direct_write() {
        let (mut reader, mut writer) = std::io::pipe().expect("pipe");
        let relay = output(&writer);
        let php_end = adopt_output(relay).expect("adopt");
        let relayed = vec![b'r'; 3 * CHUNK];

        let drained = thread::spawn(move || {
            let mut delivered = vec![0_u8; 3 * CHUNK + 6];
            reader.read_exact(&mut delivered).expect("read");

            delivered
        });

        write_all(&php_end, &relayed);
        assert!(relay.barrier(Duration::from_secs(2)));
        writer.write_all(b"direct").expect("direct write");

        let delivered = drained.join().expect("drain thread");

        assert_eq!(&delivered[..3 * CHUNK], relayed.as_slice());
        assert_eq!(&delivered[3 * CHUNK..], b"direct");
        drop(php_end);
        assert!(relay.close(Instant::now() + Duration::from_secs(5)));
    }

    /// A reset delivers what every queued end still holds, in order, then the
    /// relay exits within the bound.
    #[test]
    fn close_drains_every_end_then_joins_within_its_bound() {
        let (mut reader, writer) = std::io::pipe().expect("pipe");
        let relay = output(&writer);
        let first = adopt_output(relay).expect("first");
        let second = adopt_output(relay).expect("second");

        write_all(&first, b"first;");
        write_all(&second, b"second;");
        drop(second);
        drop(first);

        let started = Instant::now();

        assert!(relay.close(started + Duration::from_secs(2)));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(
            relay.barrier(Duration::ZERO),
            "every accepted byte delivered"
        );
        drop(writer);

        let mut delivered = Vec::new();
        reader.read_to_end(&mut delivered).expect("read");

        assert_eq!(delivered, b"first;second;");
    }

    /// A UTF-8 sequence split across chunks is encoded once, and invalid bytes
    /// each become one U+FFFD.
    #[test]
    fn a_split_sequence_is_encoded_once() {
        let mut encoder = Utf16Encoder::default();
        let mut units = Vec::new();

        encoder.encode(b"a\xe2\x82", &mut units);
        encoder.encode(b"\xacb\xf0\x9f", &mut units);
        encoder.encode(b"\x98\x80\xff", &mut units);
        encoder.encode(b"\xe2", &mut units);
        encoder.finish(&mut units);

        assert_eq!(
            String::from_utf16(&units).expect("valid UTF-16"),
            "a\u{20ac}b\u{1f600}\u{fffd}\u{fffd}",
        );
    }

    #[test]
    fn a_split_surrogate_pair_is_decoded_once() {
        let mut decoder = Utf8Decoder::default();
        let smile: Vec<u16> = "\u{1f600}".encode_utf16().collect();
        let mut bytes = decoder.decode(&[u16::from(b'a'), smile[0]]);

        bytes.extend(decoder.decode(&[smile[1], 0xdc00, u16::from(b'z')]));

        assert_eq!(
            String::from_utf8(bytes).expect("UTF-8"),
            "a\u{1f600}\u{fffd}z"
        );
    }

    /// stdin is read to EOF through the first adoption, and a later adoption
    /// reads EOF at once.
    #[test]
    fn stdin_eof_is_latched() {
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let stdin = input(&reader);

        writer.write_all(b"in\x00put\r\n").expect("write");
        drop(writer);

        let first = adopt_input(stdin).expect("first");

        assert_eq!(read_to_end(&first), b"in\x00put\r\n");

        let started = Instant::now();
        let second = adopt_input(stdin).expect("second");

        assert_eq!(read_to_end(&second), b"");
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(reader);
    }
}
