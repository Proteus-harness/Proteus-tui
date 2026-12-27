//! Keep inputs on the tool line. Only materialize a result when that call is open.
use super::dispatch::{Inline, InlineTool, Props, Status};
use super::inline;
use super::output::{Panel, one_line};
use crate::features::terminal_text::strip_ansi;
use crate::prelude::*;
use crate::routes::session::messages::list::{Context, RowEvent};
use opencode_ui::tool_info::{ToolInput, ToolKind};
use serde_json::Value;
use std::borrow::Cow;

const COMPACT_BYTES: usize = 768;

/// Whether the output could fit before JSON string escaping. The byte writer alone cannot stop serde_json from
/// looking for escapes through a long string (or object key) before its first write. A lower bound keeps that work
/// within the preview budget, while serde_json still makes the exact decision for escapes and numbers.
fn fits_compact(value: &Value, left: &mut usize) -> bool {
    fn fits(left: &mut usize, bytes: usize) -> bool {
        match left.checked_sub(bytes) {
            Some(remaining) => {
                *left = remaining;
                true
            }
            None => false,
        }
    }
    match value {
        Value::Null => fits(left, 4),
        Value::Bool(value) => fits(left, if *value { 4 } else { 5 }),
        Value::Number(_) => fits(left, 1),
        Value::String(text) => fits(left, text.len() + 2),
        Value::Array(values) => {
            fits(left, 2 + values.len().saturating_sub(1)) && values.iter().all(|value| fits_compact(value, left))
        }
        Value::Object(entries) => {
            fits(left, 2 + entries.len().saturating_sub(1))
                && entries.iter().all(|(key, value)| fits(left, key.len() + 3) && fits_compact(value, left))
        }
    }
}

/// Avoid formatting huge arrays or nested JSON in a collapsed transcript.
fn compact<'a>(value: &Value, bytes: &'a mut [u8; COMPACT_BYTES]) -> Cow<'a, str> {
    let mut left = COMPACT_BYTES;
    if !fits_compact(value, &mut left) {
        return Cow::Borrowed("…");
    }
    let mut out = std::io::Cursor::new(bytes.as_mut_slice());
    if serde_json::to_writer(&mut out, value).is_err() {
        return Cow::Borrowed("…");
    }
    let len = out.position() as usize;
    String::from_utf8_lossy(&bytes[..len])
}

fn printable_prefix(text: &str, bytes: usize) -> bool {
    text.as_bytes()[..text.len().min(bytes)].iter().all(|byte| (b' '..=b'~').contains(byte))
}

/// Only call after proving that the bytes through the first overflow are printable ASCII.
fn push_ascii_preview(out: &mut String, text: &str, width: usize) {
    if text.len() <= width {
        out.push_str(text);
    } else {
        out.push_str(&text[..width - 1]);
        out.push('…');
    }
}

/// Session IDs come first so the user can tell otherwise identical polls
/// apart even in a narrow pane. Keep 0, false and non-empty control input.
fn summary(name: &str, input: ToolInput<'_>, hide_code: bool) -> String {
    // Look up the ID separately: it may be after the last field that fits.
    let session = input.get("session_id").value().map(|value| ("session_id", value));
    let fields = input
        .iter()
        .map(|(key, value)| (key.as_str(), value))
        .filter(|(key, _)| *key != "session_id" && (!hide_code || *key != "code"));
    let mut out = String::new();
    for (index, (key, value)) in session
        .into_iter()
        .chain(fields)
        .filter(|(_, value)| !value.is_null() && value.as_str() != Some(""))
        .take(17)
        .enumerate()
    {
        if index == 0 {
            let estimated = key.len().min(80) + value.as_str().map_or(8, |text| text.len().min(180));
            out.reserve(name.len() + estimated + 4);
            out.push_str(name);
            out.push_str(" [");
        } else {
            out.push_str(", ");
        }
        if index == 16 {
            out.push('…');
            break;
        }
        if printable_prefix(key, 81) {
            push_ascii_preview(&mut out, key, 80);
        } else {
            out.push_str(&one_line(key, 80));
        }
        out.push('=');
        match value {
            // The first 192 printable bytes are also the first 192 characters.
            Value::String(text) if printable_prefix(text, 192) => push_ascii_preview(&mut out, text, 180),
            Value::String(text) if !text.chars().take(192).any(char::is_control) => out.push_str(&one_line(text, 180)),
            _ => out.push_str(&compact(value, &mut [0; COMPACT_BYTES])),
        };
    }
    if out.is_empty() {
        name.to_owned()
    } else {
        out.push(']');
        out
    }
}

fn fallback(props: &Props<'_>) -> Inline {
    let status = props.status();
    let tool = props.part.name.as_str();
    let icon = match status {
        Status::Error => "✗",
        Status::Unknown => "·",
        _ => "✓",
    };
    let hide_code = tool == "code_mode";
    let text = summary(if hide_code { "Code Mode" } else { tool }, props.input, hide_code);
    Inline {
        spinner: matches!(status, Status::Streaming | Status::Running),
        text,
        ..Inline::new(props, icon, tool, true)
    }
}

/// One disclosure owns the result, toggle and click handling. Tools only
/// specialize the heading; the read tool also has a separate list of paths.
pub struct Generic {
    kind: ToolKind,
    root: View,
    inline: InlineTool,
    panel: Panel,
    opened: Cell<bool>,
}

