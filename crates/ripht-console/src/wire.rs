//! Turns the versioned `{v, elements}` JSON envelope that PHP's `Wire::encode` produces
//! back into an [`Element`](crate::element::Element) tree the engine renders.
//!
//! This is the Rust half of the wire contract — PHP `Ripht\Console\Render\Wire` is the encoder, and the
//! field names here match it 1:1. Each element is read destructively and any leftover key is refused, so
//! a wire the engine does not understand becomes an `Err(String)`, never a panic: the caller renders the
//! reason as a diagnostic rather than dying inside a foreign frame. The console session and the
//! `ripht-console-render` binary both decode through here.

use serde_json::{Map, Value};

use crate::element::{
    Align, Column, Direction, Element, Level, MAX_GAP, MAX_LAYOUT_DEPTH, MAX_TREE_DEPTH, Role,
    RuleStatus, Size, StatusEmphasis, Text, Tone, TreeNode, layout_depth_error,
};

/// The wire envelope version this decoder accepts, matching PHP `Wire::VERSION`.
pub const VERSION: u64 = 3;

/// Decodes a `{v, elements}` envelope into an [`Element`] tree.
///
/// Every element is normalized through flattening before it is returned so no
/// raw newline or escape sequence can corrupt table or layout measurements.
/// Unknown versions, unknown kinds, missing required fields, extra unknown
/// fields, or values over the crate's resource limits return `Err(String)`
/// instead of panicking so callers can render the error as a diagnostic.
///
/// # Errors
///
/// Returns a human-readable explanation when the JSON envelope does not match
/// render wire version [`VERSION`].
///
/// # Examples
///
/// ```rust
/// use ripht_console::human;
/// use ripht_console::terminal::Viewport;
/// use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
/// use ripht_console::wire;
///
/// let payload = serde_json::json!({
///     "v": wire::VERSION,
///     "elements": [
///         { "kind": "status", "tone": "success", "subject": "checks passed", "detail": null, "emphasis": "marker" }
///     ]
/// });
///
/// let elements = wire::decode(payload).unwrap();
/// let viewport = Viewport {
///     theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
///     color: false,
///     width: Some(60),
///     height: None,
/// };
/// assert!(human::render(&elements, viewport).contains("checks passed"));
/// ```
pub fn decode(value: Value) -> Result<Vec<Element>, String> {
    let Value::Object(mut envelope) = value else {
        return Err("render wire must be an object".to_string());
    };

    match take(&mut envelope, "v")?.as_u64() {
        Some(VERSION) => {}
        Some(other) => {
            return Err(format!(
                "unsupported render wire version {other} (engine speaks {VERSION})"
            ));
        }
        None => return Err("render wire version must be a non-negative integer".to_string()),
    }

    let Value::Array(elements) = take(&mut envelope, "elements")? else {
        return Err("render wire `elements` must be a list".to_string());
    };
    finish(envelope)?;

    elements
        .into_iter()
        .map(element)
        .map(|decoded| decoded.map(Element::flattened))
        .collect()
}

/// One top-level element.
fn element(value: Value) -> Result<Element, String> {
    element_at(value, 0)
}

