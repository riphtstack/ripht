#![warn(missing_docs)]

//! Backend-neutral terminal facts, events, and restoration.
//!
//! Terminal state is measured per descriptor. Rendering, prompts, themes,
//! glyphs, and unattended-operation policy belong to the calling product.

use std::ffi::OsStr;
use std::fmt;
use std::io::{self, IsTerminal};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::Duration;

#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(windows)]
use std::os::windows::io::AsHandle;

#[cfg(unix)]
use rustix::process::{Pid, getpgrp};
#[cfg(unix)]
use rustix::termios::tcgetpgrp;

static RAW_MODE_OWNED: AtomicBool = AtomicBool::new(false);

/// One input, resize, or process-control event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalEvent {
    /// A normalized keyboard event.
    Key(TerminalKeyEvent),
    /// A normalized mouse event.
    Mouse(TerminalMouseEvent),
    /// The terminal gained input focus.
    FocusGained,
    /// The terminal lost input focus.
    FocusLost,
    /// Text delivered as one bracketed paste.
    Paste(String),
    /// The terminal window changed size.
    Resize(TerminalSize),
    /// A process-control signal was observed.
    Signal(TerminalSignal),
}

/// One normalized keyboard event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalKeyEvent {
    /// The key that changed state.
    pub code: TerminalKeyCode,
    /// Modifier keys active for this event.
    pub modifiers: TerminalKeyModifiers,
    /// Whether the key was pressed, repeated, or released.
    pub kind: TerminalKeyEventKind,
    /// Additional keypad and lock-key state.
    pub state: TerminalKeyEventState,
}

/// A normalized keyboard key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalKeyCode {
    /// One Unicode character.
    Character(char),
    /// One function key, such as F1.
    Function(u8),
    /// A named editing or navigation key.
    Named(TerminalNamedKey),
    /// A media-control key.
    Media(TerminalMediaKey),
    /// A physical modifier key.
    Modifier(TerminalModifierKey),
}

/// Named editing, navigation, and lock keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalNamedKey {
    /// Backspace.
    Backspace,
    /// Enter or Return.
    Enter,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Tab.
    Tab,
    /// Shift-Tab.
    BackTab,
    /// Delete.
    Delete,
    /// Insert.
    Insert,
    /// Null input.
    Null,
    /// Escape.
    Escape,
    /// Caps Lock.
    CapsLock,
    /// Scroll Lock.
    ScrollLock,
    /// Num Lock.
    NumLock,
    /// Print Screen.
    PrintScreen,
    /// Pause.
    Pause,
    /// Menu.
    Menu,
    /// Keypad Begin.
    KeypadBegin,
}

/// Media-control keys exposed by terminal backends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalMediaKey {
    /// Play.
    Play,
    /// Pause.
    Pause,
    /// Toggle play and pause.
    PlayPause,
    /// Reverse playback.
    Reverse,
    /// Stop.
    Stop,
    /// Fast-forward.
    FastForward,
    /// Rewind.
    Rewind,
    /// Next track.
    TrackNext,
    /// Previous track.
    TrackPrevious,
    /// Record.
    Record,
    /// Lower volume.
    LowerVolume,
    /// Raise volume.
    RaiseVolume,
    /// Mute volume.
    MuteVolume,
}

/// Physical modifier keys exposed by enhanced keyboard protocols.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalModifierKey {
    /// Left Shift.
    LeftShift,
    /// Left Control.
    LeftControl,
    /// Left Alt or Option.
    LeftAlt,
    /// Left Super, Command, or Windows key.
    LeftSuper,
    /// Left Hyper.
    LeftHyper,
    /// Left Meta.
    LeftMeta,
    /// Right Shift.
    RightShift,
    /// Right Control.
    RightControl,
    /// Right Alt or Option.
    RightAlt,
    /// Right Super, Command, or Windows key.
    RightSuper,
    /// Right Hyper.
    RightHyper,
    /// Right Meta.
    RightMeta,
    /// ISO level-three Shift.
    IsoLevel3Shift,
    /// ISO level-five Shift.
    IsoLevel5Shift,
}

