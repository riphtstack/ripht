//! Backend-neutral terminal input and window-resize events.
//!
//! Every key press, mouse action, focus change, bracketed paste, and terminal
//! resize read through [`TerminalInput`](crate::TerminalInput) is translated
//! into the types in this module so callers never depend directly on a specific
//! terminal backend's event types.

use std::io;

/// One normalized terminal input or window-resize event.
///
/// Returned inside [`TerminalInputWait::Event`](crate::TerminalInputWait::Event)
/// when reading from [`TerminalInput`](crate::TerminalInput), or sent across
/// threads via [`event_feed`](crate::event_feed).
///
/// # Examples
///
/// ```rust
/// use ripht_terminal::{
///     TerminalEvent, TerminalKeyCode, TerminalKeyEvent, TerminalKeyEventKind,
///     TerminalKeyEventState, TerminalKeyModifiers,
/// };
///
/// let ctrl_c = TerminalEvent::Key(TerminalKeyEvent::new(
///     TerminalKeyCode::Character('c'),
///     TerminalKeyModifiers::CONTROL,
///     TerminalKeyEventKind::Press,
///     TerminalKeyEventState::empty(),
/// ));
///
/// if let TerminalEvent::Key(key) = ctrl_c {
///     assert_eq!(key.code(), TerminalKeyCode::Character('c'));
///     assert!(key.modifiers().contains(TerminalKeyModifiers::CONTROL));
/// }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalEvent {
    /// A keyboard press, repeat, or release event.
    Key(TerminalKeyEvent),
    /// A mouse button, drag, pointer move, or scroll-wheel event.
    Mouse(TerminalMouseEvent),
    /// The terminal window gained keyboard focus.
    FocusGained,
    /// The terminal window lost keyboard focus.
    FocusLost,
    /// Text delivered as a single bracketed-paste block instead of individual
    /// keystrokes.
    Paste(String),
    /// The terminal window was resized to new row and column dimensions.
    Resize(TerminalSize),
}

/// One normalized keyboard event carrying the key, modifiers, transition kind,
/// and keypad/lock state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalKeyEvent {
    code: TerminalKeyCode,
    modifiers: TerminalKeyModifiers,
    kind: TerminalKeyEventKind,
    state: TerminalKeyEventState,
}

impl TerminalKeyEvent {
    /// Creates a keyboard event from explicit key code, modifiers, kind, and
    /// lock/keypad state.
    pub const fn new(
        code: TerminalKeyCode,
        modifiers: TerminalKeyModifiers,
        kind: TerminalKeyEventKind,
        state: TerminalKeyEventState,
    ) -> Self {
        Self {
            code,
            modifiers,
            kind,
            state,
        }
    }

    /// Returns the key that was pressed, repeated, or released.
    pub const fn code(self) -> TerminalKeyCode {
        self.code
    }

    /// Returns the modifier keys (`SHIFT`, `CONTROL`, `ALT`, etc.) held during
    /// this key event.
    pub const fn modifiers(self) -> TerminalKeyModifiers {
        self.modifiers
    }

    /// Returns whether this event is an initial press, a key repeat, or a
    /// release.
    pub const fn kind(self) -> TerminalKeyEventKind {
        self.kind
    }

    /// Returns extra keypad and lock-key flags reported with the event.
    pub const fn state(self) -> TerminalKeyEventState {
        self.state
    }
}

/// Which key triggered a [`TerminalKeyEvent`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalKeyCode {
    /// A printable Unicode character (for example `'a'`, `'/'`, or `'é'`).
    Character(char),
    /// A numbered function key (`1` for F1, `12` for F12, etc.).
    Function(u8),
    /// A named editing, navigation, or lock key such as Enter or Escape.
    Named(TerminalNamedKey),
    /// A media-control key such as Play, Pause, or Volume Up.
    Media(TerminalMediaKey),
    /// A standalone physical modifier key reported by enhanced keyboard
    /// protocols.
    Modifier(TerminalModifierKey),
}

/// Named editing, navigation, and lock keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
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
    /// Shift+Tab (reverse tab).
    BackTab,
    /// Delete.
    Delete,
    /// Insert.
    Insert,
    /// Null character (`Ctrl+@` / `Ctrl+Space` on some terminals).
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
    /// Pause / Break.
    Pause,
    /// Context Menu key.
    Menu,
    /// Keypad Begin (center key on a numeric keypad when Num Lock is off).
    KeypadBegin,
}

/// Media-control keys reported by terminals that forward them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalMediaKey {
    /// Play.
    Play,
    /// Pause.
    Pause,
    /// Toggle play and pause.
    PlayPause,
    /// Reverse playback.
    Reverse,
    /// Stop playback.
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
    /// Mute or unmute volume.
    MuteVolume,
}

/// Physical modifier keys reported when progressive keyboard enhancement is
/// enabled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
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
    /// ISO level-three Shift (AltGr).
    IsoLevel3Shift,
    /// ISO level-five Shift.
    IsoLevel5Shift,
}

bitflags::bitflags! {
    /// Modifier keys held during a keyboard or mouse event.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct TerminalKeyModifiers: u8 {
        /// Shift is held.
        const SHIFT = 1 << 0;
        /// Control is held.
        const CONTROL = 1 << 1;
        /// Alt or Option is held.
        const ALT = 1 << 2;
        /// Super, Command, or Windows key is held.
        const SUPER = 1 << 3;
        /// Hyper is held.
        const HYPER = 1 << 4;
        /// Meta is held.
        const META = 1 << 5;
    }
}

/// Whether a keyboard event is a press, an auto-repeat, or a release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalKeyEventKind {
    /// Initial key press.
    Press,
    /// Key held down and auto-repeating.
    Repeat,
    /// Key released (reported on Windows or when progressive keyboard
    /// enhancements are active on Unix).
    Release,
}

