//! Shell page retention and command previews shared by messages, tools and automation cards.

use std::borrow::Cow;

use opencode_api::client::Client;
use opencode_api::generated::{LocationQueryInput, ShellID, ShellOutputInput};
use opencode_util::text_boundary;
use opentui::input::strip_ansi_sequences;
use unicode_width::UnicodeWidthChar;

/// Output retention and request limit, in UTF-16 code units.
const LIMIT: usize = 1024 * 1024;
/// Publish progress between bounded batches if a busy shell keeps growing while it drains.
const DRAIN_PAGE_BUDGET: usize = 4;

/// Retain the tail of shell output across pages. Advance by the server cursor, not the length of the stripped display
/// text.
#[derive(Default)]
pub(crate) struct Output {
    text: String,
    /// UTF-16 length of the stripped text. Appending a page need not rescan the retained tail.
    units: usize,
    truncated: bool,
    cursor: i64,
    reading: Reading,
}

#[derive(Default, PartialEq)]
enum Reading {
    #[default]
    Idle,
    Running,
    ThenDrain,
}

/// A completed batch of shell pages.
pub(crate) struct Pages {
    chunks: Vec<String>,
    cursor: i64,
    skipped: bool,
    more: bool,
}

/// What [`Output::finish`] did with a read.
pub(crate) struct Finished {
    /// Continue draining after a concurrent request or an exhausted batch budget.
    pub(crate) again: bool,
    /// The text changed: the read found output, or skipped some.
    pub(crate) changed: bool,
}

impl Output {
    /// A row decides when its live pages apply. Only expanded, clipped pages need a new string.
    pub(crate) fn display<'a>(
        &'a self,
        printed: Option<&'a str>,
        use_page: bool,
        expanded: impl FnOnce() -> bool,
    ) -> Cow<'a, str> {
        let text = if use_page && !self.text.is_empty() { &self.text } else { printed.unwrap_or_default() };
        if use_page && self.truncated && expanded() {
            Cow::Owned(format!("[Начало вывода пропущено]\n{text}"))
        } else {
            Cow::Borrowed(text)
        }
    }

    /// Reads from the cursor; `drain` keeps reading to the end, skipping to the last [`LIMIT`] characters. `None`
    /// while a read runs: a drain asked meanwhile runs once it ends.
    pub(crate) fn start(
        &mut self,
        client: &Client,
        id: ShellID,
        directory: Option<String>,
        drain: bool,
    ) -> Option<impl Future<Output = Pages> + Send + use<>> {
        if self.reading != Reading::Idle {
            if drain {
                self.reading = Reading::ThenDrain;
            }
            return None;
        }
        self.reading = Reading::Running;
        let client = client.clone();
        let start = self.cursor;
        let location = directory.map(|directory| LocationQueryInput { directory: Some(directory) });
        Some(async move {
            let mut chunks = Vec::new();
            let mut cursor = start;
            let mut skipped = false;
            for _ in 0..DRAIN_PAGE_BUDGET {
                let input = ShellOutputInput {
                    id: id.clone(),
                    location: location.clone(),
                    cursor: Some(cursor),
                    limit: Some(LIMIT as i64),
                };
                let Ok(response) = client.shell_output(&input).await else {
                    return Pages { chunks, cursor, skipped, more: false };
                };
                let data = response.data;
                if !data.output.is_empty() {
                    chunks.push(data.output);
                }
                if data.cursor <= cursor {
                    return Pages { chunks, cursor, skipped, more: false };
                }
                cursor = data.cursor;
                if !drain || cursor >= data.size {
                    return Pages { chunks, cursor, skipped, more: false };
                }
                let tail = cursor.max(data.size - LIMIT as i64);
                if tail > cursor {
                    cursor = tail;
                    skipped = true;
                }
            }
            Pages { chunks, cursor, skipped, more: true }
        })
    }

    /// Appends the finished read.
    pub(crate) fn finish(&mut self, Pages { chunks, cursor, skipped, more }: Pages) -> Finished {
        let changed = !chunks.is_empty() || skipped && !self.truncated;
        for chunk in chunks {
            // The retained tail has already been stripped: a new page cannot continue an escape from it.
            let chunk = strip_ansi_sequences(&chunk);
            let units = chunk.encode_utf16().take(LIMIT + 1).count();
            if units == LIMIT {
                // The page fits exactly. Only discarding earlier text counts as clipping.
                self.truncated |= !self.text.is_empty();
                self.text = chunk;
                // Stripping ANSI can leave a much larger allocation than the visible page.
                self.text.shrink_to(LIMIT * 3);
                self.units = LIMIT;
                continue;
            }
            if units > LIMIT {
                self.truncated = true;
                self.text = text_boundary::tail(&chunk, LIMIT).to_owned();
                self.units = self.text.encode_utf16().count();
                continue;
            }
            self.units += units;
            if self.units > LIMIT {
                self.truncated = true;
                // Drop whole scalars even when the cut would bisect a surrogate pair.
                let mut cut = 0;
                for ch in self.text.chars() {
                    cut += ch.len_utf8();
                    self.units -= ch.len_utf16();
                    if self.units <= LIMIT {
                        break;
                    }
                }
                self.text.drain(..cut);
            }
            let capacity = self.text.capacity();
            let needed = self.text.len() + chunk.len();
            if needed > capacity {
                // Grow amortized, without reserving past the maximum UTF-8 bytes in the UTF-16 budget.
                let target = needed.max((capacity * 2).min(LIMIT * 3));
                self.text.reserve_exact(target - self.text.len());
            }
            self.text.push_str(&chunk);
        }
        self.truncated |= skipped;
        self.cursor = cursor;
        let requested = std::mem::take(&mut self.reading) == Reading::ThenDrain;
        Finished { again: requested || more, changed }
    }
}

