//! Text results use the same two limits as the Desktop transcript. Only the
//! footer changes the visible prefix. The header belongs to the tool itself.

use super::dispatch::{ICON_WIDTH, Inline, InlineTool, Props};
use crate::features::terminal_text::strip_ansi;
use crate::prelude::*;
use crate::routes::session::messages::list::{Context, Events, Switch, Toggles};
use opencode_ui::theme::tint;
use std::borrow::Cow;
use unicode_width::UnicodeWidthChar;

const PEEK_LINES: usize = 12;
const PEEK_BYTES: usize = 2_000;
const FULL_LINES: usize = 400;
const FULL_BYTES: usize = 40_000;

fn command_width(width: usize, background: bool) -> usize {
    width.saturating_sub(8 + if background { 7 } else { 0 })
}

/// Keep enough raw command text for both title previews. This is only used for the title,
/// not command execution or the separate result copied from the panel.
pub(crate) fn visible_command_suffix<'a>(prefix: &str, command: &'a str, width: usize, background: bool) -> &'a str {
    if command.len() < 8 * 1024 {
        return command;
    }
    long_command_suffix(prefix, command, width, background)
}

#[inline(never)]
fn long_command_suffix<'a>(prefix: &str, command: &'a str, width: usize, background: bool) -> &'a str {
    let width = command_width(width, background).max(1);
    let limit = PEEK_LINES.saturating_mul(width).saturating_add(1);
    // The extra printable cell proves the ellipsis is unchanged. An escape, newline or
    // non-ASCII cell before this boundary takes the original formatting path.
    let printable = |bytes: &[u8]| {
        bytes.chunks(64).all(|chunk| chunk.iter().fold(true, |plain, byte| plain & (b' '..=b'~').contains(byte)))
    };
    if command.len() >= limit.saturating_mul(4)
        && let Some(keep) = limit.checked_sub(prefix.len())
        && keep < command.len()
        && printable(prefix.as_bytes())
        && printable(&command.as_bytes()[..keep])
    {
        &command[..keep]
    } else {
        command
    }
}

pub(crate) fn one_line(text: &str, width: usize) -> String {
    let (line, _, _) = super::super::shell_output::collapse_command(text, 1, width.max(1));
    line
}

fn more_label(hidden: usize) -> String {
    if hidden == 0 {
        return "Показать больше".into();
    }
    let noun = match (hidden % 100, hidden % 10) {
        (11..=14, _) => "строк",
        (_, 1) => "строку",
        (_, 2..=4) => "строки",
        _ => "строк",
    };
    format!("Показать ещё {hidden} {noun}")
}

/// Both the result and its shown prefix have already had trailing whitespace trimmed.
fn hidden_lines(text: &str, shown: &str) -> usize {
    // Each LF in the hidden suffix starts another physical line, including CRLF.
    // With no shown prefix, count the first nonempty result's line as well.
    memchr::memchr_iter(b'\n', &text.as_bytes()[shown.len()..]).count()
        + usize::from(shown.is_empty() && !text.is_empty())
}

