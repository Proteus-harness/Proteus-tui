//! Shell page retention and command previews shared by messages, tools and automation cards.

mod retained;

use std::borrow::Cow;

use opencode_api::client::Client;
use opencode_api::generated::{LocationQueryInput, ShellID, ShellOutputInput};
use opentui::input::strip_ansi_sequences;
use unicode_width::UnicodeWidthChar;

use self::retained::{LIMIT, Tail};

/// Publish progress between bounded batches if a busy shell keeps growing while it drains.
const DRAIN_PAGE_BUDGET: usize = 4;

/// Retain the tail of shell output across pages. Advance by the server cursor, not the length of the stripped display
/// text.
#[derive(Default)]
pub(crate) struct Output {
    tail: Tail,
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
    // A cursor jump or a full page discarded earlier visible text.
    skipped: bool,
    more: bool,
}

/// What [`Output::finish`] did with a read.
pub(crate) struct Finished {
    /// Continue draining after a concurrent request or an exhausted batch budget.
    pub(crate) again: bool,
    /// Visible text changed, or the clipped-output notice became visible.
    pub(crate) changed: bool,
}

/// A full plain ASCII page necessarily displaces all text before it. Discard
/// earlier pages while still on the worker, but preserve whether they would
/// have set the clipping notice. Keep all uncertain pages on the old path.
#[inline(never)]
fn discard_before_full_page(chunks: &mut Vec<String>, page: &str, skipped: &mut bool) {
    if !page.is_ascii() || crate::features::terminal_text::has_ansi(page) {
        return;
    }
    debug_assert!(page.len() >= LIMIT);
    *skipped = *skipped || page.len() > LIMIT
        || chunks.iter().any(|page| {
            !page.is_empty()
                && (!crate::features::terminal_text::has_ansi(page) || !strip_ansi_sequences(page).is_empty())
        });
    chunks.clear();
}

impl Output {
    /// A row decides when its live pages apply. Only expanded, clipped pages need a new string.
    pub(crate) fn display<'a>(
        &'a self,
        printed: Option<&'a str>,
        use_page: bool,
        expanded: impl FnOnce() -> bool,
    ) -> Cow<'a, str> {
        let live = self.tail.as_str();
        let text = if use_page && !live.is_empty() { live } else { printed.unwrap_or_default() };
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
                // A page that makes no progress cannot extend the displayed tail.
                if data.cursor <= cursor {
                    return Pages { chunks, cursor, skipped, more: false };
                }
                if !data.output.is_empty() {
                    if drain && data.output.len() >= LIMIT && !chunks.is_empty() {
                        discard_before_full_page(&mut chunks, &data.output, &mut skipped);
                    }
                    chunks.push(data.output);
                }
                cursor = data.cursor;
                if !drain || cursor >= data.size {
                    return Pages { chunks, cursor, skipped, more: false };
                }
                let tail = cursor.max(data.size - LIMIT as i64);
                if tail > cursor {
                    // Only pages after the last jump belong to the contiguous retained tail.
                    chunks.clear();
                    cursor = tail;
                    skipped = true;
                }
            }
            Pages { chunks, cursor, skipped, more: true }
        })
    }

    /// Appends the finished read.
    pub(crate) fn finish(&mut self, Pages { chunks, cursor, skipped, more }: Pages) -> Finished {
        let mut changed = skipped && (!self.truncated || !self.tail.as_str().is_empty());
        if skipped {
            self.tail.clear();
        }
        for chunk in chunks {
            // The retained tail has already been stripped: a new page cannot continue an escape from it.
            let chunk =
                if crate::features::terminal_text::has_ansi(&chunk) { strip_ansi_sequences(&chunk) } else { chunk };
            if chunk.is_empty() {
                continue;
            }
            changed = true;
            self.truncated |= self.tail.push(chunk);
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
        let (output, overflow) = PreviewLines::new(output).tail(max_lines, max_chars);
        return Collapsed { input: String::new(), output, overflow };
    }
    let line_chars = (max_chars / max_lines.max(1)).max(1);
    let (command, command_overflow, command_lines) = collapse_command(input, max_lines.min(2), line_chars);
    if output.is_empty() {
        return Collapsed { input: command, output: String::new(), overflow: command_overflow };
    }
    let lines = max_lines.saturating_sub(command_lines + 1).max(1);
    let chars = max_chars.saturating_sub(command.chars().count() + 2).max(1);
    let (output, overflow) = PreviewLines::new(output).tail(lines, chars);
    Collapsed { input: command, output, overflow: command_overflow || overflow }
}