/// One element, `depth` layouts deep: pull `kind`, decode its reified state, then refuse any field
/// left unread.
fn element_at(value: Value, depth: usize) -> Result<Element, String> {
    let Value::Object(mut fields) = value else {
        return Err("each render element must be an object".to_string());
    };

    let kind = string(take(&mut fields, "kind")?, "kind")?;
    let element = match kind.as_str() {
        "heading" => Element::Heading {
            text: string(take(&mut fields, "text")?, "text")?,
            level: level(take(&mut fields, "level")?)?,
        },
        "facts" => Element::Facts {
            title: optional_string(fields.remove("title"), "title")?,
            rows: facts_rows(take(&mut fields, "rows")?)?,
        },
        "table" => Element::Table {
            columns: columns(take(&mut fields, "columns")?)?,
            rows: rows_of_cells(take(&mut fields, "rows")?)?,
            hidden: count(take(&mut fields, "hidden")?, "hidden")?,
        },
        "status" => Element::Status {
            tone: tone(take(&mut fields, "tone")?)?,
            subject: string(take(&mut fields, "subject")?, "subject")?,
            detail: optional_string(fields.remove("detail"), "detail")?,
            emphasis: emphasis(take(&mut fields, "emphasis")?)?,
        },
        "listing" => Element::Listing {
            title: optional_string(fields.remove("title"), "title")?,
            items: texts(take(&mut fields, "items")?)?,
            hidden: count(take(&mut fields, "hidden")?, "hidden")?,
        },
        "child" => Element::Child {
            text: text(take(&mut fields, "text")?)?,
        },
        "line" => Element::Line {
            text: text(take(&mut fields, "text")?)?,
        },
        "rule" => Element::Rule {
            status: rule_status(fields.remove("status"))?,
        },
        "message" => Element::Message {
            tone: tone(take(&mut fields, "tone")?)?,
            text: string(take(&mut fields, "text")?, "text")?,
            hint: optional_string(fields.remove("hint"), "hint")?,
        },
        "spinner" => Element::Spinner {
            message: string(take(&mut fields, "message")?, "message")?,
            // The wire carries no frame: whoever draws the spinner owns its clock.
            frame: 0,
        },
        "progress" => Element::Progress {
            message: string(take(&mut fields, "message")?, "message")?,
            ratio: number(take(&mut fields, "ratio")?, "ratio")?,
        },
        "input_field" => Element::InputField {
            label: string(take(&mut fields, "label")?, "label")?,
            value: string(take(&mut fields, "value")?, "value")?,
            cursor: count(take(&mut fields, "cursor")?, "cursor")?,
            mask: boolean(take(&mut fields, "mask")?, "mask")?,
        },
        "confirm" => Element::Confirm {
            label: string(take(&mut fields, "label")?, "label")?,
            value: boolean(take(&mut fields, "value")?, "value")?,
        },
        "choice_list" => Element::ChoiceList {
            label: string(take(&mut fields, "label")?, "label")?,
            items: strings(take(&mut fields, "items")?, "items")?,
            active: count(take(&mut fields, "active")?, "active")?,
            filter: optional_string(fields.remove("filter"), "filter")?,
        },
        "multi_choice_list" => Element::MultiChoiceList {
            label: string(take(&mut fields, "label")?, "label")?,
            items: strings(take(&mut fields, "items")?, "items")?,
            active: count(take(&mut fields, "active")?, "active")?,
            selected: indices(take(&mut fields, "selected")?, "selected")?,
        },
        "number_field" => Element::NumberField {
            label: string(take(&mut fields, "label")?, "label")?,
            value: string(take(&mut fields, "value")?, "value")?,
            min: optional_number(fields.remove("min"), "min")?,
            max: optional_number(fields.remove("max"), "max")?,
            step: optional_number(fields.remove("step"), "step")?,
        },
        "path_field" => Element::PathField {
            label: string(take(&mut fields, "label")?, "label")?,
            value: string(take(&mut fields, "value")?, "value")?,
            cursor: count(take(&mut fields, "cursor")?, "cursor")?,
            completions: strings(take(&mut fields, "completions")?, "completions")?,
        },
        "tree" => Element::Tree {
            nodes: tree_nodes(take(&mut fields, "nodes")?)?,
            cursor: count(take(&mut fields, "cursor")?, "cursor")?,
        },
        "layout" => {
            if depth >= MAX_LAYOUT_DEPTH {
                return Err(layout_depth_error());
            }
            Element::Layout {
                direction: direction(take(&mut fields, "direction")?)?,
                gap: bounded_count(take(&mut fields, "gap")?, "gap", MAX_GAP)?,
                children: layout_children(take(&mut fields, "children")?, depth + 1)?,
            }
        }
        other => return Err(format!("unknown render element kind: {other}")),
    };

    finish(fields)?;

    Ok(element)
}

