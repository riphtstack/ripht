//! The log of `ripht serve` on stderr. One thread writes the lines, so nothing
//! that logs waits for whatever reads them.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// How many bytes wait while stderr accepts nothing.
const QUEUE_LIMIT: usize = 4 * 1024 * 1024;

/// How long the end of the command waits for the last lines.
const LAST_LINES: Duration = Duration::from_secs(1);

/// The running log. Dropping it waits up to [`LAST_LINES`] until the queued
/// lines are written.
pub(super) struct StderrLog(Arc<LineQueue>);

impl StderrLog {
    pub(super) fn start() -> io::Result<Self> {
        let queue = Arc::new(LineQueue::default());
        let lines = Arc::clone(&queue);

        thread::Builder::new()
            .name("ripht-log".to_owned())
            .spawn(move || lines.write_to_stderr())?;

        Ok(Self(queue))
    }

    /// Where the subscriber writes its lines.
    pub(super) fn lines(&self) -> Arc<LineQueue> {
        Arc::clone(&self.0)
    }
}

impl Drop for StderrLog {
    fn drop(&mut self) {
        let _ = self
            .0
            .changed
            .wait_timeout_while(self.0.state(), LAST_LINES, |state| state.bytes > 0);
    }
}

/// The lines on their way to stderr.
#[derive(Default)]
pub(super) struct LineQueue {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    lines: VecDeque<Vec<u8>>,
    /// The size of `lines` and of the line being written.
    bytes: usize,
    /// Lines dropped since the queue was full.
    lost: u64,
}

impl LineQueue {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_to_stderr(&self) {
        let mut lost = 0;

        loop {
            let line = self.next();
            let written = io::stderr().write_all(&line).is_ok();

            lost += u64::from(!written) + self.take_lost();
            if written && lost > 0 {
                let noun = if lost == 1 { "line" } else { "lines" };
                tracing::warn!(
                    target: "ripht::server",
                    event = "server.log_lines_lost",
                    lines = lost,
                    "ripht lost {lost} log {noun} that stderr did not accept"
                );
                lost = 0;
            }
            self.finish(line.len());
        }
    }

    fn next(&self) -> Vec<u8> {
        let mut state = self
            .changed
            .wait_while(self.state(), |state| state.lines.is_empty())
            .unwrap_or_else(PoisonError::into_inner);

        state.lines.pop_front().unwrap_or_default()
    }

    /// How many lines were dropped behind the last one, once no other waits.
    fn take_lost(&self) -> u64 {
        let mut state = self.state();

        if state.lines.is_empty() {
            std::mem::take(&mut state.lost)
        } else {
            0
        }
    }

    fn finish(&self, bytes: usize) {
        let mut state = self.state();

        state.bytes -= bytes;
        if state.bytes == 0 {
            self.changed.notify_all();
        }
    }
}

impl Write for &LineQueue {
    /// Takes one log line and never waits for stderr. Once a line is dropped,
    /// so are the ones after it until the queue is written, which keeps the
    /// count in the place of the missing lines.
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let mut state = self.state();
        let full = !state.lines.is_empty() && state.bytes + line.len() > QUEUE_LIMIT;

        if full || state.lost > 0 {
            state.lost += 1;
        } else {
            state.bytes += line.len();
            state.lines.push_back(line.to_vec());
            self.changed.notify_all();
        }

        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