/// `collapseToolOutput`: the first `max_lines` lines and `max_chars` characters, and whether it cut.
pub(crate) fn collapse_tool_output(output: &str, max_lines: usize, max_chars: usize) -> (String, bool) {
    if max_lines == 0 {
        return (String::new(), true);
    }
    let mut lines = 0;
    let mut previous = 0;
    for (chars, (at, ch)) in output.char_indices().enumerate() {
        if chars == max_chars {
            return (format!("{}…", &output[..previous]), true);
        }
        if ch == '\n' {
            lines += 1;
            if lines == max_lines {
                return (format!("{}…", &output[..at]), true);
            }
        }
        previous = at;
    }
    (output.to_owned(), false)
}

pub(crate) fn collapse_command(input: &str, max_lines: usize, line_width: usize) -> (String, bool, usize) {
    let (cut, lines) = printable_command_fit(input, max_lines, line_width)
        .unwrap_or_else(|| command_fit(input.char_indices(), max_lines, line_width));
    let Some(cut) = cut else { return (input.to_owned(), false, lines) };
    let mut text = String::with_capacity(cut + '…'.len_utf8());
    text.push_str(&input[..cut]);
    text.push('…');
    (text, true, lines)
}

/// One cell per byte for printable ASCII. Examine only the bytes the
/// character fitter could reach, including the first byte beyond the budget.
fn printable_command_fit(input: &str, max_lines: usize, line_width: usize) -> Option<(Option<usize>, usize)> {
    const BLOCK: usize = 32;
    if input.len() < BLOCK {
        return None;
    }
    let cells = max_lines.saturating_mul(line_width);
    let probe = &input.as_bytes()[..input.len().min(cells.saturating_add(1))];
    if probe.len() < BLOCK
        || !probe.chunks(BLOCK).all(|chunk| chunk.iter().fold(true, |plain, &b| plain & (b' '..=b'~').contains(&b)))
    {
        return None;
    }
    if input.len() > cells {
        // Like command_fit on a full last row, replace its last cell with the ellipsis.
        Some((Some(cells - 1), max_lines))
    } else {
        Some((None, 1 + (input.len() - 1) / line_width))
    }
}

/// Preview only the visible nonblank prompt paragraphs, without joining the whole source first.
pub(crate) fn collapse_dense_command(input: &str, max_lines: usize, line_width: usize) -> (String, bool) {
    let mut preview = String::new();
    let chars = input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
        .flat_map(|(index, line)| (index != 0).then_some('\n').into_iter().chain(line.chars()));
    let (cut, _) = command_fit(
        chars.map(|ch| {
            let at = preview.len();
            preview.push(ch);
            (at, ch)
        }),
        max_lines,
        line_width,
    );
    if let Some(cut) = cut {
        preview.truncate(cut);
        preview.push('…');
    }
    (preview, cut.is_some())
}

fn command_fit(
    input: impl Iterator<Item = (usize, char)>,
    max_lines: usize,
    line_width: usize,
) -> (Option<usize>, usize) {
    let mut last = 0;
    let mut lines = 1;
    let mut width = 0;
    let mut overflow = None;
    for (at, character) in input {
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
    (overflow.map(|end| if width >= line_width { last } else { end }), lines)
}

/// A borrowed output with its line count, shared by the heading and preview.
pub(crate) struct PreviewLines<'a> {
    output: &'a str,
    newlines: usize,
}

impl<'a> PreviewLines<'a> {
    pub(crate) fn new(output: &'a str) -> Self {
        Self { output, newlines: memchr::memchr_iter(b'\n', output.as_bytes()).count() }
    }

    pub(crate) fn as_str(&self) -> &'a str {
        self.output
    }

    /// The same line count as `str::lines`, which does not show the final empty line.
    pub(crate) fn count(&self) -> usize {
        self.newlines + usize::from(!self.output.is_empty() && !self.output.ends_with('\n'))
    }

    /// `collapseTail`: `(N earlier lines)` and the last lines that fit.
    pub(crate) fn tail(&self, max_lines: usize, max_chars: usize) -> (String, bool) {
        tail_preview(self.output, self.newlines + 1, max_lines, max_chars)
    }
}