pub struct Collapsed {
    pub input: String,
    pub output: String,
    pub overflow: bool,
}

pub fn collapse_shell_output(input: &str, output: &str, max_lines: usize, max_chars: usize) -> Collapsed {
    if input.is_empty() {
        let overflow = overflows(output, max_lines, max_chars);
        return Collapsed {
            input: String::new(),
            output: if overflow { collapse_tail(output, max_lines, max_chars) } else { output.to_owned() },
            overflow,
        };
    }
    let line_chars = (max_chars / max_lines.max(1)).max(1);
    let (command, command_overflow, command_lines) = collapse_command(input, max_lines.min(2), line_chars);
    if output.is_empty() {
        return Collapsed { input: command, output: String::new(), overflow: command_overflow };
    }
    let lines = max_lines.saturating_sub(command_lines + 1).max(1);
    let chars = max_chars.saturating_sub(command.chars().count() + 2).max(1);
    let overflow = overflows(output, lines, chars);
    Collapsed {
        input: command,
        output: if overflow { collapse_tail(output, lines, chars) } else { output.to_owned() },
        overflow: command_overflow || overflow,
    }
}

/// Whether `output` has more than `max_lines` lines or `max_chars` characters. It reads no further than that, as the
/// collapsed previews do: a row shows ten lines of an output of any size.
fn overflows(output: &str, max_lines: usize, max_chars: usize) -> bool {
    max_lines == 0 || newlines(output).nth(max_lines - 1).is_some() || output.chars().nth(max_chars).is_some()
}

fn newlines(text: &str) -> impl DoubleEndedIterator<Item = usize> + '_ {
    text.bytes().enumerate().filter_map(|(at, byte)| (byte == b'\n').then_some(at))
}

/// `collapseToolOutput`: the first `max_lines` lines and `max_chars` characters, and whether it cut.
pub(crate) fn collapse_tool_output(output: &str, max_lines: usize, max_chars: usize) -> (String, bool) {
    if !overflows(output, max_lines, max_chars) {
        return (output.to_owned(), false);
    }
    let end = if max_lines == 0 { Some(0) } else { newlines(output).nth(max_lines - 1) };
    let head = &output[..end.unwrap_or(output.len())];
    let ellipsis = end.is_some() && max_lines > 0;
    if head.chars().take(max_chars + 1).count() + usize::from(ellipsis) > max_chars {
        let cut = head.char_indices().nth(max_chars.saturating_sub(1)).map_or(head.len(), |(at, _)| at);
        return (format!("{}…", &head[..cut]), true);
    }
    (format!("{head}{}", if ellipsis { "…" } else { "" }), true)
}