/// Decodes either plain/muted text (`{text, muted}`) or styled text (`{spans: [{text, role}, …]}`).
fn text(value: Value) -> Result<Text, String> {
    let Value::Object(mut fields) = value else {
        return Err("render text must be an object".to_string());
    };
    if let Some(spans) = fields.remove("spans") {
        let parts = array(spans, "spans")?
            .into_iter()
            .map(span)
            .collect::<Result<Vec<_>, _>>()?;
        if parts.is_empty() {
            return Err("render text spans must not be empty".to_string());
        }
        finish(fields)?;

        return Ok(Text::styled(parts));
    }
    let body = string(take(&mut fields, "text")?, "text")?;
    let muted = boolean(take(&mut fields, "muted")?, "muted")?;
    finish(fields)?;

    Ok(if muted {
        Text::muted(body)
    } else {
        Text::new(body)
    })
}

fn direction(value: Value) -> Result<Direction, String> {
    match value.as_str() {
        Some("row") => Ok(Direction::Row),
        Some("column") => Ok(Direction::Column),
        _ => Err("render layout direction must be \"row\" or \"column\"".to_string()),
    }
}

/// A layout's children: each `{size: {grow: n} | {fixed: n}, element}`.
fn layout_children(value: Value, depth: usize) -> Result<Vec<(Size, Element)>, String> {
    array(value, "children")?
        .into_iter()
        .map(|child| {
            let Value::Object(mut fields) = child else {
                return Err("render layout child must be an object".to_string());
            };
            let size = size(take(&mut fields, "size")?)?;
            let element = element_at(take(&mut fields, "element")?, depth)?;
            finish(fields)?;

            Ok((size, element))
        })
        .collect()
}

fn size(value: Value) -> Result<Size, String> {
    let Value::Object(mut fields) = value else {
        return Err("render layout size must be an object".to_string());
    };
    let size = match (
        fields.remove("grow"),
        fields.remove("fixed"),
        fields.remove("fit"),
    ) {
        (Some(share), None, None) => Size::Grow(extent(share, "grow")?),
        (None, Some(extent_value), None) => Size::Fixed(extent(extent_value, "fixed")?),
        (None, None, Some(Value::Bool(true))) => Size::Fit,
        _ => {
            return Err(
                "render layout size must be exactly one of {\"grow\": n}, {\"fixed\": n} or {\"fit\": true}"
                    .to_string(),
            );
        }
    };
    finish(fields)?;

    Ok(size)
}

fn extent(value: Value, field: &str) -> Result<u16, String> {
    u16::try_from(count(value, field)?)
        .map_err(|_| format!("render layout {field} must be at most {}", u16::MAX))
}

fn span(value: Value) -> Result<(String, Role), String> {
    let Value::Object(mut fields) = value else {
        return Err("render text span must be an object".to_string());
    };
    let text = string(take(&mut fields, "text")?, "text")?;
    let token = string(take(&mut fields, "role")?, "role")?;
    let role =
        Role::from_token(&token).ok_or_else(|| format!("unknown render text role: {token}"))?;
    finish(fields)?;

    Ok((text, role))
}

fn texts(value: Value) -> Result<Vec<Text>, String> {
    array(value, "items")?.into_iter().map(text).collect()
}

fn facts_rows(value: Value) -> Result<Vec<(String, Text)>, String> {
    array(value, "rows")?
        .into_iter()
        .map(|row| {
            let Value::Object(mut fields) = row else {
                return Err("facts row must be an object".to_string());
            };
            let key = string(take(&mut fields, "key")?, "key")?;
            let value = text(take(&mut fields, "value")?)?;
            finish(fields)?;
            Ok((key, value))
        })
        .collect()
}

