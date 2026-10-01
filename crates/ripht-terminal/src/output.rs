//! Terminal output that survives a non-blocking descriptor.
//!
//! Standard output's open file description is shared with everything else in the process that holds
//! fd 1, and any of them can set `O_NONBLOCK` on it — an embedded PHP script adopting its standard
//! stream does exactly that. A plain `write_all` then fails with `WouldBlock` part-way through a
//! sequence whenever the terminal is slow to drain, which corrupts the screen or, for a restoring
//! sequence, strands the terminal. Everything written here resumes from the byte it reached and waits
//! for the descriptor to become writable, within a fixed bound, instead.
//!
//! A Windows console handle has no non-blocking mode, so there a write is one plain `write_all` on
//! standard output, flushed.

use std::io::{self, Stdout, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd};
#[cfg(unix)]
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, MoveToPreviousLine, Show};
use crossterm::terminal::{Clear, ClearType};
#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, Timespec, poll};

/// How long one write may wait on a terminal that is not draining before it fails.
#[cfg(unix)]
pub const DRAIN_BOUND: Duration = Duration::from_secs(1);

/// Standard output, written unbuffered and resiliently.
///
/// On Unix bytes go straight to fd 1 through [`write_fully`]; nothing is held in `std`'s line buffer,
/// where a `WouldBlock` would lose track of how much had been written.
pub struct TerminalOutput {
    stdout: Stdout,
}

impl Default for TerminalOutput {
    fn default() -> Self {
        Self {
            stdout: io::stdout(),
        }
    }
}

impl TerminalOutput {
    /// Writes every byte of `bytes`, waiting out a full terminal for up to [`DRAIN_BOUND`].
    ///
    /// # Errors
    ///
    /// Returns the write error, or `TimedOut` when the terminal did not drain within the bound.
    #[cfg(unix)]
    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        write_fully(&mut RawFd1(&self.stdout), bytes, DRAIN_BOUND)
    }

    /// Writes every byte of `bytes` to standard output and flushes it.
    ///
    /// # Errors
    ///
    /// Returns the write or flush error.
    #[cfg(windows)]
    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut stdout = self.stdout.lock();
        stdout.write_all(bytes)?;
        stdout.flush()
    }

    /// Hides the cursor.
    ///
    /// # Errors
    ///
    /// See [`Self::write_all`].
    pub fn hide_cursor(&mut self) -> io::Result<()> {
        self.queued(|bytes| crossterm::queue!(bytes, Hide))
    }

    /// Shows the cursor.
    ///
    /// # Errors
    ///
    /// See [`Self::write_all`].
    pub fn show_cursor(&mut self) -> io::Result<()> {
        self.queued(|bytes| crossterm::queue!(bytes, Show))
    }

    /// Clears the whole screen and moves the cursor home.
    ///
    /// # Errors
    ///
    /// See [`Self::write_all`].
    pub fn clear_screen(&mut self) -> io::Result<()> {
        self.queued(|bytes| {
            crossterm::queue!(
                bytes,
                Clear(ClearType::All),
                crossterm::cursor::MoveTo(0, 0)
            )
        })
    }

    /// Moves up `rewind` lines, clears everything below the cursor, and writes `text` — one resilient
    /// write, so a slow terminal can never show half a repaint's control sequences.
    ///
    /// # Errors
    ///
    /// See [`Self::write_all`].
    pub fn repaint(&mut self, rewind: usize, text: &str) -> io::Result<()> {
        self.queued(|bytes| {
            if rewind > 0 {
                let lines = u16::try_from(rewind).unwrap_or(u16::MAX);
                crossterm::queue!(bytes, MoveToPreviousLine(lines))?;
            }
            crossterm::queue!(bytes, Clear(ClearType::FromCursorDown))?;
            bytes.write_all(text.as_bytes())
        })
    }

    fn queued(&mut self, build: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> io::Result<()> {
        let mut bytes = Vec::new();
        build(&mut bytes)?;

        self.write_all(&bytes)
    }
}

/// fd 1 as an unbuffered writer: `write` is one `write(2)` on the descriptor `std::io::Stdout` wraps.
#[cfg(unix)]
struct RawFd1<'a>(&'a Stdout);

#[cfg(unix)]
impl Write for RawFd1<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        rustix::io::write(self.0.as_fd(), bytes).map_err(io::Error::from)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
impl AsFd for RawFd1<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Writes all of `bytes`, resuming from the byte a short or refused write reached. `WouldBlock` waits
/// for the descriptor to become writable; once `bound` has passed without the bytes going out, the
/// write fails with `TimedOut`.
#[cfg(unix)]
pub(crate) fn write_fully<W: Write + AsFd>(
    writer: &mut W,
    bytes: &[u8],
    bound: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + bound;
    let mut offset = 0;

    while offset < bytes.len() {
        match writer.write(&bytes[offset..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => offset += written,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the terminal did not drain within the bound",
                    ));
                }
                wait_writable(writer.as_fd(), remaining)?;
            }
            Err(error) => return Err(error),
        }
    }

    Ok(())
}

#[cfg(unix)]
fn wait_writable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<()> {
    let timeout =
        Timespec::try_from(timeout).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut fds = [PollFd::new(&fd, PollFlags::OUT)];

    match poll(&mut fds, Some(&timeout)) {
        Ok(_) => Ok(()),
        Err(rustix::io::Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    /// A non-blocking socket whose buffer is already full, and a reader that starts draining it
    /// slowly after a delay.
    fn full_nonblocking_pair() -> (UnixStream, UnixStream) {
        let (writer, reader) = UnixStream::pair().expect("socketpair");
        writer.set_nonblocking(true).expect("non-blocking");

        let filler = [0_u8; 4096];
        let mut sink = &writer;
        while sink.write(&filler).is_ok() {}

        (writer, reader)
    }

    #[test]
    fn a_nonblocking_fd1_under_backpressure_still_gets_every_byte() {
        let (mut writer, mut reader) = full_nonblocking_pair();
        let payload: Vec<u8> = (0..200_000_u32).map(|index| (index % 251) as u8).collect();
        let expected = payload.clone();

        let (done, received) = mpsc::channel();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let mut everything = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => everything.extend_from_slice(&chunk[..read]),
                }
                thread::sleep(Duration::from_micros(50));
            }
            let _ = done.send(everything);
        });

        write_fully(&mut writer, &payload, Duration::from_secs(10))
            .expect("every byte goes out despite WouldBlock");
        drop(writer);

        let everything = received
            .recv_timeout(Duration::from_secs(20))
            .expect("the reader finishes");
        let tail = &everything[everything.len() - expected.len()..];
        assert_eq!(tail, expected.as_slice(), "byte-exact, no gaps, no repeats");
    }

    #[test]
    fn an_fd1_that_never_drains_fails_within_the_bound() {
        let (mut writer, reader) = full_nonblocking_pair();
        let started = Instant::now();

        // The write runs on its own thread so a writer that never gives up fails this test on the
        // watchdog instead of hanging the suite.
        let (done, outcome) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(write_fully(
                &mut writer,
                b"\x1b[?1049l",
                Duration::from_millis(200),
            ));
        });
        let result = outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("the write gave up within the bound");
        drop(reader);

        let error = result.expect_err("a terminal that never drains fails the write");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2), "bounded");
    }
}