/// Keep the beginning of the result at exactly the same position on expansion.
/// Count wrapped cells too, so one very long line cannot fill many screens.
fn prefix(text: &str, width: usize, full: bool) -> (&str, bool) {
    let (lines, bytes) = if full { (FULL_LINES, FULL_BYTES) } else { (PEEK_LINES, PEEK_BYTES) };
    let mut end = text.floor_char_boundary(bytes);
    let mut row = 1;
    let mut start = 0;
    let cells = width.max(1);
    'lines: for chunk in text[..end].split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').map_or(chunk, |line| {
            // The CR in CRLF is zero-width. Keep the scalar width-zero
            // behavior and leave a lone CR in the original proof.
            if width == 0 { line } else { line.strip_suffix('\r').unwrap_or(line) }
        });
        // Check through the first cell that would wrap out of view. A printable
        // prefix already proves the cut; code points later in the line cannot move it.
        let checked = if line.len() >= 2_048 && width != 0 && line.len() > cells {
            (lines - row + 1).saturating_mul(cells).saturating_add(1).min(line.len())
        } else {
            line.len()
        };
        if line.as_bytes()[..checked].iter().fold(true, |plain, &byte| plain & (b' '..=b'~').contains(&byte)) {
            if checked < line.len() {
                end = start + checked - 1;
                break;
            }
            // Each printable ASCII byte takes one cell. A full row is followed
            // by a wrap only if another byte (or an explicit newline) follows.
            if line.len() > cells {
                let wraps = (line.len() - 1) / cells;
                if wraps > lines - row {
                    end = start + (lines - row + 1) * cells;
                    break;
                }
                row += wraps;
            }
            if chunk.len() > line.len() {
                if row == lines {
                    end = start + line.len();
                    break;
                }
                row += 1;
            }
        } else {
            let mut col = 0;
            for (at, ch) in chunk.char_indices() {
                let cells = if ch == '\t' { 4 } else { ch.width().unwrap_or_default() };
                if ch == '\n' || col > 0 && col + cells > width {
                    row += 1;
                    col = 0;
                    if row > lines {
                        end = start + at;
                        break 'lines;
                    }
                }
                col += cells;
            }
        }
        start += chunk.len();
    }
    (text[..end].trim_end(), end < text.len())
}

#[cfg(test)]
mod preview_width_tests {
    use super::*;

    #[test]
    fn crlf_tool_preview_matches_printable_lf_wrapping() {
        for (full, lines) in [(false, PEEK_LINES), (true, FULL_LINES)] {
            let raw = "example\r\n".repeat(lines + 5);
            let expected = "example\r\n".repeat(lines).trim_end().to_owned();
            assert_eq!(prefix(&raw, 7, full), (expected.as_str(), true));
        }
        // Width zero historically wraps at the CR after a printed cell.
        let raw = "x\r\n".repeat(20);
        let expected = "x\r\n".repeat(6).trim_end().to_owned();
        assert_eq!(prefix(&raw, 0, false), (expected.as_str(), true));
        // A lone CR inside the line is still handled by the scalar path.
        assert_eq!(prefix("x\ry", 3, false), ("x\ry", false));
    }

    #[test]
    fn an_unseen_non_ascii_suffix_does_not_change_the_printable_cut() {
        // Only the expanded preview can reach the 2,048-byte proof. A zero-width
        // mark after the last visible cell must still be part of the prefix.
        for (full, lines) in [(false, PEEK_LINES), (true, FULL_LINES)] {
            let head = "a".repeat(lines * 10);
            let tail = "🧭 tail".repeat(400);
            let plain_first = format!("{head}x{tail}");
            assert_eq!(prefix(&plain_first, 10, full), (head.as_str(), true));

            let combining_first = format!("{head}\u{301}x{tail}");
            let expected = format!("{head}\u{301}");
            assert_eq!(prefix(&combining_first, 10, full), (expected.as_str(), true));
        }
    }
}

fn fade_tail_start(text: &str, width: usize) -> usize {
    const HIGH_BITS: u64 = 0x8080_8080_8080_8080;
    let mut remaining = width;
    let mut end = text.len();
    while remaining >= 8 {
        let Some(group) = text.as_bytes()[..end].last_chunk::<8>() else { break };
        let word = u64::from_le_bytes(*group);
        if word & HIGH_BITS != 0 {
            break;
        }
        // XOR maps only LF to zero. The bytes are ASCII, so adding 0x7f
        // cannot carry into the next byte and sets the high bit of each
        // nonzero byte. In little-endian order the closest LF is highest.
        let non_lf = word ^ u64::from_le_bytes([b'\n'; 8]);
        let newlines = !non_lf.wrapping_add(0x7f7f_7f7f_7f7f_7f7f) & HIGH_BITS;
        if newlines != 0 {
            return end - (newlines.leading_zeros() as usize / 8);
        }
        end -= 8;
        remaining -= 8;
        if remaining == 0 {
            return end;
        }
    }
    // All skipped bytes were ASCII, so end is still a UTF-8 boundary.
    for (offset, (at, ch)) in text[..end].char_indices().rev().enumerate() {
        if ch == '\n' {
            return at + 1;
        }
        if offset == remaining.saturating_sub(1) {
            return at;
        }
    }
    0
}

