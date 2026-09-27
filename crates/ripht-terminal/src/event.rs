use std::io;

/// One input or resize event.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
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
}

/// One normalized keyboard event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalKeyEvent {
    code: TerminalKeyCode,
    modifiers: TerminalKeyModifiers,
    kind: TerminalKeyEventKind,
    state: TerminalKeyEventState,
}

impl TerminalKeyEvent {
    /// Creates a normalized keyboard event.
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

    /// Returns the key that changed state.
    pub const fn code(self) -> TerminalKeyCode {
        self.code
    }

    /// Returns active modifier keys.
    pub const fn modifiers(self) -> TerminalKeyModifiers {
        self.modifiers
    }

    /// Returns whether the key was pressed, repeated, or released.
    pub const fn kind(self) -> TerminalKeyEventKind {
        self.kind
    }

    /// Returns additional keypad and lock-key state.
    pub const fn state(self) -> TerminalKeyEventState {
        self.state
    }
}

/// A normalized keyboard key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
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
    /// ISO level-three Shift.
    IsoLevel3Shift,
    /// ISO level-five Shift.
    IsoLevel5Shift,
}

bitflags::bitflags! {
    /// Active modifiers for one key or mouse event.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct TerminalKeyModifiers: u8 {
        /// Shift is active.
        const SHIFT = 1 << 0;
        /// Control is active.
        const CONTROL = 1 << 1;
        /// Alt or Option is active.
        const ALT = 1 << 2;
        /// Super, Command, or Windows is active.
        const SUPER = 1 << 3;
        /// Hyper is active.
        const HYPER = 1 << 4;
        /// Meta is active.
        const META = 1 << 5;
    }
}

/// The transition represented by a keyboard event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalKeyEventKind {
    /// Initial key press.
    Press,
    /// Repeated key press.
    Repeat,
    /// Key release.
    Release,
}

bitflags::bitflags! {
    /// Additional state reported with a keyboard event.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct TerminalKeyEventState: u8 {
        /// The key originated on the keypad.
        const KEYPAD = 1 << 0;
        /// Caps Lock was active.
        const CAPS_LOCK = 1 << 1;
        /// Num Lock was active.
        const NUM_LOCK = 1 << 2;
    }
}

/// One normalized mouse event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalMouseEvent {
    kind: TerminalMouseEventKind,
    column: u16,
    row: u16,
    modifiers: TerminalKeyModifiers,
}

impl TerminalMouseEvent {
    /// Creates a normalized mouse event.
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

    /// Returns the mouse action.
    pub const fn kind(self) -> TerminalMouseEventKind {
        self.kind
    }

    /// Returns the zero-based column.
    pub const fn column(self) -> u16 {
        self.column
    }

    /// Returns the zero-based row.
    pub const fn row(self) -> u16 {
        self.row
    }

    /// Returns active modifier keys.
    pub const fn modifiers(self) -> TerminalKeyModifiers {
        self.modifiers
    }
}

/// A normalized mouse action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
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
#[non_exhaustive]
pub enum TerminalMouseButton {
    /// Left button.
    Left,
    /// Right button.
    Right,
    /// Middle button.
    Middle,
}

/// Terminal window dimensions in character cells.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalSize {
    rows: u16,
    columns: u16,
}

impl TerminalSize {
    /// Creates terminal dimensions from rows and columns.
    pub const fn new(rows: u16, columns: u16) -> Self {
        Self { rows, columns }
    }

    /// Returns visible rows.
    pub const fn rows(self) -> u16 {
        self.rows
    }

    /// Returns visible columns.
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
