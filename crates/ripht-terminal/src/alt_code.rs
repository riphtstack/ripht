//! Windows Alt codes. Holding Alt and typing a character's code on the numpad (Alt+0233 for `é`)
//! reaches a console program as the Alt key's release record carrying the character: the Alt press
//! and the numpad digits make no events. So the program sees the character only as a release, and a
//! reader that drops releases never sees it.
//!
//! ```text
//! Press  'a' -> held {a}  -> passed through
//! Release 'a' -> held {}  -> passed through (a key's release, ignored by readers of presses)
//! Release 'é', nothing held -> reported as Press 'é'   the Alt code
//! ```
//!
//! Only a non-ASCII character counts. An ASCII release with nothing held is more likely a key pressed
//! before input was taken, or a letter whose Shift was let go first, than an Alt code, so an ASCII Alt
//! code (Alt+64 for `@`) is not reported.
//!
//! The held set forgets everything on a focus change, on [`AltCodes::reset`], and past
//! [`MAX_HELD`] keys, because a key released while another window had focus never reports its release
//! here. A character outside the Basic Multilingual Plane is never held: crossterm reports both of its
//! records as presses.
//!
//! Limits:
//! - A non-ASCII key whose press another reader took before this one started (a key let go just after a
//!   prompt returned) is reported as a press here.
//! - Unverified: on a dead-key layout (German `´` then `e`, French `¨` then `u`), if a classic console's
//!   release record for the dead key carries the dead character, that release has nothing held and is
//!   reported as a press, so a stray `´` or `¨` reaches the reader before the composed letter. Injected
//!   records cannot show what a real keyboard sends; only typing on such a layout can.

use std::collections::BTreeSet;

use crate::event::{TerminalEvent, TerminalKeyCode, TerminalKeyEvent, TerminalKeyEventKind};

/// More keys than a keyboard reports at once: past this, the held set has missed releases.
const MAX_HELD: usize = 8;

/// The character keys currently held, so a release with none held can be told apart from the
/// release of a key whose press was seen.
#[derive(Debug, Default)]
pub(crate) struct AltCodes {
    held: BTreeSet<char>,
}

impl AltCodes {
    /// `event`, or the press an Alt code's release stands for.
    pub(crate) fn admit(&mut self, event: TerminalEvent) -> TerminalEvent {
        if matches!(event, TerminalEvent::FocusGained | TerminalEvent::FocusLost) {
            self.reset();
        }
        let TerminalEvent::Key(key) = &event else {
            return event;
        };
        let TerminalKeyCode::Character(character) = key.code() else {
            return event;
        };

        match key.kind() {
            TerminalKeyEventKind::Press | TerminalKeyEventKind::Repeat => {
                if character.len_utf16() == 1 {
                    if self.held.len() >= MAX_HELD {
                        self.reset();
                    }
                    self.held.insert(character);
                }
                event
            }
            TerminalKeyEventKind::Release if self.held.is_empty() && !character.is_ascii() => {
                TerminalEvent::Key(TerminalKeyEvent::new(
                    key.code(),
                    key.modifiers(),
                    TerminalKeyEventKind::Press,
                    key.state(),
                ))
            }
            TerminalKeyEventKind::Release => {
                // A held key can release under another character (a letter whose Shift was let go
                // first); either way, one held key is no longer held.
                if !self.held.remove(&character) {
                    self.held.pop_first();
                }
                event
            }
        }
    }
}