fn faded(text: &str, fg: Color, bg: Color, width: usize) -> Vec<Span<'static>> {
    // Fade the last two lines, including the end of a wrapped single line.
    let last = fade_tail_start(text, width);
    let prior = fade_tail_start(text[..last].trim_end_matches('\n'), width);
    vec![
        Span::raw(text[..prior].to_owned()),
        Span::styled(text[prior..last].to_owned(), Style::new().fg(tint(fg, bg, 0.28))),
        Span::styled(text[last..].to_owned(), Style::new().fg(tint(fg, bg, 0.58))),
    ]
}

/// A content projection last shown by `show_tool`. A tool's text is not
/// duplicated to make this certificate. Only large mounted results need it.
struct ToolProjection {
    revision: u64,
    session: SessionID,
    message: String,
    tool: String,
    width: usize,
    failed: bool,
    code_mode: bool,
}

impl ToolProjection {
    fn same_source(
        &self,
        session: &SessionID,
        message: &str,
        tool: &str,
        width: usize,
        failed: bool,
        code_mode: bool,
    ) -> bool {
        &self.session == session
            && self.message == message
            && self.tool == tool
            && self.width == width
            && self.failed == failed
            && self.code_mode == code_mode
    }

    fn adjacent(&self, revision: Option<u64>) -> bool {
        revision.is_some() && self.revision.checked_add(1) == revision
    }
}

#[test]
fn tool_projection_requires_exact_source_and_adjacent_revision() {
    let session = SessionID("one".into());
    let mut projected = ToolProjection {
        revision: 11,
        session: session.clone(),
        message: "message".into(),
        tool: "tool".into(),
        width: 90,
        failed: false,
        code_mode: true,
    };
    assert!(projected.same_source(&session, "message", "tool", 90, false, true));
    assert!(!projected.same_source(&SessionID("two".into()), "message", "tool", 90, false, true));
    assert!(!projected.same_source(&session, "other", "tool", 90, false, true));
    assert!(!projected.same_source(&session, "message", "other", 90, false, true));
    assert!(!projected.same_source(&session, "message", "tool", 91, false, true));
    assert!(!projected.same_source(&session, "message", "tool", 90, true, true));
    assert!(!projected.same_source(&session, "message", "tool", 90, false, false));
    for revision in [None, Some(10), Some(11), Some(13)] {
        assert!(!projected.adjacent(revision));
    }
    assert!(projected.adjacent(Some(12)));
    projected.revision = u64::MAX;
    assert!(!projected.adjacent(None));
    assert!(!projected.adjacent(Some(0)));
}

/// Bodies are built only for open rows. Dropping a body also drops its text
/// and handlers. Disclosure state lives in the transcript across remounts.
pub(crate) struct Panel {
    root: View,
    tui: Weak<Tui>,
    toggles: Toggles,
    events: Events,
    blocks: RefCell<Vec<Rc<Block>>>,
    tool_projection: Cell<Option<Box<ToolProjection>>>,
}

impl Panel {
    pub(crate) fn new(cx: &Context<'_>) -> Self {
        Self {
            root: View::new(cx.app).column().padding_edge(Edge::Left, 3 + ICON_WIDTH).visible(false),
            tui: cx.tui.weak(),
            toggles: cx.toggles.clone(),
            events: cx.events.clone(),
            blocks: RefCell::default(),
            tool_projection: Cell::new(None),
        }
    }

    pub(crate) fn root(&self) -> &View {
        &self.root
    }

    /// Only an explicit close resets a long preview. A row temporarily
    /// removed by virtualization must keep its expansion state.
    pub(crate) fn close(&self) {
        for block in self.blocks.borrow().iter() {
            if block.full.get() {
                block.full.flip();
            }
        }
        self.clear();
    }

    pub(crate) fn clear(&self) {
        self.tool_projection.take();
        if !self.blocks.borrow().is_empty() {
            self.root.clear();
            self.blocks.borrow_mut().clear();
            self.root.visible(false);
        }
    }

    pub(crate) fn restyle(&self) {
        for block in self.blocks.borrow().iter() {
            block.paint();
        }
    }