/// Active modifiers for one key or mouse event.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TerminalKeyModifiers {
    /// Shift is active.
    pub shift: bool,
    /// Control is active.
    pub control: bool,
    /// Alt or Option is active.
    pub alt: bool,
    /// Super, Command, or Windows is active.
    pub super_key: bool,
    /// Hyper is active.
    pub hyper: bool,
    /// Meta is active.
    pub meta: bool,
}

/// The transition represented by a keyboard event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalKeyEventKind {
    /// Initial key press.
    Press,
    /// Repeated key press.
    Repeat,
    /// Key release.
    Release,
}

/// Additional state reported with a keyboard event.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TerminalKeyEventState {
    /// The key originated on the keypad.
    pub keypad: bool,
    /// Caps Lock was active.
    pub caps_lock: bool,
    /// Num Lock was active.
    pub num_lock: bool,
}

/// One normalized mouse event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalMouseEvent {
    /// Mouse action.
    pub kind: TerminalMouseEventKind,
    /// Zero-based column.
    pub column: u16,
    /// Zero-based row.
    pub row: u16,
    /// Modifier keys active for this event.
    pub modifiers: TerminalKeyModifiers,
}

/// A normalized mouse action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalMouseEventKind {
    /// A button was pressed.
    Down(TerminalMouseButton),
    /// A button was released.
    Up(TerminalMouseButton),
    /// The pointer moved while a button was pressed.
    Drag(TerminalMouseButton),
    /// The pointer moved without a button press.
    Moved,
    /// The wheel moved down.
    ScrollDown,
    /// The wheel moved up.
    ScrollUp,
    /// The wheel moved left.
    ScrollLeft,
    /// The wheel moved right.
    ScrollRight,
}

/// A normalized mouse button.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalMouseButton {
    /// Left button.
    Left,
    /// Right button.
    Right,
    /// Middle button.
    Middle,
}

/// A process-control signal relevant to terminal restoration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalSignal {
    /// Interactive interruption.
    Interrupt,
    /// Requested termination.
    Terminate,
    /// Terminal disconnection.
    Hangup,
    /// Job-control suspension.
    Suspend,
    /// Job-control continuation.
    Continue,
}

/// Terminal window dimensions in character cells.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSize {
    /// Visible rows.
    pub rows: u16,
    /// Visible columns.
    pub columns: u16,
}

/// Color depth advertised by the terminal environment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorCapability {
    /// Color is disabled or the destination is not a terminal.
    None,
    /// ANSI 16-color output.
    Ansi16,
    /// ANSI 256-color output.
    Ansi256,
    /// 24-bit color output.
    TrueColor,
}

/// Facts measured for one descriptor at one point in time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalFacts {
    /// Whether the descriptor refers to a terminal.
    pub is_terminal: bool,
    /// Current terminal dimensions, when available.
    pub size: Option<TerminalSize>,
    /// Advertised color depth.
    pub color: ColorCapability,
    /// Foreground process-group identifier, when available.
    pub foreground_process_group: Option<i32>,
    /// Whether the current process group owns the terminal foreground.
    pub owns_foreground: bool,
}

/// Result of a nonblocking event publication attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishOutcome {
    /// The event entered the bounded feed.
    Published,
    /// The bounded feed had no remaining capacity.
    Full,
    /// The receiver has been dropped.
    Closed,
}

/// Error returned when constructing an event feed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventFeedError {
    /// A bounded feed requires at least one slot.
    ZeroCapacity,
}

impl fmt::Display for EventFeedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroCapacity => formatter.write_str("terminal event capacity must be positive"),
        }
    }
}

impl std::error::Error for EventFeedError {}

/// Error returned while waiting for an event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiveError {
    /// The requested deadline elapsed.
    Timeout,
    /// Every sender has been dropped.
    Closed,
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => formatter.write_str("terminal event deadline elapsed"),
            Self::Closed => formatter.write_str("terminal event feed closed"),
        }
    }
}

impl std::error::Error for ReceiveError {}

/// Producer side of a bounded terminal event feed.
#[derive(Clone)]
pub struct EventSender {
    sender: SyncSender<TerminalEvent>,
}

