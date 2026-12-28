//! Headless capture mode for deterministic session testing without a TTY.
//!
//! Instead of taking raw mode or drawing to a real terminal, capture mode holds
//! the latest rendered element tree and answers explicit PHP control frames in
//! exact arrival order:
//!
//! ```text
//! PHP  -> config   {"v":3,"mode":"capture","columns":80,"rows":24,"brand":…,"env":…}
//! PHP  <- ready    {"v":3,"ready":true}
//! PHP  -> render   {"v":3,"elements":[…]}                      kept; nothing is drawn
//! PHP  -> press    {"v":3,"press":{"id":1,"code":"down",…}}    -> {"event":{"kind":"key",…,"seq":1}}
//! PHP  -> resize   {"v":3,"resize":{"id":2,"columns":60,"rows":12}}
//!                                                              -> {"event":{"kind":"resize",…,"seq":2}}
//! PHP  -> flush    {"v":3,"flush":{"id":3}}                    -> {"event":{"kind":"frame","seq":3,"text":…}}
//! ```
//!
//! Nothing runs on a wall-clock timer: every `flush` renders everything sent
//! before it with fixed ASCII/no-color facts at the configured size and tags
//! the reply with the caller's `seq`, so tests synchronize on sequence numbers
//! rather than sleeps. The process terminal and environment are never touched.

use std::sync::mpsc::Receiver;

use serde_json::{Map, Value, json};

use super::{
    Inbound, Kind, MAX_FRAME, Outbox, Refusal, RefusalCode, Sent, VERSION, encode_event,
    encode_frame, render_at, sent,
};
use crate::element::Element;
use crate::profile::TerminalProfile;
use crate::theme::{Brand, Depth, Glyphs, Ground};
use ripht_terminal::{
    TerminalEvent, TerminalKeyCode, TerminalKeyEvent, TerminalKeyEventKind, TerminalKeyEventState,
    TerminalKeyModifiers, TerminalNamedKey,
};

/// The most columns or rows a capture session takes.
pub(super) const MAX_SIZE: u16 = 1000;

/// What every capture session renders with, whatever the environment says.
const PROFILE: TerminalProfile = TerminalProfile {
    depth: Depth::Basic,
    glyphs: Glyphs::Ascii,
    ground: Ground::Dark,
    color: false,
    columns: None,
};

/// A control frame: input or a size change to pass through the session, or a request for a frame.
#[derive(Debug)]
pub(super) enum Control {
    Press { id: u64, key: TerminalEvent },
    Resize { id: u64, columns: u16, rows: u16 },
    Flush { id: u64 },
}

/// Serves a capture session after its ready frame, until PHP closes the duplex.
pub(super) fn serve(
    queue: &Receiver<Inbound>,
    outbox: &Outbox,
    brand: Brand,
    mut columns: u16,
    mut rows: u16,
) -> Result<(), Refusal> {
    let mut shown: Vec<Element> = Vec::new();

    loop {
        let body = match queue.recv() {
            Ok(Inbound::Frame(body)) => body,
            Ok(Inbound::Fault(detail)) => {
                return Err(Refusal::new(RefusalCode::StreamCorrupt, detail));
            }
            Err(_) => return Ok(()),
        };

        let reply = match sent(&body)? {
            Sent::Render(elements) => {
                shown = elements;
                continue;
            }
            Sent::Control(Control::Press { id, key }) => {
                // Every key a press can name has an event shape; a key without one is refused, never
                // sent half-formed.
                let Some(mut event) = encode_event(&key) else {
                    return Err(Refusal::new(
                        RefusalCode::ControlInvalid,
                        "the pressed key has no key event".to_string(),
                    ));
                };
                event["seq"] = json!(id);
                encode_frame(&json!({"v": VERSION, "event": event}))
            }
            Sent::Control(Control::Resize {
                id,
                columns: wide,
                rows: tall,
            }) => {
                (columns, rows) = (wide, tall);
                encode_frame(&json!({
                    "v": VERSION,
                    "event": {"kind": "resize", "columns": columns, "rows": rows, "seq": id},
                }))
            }
            Sent::Control(Control::Flush { id }) => {
                let text = render_at(
                    &shown,
                    PROFILE,
                    brand,
                    Some(usize::from(columns)),
                    Some(usize::from(rows)),
                );
                frame_event(id, &text)?
            }
        };
        outbox.push(reply, Kind::Other)?;
    }
}