    pub(crate) fn show<'a>(
        &self,
        key: &str,
        width: usize,
        result: impl Into<Cow<'a, str>>,
        error: Option<&str>,
        failed: bool,
    ) {
        self.show_code(key, width, result.into(), error, failed, None);
    }

    pub(super) fn show_tool(&self, cx: &Context<'_>, props: &Props<'_>, failed: bool, code_mode: bool) {
        let key = &props.part.id;
        let width = cx.content_width();
        let mut previous = self.tool_projection.take();
        // Only the certified text append of this same message can skip reading
        // the tool's static result. A gap, refit, direct show, source change or
        // new panel always follows the normal projection/cleaning route.
        if let Some(projection) = previous.as_mut()
            && cx.text_append_message.is_some()
            && cx.lookup.key(props.message) == cx.text_append_message
            && projection.same_source(cx.session, props.message, key, width, failed, code_mode)
        {
            let revision = cx.tui.data.flushed_revision();
            if projection.adjacent(revision) {
                projection.revision = revision.expect("checked adjacent source revision");
                self.tool_projection.set(previous);
                return;
            }
        }
        let code = code_mode.then(|| props.input.get("code").str()).flatten();
        let reused = self
            .blocks
            .borrow()
            .first()
            .filter(|block| {
                block.key == *key
                    && matches!(block.part, "result" | "Вывод")
                    && props.joined_output_is(block.text.as_str())
            })
            .cloned();
        // If the exact raw bytes already match the block, they can go through the same cleaning and section
        // checks borrowed. Otherwise join the original parts first, including any ANSI sequence spanning them.
        let raw = reused
            .as_ref()
            .map_or_else(|| props.output().unwrap_or_default(), |block| Cow::Borrowed(block.text.as_str()));
        self.show_code(key, width, raw, props.error(), failed, code);
        if self.blocks.borrow().iter().any(|block| block.text.len() >= 64 * 1024)
            && let Some(revision) = cx.tui.data.flushed_revision()
        {
            let mut projection = previous
                .filter(|old| old.same_source(cx.session, props.message, key, width, failed, code_mode))
                .unwrap_or_else(|| {
                    Box::new(ToolProjection {
                        revision,
                        session: cx.session.clone(),
                        message: props.message.to_owned(),
                        tool: key.clone(),
                        width,
                        failed,
                        code_mode,
                    })
                });
            projection.revision = revision;
            self.tool_projection.set(Some(projection));
        }
    }

    pub(super) fn show_code(
        &self,
        key: &str,
        width: usize,
        result: Cow<'_, str>,
        error: Option<&str>,
        failed: bool,
        code: Option<&str>,
    ) {
        self.show_shared(key, width, result, error, failed, code, None);
    }

    fn show_shared(
        &self,
        key: &str,
        width: usize,
        result: Cow<'_, str>,
        error: Option<&str>,
        failed: bool,
        code: Option<&str>,
        shared: Option<&Rc<String>>,
    ) {
        self.tool_projection.take();
        let Some(tui) = self.tui.upgrade() else { return };
        let result = strip_ansi(result);
        let error = strip_ansi(error.unwrap_or_default());
        let code = strip_ansi(code.unwrap_or_default());
        let sections = code_sections(result, error, code, failed);
        let width = width.saturating_sub(8).max(1);
        let matches = {
            let blocks = self.blocks.borrow();
            let matches = sections.each_ref().map(|section| {
                let (part, text, failed) = section.as_ref()?;
                blocks.iter().position(|block| {
                    (block.key.as_str(), block.width, block.part, block.text.as_str(), block.failed)
                        == (key, width, *part, text.as_ref(), *failed)
                })
            });
            if matches.iter().flatten().copied().eq(0..blocks.len())
                && sections.iter().flatten().count() == blocks.len()
            {
                return;
            }
            matches
        };
        let mut previous: Vec<_> = self.blocks.take().into_iter().map(Some).collect();
        let mut blocks = Vec::new();
        // Section order is fixed and section names are unique. Surviving widgets are already in relative order.
        for (section, matched) in sections.into_iter().zip(matches) {
            let Some((part, text, failed)) = section else { continue };
            let block = matched.and_then(|index| previous[index].take());
            blocks.push((part, text, failed, block));
        }
        for block in previous.into_iter().flatten() {
            block.root.detach();
        }
        let blocks: Vec<_> = blocks
            .into_iter()
            .enumerate()
            .map(|(index, (part, text, failed, block))| {
                block.unwrap_or_else(|| {
                    let text = ResultText::section(text, shared);
                    let block = Block::new(&tui, key.to_owned(), width, part, text, failed, self);
                    self.root.insert(index, &block.root);
                    block
                })
            })
            .collect();
        self.root.visible(!blocks.is_empty());
        self.blocks.replace(blocks);
    }
}