/// Consumer side of a bounded terminal event feed.
pub struct EventReceiver {
    receiver: Receiver<TerminalEvent>,
}

/// Creates a bounded terminal event feed.
///
/// # Errors
///
/// Returns [`EventFeedError::ZeroCapacity`] when `capacity` is zero.
pub fn event_feed(capacity: usize) -> Result<(EventSender, EventReceiver), EventFeedError> {
    if capacity == 0 {
        return Err(EventFeedError::ZeroCapacity);
    }

    let (sender, receiver) = mpsc::sync_channel(capacity);

    Ok((EventSender { sender }, EventReceiver { receiver }))
}

impl EventSender {
    /// Publishes without blocking the caller.
    pub fn publish(&self, event: TerminalEvent) -> PublishOutcome {
        match self.sender.try_send(event) {
            Ok(()) => PublishOutcome::Published,
            Err(TrySendError::Full(_)) => PublishOutcome::Full,
            Err(TrySendError::Disconnected(_)) => PublishOutcome::Closed,
        }
    }
}

impl EventReceiver {
    /// Waits for one event until `timeout` elapses.
    pub fn receive_timeout(&self, timeout: Duration) -> Result<TerminalEvent, ReceiveError> {
        self.receiver
            .recv_timeout(timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => ReceiveError::Timeout,
                mpsc::RecvTimeoutError::Disconnected => ReceiveError::Closed,
            })
    }
}

/// Waits up to `timeout` for one normalized terminal event.
///
/// Crossterm requires every call to this function to occur on the same thread.
/// Do not combine it with Crossterm's event stream.
///
/// # Errors
///
/// Returns the backend I/O error when polling or reading fails.
pub fn read_event(timeout: Duration) -> io::Result<Option<TerminalEvent>> {
    if !crossterm::event::poll(timeout)? {
        return Ok(None);
    }

    crossterm::event::read().map(|event| Some(normalize_event(event)))
}

fn normalize_event(event: crossterm::event::Event) -> TerminalEvent {
    use crossterm::event::Event;

    match event {
        Event::FocusGained => TerminalEvent::FocusGained,
        Event::FocusLost => TerminalEvent::FocusLost,
        Event::Key(event) => TerminalEvent::Key(normalize_key_event(event)),
        Event::Mouse(event) => TerminalEvent::Mouse(normalize_mouse_event(event)),
        Event::Paste(text) => TerminalEvent::Paste(text),
        Event::Resize(columns, rows) => TerminalEvent::Resize(TerminalSize { rows, columns }),
    }
}

fn normalize_key_event(event: crossterm::event::KeyEvent) -> TerminalKeyEvent {
    TerminalKeyEvent {
        code: normalize_key_code(event.code),
        modifiers: normalize_modifiers(event.modifiers),
        kind: normalize_key_kind(event.kind),
        state: normalize_key_state(event.state),
    }
}