impl AltCodes {
    /// Forgets every held key: input changed hands, so releases may have been read elsewhere.
    pub(crate) fn reset(&mut self) {
        self.held.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{TerminalKeyEventState, TerminalKeyModifiers};

    fn key(character: char, kind: TerminalKeyEventKind) -> TerminalEvent {
        TerminalEvent::Key(TerminalKeyEvent::new(
            TerminalKeyCode::Character(character),
            TerminalKeyModifiers::empty(),
            kind,
            TerminalKeyEventState::empty(),
        ))
    }

    fn admitted(events: &[TerminalEvent]) -> Vec<TerminalEvent> {
        let mut codes = AltCodes::default();
        events
            .iter()
            .map(|event| codes.admit(event.clone()))
            .collect()
    }

    #[test]
    fn an_alt_code_release_with_nothing_held_is_reported_as_its_press() {
        assert_eq!(
            admitted(&[key('é', TerminalKeyEventKind::Release)]),
            [key('é', TerminalKeyEventKind::Press)],
        );
    }

    #[test]
    fn a_key_typed_directly_keeps_its_press_and_its_release() {
        for character in ['a', 'é', 'ü'] {
            let typed = [
                key(character, TerminalKeyEventKind::Press),
                key(character, TerminalKeyEventKind::Release),
            ];

            assert_eq!(admitted(&typed), typed, "{character}");
        }
    }

    #[test]
    fn a_repeating_key_clears_on_one_release_and_an_alt_code_after_it_is_seen() {
        let typed = [
            key('é', TerminalKeyEventKind::Press),
            key('é', TerminalKeyEventKind::Press),
            key('é', TerminalKeyEventKind::Release),
            key('ü', TerminalKeyEventKind::Release),
        ];

        assert_eq!(
            admitted(&typed),
            [
                key('é', TerminalKeyEventKind::Press),
                key('é', TerminalKeyEventKind::Press),
                key('é', TerminalKeyEventKind::Release),
                key('ü', TerminalKeyEventKind::Press),
            ],
        );
    }

    #[test]
    fn a_release_while_another_key_is_held_is_not_an_alt_code() {
        let typed = [
            key('a', TerminalKeyEventKind::Press),
            key('é', TerminalKeyEventKind::Release),
        ];

        assert_eq!(admitted(&typed), typed);
    }

    #[test]
    fn a_character_crossterm_never_releases_is_not_held() {
        let typed = [
            key('\u{1f600}', TerminalKeyEventKind::Press),
            key('é', TerminalKeyEventKind::Release),
        ];

        assert_eq!(
            admitted(&typed),
            [
                key('\u{1f600}', TerminalKeyEventKind::Press),
                key('é', TerminalKeyEventKind::Press),
            ],
        );
    }

    #[test]
    fn a_focus_change_forgets_keys_released_in_another_window() {
        let typed = [
            key('a', TerminalKeyEventKind::Press),
            TerminalEvent::FocusLost,
            TerminalEvent::FocusGained,
            key('é', TerminalKeyEventKind::Release),
        ];

        assert_eq!(admitted(&typed)[3], key('é', TerminalKeyEventKind::Press));
    }

    #[test]
    fn more_keys_than_a_keyboard_holds_forget_the_missed_releases() {
        let mut codes = AltCodes::default();
        for character in "abcdefghij".chars() {
            codes.admit(key(character, TerminalKeyEventKind::Press));
        }

        assert!(codes.held.len() <= MAX_HELD, "{:?}", codes.held);
    }

    #[test]
    fn an_alt_code_keeps_its_modifiers_and_a_mismatched_release_ends_one_held_key() {
        let shifted = TerminalEvent::Key(TerminalKeyEvent::new(
            TerminalKeyCode::Character('é'),
            TerminalKeyModifiers::SHIFT,
            TerminalKeyEventKind::Release,
            TerminalKeyEventState::empty(),
        ));
        let mut codes = AltCodes::default();

        let TerminalEvent::Key(converted) = codes.admit(shifted) else {
            panic!("a key");
        };
        assert_eq!(converted.kind(), TerminalKeyEventKind::Press);
        assert_eq!(converted.modifiers(), TerminalKeyModifiers::SHIFT);

        codes.admit(key('A', TerminalKeyEventKind::Press));
        codes.admit(key('a', TerminalKeyEventKind::Release));
        assert!(codes.held.is_empty());
    }

    #[test]
    fn an_ascii_release_with_nothing_held_stays_a_release() {
        let typed = [
            key('A', TerminalKeyEventKind::Press),
            key('a', TerminalKeyEventKind::Release),
        ];
        assert_eq!(admitted(&typed), typed);
        assert_eq!(
            admitted(&[key('y', TerminalKeyEventKind::Release)]),
            [key('y', TerminalKeyEventKind::Release)],
        );
    }
}
