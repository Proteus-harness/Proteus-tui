use std::{borrow::Cow, cell::Cell};

const REDACTED: &str = "[REDACTED]";

/// A group counts the thought without building or looking through its body.
/// Removing one placeholder can hide the entire text only if that is all it contains.
pub(in crate::routes::session) fn visible(text: &str) -> bool {
    !matches!(text.trim(), "" | REDACTED)
}

/// The trimmed visible thought, borrowing the slices on either side of the first hidden marker.
#[derive(Clone, Copy)]
pub(in crate::routes::session) struct Shown<'a> {
    pub(super) before: &'a str,
    pub(super) after: &'a str,
}

impl<'a> Shown<'a> {
    pub(in crate::routes::session) fn is_empty(self) -> bool {
        self.before.is_empty() && self.after.is_empty()
    }

    /// The suffix if the current Markdown is a prefix extending to (or past) the split.
    /// If its prefix ends before a real split, the caller still replaces the source in one operation.
    pub(super) fn tail_after(self, current: &str) -> Option<&'a str> {
        if self.after.is_empty() {
            // Keep the cheap equality check on ordinary, already-painted Markdown.
            if self.before == current {
                return Some("");
            }
            return self.before.strip_prefix(current);
        }
        self.after.strip_prefix(current.strip_prefix(self.before)?)
    }

    pub(super) fn into_cow(self) -> Cow<'a, str> {
        if self.after.is_empty() {
            return self.before.into();
        }
        let mut joined = String::with_capacity(self.before.len() + self.after.len());
        joined.push_str(self.before);
        joined.push_str(self.after);
        joined.into()
    }
}

/// Remove only the first OpenRouter placeholder. A placeholder at either edge leaves one slice.
pub(in crate::routes::session) fn shown(text: &str) -> Shown<'_> {
    let Some(marker) = memchr::memmem::find(text.as_bytes(), REDACTED.as_bytes()) else {
        return Shown { before: text.trim(), after: "" };
    };
    remove_redaction(text, marker)
}

fn remove_redaction(text: &str, marker: usize) -> Shown<'_> {
    // The matched marker is ASCII, so both offsets are UTF-8 boundaries.
    let before = text[..marker].trim_start();
    let after = text[marker + REDACTED.len()..].trim_end();
    let (before, after) = if before.is_empty() {
        (after.trim_start(), "")
    } else if after.is_empty() {
        (before.trim_end(), "")
    } else {
        (before, after)
    };
    Shown { before, after }
}

/// The last displayed source was certified as a prefix of text with no hidden marker.
#[derive(Default)]
pub(in crate::routes::session) struct ShownStream(Cell<bool>);

impl ShownStream {
    /// Returns the current display and its append suffix, without rescanning a known clean prefix.
    pub(in crate::routes::session) fn project<'a>(
        &self,
        text: &'a str,
        current: &str,
    ) -> (Shown<'a>, Option<&'a str>) {
        let text = text.trim();
        let check_append = self.0.get() && current.len() >= 128;
        if check_append && let Some(tail) = text.strip_prefix(current) {
            let display = Shown { before: text, after: "" };
            if tail.is_empty() {
                return (display, Some(tail));
            }
            // An incomplete marker at the end of the checked prefix can complete in the new chunk.
            let start = text.floor_char_boundary(current.len().saturating_sub(REDACTED.len() - 1));
            if let Some(marker) = memchr::memmem::find(&text.as_bytes()[start..], REDACTED.as_bytes()) {
                self.0.set(false);
                let display = remove_redaction(text, start + marker);
                return (display, display.tail_after(current));
            }
            return (display, Some(tail));
        }

        let display = shown(text);
        // Removing a marker always shortens the trimmed input.
        let clean = display.before.len() == text.len();
        let suffix = if check_append && clean { None } else { display.tail_after(current) };
        // An attempted replacement of other text is not itself a proof. In particular, a write
        // that leaves the old Markdown intact must not let us skip scanning a different prefix.
        // An unavailable source read is represented by an empty string by the widget.
        self.0.set(!current.is_empty() && clean && suffix.is_some());
        (display, suffix)
    }
}

/// A folded group needs only the title of its newest shown thought, never a copy of every thought body.
pub(in crate::routes::session) fn header_summary(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(after) = text.strip_prefix(REDACTED) {
        return summary(after);
    }
    if !text.starts_with('*') {
        return None;
    }
    if let Some(title) = title(text).filter(|title| !title.contains(REDACTED)) {
        // This header already ends at a known paragraph boundary. Removing a placeholder later in
        // the text cannot change it.
        return Some(title.to_owned());
    }
    // A placeholder inside the heading, its markers, or its blank line may affect recognition.
    summary(&shown(text).into_cow())
}