impl Generic {
    pub fn new(cx: &Context<'_>) -> Self {
        Self::for_kind(cx, ToolKind::Other)
    }

    pub(super) fn for_kind(cx: &Context<'_>, kind: ToolKind) -> Self {
        let inline = InlineTool::new(cx);
        let panel = Panel::new(cx);
        let root = View::new(cx.app).column().shrink(0.0).child(inline.root()).child(panel.root());
        Self { kind, root, inline, panel, opened: Cell::new(false) }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, _cx: &Context<'_>) {
        self.inline.restyle();
        self.panel.restyle();
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let mut inline = match self.kind {
            ToolKind::Read => inline::read(cx, props),
            ToolKind::Glob => inline::glob(cx, props),
            ToolKind::Grep => inline::grep(cx, props),
            ToolKind::WebFetch => inline::webfetch(cx, props),
            ToolKind::WebSearch => inline::websearch(cx, props),
            ToolKind::Skill => inline::skill(cx, props),
            _ => fallback(props),
        };
        if !matches!(props.status(), Status::Running | Status::Streaming) {
            inline.complete = true;
        }
        let width = cx.content_width();
        let id = &props.part.id;
        let code_mode = props.part.name == "code_mode";
        let expanded = cx.toggles.details(props.message, id);
        let open = expanded.get();
        if self.opened.replace(open) && !open {
            self.panel.close();
        }
        let limit = width.saturating_sub(8).max(1);
        let heading = strip_ansi(&inline.text);
        let short = one_line(&heading, limit);
        let long = short.as_str() != heading.as_ref();
        inline.text =
            if open && long { super::super::shell_output::collapse_command(&heading, 4, limit).0 } else { short };
        inline.clickable =
            code_mode || long || props.error().is_some() || (!props.output_is(None) && !props.output_is(Some("")));
        inline.disclosure = inline.clickable.then_some(open);
        inline.error_click = true;
        if let Some(error) = &mut inline.error {
            error.truncate(error.floor_char_boundary(512));
        }
        let key = cx.lookup.key(props.message).filter(|_| inline.clickable);
        let events = cx.events.clone();
        self.inline.on_click(move || {
            let Some(key) = key else { return };
            events.hold_for_disclosure();
            expanded.flip();
            if code_mode {
                events.send(RowEvent::Toggled { held: None, closed: 0. });
            } else {
                events.send(RowEvent::Switched(key));
            }
        });
        self.inline.set(inline);
        if open {
            let code = code_mode.then(|| ToolInput::of(&props.part.state).get("code").str()).flatten();
            self.panel.show_tool(width, props, props.error().is_some(), code);
        } else {
            self.panel.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use serde_json::json;

    #[test]
    fn session_id_survives_the_field_budget_at_the_end_of_input() {
        let mut input = IndexMap::new();
        for i in 0..20 {
            input.insert(format!("field_{i:02}"), json!(i));
        }
        input.insert("session_id".into(), json!("sess_α"));
        let shown = summary("poll", ToolInput::map(&input), false);
        assert!(shown.starts_with("poll [session_id=sess_α, field_00=0, "));
        assert!(shown.ends_with("field_14=14, …]"));
        assert!(!shown.contains("field_15"));
    }

    #[test]
    fn compact_sanitizes_no_extra_bytes_and_uses_the_original_serialized_limit() {
        let cases = [
            serde_json::Value::Null,
            json!(false),
            json!(-1.239985127e-25),
            json!("x".repeat(766)),
            json!("x".repeat(767)),
            json!("Ж".repeat(383)),
            json!("Ж".repeat(384)),
            json!({ "x": ["\n".repeat(379), {}] }),
            json!({ "x": ["\n".repeat(380), false] }),
            json!({ "x".repeat(4_096): 1 }),
            json!({ "x": [{ "nested": "x".repeat(4_096) }] }),
            json!(vec![0; 800]),
        ];
        for value in cases {
            let full = serde_json::to_string(&value).unwrap();
            assert_eq!(compact(&value, &mut [0; COMPACT_BYTES]), if full.len() <= 768 { full.as_str() } else { "…" });
        }
    }

    #[test]
    fn clipped_ascii_captions_preserve_controls_unicode_and_the_budget() {
        let ascii = "A".repeat(192);
        let fields = IndexMap::from([
            ("k".repeat(90), json!(format!("{ascii}\nnot inspected"))),
            ("unicode".into(), json!(format!("{}🙂", "Ж".repeat(181)))),
            ("control".into(), json!(format!("{}\n", &ascii[..191]))),
        ]);
        let rendered = summary("x", ToolInput::map(&fields), false);
        assert_eq!(
            rendered,
            format!(
                "x [{}…={}…, unicode={}…, control=\"{}\\n\"]",
                "k".repeat(79),
                "A".repeat(179),
                "Ж".repeat(179),
                &ascii[..191]
            )
        );
    }

    #[test]
    fn code_filter_and_empty_fields_do_not_hide_control_values() {
        let input = json!({"code":"large script", "session_id":"", "flag": false, "count":0, "empty":null});
        let input = ToolInput::json(&input);
        let code = summary("Code Mode", input, true);
        assert!(code == "Code Mode [count=0, flag=false]" || code == "Code Mode [flag=false, count=0]");
        let shown = summary("tool", input, false);
        assert!(shown.contains("code=large script"));
        assert!(!shown.contains("session_id"));
    }
}
