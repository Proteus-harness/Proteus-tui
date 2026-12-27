//! LSP error rows for file writes and edits.

use std::hash::{Hash, Hasher};

use indexmap::IndexMap;
use opencode_ui::theme::Paints;
use opentui::prelude::*;
use serde_json::Value;

use crate::routes::session::messages::list::Context;

#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostic {
    pub line: f64,
    pub character: f64,
    pub message: String,
}

/// `parseDiagnostics`: the first three errors (severity 1) the tool's metadata lists for `path`.
pub fn parse(diagnostics: Option<&Value>, path: &str) -> Vec<Diagnostic> {
    Visible::read(diagnostics, path).owned()
}

/// The errors as lines of error text, or `None` when there are none; `paints` restyles them.
pub fn view(cx: &Context<'_>, metadata: &IndexMap<String, Value>, path: &str, paints: &Paints) -> Option<View> {
    Visible::read(metadata.get("diagnostics"), path).view(cx, paints)
}

/// The displayed prefix, borrowed for one update. Neither card caches the workspace report.
pub(super) struct Visible<'a>([Option<(f64, f64, &'a str)>; 3]);

impl Hash for Visible<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.map(|row| row.map(|(line, col, message)| (line.to_bits(), col.to_bits(), message))).hash(state);
    }
}

impl<'a> Visible<'a> {
    pub(super) fn read(diagnostics: Option<&'a Value>, path: &str) -> Self {
        let Some(Value::Array(items)) = diagnostics.and_then(Value::as_object).and_then(|files| files.get(path)) else {
            return Self([None; 3]);
        };
        let mut errors = items.iter().filter_map(|item| {
            let item = item.as_object()?;
            let range = item.get("range").and_then(Value::as_object)?;
            // Warnings and hints do not contribute rows. Once a range is present,
            // classify severity before walking its start or looking up a message.
            if item.get("severity").and_then(Value::as_f64) != Some(1.0) {
                return None;
            }
            let start = range.get("start").and_then(Value::as_object)?;
            let finite = |key: &str| start.get(key).and_then(opencode_ui::tool_info::finite_number);
            let message = item.get("message").and_then(Value::as_str).filter(|message| !message.is_empty())?;
            Some((finite("line")?, finite("character")?, message))
        });
        Self(std::array::from_fn(|_| errors.next()))
    }

    pub(super) fn owned(&self) -> Vec<Diagnostic> {
        self.0
            .into_iter()
            .flatten()
            .map(|(line, character, message)| Diagnostic { line, character, message: message.to_owned() })
            .collect()
    }

    pub(super) fn matches_owned(&self, owned: &[Diagnostic]) -> bool {
        let rows = self.0.into_iter().flatten();
        rows.clone().count() == owned.len()
            && rows.zip(owned).all(|((line, character, message), diagnostic)| {
                line == diagnostic.line && character == diagnostic.character && message == diagnostic.message
            })
    }

    pub(super) fn view(&self, cx: &Context<'_>, paints: &Paints) -> Option<View> {
        self.0[0]?;
        let column = View::new(cx.app).column();
        for (line, character, message) in self.0.into_iter().flatten() {
            let line = format!(
                "Error [{}:{}] {}",
                super::dispatch::number(line + 1.0),
                super::dispatch::number(character + 1.0),
                message
            );
            let text = Text::new(cx.app, line);
            column.add(&text);
            paints.add(cx.theme, move |theme| {
                text.fg(theme.text.feedback.error.base);
            });
        }
        Some(column)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn warning_runs_and_incomplete_rows_do_not_hide_later_errors() {
        let range = json!({ "start": { "line": 3.25, "character": -0.0 } });
        let mut rows = vec![json!({ "severity": 2, "message": "ordinary warning", "range": range }); 512];
        rows.extend([
            json!({ "severity": 1, "message": "missing range" }),
            json!({ "severity": "1", "message": "wrong severity type", "range": range }),
            json!({ "severity": 1.0, "message": "first", "range": range }),
            json!({ "severity": 1, "message": "", "range": range }),
            json!({ "severity": 1, "message": "missing start", "range": {} }),
            json!({ "severity": 1, "message": "second", "range": range }),
        ]);
        let payload = json!({ "/p/a.rs": rows });
        let parsed = parse(Some(&payload), "/p/a.rs");
        assert_eq!(parsed.iter().map(|row| row.message.as_str()).collect::<Vec<_>>(), ["first", "second"]);
        assert_eq!((parsed[0].line, parsed[0].character.to_bits()), (3.25, (-0.0_f64).to_bits()));
    }

    #[test]
    fn only_the_first_three_errors_of_the_file_show() {
        let error = |line: u32, message: &str| json!({ "severity": 1, "message": message, "range": { "start": { "line": line, "character": 4 } } });
        let diagnostics = json!({
            "/p/a.rs": [
                error(0, "first"),
                { "severity": 2, "message": "warning", "range": { "start": { "line": 1, "character": 0 } } },
                error(2, ""),
                { "severity": 1, "message": "no range" },
                error(3, "second"),
                error(4, "third"),
                error(5, "fourth"),
            ],
            "/p/b.rs": [error(9, "other file")],
        });
        let parsed = parse(Some(&diagnostics), "/p/a.rs");
        let messages: Vec<_> = parsed.iter().map(|item| item.message.as_str()).collect();
        assert_eq!(messages, ["first", "second", "third"]);
        assert_eq!((parsed[1].line, parsed[1].character), (3.0, 4.0));
        assert!(parse(Some(&diagnostics), "/p/c.rs").is_empty());
        assert!(parse(Some(&json!([])), "/p/a.rs").is_empty());
        assert!(parse(None, "/p/a.rs").is_empty());
    }
}
