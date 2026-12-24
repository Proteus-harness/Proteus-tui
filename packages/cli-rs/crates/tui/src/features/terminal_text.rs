//! Plain-text conversion at terminal input and output boundaries.
use std::borrow::Cow;

use opentui::input::strip_ansi_sequences;

/// Normalize CRLF and lone CR without copying borrowed input before writing the normalized text.
pub(crate) fn unix_lines<'a>(text: impl Into<Cow<'a, str>>) -> String {
    let text = text.into();
    let Some((first, rest)) = text.split_once('\r') else {
        return text.into_owned();
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(first);
    for piece in rest.split('\r') {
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
    if escaped { unix_lines(strip_ansi_sequences(&text)) } else { unix_lines(text) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_and_owned_lines_preserve_utf8_and_blank_lines() {
        let input = "α\r\n\r\n🙂\rβ\r";
        let output = "α\n\n🙂\nβ\n";
        assert_eq!(unix_lines(input), output);
        assert_eq!(unix_lines(input.to_owned()), output);
        assert_eq!(unix_lines(""), "");
        let plain = String::from("α\n🙂");
        let pointer = plain.as_ptr();
        assert_eq!(unix_lines(plain).as_ptr(), pointer);
    }
}