fn normalize_key_code(code: crossterm::event::KeyCode) -> TerminalKeyCode {
    use crossterm::event::KeyCode;

    match code {
        KeyCode::F(number) => TerminalKeyCode::Function(number),
        KeyCode::Char(character) => TerminalKeyCode::Character(character),
        KeyCode::Media(key) => TerminalKeyCode::Media(normalize_media_key(key)),
        KeyCode::Modifier(key) => TerminalKeyCode::Modifier(normalize_modifier_key(key)),
        KeyCode::Backspace => TerminalKeyCode::Named(TerminalNamedKey::Backspace),
        KeyCode::Enter => TerminalKeyCode::Named(TerminalNamedKey::Enter),
        KeyCode::Left => TerminalKeyCode::Named(TerminalNamedKey::Left),
        KeyCode::Right => TerminalKeyCode::Named(TerminalNamedKey::Right),
        KeyCode::Up => TerminalKeyCode::Named(TerminalNamedKey::Up),
        KeyCode::Down => TerminalKeyCode::Named(TerminalNamedKey::Down),
        KeyCode::Home => TerminalKeyCode::Named(TerminalNamedKey::Home),
        KeyCode::End => TerminalKeyCode::Named(TerminalNamedKey::End),
        KeyCode::PageUp => TerminalKeyCode::Named(TerminalNamedKey::PageUp),
        KeyCode::PageDown => TerminalKeyCode::Named(TerminalNamedKey::PageDown),
        KeyCode::Tab => TerminalKeyCode::Named(TerminalNamedKey::Tab),
        KeyCode::BackTab => TerminalKeyCode::Named(TerminalNamedKey::BackTab),
        KeyCode::Delete => TerminalKeyCode::Named(TerminalNamedKey::Delete),
        KeyCode::Insert => TerminalKeyCode::Named(TerminalNamedKey::Insert),
        KeyCode::Null => TerminalKeyCode::Named(TerminalNamedKey::Null),
        KeyCode::Esc => TerminalKeyCode::Named(TerminalNamedKey::Escape),
        KeyCode::CapsLock => TerminalKeyCode::Named(TerminalNamedKey::CapsLock),
        KeyCode::ScrollLock => TerminalKeyCode::Named(TerminalNamedKey::ScrollLock),
        KeyCode::NumLock => TerminalKeyCode::Named(TerminalNamedKey::NumLock),
        KeyCode::PrintScreen => TerminalKeyCode::Named(TerminalNamedKey::PrintScreen),
        KeyCode::Pause => TerminalKeyCode::Named(TerminalNamedKey::Pause),
        KeyCode::Menu => TerminalKeyCode::Named(TerminalNamedKey::Menu),
        KeyCode::KeypadBegin => TerminalKeyCode::Named(TerminalNamedKey::KeypadBegin),
    }
}

fn normalize_media_key(key: crossterm::event::MediaKeyCode) -> TerminalMediaKey {
    use crossterm::event::MediaKeyCode;

    match key {
        MediaKeyCode::Play => TerminalMediaKey::Play,
        MediaKeyCode::Pause => TerminalMediaKey::Pause,
        MediaKeyCode::PlayPause => TerminalMediaKey::PlayPause,
        MediaKeyCode::Reverse => TerminalMediaKey::Reverse,
        MediaKeyCode::Stop => TerminalMediaKey::Stop,
        MediaKeyCode::FastForward => TerminalMediaKey::FastForward,
        MediaKeyCode::Rewind => TerminalMediaKey::Rewind,
        MediaKeyCode::TrackNext => TerminalMediaKey::TrackNext,
        MediaKeyCode::TrackPrevious => TerminalMediaKey::TrackPrevious,
        MediaKeyCode::Record => TerminalMediaKey::Record,
        MediaKeyCode::LowerVolume => TerminalMediaKey::LowerVolume,
        MediaKeyCode::RaiseVolume => TerminalMediaKey::RaiseVolume,
        MediaKeyCode::MuteVolume => TerminalMediaKey::MuteVolume,
    }
}

fn normalize_modifier_key(key: crossterm::event::ModifierKeyCode) -> TerminalModifierKey {
    use crossterm::event::ModifierKeyCode;

    match key {
        ModifierKeyCode::LeftShift => TerminalModifierKey::LeftShift,
        ModifierKeyCode::LeftControl => TerminalModifierKey::LeftControl,
        ModifierKeyCode::LeftAlt => TerminalModifierKey::LeftAlt,
        ModifierKeyCode::LeftSuper => TerminalModifierKey::LeftSuper,
        ModifierKeyCode::LeftHyper => TerminalModifierKey::LeftHyper,
        ModifierKeyCode::LeftMeta => TerminalModifierKey::LeftMeta,
        ModifierKeyCode::RightShift => TerminalModifierKey::RightShift,
        ModifierKeyCode::RightControl => TerminalModifierKey::RightControl,
        ModifierKeyCode::RightAlt => TerminalModifierKey::RightAlt,
        ModifierKeyCode::RightSuper => TerminalModifierKey::RightSuper,
        ModifierKeyCode::RightHyper => TerminalModifierKey::RightHyper,
        ModifierKeyCode::RightMeta => TerminalModifierKey::RightMeta,
        ModifierKeyCode::IsoLevel3Shift => TerminalModifierKey::IsoLevel3Shift,
        ModifierKeyCode::IsoLevel5Shift => TerminalModifierKey::IsoLevel5Shift,
    }
}