fn columns(value: Value) -> Result<Vec<Column>, String> {
    array(value, "columns")?
        .into_iter()
        .map(|column| {
            let Value::Object(mut fields) = column else {
                return Err("table column must be an object".to_string());
            };
            let label = string(take(&mut fields, "label")?, "label")?;
            let align = align(take(&mut fields, "align")?)?;
            finish(fields)?;
            Ok(match align {
                Align::End => Column::aligned_end(label),
                Align::Start => Column::new(label),
            })
        })
        .collect()
}

fn rows_of_cells(value: Value) -> Result<Vec<Vec<Text>>, String> {
    array(value, "rows")?
        .into_iter()
        .map(|row| array(row, "row")?.into_iter().map(text).collect())
        .collect()
}

fn tree_nodes(value: Value) -> Result<Vec<TreeNode>, String> {
    array(value, "nodes")?
        .into_iter()
        .map(|node| {
            let Value::Object(mut fields) = node else {
                return Err("tree node must be an object".to_string());
            };
            let node = TreeNode {
                label: string(take(&mut fields, "label")?, "label")?,
                depth: bounded_count(take(&mut fields, "depth")?, "tree depth", MAX_TREE_DEPTH)?,
                expandable: boolean(take(&mut fields, "expandable")?, "expandable")?,
                expanded: boolean(take(&mut fields, "expanded")?, "expanded")?,
            };
            finish(fields)?;
            Ok(node)
        })
        .collect()
}

fn bounded_count(value: Value, field: &str, maximum: usize) -> Result<usize, String> {
    let value = count(value, field)?;
    if value <= maximum {
        Ok(value)
    } else {
        Err(format!("render {field} must be at most {maximum}"))
    }
}

fn rule_status(value: Option<Value>) -> Result<Option<RuleStatus>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(mut fields)) => {
            let status = RuleStatus {
                tone: tone(take(&mut fields, "tone")?)?,
                subject: string(take(&mut fields, "subject")?, "subject")?,
                detail: optional_string(fields.remove("detail"), "detail")?,
            };
            finish(fields)?;
            Ok(Some(status))
        }
        Some(_) => Err("rule status must be an object or null".to_string()),
    }
}

fn tone(value: Value) -> Result<Tone, String> {
    match string(value, "tone")?.as_str() {
        "success" => Ok(Tone::Success),
        "info" => Ok(Tone::Info),
        "warn" => Ok(Tone::Warn),
        "error" => Ok(Tone::Error),
        "muted" => Ok(Tone::Muted),
        "prompt" => Ok(Tone::Prompt),
        other => Err(format!("unknown tone: {other}")),
    }
}

fn level(value: Value) -> Result<Level, String> {
    match string(value, "level")?.as_str() {
        "title" => Ok(Level::Title),
        "section" => Ok(Level::Section),
        other => Err(format!("unknown heading level: {other}")),
    }
}

fn align(value: Value) -> Result<Align, String> {
    match string(value, "align")?.as_str() {
        "start" => Ok(Align::Start),
        "end" => Ok(Align::End),
        other => Err(format!("unknown column alignment: {other}")),
    }
}

fn emphasis(value: Value) -> Result<StatusEmphasis, String> {
    match string(value, "emphasis")?.as_str() {
        "marker" => Ok(StatusEmphasis::Marker),
        "subject" => Ok(StatusEmphasis::Subject),
        other => Err(format!("unknown status emphasis: {other}")),
    }
}

/// Remove a required field by name, or report it missing.
fn take(fields: &mut Map<String, Value>, name: &str) -> Result<Value, String> {
    fields
        .remove(name)
        .ok_or_else(|| format!("missing render field: {name}"))
}

/// Any key left after every known field was removed is one the engine does not understand.
fn finish(fields: Map<String, Value>) -> Result<(), String> {
    match fields.keys().next() {
        Some(key) => Err(format!("unknown render field: {key}")),
        None => Ok(()),
    }
}

fn array(value: Value, field: &str) -> Result<Vec<Value>, String> {
    match value {
        Value::Array(values) => Ok(values),
        _ => Err(format!("render field {field} must be a list")),
    }
}