// Visibility and equivalence are unchanged; keep an owned cleaned string
// from strip_ansi() intact until the mounted block takes it.
type CodeSection<'a> = (&'static str, Cow<'a, str>, bool);

fn code_sections<'a>(
    result: Cow<'a, str>,
    error: Cow<'a, str>,
    code: Cow<'a, str>,
    failed: bool,
) -> [Option<CodeSection<'a>>; 3] {
    let title = if code.is_empty() { "result" } else { "Вывод" };
    let visible = result.trim();
    let result_visible = !visible.is_empty();
    let error_visible = !error.trim().is_empty() && error.trim() != visible;
    let code_visible = !code.trim().is_empty() && code.trim() != visible;
    [
        result_visible.then_some((title, result, failed)),
        error_visible.then_some(("error", error, true)),
        code_visible.then_some(("JavaScript", code, false)),
    ]
}

fn compact_section(text: Cow<'_, str>) -> String {
    text.into_owned().into_boxed_str().into_string()
}

/// Large shell snapshots can also supply an expanded result's Copy bytes.
pub(super) enum ResultText {
    Owned(String),
    Shared(Rc<String>),
}

impl std::ops::Deref for ResultText {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl ResultText {
    pub(super) fn printed(text: String) -> Self {
        if text.len() >= 64 * 1024 {
            Self::Shared(Rc::new(text))
        } else {
            Self::Owned(text)
        }
    }

    pub(super) fn shared(&self) -> Option<&Rc<String>> {
        match self {
            Self::Shared(text) => Some(text),
            Self::Owned(_) => None,
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Shared(text) => text.as_str(),
            Self::Owned(text) => text.as_str(),
        }
    }

    fn section(text: Cow<'_, str>, shared: Option<&Rc<String>>) -> Self {
        // Only the exact borrowed snapshot can share its allocation. Cleaned ANSI output,
        // clipped pages, unrelated results and other sections retain their own text.
        if let (Some(shared), Cow::Borrowed(text)) = (shared, &text)
            && std::ptr::eq::<str>(*text, shared.as_str())
        {
            return Self::Shared(Rc::clone(shared));
        }
        Self::Owned(compact_section(text))
    }
}

struct Block {
    key: String,
    width: usize,
    part: &'static str,
    text: ResultText,
    failed: bool,
    full: Switch,
    theme: Live,
    root: View,
    body: Text,
    heading: Option<Text>,
    more: Text,
    copy: Text,
}

impl Block {
    fn new(
        tui: &Tui,
        key: String,
        width: usize,
        part: &'static str,
        text: ResultText,
        failed: bool,
        panel: &Panel,
    ) -> Rc<Self> {
        let full = panel.toggles.switch();
        full.key(format!("tool block {part} {key}"));
        let app = &tui.app;
        let body = Text::new(app, "").wrap(WrapMode::Char);
        let button = |label| {
            Text::new(app, label)
                .wrap(WrapMode::None)
                .truncate(true)
                .selectable(false)
                .mouse_pointer(MousePointer::POINTER)
        };
        let more = button("").grow(1.0).min_width(0);
        let copy = button("Копировать").shrink(0.0);
        let controls = View::new(app).row().gap(1).justify(Justify::End).child(&more).child(&copy);
        let root = View::new(app).column().shrink(0.0).padding_edge(Edge::Left, 1).padding_edge(Edge::Right, 1);
        let heading = matches!(part, "JavaScript" | "Вывод").then(|| Text::new(app, part).selectable(false));
        if let Some(title) = &heading {
            root.add(title);
        }
        root.add(&body);
        root.add(&controls);
        let block = Rc::new(Self {
            key,
            width,
            part,
            text,
            failed,
            full,
            theme: tui.live_theme(),
            root,
            body,
            heading,
            more,
            copy,
        });
        let events = panel.events.clone();
        block.more.on_click(bind!(block, |block, cx, _| {
            cx.stop_propagation();
            if !cx.app().selected_text().is_some_and(|s| !s.is_empty()) {
                events.hold_for_disclosure();
                block.full.flip();
                block.paint();
            }
        }));
        let weak = tui.weak();
        block.copy.on_click(bind!(block, |block, cx, _| {
            cx.stop_propagation();
            if let Some(tui) = weak.upgrade() {
                crate::features::selection::copy(&tui, block.text.as_str(), "Текст скопирован");
            }
        }));
        for (button, more) in [(&block.more, true), (&block.copy, false)] {
            button.on_hover(bind!(block, |block, _, hovered| {
                let theme = block.theme.get();
                let text = if more { &block.more } else { &block.copy };
                text.fg(if hovered { theme.text.base } else { theme.text.action.secondary.base });
            }));
        }
        block.paint();
        block
    }

