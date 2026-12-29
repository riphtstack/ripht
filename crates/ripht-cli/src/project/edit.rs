//! Changes to a TOML file that leave every other byte as it is, comments, key
//! order and line ends included.

use std::io;
use std::ops::Range;

use toml_edit::{Document, Item};

/// `text` with `key` in the table at `path` set to the TOML value `value`. A
/// missing table goes to the end of the file.
pub(super) fn set_value(text: &str, path: &[&str], key: &str, value: &str) -> io::Result<String> {
    let document = Document::parse(text).map_err(io::Error::other)?;
    let mut item = document.as_item();
    let mut missing = path;
    // Dotted keys name their table on every line.
    let mut dotted = String::new();
    while let [name, rest @ ..] = missing
        && let Some(found) = item.get(name)
    {
        let table = found
            .as_table_like()
            .ok_or_else(|| io::Error::other(format!("[{}] must be a table", path.join("."))))?;
        if table.is_dotted() {
            dotted = format!("{dotted}{name}.");
        } else {
            dotted.clear();
        }
        item = found;
        missing = rest;
    }
    if missing.is_empty()
        && let Some(written) = item.get(key).and_then(Item::span)
    {
        return Ok(splice(text, written, value));
    }

    let line_end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let last = item.as_table_like().and_then(|table| {
        last_end(
            table
                .get_values()
                .into_iter()
                .map(|(_, value)| value.span()),
        )
    });
    match item {
        Item::Value(inline) => {
            let names = missing.iter().map(|name| format!("{name}."));
            let entry = format!("{dotted}{}{key} = {value}", names.collect::<String>());
            Ok(add_entry(text, inline.span(), last, &entry))
        }
        Item::Table(table) if missing.is_empty() && (table.is_dotted() || !table.is_implicit()) => {
            let before = last.or_else(|| table.span().map(|header| header.end));
            let before = before.expect("a parsed table has a header or a value");
            let entry = format!("{dotted}{key} = {value}{line_end}");
            Ok(match text[before..].find('\n') {
                Some(end) => splice(text, before + end + 1..before + end + 1, &entry),
                None => format!("{text}{line_end}{entry}"),
            })
        }
        _ => {
            let gap = match text {
                "" => String::new(),
                _ if text.ends_with('\n') => line_end.to_owned(),
                _ => line_end.repeat(2),
            };
            let header = path.join(".");
            Ok(format!(
                "{text}{gap}[{header}]{line_end}{key} = {value}{line_end}"
            ))
        }
    }
}

/// `text` with `entry` after the last one in the array or inline table at `span`.
pub(super) fn add_entry(
    text: &str,
    span: Option<Range<usize>>,
    last: Option<usize>,
    entry: &str,
) -> String {
    match last {
        Some(end) => splice(text, end..end, &format!(", {entry}")),
        None => {
            let open = span.expect("a parsed value has a position").start + 1;
            splice(text, open..open, entry)
        }
    }
}

/// Where the last of the values at `spans` ends.
pub(super) fn last_end(spans: impl Iterator<Item = Option<Range<usize>>>) -> Option<usize> {
    spans.flatten().map(|span| span.end).max()
}

fn splice(text: &str, range: Range<usize>, new: &str) -> String {
    format!("{}{new}{}", &text[..range.start], &text[range.end..])
}
