//! Plain-text conversion at terminal input and output boundaries.
use std::borrow::Cow;

use memchr::memchr2_iter;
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

/// Strip terminal sequences, retaining the original storage when no sequence can start.
pub(crate) fn strip_ansi<'a>(text: impl Into<Cow<'a, str>>) -> Cow<'a, str> {
    let text = text.into();
    if has_ansi(&text) { Cow::Owned(strip_ansi_sequences(&text)) } else { text }
}

pub(crate) fn has_ansi(text: &str) -> bool {
    let bytes = text.as_bytes();
    // In valid UTF-8 every C1 sequence starter is encoded as C2 followed by one of these bytes.
    // Check only possible starters; the same OpenTUI parser still handles all escape forms.
    for (seen, at) in memchr2_iter(b'\x1b', 0xc2, bytes).enumerate() {
        if bytes[at] == b'\x1b' || matches!(bytes[at + 1], 0x90 | 0x98 | 0x9b | 0x9d..=0x9f) {
            return true;
        }
        // Dense non-controls such as non-breaking spaces and © make byte-by-byte
        // search resumptions expensive. The two-byte character just tested was not a starter.
        if seen == 15 {
            let rest = &text[at + 2..];
            return ['\x1b', '\u{90}', '\u{98}', '\u{9b}', '\u{9d}', '\u{9e}', '\u{9f}']
                .iter()
                .any(|&c| rest.contains(c));
        }
    }
    false
}

/// Remove terminal sequences before normalizing line endings. Plain owned text without CR passes through.
pub(crate) fn plain<'a>(text: impl Into<Cow<'a, str>>) -> String {
    unix_lines(strip_ansi(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_free_text_keeps_borrowed_and_owned_storage() {
        let borrowed = "test log 🦀 © naïve\n\u{9c}";
        assert!(matches!(strip_ansi(borrowed), Cow::Borrowed(shown) if shown.as_ptr() == borrowed.as_ptr()));
        let owned = borrowed.to_owned();
        let pointer = owned.as_ptr();
        assert!(matches!(strip_ansi(owned), Cow::Owned(shown) if shown.as_ptr() == pointer && shown == borrowed));
    }

    #[test]
    fn sequence_starters_and_line_endings_match_the_native_parser() {
        let ends = ["", "\r\n", "\x07done", "\x1b\\🧭", "\u{9c}done", "\x1b[0m\r"];
        for starter in (0x80..=0xbf).filter_map(char::from_u32).chain(['\x1b']) {
            for data in ["", "[31m", "(B", "Ppayload", "31m", "title\r\nα"] {
                for end in ends {
                    let text = format!("β\r\n{starter}{data}{end}");
                    let expected = strip_ansi_sequences(&text);
                    assert_eq!(strip_ansi(text.as_str()), expected);
                    assert_eq!(plain(text), unix_lines(expected));
                }
            }
        }
    }

    #[test]
    fn dense_unicode_still_detects_a_late_escape() {
        let lead = "©\u{a0}£".repeat(512);
        assert!(!has_ansi(&lead));
        for suffix in ["\x1b[0mok", "\u{9b}31mok", "\u{9d}title\x07ok"] {
            let text = format!("{lead}{suffix}");
            assert_eq!(strip_ansi(&text), format!("{lead}ok"));
        }
    }

    #[test]
    fn borrowed_and_owned_lines_preserve_utf8_and_blank_lines() {
        let input = "α\r\n\r\n🙂\rβ\r";
        let output = "α\n\n🙂\nβ\n";
        assert_eq!(unix_lines(input), output);
        assert_eq!(unix_lines(input.to_owned()), output);
        assert_eq!(unix_lines(""), "");
        let plain = String::from("α\n🙂");
        let pointer = plain.as_ptr();
        let normalized = unix_lines(plain);
        assert_eq!(normalized.as_ptr(), pointer);
    }
}