fn normalize_modifiers(modifiers: crossterm::event::KeyModifiers) -> TerminalKeyModifiers {
    use crossterm::event::KeyModifiers;

    TerminalKeyModifiers {
        shift: modifiers.contains(KeyModifiers::SHIFT),
        control: modifiers.contains(KeyModifiers::CONTROL),
        alt: modifiers.contains(KeyModifiers::ALT),
        super_key: modifiers.contains(KeyModifiers::SUPER),
        hyper: modifiers.contains(KeyModifiers::HYPER),
        meta: modifiers.contains(KeyModifiers::META),
    }
}

fn normalize_key_kind(kind: crossterm::event::KeyEventKind) -> TerminalKeyEventKind {
    use crossterm::event::KeyEventKind;

    match kind {
        KeyEventKind::Press => TerminalKeyEventKind::Press,
        KeyEventKind::Repeat => TerminalKeyEventKind::Repeat,
        KeyEventKind::Release => TerminalKeyEventKind::Release,
    }
}

fn normalize_key_state(state: crossterm::event::KeyEventState) -> TerminalKeyEventState {
    use crossterm::event::KeyEventState;

    TerminalKeyEventState {
        keypad: state.contains(KeyEventState::KEYPAD),
        caps_lock: state.contains(KeyEventState::CAPS_LOCK),
        num_lock: state.contains(KeyEventState::NUM_LOCK),
    }
}

fn normalize_mouse_event(event: crossterm::event::MouseEvent) -> TerminalMouseEvent {
    TerminalMouseEvent {
        kind: normalize_mouse_kind(event.kind),
        column: event.column,
        row: event.row,
        modifiers: normalize_modifiers(event.modifiers),
    }
}

fn normalize_mouse_kind(kind: crossterm::event::MouseEventKind) -> TerminalMouseEventKind {
    use crossterm::event::MouseEventKind;

    match kind {
        MouseEventKind::Down(button) => {
            TerminalMouseEventKind::Down(normalize_mouse_button(button))
        }
        MouseEventKind::Up(button) => TerminalMouseEventKind::Up(normalize_mouse_button(button)),
        MouseEventKind::Drag(button) => {
            TerminalMouseEventKind::Drag(normalize_mouse_button(button))
        }
        MouseEventKind::Moved => TerminalMouseEventKind::Moved,
        MouseEventKind::ScrollDown => TerminalMouseEventKind::ScrollDown,
        MouseEventKind::ScrollUp => TerminalMouseEventKind::ScrollUp,
        MouseEventKind::ScrollLeft => TerminalMouseEventKind::ScrollLeft,
        MouseEventKind::ScrollRight => TerminalMouseEventKind::ScrollRight,
    }
}

fn normalize_mouse_button(button: crossterm::event::MouseButton) -> TerminalMouseButton {
    use crossterm::event::MouseButton;

    match button {
        MouseButton::Left => TerminalMouseButton::Left,
        MouseButton::Right => TerminalMouseButton::Right,
        MouseButton::Middle => TerminalMouseButton::Middle,
    }
}