pub(super) fn summary(content: &str) -> Option<String> {
    title(content).map(str::to_owned)
}

fn title(content: &str) -> Option<&str> {
    let rest = content.trim().strip_prefix("**")?;
    let end = rest.find(['*', '\n'])?;
    let after = rest[end..].strip_prefix("**")?;
    if end == 0 {
        return None;
    }
    let closed = after.is_empty()
        || after.starts_with("\n\n")
        || after.starts_with("\r\n\r\n")
        || after.starts_with("\n\r\n")
        || after.starts_with("\r\n\n");
    closed.then(|| rest[..end].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_group_headings_follow_displayed_text() {
        let cases = [
            (" **Check π**\n\nbody [REDACTED] tail", Some("Check π")),
            ("[REDACTED]  **Check π**\r\n\r\nbody", Some("Check π")),
            ("**Check[REDACTED]π**", Some("Checkπ")),
            ("*[REDACTED]*title**", Some("title")),
            ("**title*[REDACTED]*", Some("title")),
            ("**title**\r\n[REDACTED]\nbody", Some("title")),
            ("**title**[REDACTED]", Some("title")),
            ("**title**\nbody", None),
            ("body [REDACTED] **title**", None),
            ("[REDACTED] [REDACTED] **title**", None),
            ("**[REDACTED]**", None),
            ("** [REDACTED] **", Some("")),
            ("\u{2003}[REDACTED]  ", None),
        ];
        for (raw, expected) in cases {
            assert_eq!(header_summary(raw).as_deref(), expected, "{raw:?}");
            assert_eq!(visible(raw), !shown(raw).is_empty(), "{raw:?}");
        }
    }

    #[test]
    fn borrow_only_a_contiguous_suffix_after_the_marker() {
        let body = shown("  aπ[REDACTED]βγ  ");
        assert_eq!(body.tail_after("aπβγ"), Some(""));
        assert_eq!(body.tail_after("aπβ"), Some("γ"));
        assert_eq!(body.tail_after("aπ"), Some("βγ"));
        assert_eq!(body.tail_after("a"), None);
        assert_eq!(body.tail_after("aπ[REDACTED]"), None);
        assert_eq!(body.tail_after("aπβγ!"), None);
        assert_eq!(shown("[REDACTED]  γδ ").tail_after("γ"), Some("δ"));
        assert_eq!(shown(" aπ [REDACTED] ").tail_after("a"), Some("π"));
    }


    #[test]
    fn stream_detects_a_redaction_split_across_utf8_chunks() {
        let stream = ShownStream::default();
        let previous = format!(" {}[REDAC", "λφ".repeat(100));
        let (first, first_tail) = stream.project(&previous, "");
        assert_eq!(first_tail, Some(previous.trim()));
        let shown = first.into_cow();
        assert_eq!(stream.project(&previous, &shown).1, Some(""));
        let next = format!("{previous}TED]но [REDACTED]!");
        let (second, _) = stream.project(&next, &shown);
        assert_eq!(second.into_cow(), format!("{}но [REDACTED]!", "λφ".repeat(100)));
    }

    #[test]
    fn a_failed_replacement_cannot_certify_the_old_marked_source() {
        let stream = ShownStream::default();
        let old = format!("{}[REDACTED] suffix", "x".repeat(700));
        let replacement = "a".repeat(700);
        assert_eq!(stream.project(&replacement, &old).1, None);
        let extended = format!("{old}, next update");
        let (shown, _) = stream.project(&extended, &old);
        assert_eq!(shown.into_cow(), extended.replacen("[REDACTED]", "", 1));
    }

    #[test]
    fn summary_and_visibility_match_rendered_body_for_marker_boundaries() {
        let fragments = ["", "*", "**", "h", "π😀", "  ", "\u{2003}", "\r", "\n", "\r\n", "\n\n", REDACTED];
        for a in fragments {
            for b in fragments {
                for c in fragments {
                    for d in fragments {
                        for e in fragments {
                            let text = format!("{a}{b}{c}{d}{e}");
                            let body = shown(&text).into_cow();
                            assert_eq!(body, text.replacen(REDACTED, "", 1).trim(), "{text:?}");
                            assert_eq!(visible(&text), !body.is_empty(), "{text:?}");
                            assert_eq!(header_summary(&text), summary(&body), "{text:?}");
                        }
                    }
                }
            }
        }
    }
}