fn string(value: Value, field: &str) -> Result<String, String> {
    match value {
        Value::String(value) => Ok(value),
        _ => Err(format!("render field {field} must be a string")),
    }
}

fn optional_string(value: Option<Value>, field: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => string(value, field).map(Some),
    }
}

fn boolean(value: Value, field: &str) -> Result<bool, String> {
    match value {
        Value::Bool(value) => Ok(value),
        _ => Err(format!("render field {field} must be a boolean")),
    }
}

fn count(value: Value, field: &str) -> Result<usize, String> {
    value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| format!("render field {field} must be a non-negative integer"))
}

fn number(value: Value, field: &str) -> Result<f64, String> {
    value
        .as_f64()
        .ok_or_else(|| format!("render field {field} must be a number"))
}

fn optional_number(value: Option<Value>, field: &str) -> Result<Option<f64>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => number(value, field).map(Some),
    }
}

fn strings(value: Value, field: &str) -> Result<Vec<String>, String> {
    array(value, field)?
        .into_iter()
        .map(|value| string(value, field))
        .collect()
}

fn indices(value: Value, field: &str) -> Result<Vec<usize>, String> {
    array(value, field)?
        .into_iter()
        .map(|value| count(value, field))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_str(json: &str) -> Result<Vec<Element>, String> {
        let value: Value = serde_json::from_str(json).map_err(|error| error.to_string())?;
        decode(value)
    }

    #[test]
    fn decodes_a_heading() {
        let elements = decode_str(
            r#"{"v":3,"elements":[{"kind":"heading","text":"Runtime","level":"title"}]}"#,
        )
        .unwrap();
        assert!(
            matches!(&elements[0], Element::Heading { level: Level::Title, text } if text == "Runtime")
        );
    }

    #[test]
    fn decodes_every_widget_kind() {
        // One of each widget variant, so a field-name drift between the PHP encoder and this decoder
        // fails here rather than silently at render time.
        let json = r#"{"v":3,"elements":[
            {"kind":"spinner","message":"m"},
            {"kind":"progress","message":"m","ratio":0.42},
            {"kind":"input_field","label":"l","value":"v","cursor":1,"mask":false},
            {"kind":"confirm","label":"l","value":true},
            {"kind":"choice_list","label":"l","items":["a","b"],"active":0,"filter":null},
            {"kind":"multi_choice_list","label":"l","items":["a","b"],"active":1,"selected":[0]},
            {"kind":"number_field","label":"l","value":"4","min":1,"max":16,"step":1},
            {"kind":"path_field","label":"l","value":"src/","cursor":4,"completions":["src/a"]},
            {"kind":"tree","nodes":[{"label":"n","depth":0,"expandable":true,"expanded":true}],"cursor":0}
        ]}"#;
        assert_eq!(decode_str(json).unwrap().len(), 9);
    }

    #[test]
    fn a_spinner_carries_no_frame_and_decodes_at_frame_zero() {
        // The engine owns the spinner's clock; the wire carries only the message.
        let elements =
            decode_str(r#"{"v":3,"elements":[{"kind":"spinner","message":"m"}]}"#).unwrap();
        assert!(matches!(&elements[0], Element::Spinner { message, frame: 0 } if message == "m"));

        let error =
            decode_str(r#"{"v":3,"elements":[{"kind":"spinner","message":"m","frame":3}]}"#)
                .unwrap_err();
        assert!(error.contains("unknown render field: frame"), "{error}");
    }

    #[test]
    fn refuses_the_previous_wire_version() {
        let error = decode_str(r#"{"v":2,"elements":[]}"#).unwrap_err();
        assert!(error.contains("version 2"), "{error}");
    }

    #[test]
    fn refuses_an_unknown_version_without_panicking() {
        let error = decode_str(r#"{"v":99,"elements":[]}"#).unwrap_err();
        assert!(error.contains("version 99"), "{error}");
    }

    #[test]
    fn refuses_an_unknown_kind() {
        let error = decode_str(r#"{"v":3,"elements":[{"kind":"widget9000"}]}"#).unwrap_err();
        assert!(error.contains("widget9000"), "{error}");
    }

    #[test]
    fn refuses_an_unknown_field() {
        let error = decode_str(
            r#"{"v":3,"elements":[{"kind":"confirm","label":"l","value":true,"extra":1}]}"#,
        )
        .unwrap_err();
        assert!(error.contains("unknown render field: extra"), "{error}");
    }

    #[test]
    fn refuses_a_missing_field() {
        let error =
            decode_str(r#"{"v":3,"elements":[{"kind":"confirm","label":"l"}]}"#).unwrap_err();
        assert!(error.contains("missing render field: value"), "{error}");
    }

    #[test]
    fn decodes_styled_text_spans() {
        let elements = decode_str(
            r#"{"v":3,"elements":[{"kind":"child","text":{"spans":[{"text":"desk","role":"accent"},{"text":" 3 open","role":"muted"}]}}]}"#,
        )
        .unwrap();
        let Element::Child { text } = &elements[0] else {
            panic!("a child");
        };

        assert_eq!(text.text, "desk 3 open");
        assert_eq!(
            text.parts().unwrap(),
            vec![("desk", Role::Accent), (" 3 open", Role::Muted)]
        );
    }

    #[test]
    fn refuses_an_unknown_role_and_empty_spans() {
        let unknown = decode_str(
            r#"{"v":3,"elements":[{"kind":"child","text":{"spans":[{"text":"x","role":"neon"}]}}]}"#,
        )
        .unwrap_err();
        assert!(
            unknown.contains("unknown render text role: neon"),
            "{unknown}"
        );

        let empty =
            decode_str(r#"{"v":3,"elements":[{"kind":"child","text":{"spans":[]}}]}"#).unwrap_err();
        assert!(empty.contains("must not be empty"), "{empty}");
    }

    #[test]
    fn decodes_a_nested_layout() {
        let elements = decode_str(
            r#"{"v":3,"elements":[{"kind":"layout","direction":"column","gap":1,"children":[
                {"size":{"fixed":2},"element":{"kind":"layout","direction":"row","gap":0,"children":[
                    {"size":{"grow":1},"element":{"kind":"child","text":{"text":"a","muted":false}}}
                ]}},
                {"size":{"grow":3},"element":{"kind":"child","text":{"text":"b","muted":false}}}
            ]}]}"#,
        )
        .unwrap();
        let Element::Layout {
            direction: Direction::Column,
            gap: 1,
            children,
        } = &elements[0]
        else {
            panic!("a column layout");
        };

        assert_eq!(children[0].0, Size::Fixed(2));
        assert!(matches!(
            children[0].1,
            Element::Layout {
                direction: Direction::Row,
                ..
            }
        ));
        assert_eq!(children[1].0, Size::Grow(3));
    }

    #[test]
    fn accepts_resource_limits_and_refuses_one_over() {
        let layout = |gap| {
            format!(
                r#"{{"v":3,"elements":[{{"kind":"layout","direction":"row","gap":{gap},"children":[]}}]}}"#
            )
        };
        assert!(decode_str(&layout(MAX_GAP)).is_ok());
        assert_eq!(
            decode_str(&layout(MAX_GAP + 1)).unwrap_err(),
            format!("render gap must be at most {MAX_GAP}")
        );

        let tree = |depth| {
            format!(
                r#"{{"v":3,"elements":[{{"kind":"tree","nodes":[{{"label":"n","depth":{depth},"expandable":false,"expanded":false}}],"cursor":0}}]}}"#
            )
        };
        assert!(decode_str(&tree(MAX_TREE_DEPTH)).is_ok());
        assert_eq!(
            decode_str(&tree(MAX_TREE_DEPTH + 1)).unwrap_err(),
            format!("render tree depth must be at most {MAX_TREE_DEPTH}")
        );
    }

    #[test]
    fn decoded_elements_are_normalized_once_before_the_caller_stores_them() {
        let elements = decode_str(
            r#"{"v":3,"elements":[{"kind":"layout","direction":"column","gap":0,"children":[{"size":{"fit":true},"element":{"kind":"line","text":{"text":"first\nsecond","muted":false}}},{"size":{"fit":true},"element":{"kind":"spinner","message":"spin\tning"}}]}]}"#,
        )
        .unwrap();
        let Element::Layout { children, .. } = &elements[0] else {
            panic!("{elements:?}");
        };
        let Element::Line { text } = &children[0].1 else {
            panic!("{children:?}");
        };
        let Element::Spinner { message, .. } = &children[1].1 else {
            panic!("{children:?}");
        };

        assert_eq!(text.text, "first second");
        assert_eq!(message, "spin ning");
    }

    #[test]
    fn decodes_plain_and_styled_lines_and_refuses_extra_fields() {
        let decoded = decode_str(
            r#"{"v":3,"elements":[{"kind":"line","text":{"text":"q quit","muted":false}},{"kind":"line","text":{"spans":[{"text":"q","role":"accent"},{"text":" quit","role":"muted"}]}}]}"#,
        )
        .unwrap();

        for element in &decoded {
            let Element::Line { text } = element else {
                panic!("{decoded:?}");
            };
            assert_eq!(text.text, "q quit");
        }

        let extra = decode_str(
            r#"{"v":3,"elements":[{"kind":"line","text":{"text":"x","muted":false},"glyph":"-"}]}"#,
        )
        .unwrap_err();
        assert!(extra.contains("glyph"), "{extra}");
    }

    #[test]
    fn decodes_a_fit_size() {
        let decoded = decode_str(
            r#"{"v":3,"elements":[{"kind":"layout","direction":"column","gap":0,"children":[{"size":{"fit":true},"element":{"kind":"child","text":{"text":"x","muted":false}}}]}]}"#,
        )
        .unwrap();

        let Element::Layout { children, .. } = &decoded[0] else {
            panic!("{decoded:?}");
        };
        assert_eq!(children[0].0, Size::Fit);
    }

    #[test]
    fn refuses_layouts_nested_past_the_cap_and_bad_sizes() {
        let mut nested = r#"{"kind":"child","text":{"text":"x","muted":false}}"#.to_string();
        for _ in 0..=MAX_LAYOUT_DEPTH {
            nested = format!(
                r#"{{"kind":"layout","direction":"row","gap":0,"children":[{{"size":{{"grow":1}},"element":{nested}}}]}}"#
            );
        }
        let deep = decode_str(&format!(r#"{{"v":3,"elements":[{nested}]}}"#)).unwrap_err();
        assert!(deep.contains("nest deeper than 16"), "{deep}");

        let both = decode_str(
            r#"{"v":3,"elements":[{"kind":"layout","direction":"row","gap":0,"children":[{"size":{"grow":1,"fixed":2},"element":{"kind":"child","text":{"text":"x","muted":false}}}]}]}"#,
        )
        .unwrap_err();
        assert!(both.contains("exactly one of"), "{both}");

        for size in [
            r#"{"fit":false}"#,
            r#"{"fit":1}"#,
            r#"{"fit":true,"grow":1}"#,
            r#"{"fit":true,"fixed":1}"#,
        ] {
            let refused = decode_str(&format!(
                r#"{{"v":3,"elements":[{{"kind":"layout","direction":"row","gap":0,"children":[{{"size":{size},"element":{{"kind":"child","text":{{"text":"x","muted":false}}}}}}]}}]}}"#
            ))
            .unwrap_err();
            assert!(refused.contains("{\"fit\": true}"), "{size}: {refused}");
        }

        let huge = decode_str(
            r#"{"v":3,"elements":[{"kind":"layout","direction":"row","gap":0,"children":[{"size":{"fixed":70000},"element":{"kind":"child","text":{"text":"x","muted":false}}}]}]}"#,
        )
        .unwrap_err();
        assert!(huge.contains("at most 65535"), "{huge}");
    }
}