fn tail_preview(output: &str, lines: usize, max_lines: usize, max_chars: usize) -> (String, bool) {
    if lines <= max_lines && (output.len() <= max_chars || output.chars().nth(max_chars).is_none()) {
        return (output.to_owned(), false);
    }
    let start = if max_lines >= 2 && lines >= max_lines {
        memchr::memrchr_iter(b'\n', output.as_bytes()).nth(max_lines - 2).map_or(0, |at| at + 1)
    } else {
        0
    };
    let preview = &output[start..];
    let omitted = lines.saturating_sub(max_lines.saturating_sub(1));
    const EARLIER_OUTPUT: &str = "(earlier output)";
    let mut label = if omitted == 0 {
        EARLIER_OUTPUT.to_owned()
    } else {
        format!("({omitted} earlier {})", if omitted == 1 { "line" } else { "lines" })
    };
    if max_lines <= 1 {
        return (label, true);
    }
    let room = max_chars
        .checked_sub(label.chars().count() + 1)
        .filter(|&remaining| preview.len() <= remaining || preview.chars().nth(remaining).is_none());
    if let Some(room) = room {
        // The entire suffix fits; there is no prefix to cut.
        return if room == 0 { (label, true) } else { (format!("{label}\n{preview}"), true) };
    }
    // The character budget can remove additional lines or part of a line.
    // Use a non-numeric label when the line count is no longer exact.
    label = EARLIER_OUTPUT.to_owned();
    let available = max_chars.saturating_sub(label.chars().count() + 1);
    if available == 0 {
        return (label, true);
    }
    let cut = preview.char_indices().nth_back(available - 1).map_or(0, |(at, _)| at);
    (format!("{label}\n{}", &preview[cut..]), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencode_util::text_boundary;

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

    #[test]
    fn command_preview_preserves_the_exact_last_visible_cell() {
        let full = "x".repeat(128);
        assert_eq!(collapse_command(&full, 2, 64), (full.clone(), false, 2));
        assert_eq!(collapse_command(&format!("{full}x🦀"), 2, 64), (format!("{}…", &full[..127]), true, 2));
        // A zero-width scalar just after the last cell is still read by the character fitter.
        assert_eq!(collapse_command(&format!("{full}\u{0301}x"), 2, 64), (format!("{full}…"), true, 2));
    }

    #[test]
    fn preview_line_count_and_tail_keep_their_distinct_trailing_newline_rules() {
        let output = PreviewLines::new("a\r\nb\nc\n");
        assert_eq!(output.count(), 3);
        assert_eq!(output.tail(2, 100), ("(3 earlier lines)\n".into(), true));
        assert_eq!(output.tail(3, 100), ("(2 earlier lines)\nc\n".into(), true));
        assert_eq!(output.tail(4, 100), ("a\r\nb\nc\n".into(), false));
        assert_eq!(PreviewLines::new("").count(), 0);
    }

    #[test]
    fn tail_preview_preserves_labels_at_exact_unicode_budget() {
        let log = "one\r\ntwo\r\né 🧪\r\n";
        let preview = PreviewLines::new(log);
        let suffix = "é 🧪\r\n";
        let label = "(2 earlier lines)";
        let fit = label.len() + 1 + suffix.chars().count();
        assert_eq!(preview.tail(3, fit), (format!("{label}\n{suffix}"), true));
        assert_eq!(preview.tail(3, fit - 1), (format!("(earlier output)\n{suffix}"), true));
        assert_eq!(preview.tail(3, fit - 2), ("(earlier output)\n 🧪\r\n".into(), true));
        assert_eq!(preview.tail(4, log.chars().count()), (log.into(), false));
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
        assert_eq!(output.tail.as_str(), "1234");
        assert_eq!(*transport.0.lock().unwrap(), [0, 1, 2, 3]);

        let second = output.start(&client, ShellID("sh_one".into()), None, true).unwrap().await;
        assert!(output.finish(second).again);
        assert_eq!(output.tail.as_str(), "12345678");
        assert_eq!(*transport.0.lock().unwrap(), [0, 1, 2, 3, 4, 5, 6, 7]);

        let last = output.start(&client, ShellID("sh_one".into()), None, true).unwrap().await;
        assert!(!output.finish(last).again);
        assert_eq!(output.tail.as_str(), "123456789");
        assert_eq!(output.cursor, 9);
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn full_plain_pages_are_pruned_in_completed_and_growing_drains() {
        use opencode_api::transport::{BoxFuture, Request, Response, Transport};
        use std::sync::{Arc, Mutex};

        struct FullPages {
            seen: Mutex<Vec<i64>>,
            count: i64,
        }
        impl Transport for FullPages {
            fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
                Box::pin(async move {
                    let cursor: i64 = request.url.query_pairs()
                        .find_map(|(key, value)| (key == "cursor").then(|| value.parse().unwrap()))
                        .unwrap();
                    self.seen.lock().unwrap().push(cursor);
                    let page = cursor / LIMIT as i64;
                    let next = cursor + LIMIT as i64;
                    // A completed two-page shell has just its second page left;
                    // the growing shell publishes one more each time we read.
                    let size = (next + LIMIT as i64).min(self.count * LIMIT as i64);
                    let text = char::from(b'a' + page as u8).to_string().repeat(LIMIT);
                    let payload = serde_json::to_vec(&serde_json::json!({
                        "location":{"directory":"/workspace"},
                        "data":{"output":text,"cursor":next,"size":size,"truncated":false}
                    })).unwrap();
                    Ok(Response {
                        status: 200,
                        headers: vec![("content-type".into(), "application/json".into())],
                        body: Box::pin(futures_util::stream::once(async move { Ok(payload.into()) })),
                    })
                })
            }
        }

        for count in [2, 5] {
            let transport = Arc::new(FullPages { seen: Mutex::new(Vec::new()), count });
            let client = Client::with_transport("http://localhost:4096", transport.clone()).unwrap();
            let mut output = Output::default();
            let first = output.start(&client, ShellID("sh_one".into()), None, true).unwrap().await;
            let read = count.min(DRAIN_PAGE_BUDGET as i64);
            // Only the newest full page must cross to the UI.
            assert_eq!(first.chunks.len(), 1);
            assert!(first.skipped);
            assert_eq!(first.cursor, read * LIMIT as i64);
            let finished = output.finish(first);
            assert!(finished.changed);
            assert_eq!(finished.again, read < count);
            assert_eq!(output.tail.as_str(), char::from(b'a' + (read - 1) as u8).to_string().repeat(LIMIT));
            assert!(output.truncated);
            if finished.again {
                let final_page = output.start(&client, ShellID("sh_one".into()), None, true).unwrap().await;
                assert_eq!(final_page.chunks.len(), 1);
                assert!(!output.finish(final_page).again);
                assert_eq!(output.tail.as_str(), "e".repeat(LIMIT));
            }
            assert_eq!(*transport.seen.lock().unwrap(), (0..count).map(|page| page * LIMIT as i64).collect::<Vec<_>>());
        }
    }

    #[test]
    fn cursor_jump_replaces_the_previous_tail_even_without_a_new_page() {
        let mut out = Output::default();
        out.finish(Pages { chunks: vec!["before🌊".into()], cursor: 8, skipped: false, more: false });
        out.finish(Pages { chunks: vec!["after".into()], cursor: 50, skipped: true, more: false });
        assert_eq!(out.display(None, true, || true), "[Начало вывода пропущено]\nafter");
        assert_eq!(out.tail.units(), 5);

        let change = out.finish(Pages { chunks: vec![], cursor: 100, skipped: true, more: true });
        assert!(change.changed && change.again);
        assert!(out.tail.as_str().is_empty());
        assert_eq!(out.tail.units(), 0);
        assert_eq!(out.cursor, 100);
        out.finish(Pages { chunks: vec!["next🌊".into()], cursor: 106, skipped: false, more: false });
        assert_eq!(out.tail.as_str(), "next🌊");
        assert_eq!(out.tail.units(), 6);
    }

    // `tput sgr0` resets the character set before the SGR reset; neither sequence produces text.
    #[test]
    fn the_output_drops_a_charset_reset() {
        let mut output = Output::default();
        output.finish(Pages { chunks: vec!["ok\u{1b}(B\u{1b}[mdone".into()], cursor: 1, skipped: false, more: false });
        assert_eq!(output.tail.as_str(), "okdone");
    }

    // The cap falls between the emoji's surrogate halves.
    #[test]
    fn the_retained_tail_starts_on_a_whole_character() {
        let rest = format!("{}{}", format!("{}\n", "x".repeat(1023)).repeat(1023), "x".repeat(1023));
        let mut output = Output::default();
        output.finish(Pages { chunks: vec!["😀".into(), rest.clone()], cursor: 1, skipped: false, more: false });
        assert!(output.truncated);
        assert_eq!(output.tail.as_str(), rest);
        assert_eq!(output.tail.units(), LIMIT - 1);
        output.finish(Pages { chunks: vec!["ß".into(), "😀".into()], cursor: 2, skipped: false, more: false });
        assert_eq!(output.tail.units(), LIMIT);
        assert_eq!(output.tail.as_str(), format!("{}ß😀", &rest[2..]));
    }

    #[test]
    fn a_full_page_replaces_only_earlier_text_and_preserves_the_clip_flag() {
        let mut output = Output::default();
        let full = "😀".repeat(LIMIT / 2);
        output.finish(Pages { chunks: vec![format!("\x1b[32m{full}\x1b[0m")], cursor: 1, skipped: false, more: false });
        assert!(!output.truncated);
        assert_eq!(output.tail.as_str(), full);
        assert_eq!(output.tail.units(), LIMIT);

        output.finish(Pages { chunks: vec!["a".repeat(LIMIT), "ß".into()], cursor: 2, skipped: false, more: false });
        assert!(output.truncated);
        assert_eq!(output.tail.as_str(), format!("{}ß", "a".repeat(LIMIT - 1)));
        assert_eq!(output.tail.units(), LIMIT);

        output.finish(Pages { chunks: vec![full.clone(), "x".into()], cursor: 3, skipped: false, more: false });
        assert_eq!(output.tail.as_str(), format!("{}x", &full['😀'.len_utf8()..]));
        assert_eq!(output.tail.units(), LIMIT - 1);
        assert!(output.truncated);

        let mut skipped = Output::default();
        skipped.finish(Pages { chunks: vec![], cursor: 4, skipped: true, more: false });
        skipped.finish(Pages { chunks: vec![full], cursor: 5, skipped: false, more: false });
        assert!(skipped.truncated);
    }

    #[test]
    fn full_ascii_page_prunes_only_text_that_the_ui_would_clip() {
        let full = "x".repeat(LIMIT);
        let sentinel = "final🌊".to_owned();
        for prefix in ["", "\x1b[m", "\u{9d}unfinished", "before", "😀\x1b[", "é\x1b[m"] {
            for later in ["", "終", "\x1b[m"] {
                for prior in ["", "previous🌊"] {
                    for skip in [false, true] {
                        let mut before = Output::default();
                        let mut after = Output::default();
                        for output in [&mut before, &mut after] {
                            output.finish(Pages { chunks: vec![prior.into()], cursor: 7, skipped: false, more: false });
                            output.reading = Reading::ThenDrain;
                        }
                        let raw = vec![prefix.into(), full.clone(), later.into(), sentinel.clone()];
                        let expected = before.finish(Pages { chunks: raw.clone(), cursor: 19, skipped: skip, more: false });
                        let mut chunks = Vec::new();
                        let mut skipped = skip;
                        for page in raw {
                            if page.is_empty() {
                                continue;
                            }
                            if page.len() >= LIMIT && !chunks.is_empty() {
                                discard_before_full_page(&mut chunks, &page, &mut skipped);
                            }
                            chunks.push(page);
                        }
                        let actual = after.finish(Pages { chunks, cursor: 19, skipped, more: false });
                        assert_eq!(after.tail.as_str(), before.tail.as_str());
                        assert_eq!(after.tail.units(), before.tail.units());
                        assert_eq!(after.truncated, before.truncated);
                        assert_eq!(after.cursor, before.cursor);
                        assert_eq!((actual.changed, actual.again), (expected.changed, expected.again));
                        assert!(after.reading == Reading::Idle);
                    }
                }
            }
        }

        // A raw page at the byte limit is not necessarily a full visible page.
        for page in ["文".repeat(LIMIT / 3 + 1), "\x1b[m".repeat(LIMIT / 3 + 1)] {
            let mut chunks = vec!["still visible".to_owned()];
            let mut skipped = false;
            discard_before_full_page(&mut chunks, &page, &mut skipped);
            assert_eq!(chunks, ["still visible"]);
            assert!(!skipped);
        }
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
            let changed = !chunks.is_empty() || skipped && (!clipped || !text.is_empty());
            if skipped {
                text.clear();
            }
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
            assert_eq!(output.tail.as_str(), text);
            assert_eq!(output.tail.units(), text.encode_utf16().count());
            assert_eq!(output.truncated, clipped);
            assert_eq!(output.cursor, cursor);
            assert_eq!(finished.changed, changed);
            assert!(finished.again && output.reading == Reading::Idle);
        }
    }
}