    fn paint(&self) {
        let theme = self.theme.get();
        let bg = theme.background.raised.base;
        let fg = if self.failed { theme.text.feedback.error.base } else { theme.text.base };
        let text = self.text.trim_end();
        let (peek, long) = prefix(text, self.width, false);
        let full = long && self.full.get();
        self.root.bg(bg);
        if let Some(title) = &self.heading {
            title.fg(theme.syntax.keyword);
        }
        self.body.fg(fg);
        if full {
            let (shown, clipped) = prefix(text, self.width, true);
            self.body.set_text(if clipped {
                format!("{shown}\n… Текст обрезан")
            } else {
                shown.to_owned()
            });
        } else if long {
            self.body.set_text(faded(peek, fg, bg, self.width));
        } else {
            self.body.set_text(peek);
        }
        self.more.visible(long).fg(theme.text.action.secondary.base);
        if long {
            let label = if full {
                "Свернуть".to_owned()
            } else if text.len() > FULL_BYTES {
                more_label(0)
            } else {
                more_label(hidden_lines(text, peek))
            };
            self.more.set_text(format!("{} {label}", if full { "▲" } else { "▼" }));
        }
        self.copy.fg(theme.text.action.secondary.base);
    }
}

/// Both a shell message and a shell tool keep their own paging lifecycle.
pub(crate) struct CommandRow {
    root: View,
    pub(crate) header: InlineTool,
    panel: Panel,
    pub(crate) expanded: Switch,
    clickable: Cell<bool>,
}

pub(crate) struct Command<'a> {
    pub id: &'a str,
    pub text: &'a str,
    pub width: usize,
    pub running: bool,
    pub background: bool,
    pub permission: bool,
    pub has_pages: bool,
    // Clipped pages already own the note and text; transfer that buffer to the panel.
    pub output: Cow<'a, str>,
    /// Present only for a shell tool with a large retained printed snapshot.
    pub(crate) shared_output: Option<&'a Rc<String>>,
    pub error: Option<&'a str>,
}

impl CommandRow {
    pub(crate) fn new(cx: &Context<'_>) -> Self {
        let header = InlineTool::new(cx);
        let panel = Panel::new(cx);
        let root = View::new(cx.app).column().shrink(0.0).child(header.root()).child(panel.root());
        Self { root, header, panel, expanded: cx.toggles.switch(), clickable: Cell::new(false) }
    }

    pub(crate) fn root(&self) -> &View {
        &self.root
    }

    pub(crate) fn restyle(&self) {
        self.header.restyle();
        self.panel.restyle();
    }

    pub(crate) fn toggle(&self) -> Option<bool> {
        if !self.clickable.get() {
            return None;
        }
        self.panel.events.hold_for_disclosure();
        let open = self.expanded.flip();
        if !open {
            self.panel.close();
        }
        Some(open)
    }