/// The frame event for `text`, or a refusal when it would not fit in one frame: a cell can hold a
/// letter and any number of combining marks, so the size does not bound the text.
fn frame_event(id: u64, text: &str) -> Result<Vec<u8>, Refusal> {
    let frame = encode_frame(&json!({
        "v": VERSION,
        "event": {"kind": "frame", "seq": id, "text": text},
    }));
    if frame.len() - 4 > MAX_FRAME {
        return Err(Refusal::new(
            RefusalCode::TerminalFailed,
            format!(
                "the captured frame is {} bytes, over the {MAX_FRAME}-byte frame cap",
                frame.len() - 4
            ),
        ));
    }

    Ok(frame)
}

/// A control frame's fields, or `None` when the frame names no control.
pub(super) fn control(fields: &mut Map<String, Value>) -> Option<Result<Control, String>> {
    let named = ["press", "resize", "flush"]
        .into_iter()
        .filter(|name| fields.contains_key(*name))
        .collect::<Vec<_>>();
    match named.as_slice() {
        [] => None,
        [name] => Some(control_named(name, fields)),
        _ => Some(Err(format!(
            "a control frame names one control, not {}",
            named.join(" and ")
        ))),
    }
}

fn control_named(name: &str, fields: &mut Map<String, Value>) -> Result<Control, String> {
    if fields.remove("v") != Some(json!(VERSION)) {
        return Err(format!("a {name} frame must carry \"v\": {VERSION}"));
    }
    let Some(Value::Object(mut body)) = fields.remove(name) else {
        return Err(format!("{name} must be an object"));
    };
    if !fields.is_empty() {
        return Err(format!("a {name} frame has an unknown field"));
    }
    let id = body
        .remove("id")
        .and_then(|id| id.as_u64())
        .ok_or_else(|| format!("{name}.id must be a non-negative integer"))?;

    let control = match name {
        "press" => Control::Press {
            id,
            key: key(&mut body)?,
        },
        "resize" => Control::Resize {
            id,
            columns: size(body.remove("columns"), "resize.columns")?,
            rows: size(body.remove("rows"), "resize.rows")?,
        },
        _ => Control::Flush { id },
    };
    if !body.is_empty() {
        return Err(format!("{name} has an unknown field"));
    }

    Ok(control)
}

/// A capture size: a whole number of columns or rows, 1 to [`MAX_SIZE`].
pub(super) fn size(value: Option<Value>, field: &str) -> Result<u16, String> {
    value
        .and_then(|value| value.as_u64())
        .and_then(|count| u16::try_from(count).ok())
        .filter(|count| (1..=MAX_SIZE).contains(count))
        .ok_or_else(|| format!("{field} must be a whole number from 1 to {MAX_SIZE}"))
}