bitflags::bitflags! {
    /// Extra keypad and lock-key flags reported alongside a keyboard event.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct TerminalKeyEventState: u8 {
        /// The key came from the numeric keypad.
        const KEYPAD = 1 << 0;
        /// Caps Lock was active when the key was pressed.
        const CAPS_LOCK = 1 << 1;
        /// Num Lock was active when the key was pressed.
        const NUM_LOCK = 1 << 2;
    }
}

/// One normalized mouse button, movement, or scroll-wheel event.
///
/// Coordinates are zero-based relative to the visible terminal window (top-left
/// cell is `(0, 0)`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalMouseEvent {
    kind: TerminalMouseEventKind,
    column: u16,
    row: u16,
    modifiers: TerminalKeyModifiers,
}

impl TerminalMouseEvent {
    /// Creates a mouse event from its action, zero-based column and row, and
    /// active keyboard modifiers.
    pub const fn new(
        kind: TerminalMouseEventKind,
        column: u16,
        row: u16,
        modifiers: TerminalKeyModifiers,
    ) -> Self {
        Self {
            kind,
            column,
            row,
            modifiers,
        }
    }

    /// Returns which mouse button, movement, or scroll action occurred.
    pub const fn kind(self) -> TerminalMouseEventKind {
        self.kind
    }

    /// Returns the zero-based column within the visible terminal window.
    pub const fn column(self) -> u16 {
        self.column
    }

    /// Returns the zero-based row within the visible terminal window.
    pub const fn row(self) -> u16 {
        self.row
    }

    /// Returns keyboard modifiers held during the mouse event.
    pub const fn modifiers(self) -> TerminalKeyModifiers {
        self.modifiers
    }
}

/// The action reported by a [`TerminalMouseEvent`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalMouseEventKind {
    /// A mouse button was pressed down.
    Down(TerminalMouseButton),
    /// A mouse button was released.
    Up(TerminalMouseButton),
    /// The pointer moved while a mouse button was held down.
    Drag(TerminalMouseButton),
    /// The pointer moved with no mouse button held.
    Moved,
    /// The scroll wheel moved down.
    ScrollDown,
    /// The scroll wheel moved up.
    ScrollUp,
    /// The scroll wheel moved left.
    ScrollLeft,
    /// The scroll wheel moved right.
    ScrollRight,
}

/// Which mouse button was pressed, released, or dragged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalMouseButton {
    /// Primary (left) mouse button.
    Left,
    /// Secondary (right) mouse button.
    Right,
    /// Middle (wheel click) mouse button.
    Middle,
}

/// Visible terminal window dimensions in character cells (`rows` x `columns`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalSize {
    rows: u16,
    columns: u16,
}

impl TerminalSize {
    /// Creates terminal dimensions from visible `rows` and `columns`.
    pub const fn new(rows: u16, columns: u16) -> Self {
        Self { rows, columns }
    }

    /// Returns the number of visible rows (height in lines).
    pub const fn rows(self) -> u16 {
        self.rows
    }

    /// Returns the number of visible columns (width in character cells).
    pub const fn columns(self) -> u16 {
        self.columns
    }
}

pub(crate) fn normalize_event(event: crossterm::event::Event) -> io::Result<TerminalEvent> {
    use crossterm::event::Event;

    let event = match event {
        Event::FocusGained => TerminalEvent::FocusGained,
        Event::FocusLost => TerminalEvent::FocusLost,
        Event::Key(event) => TerminalEvent::Key(normalize_key_event(event)),
        Event::Mouse(event) => TerminalEvent::Mouse(normalize_mouse_event(event)),
        Event::Paste(text) => TerminalEvent::Paste(text),
        Event::Resize(columns, rows) => TerminalEvent::Resize(TerminalSize::new(rows, columns)),
    };

    Ok(event)
}

fn normalize_key_event(event: crossterm::event::KeyEvent) -> TerminalKeyEvent {
    TerminalKeyEvent::new(
        normalize_key_code(event.code),
        normalize_modifiers(event.modifiers),
        normalize_key_kind(event.kind),
        normalize_key_state(event.state),
    )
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

    let mut normalized = TerminalKeyModifiers::empty();

    if modifiers.contains(KeyModifiers::SHIFT) {
        normalized.insert(TerminalKeyModifiers::SHIFT);
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        normalized.insert(TerminalKeyModifiers::CONTROL);
    }
    if modifiers.contains(KeyModifiers::ALT) {
        normalized.insert(TerminalKeyModifiers::ALT);
    }
    if modifiers.contains(KeyModifiers::SUPER) {
        normalized.insert(TerminalKeyModifiers::SUPER);
    }
    if modifiers.contains(KeyModifiers::HYPER) {
        normalized.insert(TerminalKeyModifiers::HYPER);
    }
    if modifiers.contains(KeyModifiers::META) {
        normalized.insert(TerminalKeyModifiers::META);
    }

    normalized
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

    let mut normalized = TerminalKeyEventState::empty();

    if state.contains(KeyEventState::KEYPAD) {
        normalized.insert(TerminalKeyEventState::KEYPAD);
    }
    if state.contains(KeyEventState::CAPS_LOCK) {
        normalized.insert(TerminalKeyEventState::CAPS_LOCK);
    }
    if state.contains(KeyEventState::NUM_LOCK) {
        normalized.insert(TerminalKeyEventState::NUM_LOCK);
    }

    normalized
}

fn normalize_mouse_event(event: crossterm::event::MouseEvent) -> TerminalMouseEvent {
    TerminalMouseEvent::new(
        normalize_mouse_kind(event.kind),
        event.column,
        event.row,
        normalize_modifiers(event.modifiers),
    )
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
