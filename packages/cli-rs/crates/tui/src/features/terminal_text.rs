//! Plain-text conversion at terminal input and output boundaries.
use std::borrow::Cow;

use opentui::input::strip_ansi_sequences;

/// `text` with each CRLF and lone CR as LF, in one pass, and moved through untouched when it has neither.
pub(crate) fn unix_lines(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    let mut pieces = text.split('\r');
    let mut out = String::with_capacity(text.len());
    out.push_str(pieces.next().unwrap_or_default());
    for piece in pieces {
        out.push('\n');
        out.push_str(piece.strip_prefix('\n').unwrap_or(piece));
    }
    out
}

/// Remove terminal sequences before normalizing line endings. Plain owned text without CR passes through.
pub(crate) fn plain<'a>(text: impl Into<Cow<'a, str>>) -> String {
    let text = text.into();
    // Only an escape or a C1 control starts a sequence `strip_ansi_sequences` removes.
    let escaped =
        ['\x1b', '\u{90}', '\u{98}', '\u{9b}', '\u{9d}', '\u{9e}', '\u{9f}'].iter().any(|c| text.contains(*c));
    unix_lines(if escaped { strip_ansi_sequences(&text) } else { text.into_owned() })
}