/// Measures terminal state for one Unix descriptor.
///
/// `term`, `colorterm`, and `no_color` are explicit so callers decide where
/// environment policy is read. A redirected descriptor reports no size,
/// color, or foreground ownership.
#[cfg(unix)]
pub fn inspect_terminal<Fd: AsFd>(
    fd: Fd,
    term: Option<&OsStr>,
    colorterm: Option<&OsStr>,
    no_color: bool,
) -> TerminalFacts {
    let fd = fd.as_fd();
    let is_terminal = fd.is_terminal();

    if !is_terminal {
        return TerminalFacts {
            is_terminal,
            size: None,
            color: ColorCapability::None,
            foreground_process_group: None,
            owns_foreground: false,
        };
    }

    let size = terminal_size::terminal_size_of(fd).map(|(width, height)| TerminalSize {
        rows: height.0,
        columns: width.0,
    });
    let foreground_process_group = tcgetpgrp(fd).ok().map(Pid::as_raw_nonzero);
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

/// Measures terminal state for one Windows handle.
///
/// `term`, `colorterm`, and `no_color` are explicit so callers decide where
/// environment policy is read. A redirected handle reports no size or color.
#[cfg(windows)]
pub fn inspect_terminal<Handle: AsHandle>(
    handle: Handle,
    term: Option<&OsStr>,
    colorterm: Option<&OsStr>,
    no_color: bool,
) -> TerminalFacts {
    let handle = handle.as_handle();
    let is_terminal = handle.is_terminal();

    if !is_terminal {
        return redirected_terminal_facts();
    }

    let size = terminal_size::terminal_size_of(handle).map(|(width, height)| TerminalSize {
        rows: height.0,
        columns: width.0,
    });

    TerminalFacts {
        is_terminal,
        size,
        color: measure_color(term, colorterm, no_color),
        foreground_process_group: None,
        owns_foreground: false,
    }
}

#[cfg(windows)]
fn redirected_terminal_facts() -> TerminalFacts {
    TerminalFacts {
        is_terminal: false,
        size: None,
        color: ColorCapability::None,
        foreground_process_group: None,
        owns_foreground: false,
    }
}

/// Resolves color depth from terminal environment values.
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

/// Owned cross-platform raw-mode restoration guard backed by Crossterm.
///
/// Dropping the guard restores the captured terminal state during ordinary
/// return, error return, and panic unwinding. A signal handler must call
/// [`Self::restore`] before accepting a termination or suspension signal and
/// [`Self::reenter`] after continuation. `SIGKILL` and process abort cannot run
/// restoration code and are explicitly outside this guard's contract.
#[cfg(any(unix, windows))]
pub struct RawMode {
    active: bool,
    #[cfg(windows)]
    original_input_mode: u32,
}

#[cfg(any(unix, windows))]
impl RawMode {
    /// Captures the terminal state and enables raw mode.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::AlreadyExists`] when another guard owns raw
    /// mode, or the backend terminal-control error when the mode cannot change.
    pub fn enable() -> io::Result<Self> {
        RAW_MODE_OWNED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::AlreadyExists, "raw mode is already owned")
            })?;

        match Self::enable_inner() {
            Ok(guard) => Ok(guard),
            Err(error) => {
                RAW_MODE_OWNED.store(false, Ordering::Release);
                Err(error)
            }
        }
    }

    #[cfg(unix)]
    fn enable_inner() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;

        Ok(Self { active: true })
    }

    #[cfg(windows)]
    fn enable_inner() -> io::Result<Self> {
        use crossterm_winapi::{ConsoleMode, Handle};

        let input = Handle::current_in_handle()?;
        let original_input_mode = ConsoleMode::from(input).mode()?;
        crossterm::terminal::enable_raw_mode()?;

        Ok(Self {
            active: true,
            original_input_mode,
        })
    }

    /// Returns whether raw mode is currently active through this guard.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Restores the captured terminal state once.
    ///
    /// # Errors
    ///
    /// Returns the terminal-control error when restoration fails.
    pub fn restore(&mut self) -> io::Result<()> {
        if self.active {
            self.restore_inner()?;
            self.active = false;
        }

        Ok(())
    }

    #[cfg(unix)]
    fn restore_inner(&self) -> io::Result<()> {
        crossterm::terminal::disable_raw_mode()
    }

    #[cfg(windows)]
    fn restore_inner(&self) -> io::Result<()> {
        use crossterm_winapi::{ConsoleMode, Handle};

        ConsoleMode::from(Handle::current_in_handle()?).set_mode(self.original_input_mode)
    }

    /// Reapplies raw mode after a prior restoration.
    ///
    /// # Errors
    ///
    /// Returns the terminal-control error when raw mode cannot be reapplied.
    pub fn reenter(&mut self) -> io::Result<()> {
        if !self.active {
            crossterm::terminal::enable_raw_mode()?;
            self.active = true;
        }

        Ok(())
    }
}

#[cfg(any(unix, windows))]
impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = self.restore();
        RAW_MODE_OWNED.store(false, Ordering::Release);
    }
}