    /// The complete result kept for Copy, not just the visible (possibly clipped) preview.
    pub(crate) fn shows_result(&self, key: &str, text: &str) -> bool {
        self.panel
            .blocks
            .borrow()
            .first()
            .is_some_and(|block| block.key == key && block.part == "result" && block.text.as_str() == text)
    }

    pub(crate) fn paint(&self, cmd: Command<'_>) {
        let clean = strip_ansi(cmd.text);
        let width = command_width(cmd.width, cmd.background);
        let short = one_line(&clean, width);
        let long = short.as_str() != clean.as_ref();
        let failed = cmd.error.is_some();
        let clickable = long || cmd.has_pages || failed || !cmd.output.trim().is_empty();
        self.clickable.set(clickable);
        self.header.set(Inline {
            id: cmd.id.to_owned(),
            icon: if failed {
                "✗"
            } else if cmd.permission {
                "!"
            } else {
                "✓"
            },
            color: None,
            complete: true,
            pending: String::new(),
            spinner: cmd.running && !cmd.permission,
            text: if long && self.expanded.get() {
                super::super::shell_output::collapse_command(&clean, PEEK_LINES, width.max(1)).0
            } else {
                short
            },
            permission: cmd.permission,
            error: cmd.error.map(|text| one_line(text, width)),
            clickable,
            badge: cmd.background.then(|| "В фоне".to_owned()),
            counts: None,
            disclosure: clickable.then_some(self.expanded.get()),
            error_click: true,
        });
        if !clickable || !self.expanded.get() {
            self.panel.clear();
            return;
        }
        self.panel.show_shared(cmd.id, cmd.width, cmd.output, cmd.error, failed, None, cmd.shared_output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_result_shares_only_the_exact_clean_printed_snapshot() {
        let printed = ResultText::printed(format!("{}\n\t🧭", "x".repeat(64 * 1024)));
        let source = printed.as_str();
        let owner = printed.shared().unwrap();
        let collapsed = || ResultText::section(strip_ansi(source), Some(owner));
        let first = collapsed();
        assert_eq!(first.as_ptr(), source.as_ptr());
        assert_eq!(Rc::strong_count(owner), 2);
        drop(first);
        assert_eq!(Rc::strong_count(owner), 1);

        // A live page, prefix note, equal but independently allocated text, or substring
        // cannot be mistaken for the complete printed snapshot.
        let distinct = source.to_owned();
        for page in [
            Cow::Borrowed("live page"),
            Cow::Borrowed(&source[1..]),
            Cow::Borrowed(distinct.as_str()),
            Cow::Owned(format!("[Начало вывода пропущено]\n{source}")),
        ] {
            let expected = page.to_string();
            let block = ResultText::section(strip_ansi(page), Some(owner));
            assert_eq!(block.as_str(), expected);
            assert!(matches!(block, ResultText::Owned(_)));
        }

        // The result continues to own the correct Copy bytes after a later update
        // replaces or drops the shell's raw snapshot.
        let survivor = collapsed();
        let expected = source.to_owned();
        drop(printed);
        assert_eq!(survivor.as_str(), expected);

        for size in [0, 128, 64 * 1024 - 1] {
            let small = ResultText::printed("x".repeat(size));
            assert!(small.shared().is_none());
            let block = ResultText::section(strip_ansi(small.as_str()), small.shared());
            assert_eq!(block.as_str(), small.as_str());
            assert!(matches!(block, ResultText::Owned(_)));
        }

        for ansi in ["\x1b[31mred\x1b[0m", "\u{9b}1mbold", "\x1b]title\x07"] {
            let raw = ResultText::printed(format!("{}{ansi}", "x".repeat(64 * 1024)));
            let expected = strip_ansi(raw.as_str()).into_owned();
            let block = ResultText::section(strip_ansi(raw.as_str()), raw.shared());
            assert_eq!(block.as_str(), expected);
            assert!(matches!(block, ResultText::Owned(_)));
        }
    }

    #[test]
    fn bounded_command_labels_have_the_same_visible_title_and_disclosure() {
        let header = |text: &str, width: usize| {
            let clean = strip_ansi(text);
            let short = one_line(&clean, width);
            let clipped = short.as_str() != clean.as_ref();
            let expanded = super::super::super::shell_output::collapse_command(&clean, PEEK_LINES, width.max(1)).0;
            (short, expanded, clipped)
        };
        let command = "x".repeat(24_000);
        for background in [false, true] {
            for width in [0, 16, 30, 42, 90, 143, 2_000] {
                for prefix in ["", "exec_command ", "$ cd 文 && ", "$ cd folder && "] {
                    let title_width = command_width(width, background);
                    let limit = PEEK_LINES.saturating_mul(title_width.max(1)).saturating_add(1);
                    let boundary = limit.saturating_sub(prefix.len());
                    for at in [0, boundary.saturating_sub(1), boundary, boundary + 1] {
                        for token in ["", "\x1b[31m", "\u{9b}2m", "🧭", "\n", "\t", "\r"] {
                            let mut input = command.clone();
                            input.insert_str(at.min(command.len()), token);
                            let full = format!("{prefix}{input}");
                            assert_eq!(
                                header(
                                    &format!("{prefix}{}", visible_command_suffix(prefix, &input, width, background)),
                                    title_width
                                ),
                                header(&full, title_width)
                            );
                        }
                    }
                }
            }
        }
        assert!(visible_command_suffix("exec_command ", &command, 88, false).len() < 960);
    }

    #[test]
    fn footer_counts_only_missing_lines_and_keeps_the_same_prefix() {
        let source = (1..=25).map(|i| format!("  строка {i}")).collect::<Vec<_>>().join("\n");
        let (peek, long) = prefix(&source, 100, false);
        assert!(long);
        assert_eq!(peek.lines().count(), 12);
        assert!(peek.starts_with("  строка 1\n"));
        assert_eq!(prefix(&source, 100, true), (source.as_str(), false));
        for (n, noun) in [(1, "строку"), (2, "строки"), (11, "строк"), (12, "строк"), (21, "строку"), (114, "строк")]
        {
            assert_eq!(more_label(n), format!("Показать ещё {n} {noun}"));
        }
        assert_eq!(more_label(0), "Показать больше");
    }

    #[test]
    fn hidden_lines_match_line_iterator_even_inside_a_wrapped_line() {
        for raw in ["", "\n\nlast", " single line ", "a\n\n", "a\r\n界\n\r\nω\r\n", "a\rbc\n  x"] {
            let text = raw.trim_end();
            let ends = text.char_indices().map(|(index, _)| index).chain(std::iter::once(text.len()));
            for end in ends {
                let shown = text[..end].trim_end();
                assert_eq!(hidden_lines(text, shown), text.lines().count() - shown.lines().count());
            }
        }
    }

    #[test]
    fn one_long_line_respects_real_cells_and_both_byte_caps() {
        let text = format!("a{}", "я🦀".repeat(10_000));
        let (peek, more) = prefix(&text, 500, false);
        let (full, clipped) = prefix(&text, 500, true);
        assert!(more && clipped && full.starts_with(peek));
        assert!(peek.len() <= PEEK_BYTES && full.len() <= FULL_BYTES);
        assert_eq!(prefix(&"a".repeat(121), 10, false).0.len(), 120);
        assert_eq!(prefix(&"я".repeat(401), 1, true).0.chars().count(), 400);
    }

    #[test]
    fn ascii_wraps_cut_after_the_last_row_and_before_explicit_newlines() {
        let wrapped = "ab".repeat(31);
        assert_eq!(prefix(&wrapped, 5, false), (&wrapped[..60], true));
        let bounded = format!("{}unseen", "12345\n".repeat(12));
        assert_eq!(prefix(&bounded, 5, false), (&bounded[..71], true));
        let short = "abcde\n12345";
        assert_eq!(prefix(short, 5, false), (short, false));
        let mixed = format!("{}α\t末", "a\n".repeat(11));
        assert_eq!(prefix(&mixed, 4, false), (&mixed[..24], true));
        let bytes = format!("{}末", "a".repeat(PEEK_BYTES - 1));
        assert_eq!(prefix(&bytes, PEEK_BYTES, false), (&bytes[..PEEK_BYTES - 1], true));
    }
}