/// The key a press carries, in the shape a key event is sent to PHP: exactly one of `code` (a named
/// key or `f1`–`f12`) and `char` (one character), and the four modifier flags.
fn key(body: &mut Map<String, Value>) -> Result<TerminalEvent, String> {
    let code = match (body.remove("code"), body.remove("char")) {
        (Some(Value::String(name)), None | Some(Value::Null)) => {
            named(&name).ok_or_else(|| "press.code is not a key PHP names".to_string())?
        }
        (None | Some(Value::Null), Some(Value::String(text))) => {
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(character), None) => TerminalKeyCode::Character(character),
                _ => return Err("press.char must be exactly one character".to_string()),
            }
        }
        _ => return Err("a press carries exactly one of press.code and press.char".to_string()),
    };

    let mut modifiers = TerminalKeyModifiers::empty();
    for (field, flag) in [
        ("ctrl", TerminalKeyModifiers::CONTROL),
        ("alt", TerminalKeyModifiers::ALT),
        ("shift", TerminalKeyModifiers::SHIFT),
        ("meta", TerminalKeyModifiers::META),
    ] {
        match body.remove(field) {
            Some(Value::Bool(true)) => modifiers |= flag,
            Some(Value::Bool(false)) | None => {}
            Some(_) => return Err(format!("press.{field} must be a boolean")),
        }
    }

    Ok(TerminalEvent::Key(TerminalKeyEvent::new(
        code,
        modifiers,
        TerminalKeyEventKind::Press,
        TerminalKeyEventState::empty(),
    )))
}

/// The key a PHP `KeyCode` name stands for: the inverse of the names a key event is sent with.
fn named(name: &str) -> Option<TerminalKeyCode> {
    if let Some(number) = (1..=12).find(|number: &u8| name == format!("f{number}")) {
        return Some(TerminalKeyCode::Function(number));
    }

    Some(TerminalKeyCode::Named(match name {
        "enter" => TerminalNamedKey::Enter,
        "escape" => TerminalNamedKey::Escape,
        "tab" => TerminalNamedKey::Tab,
        "backtab" => TerminalNamedKey::BackTab,
        "backspace" => TerminalNamedKey::Backspace,
        "delete" => TerminalNamedKey::Delete,
        "insert" => TerminalNamedKey::Insert,
        "up" => TerminalNamedKey::Up,
        "down" => TerminalNamedKey::Down,
        "left" => TerminalNamedKey::Left,
        "right" => TerminalNamedKey::Right,
        "home" => TerminalNamedKey::Home,
        "end" => TerminalNamedKey::End,
        "pageup" => TerminalNamedKey::PageUp,
        "pagedown" => TerminalNamedKey::PageDown,
        _ => return None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_too_large_for_one_frame_is_refused_not_sent() {
        let refusal = frame_event(1, &"x".repeat(MAX_FRAME)).unwrap_err();

        assert_eq!(refusal.code, RefusalCode::TerminalFailed);
        assert!(refusal.detail.contains("frame cap"), "{}", refusal.detail);
        assert!(frame_event(1, "fits").is_ok());
    }

    #[test]
    fn the_largest_capture_frame_of_ordinary_text_fits_in_one_frame() {
        // A cell of ordinary text is one character, which JSON writes in at most six bytes (a `\uXXXX`
        // escape). A cell holding more (a letter and combining marks) is caught by the frame cap.
        let cells = usize::from(MAX_SIZE) * usize::from(MAX_SIZE);
        assert!(cells * 6 + usize::from(MAX_SIZE) < MAX_FRAME);
    }

    #[test]
    fn every_name_a_key_event_is_sent_with_reads_back_as_that_key() {
        for name in [
            "enter",
            "escape",
            "tab",
            "backtab",
            "backspace",
            "delete",
            "insert",
            "up",
            "down",
            "left",
            "right",
            "home",
            "end",
            "pageup",
            "pagedown",
            "f1",
            "f12",
        ] {
            let key = TerminalEvent::Key(TerminalKeyEvent::new(
                named(name).unwrap_or_else(|| panic!("{name} reads back")),
                TerminalKeyModifiers::empty(),
                TerminalKeyEventKind::Press,
                TerminalKeyEventState::empty(),
            ));

            assert_eq!(encode_event(&key).unwrap()["code"], name);
        }
        for name in ["f13", "f0", "f01", "f+1", "F1", "nope"] {
            assert!(named(name).is_none(), "{name}");
        }
    }
}