pub(crate) fn collapse_command(input: &str, max_lines: usize, line_width: usize) -> (String, bool, usize) {
    let mut last = 0;
    let mut lines = 1;
    let mut width = 0;
    let mut overflow = None;
    for (at, character) in input.char_indices() {
        if character == '\n' {
            if lines >= max_lines {
                overflow = Some(at);
                break;
            }
            last = at;
            lines += 1;
            width = 0;
            continue;
        }
        let next = character.width().unwrap_or(0);
        if width + next > line_width {
            if lines >= max_lines {
                overflow = Some(at);
                break;
            }
            lines += 1;
            width = 0;
        }
        last = at;
        width += next;
    }
    let Some(end) = overflow else {
        return (input.to_owned(), false, lines);
    };
    let cut = if width >= line_width { last } else { end };
    let mut text = String::with_capacity(cut + '…'.len_utf8());
    text.push_str(&input[..cut]);
    text.push('…');
    (text, true, lines)
}

/// `collapseTail`: `(N earlier lines)` and the last lines that fit.
pub(crate) fn collapse_tail(output: &str, max_lines: usize, max_chars: usize) -> String {
    if !overflows(output, max_lines, max_chars) {
        return output.to_owned();
    }
    let count = (newlines(output).count() + 1).saturating_sub(max_lines.saturating_sub(1)).max(1);
    let label = format!("({count} earlier {})", if count == 1 { "line" } else { "lines" });
    if max_lines <= 1 {
        return label;
    }
    let start = newlines(output).nth_back(max_lines - 2).map_or(0, |at| at + 1);
    let available = max_chars as isize - label.chars().count() as isize - 1;
    if available <= 0 {
        return label;
    }
    let preview = &output[start..];
    let cut = preview.char_indices().nth_back(available as usize - 1).map_or(0, |(at, _)| at);
    format!("{label}\n{}", &preview[cut..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_active_clipped_pages_show_the_note_even_while_falling_back_to_printed_text() {
        let mut out = Output::default();
        out.finish(Pages { chunks: vec![], cursor: 7, skipped: true, more: false });
        assert_eq!(out.display(Some("old"), true, || true), "[Начало вывода пропущено]\nold");
        out.finish(Pages { chunks: vec!["live".into()], cursor: 11, skipped: false, more: false });
        assert_eq!(out.display(Some("old"), true, || false), "live");
        assert_eq!(out.display(Some("old"), false, || unreachable!()), "old");
        assert_eq!(out.display(None, false, || unreachable!()), "");
    }

    #[tokio::test]
    async fn growing_shell_drain_publishes_a_bounded_batch_then_resumes() {
        use opencode_api::transport::{BoxFuture, Request, Response, Transport};
        use std::sync::{Arc, Mutex};

        // A producer that emits one short page behind a moving end, then settles.
        #[derive(Default)]
        struct Growing(Mutex<Vec<i64>>);
        impl Transport for Growing {
            fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
                Box::pin(async move {
                    let cursor: i64 = request
                        .url
                        .query_pairs()
                        .find_map(|(key, value)| (key == "cursor").then(|| value.parse().unwrap()))
                        .unwrap();
                    self.0.lock().unwrap().push(cursor);
                    let next = cursor + 1;
                    let size = if next < 9 { next + 1 } else { next };
                    let payload = serde_json::to_vec(&serde_json::json!({
                        "location": {"directory": "/workspace"},
                        "data": {"output": format!("{next}"), "cursor": next, "size": size, "truncated": false}
                    }))
                    .unwrap();
                    Ok(Response {
                        status: 200,
                        headers: vec![("content-type".into(), "application/json".into())],
                        body: Box::pin(futures_util::stream::once(async move { Ok(payload.into()) })),
                    })
                })
            }
        }

        let transport = Arc::new(Growing::default());
        let client = Client::with_transport("http://localhost:4096", transport.clone()).unwrap();
        let mut output = Output::default();

        let first = output.start(&client, ShellID("sh_one".into()), None, true).unwrap().await;
        assert!(output.finish(first).again);
        assert_eq!(output.text, "1234");
        assert_eq!(*transport.0.lock().unwrap(), [0, 1, 2, 3]);

        let second = output.start(&client, ShellID("sh_one".into()), None, true).unwrap().await;
        assert!(output.finish(second).again);
        assert_eq!(output.text, "12345678");
        assert_eq!(*transport.0.lock().unwrap(), [0, 1, 2, 3, 4, 5, 6, 7]);

        let last = output.start(&client, ShellID("sh_one".into()), None, true).unwrap().await;
        assert!(!output.finish(last).again);
        assert_eq!(output.text, "123456789");
        assert_eq!(output.cursor, 9);
        assert!(!output.truncated);
    }

    // `tput sgr0` resets the character set before the SGR reset; neither sequence produces text.
    #[test]
    fn the_output_drops_a_charset_reset() {
        let mut output = Output::default();
        output.finish(Pages { chunks: vec!["ok\u{1b}(B\u{1b}[mdone".into()], cursor: 1, skipped: false, more: false });
        assert_eq!(output.text, "okdone");
    }

    // The cap falls between the emoji's surrogate halves.
    #[test]
    fn the_retained_tail_starts_on_a_whole_character() {
        let rest = format!("{}{}", format!("{}\n", "x".repeat(1023)).repeat(1023), "x".repeat(1023));
        let mut output = Output::default();
        output.finish(Pages { chunks: vec!["😀".into(), rest.clone()], cursor: 1, skipped: false, more: false });
        assert!(output.truncated);
        assert_eq!(output.text, rest);
        assert_eq!(output.units, LIMIT - 1);
        output.finish(Pages { chunks: vec!["ß".into(), "😀".into()], cursor: 2, skipped: false, more: false });
        assert_eq!(output.units, LIMIT);
        assert_eq!(output.text, format!("{}ß😀", &rest[2..]));
    }

    #[test]
    fn a_full_page_replaces_only_earlier_text_and_preserves_the_clip_flag() {
        let mut output = Output::default();
        let full = "😀".repeat(LIMIT / 2);
        output.finish(Pages { chunks: vec![format!("\x1b[32m{full}\x1b[0m")], cursor: 1, skipped: false, more: false });
        assert!(!output.truncated);
        assert_eq!(output.text, full);
        assert_eq!(output.units, LIMIT);

        output.finish(Pages { chunks: vec!["a".repeat(LIMIT), "ß".into()], cursor: 2, skipped: false, more: false });
        assert!(output.truncated);
        assert_eq!(output.text, format!("{}ß", "a".repeat(LIMIT - 1)));
        assert_eq!(output.units, LIMIT);

        output.finish(Pages { chunks: vec![full.clone(), "x".into()], cursor: 3, skipped: false, more: false });
        assert_eq!(output.text, format!("{}x", &full['😀'.len_utf8()..]));
        assert_eq!(output.units, LIMIT - 1);
        assert!(output.truncated);

        let mut skipped = Output::default();
        skipped.finish(Pages { chunks: vec![], cursor: 4, skipped: true, more: false });
        skipped.finish(Pages { chunks: vec![full], cursor: 5, skipped: false, more: false });
        assert!(skipped.truncated);
    }

    #[test]
    fn pages_preserve_reference_sanitizing_clipping_and_cursor() {
        let mut output = Output::default();
        let mut text = String::new();
        let mut clipped = false;
        let pages = [
            vec!["😀\x1b[".to_owned(), "31mabc\u{9d}unfinished".to_owned(), "\x07tail\x1b".to_owned()],
            vec!["word".repeat(LIMIT / 4), "\u{90}\x1b\\é".to_owned()],
            vec!["€".repeat(LIMIT + 1)],
            vec![],
            vec!["\u{9b}31mend😀".to_owned()],
        ];
        for (i, chunks) in pages.into_iter().enumerate() {
            let skipped = i == 3;
            let changed = !chunks.is_empty() || skipped && !clipped;
            for chunk in &chunks {
                let next = strip_ansi_sequences(&format!("{text}{chunk}"));
                let retained = text_boundary::tail(&next, LIMIT);
                clipped |= retained.len() < next.len();
                text = retained.to_owned();
            }
            clipped |= skipped;
            output.reading = Reading::ThenDrain;
            let cursor = (i * 17) as i64;
            let finished = output.finish(Pages { chunks, cursor, skipped, more: false });
            assert_eq!(output.text, text);
            assert_eq!(output.units, text.encode_utf16().count());
            assert_eq!(output.truncated, clipped);
            assert_eq!(output.cursor, cursor);
            assert_eq!(finished.changed, changed);
            assert!(finished.again && output.reading == Reading::Idle);
        }
    }
}
