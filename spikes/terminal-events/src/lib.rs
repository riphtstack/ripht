use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::Duration;

use rustix::io::dup;
use rustix::process::{Pid, getpgrp};
use rustix::termios::{
    OptionalActions, SpecialCodeIndex, Termios, isatty, tcgetattr, tcgetpgrp, tcgetwinsize,
    tcsetattr,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalEvent {
    Key(Vec<u8>),
    Resize(TerminalSize),
    Signal(TerminalSignal),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalSignal {
    Interrupt,
    Terminate,
    Hangup,
    Suspend,
    Continue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSize {
    pub rows: u16,
    pub columns: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorCapability {
    None,
    Ansi16,
    Ansi256,
    TrueColor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalFacts {
    pub is_terminal: bool,
    pub size: Option<TerminalSize>,
    pub color: ColorCapability,
    pub foreground_process_group: Option<i32>,
    pub owns_foreground: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishOutcome {
    Published,
    Full,
    Closed,
}

pub struct EventSender {
    sender: SyncSender<TerminalEvent>,
}

pub struct EventReceiver {
    receiver: Receiver<TerminalEvent>,
}

pub fn event_feed(capacity: usize) -> io::Result<(EventSender, EventReceiver)> {
    if capacity == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "terminal event capacity must be positive",
        ));
    }

    let (sender, receiver) = mpsc::sync_channel(capacity);

    Ok((EventSender { sender }, EventReceiver { receiver }))
}

impl EventSender {
    pub fn publish(&self, event: TerminalEvent) -> PublishOutcome {
        match self.sender.try_send(event) {
            Ok(()) => PublishOutcome::Published,
            Err(TrySendError::Full(_)) => PublishOutcome::Full,
            Err(TrySendError::Disconnected(_)) => PublishOutcome::Closed,
        }
    }
}

impl EventReceiver {
    pub fn receive_timeout(&self, timeout: Duration) -> io::Result<TerminalEvent> {
        self.receiver
            .recv_timeout(timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => {
                    io::Error::new(io::ErrorKind::TimedOut, "terminal event deadline elapsed")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "terminal event feed closed")
                }
            })
    }
}

pub fn inspect_terminal<Fd: AsFd>(
    fd: Fd,
    term: Option<&OsStr>,
    colorterm: Option<&OsStr>,
    no_color: bool,
) -> TerminalFacts {
    let is_terminal = isatty(&fd);

    if !is_terminal {
        return TerminalFacts {
            is_terminal,
            size: None,
            color: ColorCapability::None,
            foreground_process_group: None,
            owns_foreground: false,
        };
    }

    let size = tcgetwinsize(&fd).ok().map(|size| TerminalSize {
        rows: size.ws_row,
        columns: size.ws_col,
    });
    let foreground_process_group = tcgetpgrp(&fd).ok().map(Pid::as_raw_nonzero);
    let owns_foreground = foreground_process_group
        .is_some_and(|foreground| foreground.get() == getpgrp().as_raw_nonzero().get());

    TerminalFacts {
        is_terminal,
        size,
        color: measure_color(term, colorterm, no_color),
        foreground_process_group: foreground_process_group.map(|pid| pid.get()),
        owns_foreground,
    }
}

pub fn measure_color(
    term: Option<&OsStr>,
    colorterm: Option<&OsStr>,
    no_color: bool,
) -> ColorCapability {
    if no_color || term.is_none_or(|value| value == OsStr::new("dumb")) {
        return ColorCapability::None;
    }

    let colorterm = colorterm.and_then(OsStr::to_str).unwrap_or_default();

    if colorterm.eq_ignore_ascii_case("truecolor") || colorterm.eq_ignore_ascii_case("24bit") {
        return ColorCapability::TrueColor;
    }

    let term = term.and_then(OsStr::to_str).unwrap_or_default();

    if term.contains("256color") {
        ColorCapability::Ansi256
    } else {
        ColorCapability::Ansi16
    }
}

pub struct RawMode {
    fd: OwnedFd,
    original: Termios,
    raw: Termios,
    active: bool,
}

impl RawMode {
    pub fn enable<Fd: AsFd>(fd: Fd) -> io::Result<Self> {
        let fd = dup(fd)?;
        let original = tcgetattr(&fd)?;
        let mut raw = original.clone();

        raw.make_raw();
        raw.special_codes[SpecialCodeIndex::VMIN] = 0;
        raw.special_codes[SpecialCodeIndex::VTIME] = 1;
        tcsetattr(&fd, OptionalActions::Now, &raw)?;

        Ok(Self {
            fd,
            original,
            raw,
            active: true,
        })
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if self.active {
            tcsetattr(&self.fd, OptionalActions::Now, &self.original)?;
            self.active = false;
        }

        Ok(())
    }

    pub fn reenter(&mut self) -> io::Result<()> {
        if !self.active {
            tcsetattr(&self.fd, OptionalActions::Now, &self.raw)?;
            self.active = true;
        }

        Ok(())
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn bounded_feed_reports_backpressure_and_closure() {
        let (sender, receiver) = event_feed(1).expect("positive capacity should be accepted");
        let event = TerminalEvent::Signal(TerminalSignal::Interrupt);

        assert_eq!(sender.publish(event.clone()), PublishOutcome::Published);
        assert_eq!(sender.publish(event.clone()), PublishOutcome::Full);
        assert_eq!(
            receiver
                .receive_timeout(Duration::ZERO)
                .expect("published event should be available"),
            event
        );

        drop(receiver);

        assert_eq!(
            sender.publish(TerminalEvent::Signal(TerminalSignal::Terminate)),
            PublishOutcome::Closed
        );
    }

    #[test]
    fn zero_capacity_is_rejected() {
        assert_eq!(
            event_feed(0).err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
    }

    #[test]
    fn color_measurement_is_explicit() {
        assert_eq!(
            measure_color(Some(OsStr::new("xterm-256color")), None, false),
            ColorCapability::Ansi256
        );
        assert_eq!(
            measure_color(
                Some(OsStr::new("xterm")),
                Some(OsStr::new("truecolor")),
                false
            ),
            ColorCapability::TrueColor
        );
        assert_eq!(
            measure_color(Some(OsStr::new("xterm")), None, true),
            ColorCapability::None
        );
        assert_eq!(
            measure_color(Some(OsStr::new("dumb")), None, false),
            ColorCapability::None
        );
    }
}
