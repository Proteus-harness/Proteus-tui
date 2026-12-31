//! Find-in-session bar, key mode, match navigation, and Markdown highlight attachment.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::sync::Arc;

use opencode_store::MessageKey;
use opencode_ui::markdown::{
    CodeBlockKind, CodeBlockRenderers, MarkdownParser, ParsedMarkdown, ShownBlock, hyperlinks, tag_untagged_code_blocks,
};
use opentui::syntax::SyntaxTheme;
use opentui::widget::{CodeBlock, InlineContext, InlineSpan, Input, Markdown, MarkdownColors, WeakWidget};

use super::find::{
    FindList, FindMatch, FindPartId, FindPartKey, FindPattern, PLAIN_FENCE_LANG, find_key, find_ranges,
    paint_inline_spans, paint_spans, wrapped_row,
};
use super::messages::list::{Context, Transcript};
use super::scroll::{self, after_layout};
use crate::features::session_links::{self, Links};
use crate::prelude::*;

pub const FIND_MODE: &str = "find";

type RowLocator = Box<dyn Fn() -> Option<f64>>;
type OnVisibility = Box<dyn Fn(&Tui, bool)>;

/// What a mounted row counted. `text` is a hash of the part's source, which the store already holds.
struct ShownEntry {
    seen: bool,
    pattern_key: String,
    text: u64,
    linked: bool,
    conceal: bool,
    hyperlinks: bool,
    has_claimed: bool,
    count: usize,
}

impl ShownEntry {
    fn matches(&self, pattern: &FindPattern, text: u64, conceal: bool, links: bool) -> bool {
        self.pattern_key == pattern.key && (self.text, self.conceal, self.hyperlinks) == (text, conceal, links)
    }
}

/// Sparse transcript order. Cold Markdown alone needs a copy for parsing outside the store read.
/// An unresolved entry without source needs a real plugin mount to settle the count.
enum PartCount {
    Known(usize),
    Pending { text: u64, source: Option<String>, physical: Option<MessageKey> },
}

struct CachedBlock {
    text: String,
    claimed: bool,
}

/// An unmounted part's shown blocks, for the source whose hash is `text`. `linked` parts mention a session, whose
/// title can change; `sized` ones have a fence a renderer classified at the terminal's width.
struct CachedBlocks {
    seen: bool,
    /// The current query only. Query changes keep the parse and invalidate the count.
    count: Option<(bool, usize)>,
    text: u64,
    /// The exact physical assistant row at the completed source scan.
    physical: Option<MessageKey>,
    linked: bool,
    sized: bool,
    conceal: bool,
    hyperlinks: bool,
    blocks: Vec<CachedBlock>,
}

/// Mark even zero-hit parts during the store read. Once that read ends, entries from
/// earlier pages can be dropped before allocating any new parsed blocks.
#[allow(clippy::too_many_arguments)]
fn markdown_count(
    source: &str,
    physical: Option<MessageKey>,
    certified: bool,
    pattern: &FindPattern,
    conceal: bool,
    links: bool,
    shown: Option<&mut ShownEntry>,
    parsed: Option<&mut CachedBlocks>,
) -> PartCount {
    let text = if certified && physical.is_some() {
        parsed.as_ref().filter(|entry| entry.physical == physical)
            .map_or_else(|| digest(source), |entry| entry.text)
    } else {
        digest(source)
    };
    let mut parsed = parsed.filter(|entry| (entry.text, entry.conceal, entry.hyperlinks) == (text, conceal, links));
    if let Some(entry) = parsed.as_mut() {
        entry.seen = true;
        entry.physical = physical;
    }
    if let Some(entry) = shown.filter(|entry| entry.matches(pattern, text, conceal, links)) {
        entry.seen = true;
        if !entry.has_claimed {
            return PartCount::Known(entry.count);
        }
    }
    let Some(entry) = parsed else { return PartCount::Pending { text, source: Some(source.to_owned()), physical } };
    match *entry.count.get_or_insert_with(|| scan_cached_blocks(&entry.blocks, pattern)) {
        (false, count) => PartCount::Known(count),
        (true, _) => PartCount::Pending { text, source: None, physical },
    }
}

fn reset_counts(parsed: &mut HashMap<FindPartKey, CachedBlocks>) {
    for entry in parsed.values_mut() {
        entry.count = None;
    }
}

fn finish_window(parsed: &mut HashMap<FindPartKey, CachedBlocks>, shown: &mut HashMap<FindPartKey, ShownEntry>) {
    parsed.retain(|_, entry| std::mem::take(&mut entry.seen));
    shown.retain(|_, entry| std::mem::take(&mut entry.seen));
    // Find can stay open while a long loaded window is replaced with a much shorter one.
    // Keep normal scratch capacity, but don't keep oversized tables for pages no longer in view.
    trim_window_cache(parsed);
    trim_window_cache(shown);
}

fn trim_window_cache<T>(cache: &mut HashMap<FindPartKey, T>) {
    if cache.capacity() > cache.len().saturating_mul(4).max(256) {
        cache.shrink_to_fit();
    }
}

fn digest(text: &str) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one(text)
}

/// Session links draw a mentioned session's title, so another session's change can change what such a part shows.
fn linked(text: &str) -> bool {
    text.contains("ses_")
}

struct FindSpot {
    matched: FindMatch,
    pattern_key: String,
    row: RowLocator,
}

/// Active find state read by mounted transcript rows during a render or patch.
pub struct FindSnapshot {
    pub pattern: FindPattern,
    pub current: Option<FindMatch>,
    parse_epoch: u64,
    handle: Weak<FindInner>,
}

impl FindSnapshot {
    /// Occurrence index of the current match if it falls inside `key`.
    pub fn current_occurrence(&self, key: &FindPartKey) -> Option<usize> {
        self.current.as_ref().filter(|matched| matched.key == *key).map(|matched| matched.occurrence)
    }

    /// Parses `source` through the shared widget-free native Markdown engine.
    pub fn parse_markdown(&self, tui: &Tui, source: &str, conceal: bool) -> ParsedMarkdown {
        match self.handle.upgrade() {
            Some(inner) => inner.parse_markdown(tui, source, conceal),
            None => ParsedMarkdown::default(),
        }
    }

    /// Reports how many matches a rendered part shows for the current pattern.
    pub fn counted(&self, key: FindPartKey, text: &str, conceal: bool, links: bool, has_claimed: bool, count: usize) {
        if let Some(inner) = self.handle.upgrade() {
            inner.counted(key, &self.pattern, text, conceal, links, has_claimed, count);
        }
    }

    /// Reports how to read the screen row of `matched` once laid out.
    pub fn located(&self, matched: FindMatch, row: impl Fn() -> Option<f64> + 'static) {
        if let Some(inner) = self.handle.upgrade() {
            inner.located(matched, &self.pattern.key, Box::new(row));
        }
    }
}

/// Cloneable weak handle given to [`Transcript`] so rows can query active find state with zero cost
/// when Find is closed.
#[derive(Clone, Default)]
pub struct FindHandle(Weak<FindInner>);

impl FindHandle {
    pub fn snapshot(&self) -> Option<FindSnapshot> {
        let inner = self.0.upgrade()?;
        if !inner.open.get() {
            return None;
        }
        let pattern = inner.pattern.borrow().clone()?;
        let current = inner.current();
        Some(FindSnapshot { pattern, current, parse_epoch: inner.parse_epoch.get(), handle: self.0.clone() })
    }
}

/// Session-scoped controller for Find-in-session. The bar widgets and native Markdown parser mount
/// lazily on first open so sessions that never open Find allocate neither.
pub struct Find(Rc<FindInner>);

pub(super) struct FindInner {
    tui: Weak<Tui>,
    this: Weak<FindInner>,
    transcript: Transcript,
    scroll: Weak<scroll::Inner>,
    root: View,
    bar: RefCell<Option<FindBar>>,
    parser: RefCell<Option<MarkdownParser>>,
    parsed_cache: RefCell<HashMap<FindPartKey, CachedBlocks>>,
    /// A completed, non-reentrant scan of this session's immutable source.
    source_at: RefCell<Option<(SessionID, u64)>>,
    source_scan: Cell<u64>,
    on_visibility: OnVisibility,
    open: Cell<bool>,
    query: RefCell<String>,
    pattern: RefCell<Option<FindPattern>>,
    selected: RefCell<Option<FindMatch>>,
    shown: RefCell<HashMap<FindPartKey, ShownEntry>>,
    list: RefCell<FindList>,
    index: Cell<usize>,
    seek: RefCell<Option<FindMatch>>,
    spot: RefCell<Option<FindSpot>>,
    reconcile_due: Cell<bool>,
    pinning: Cell<bool>,
    parse_epoch: Cell<u64>,
    layers: RefCell<Vec<Disposer>>,
    resize: Cell<Option<HandlerId>>,
    settings: RefCell<Option<Disposer>>,
}

struct FindBar {
    frame: View,
    body: View,
    input: Input,
    counter: Text,
    bottom: View,
    edge: View,
    next_hint: Text,
    prev_hint: Text,
    close_hint: Text,
}

impl FindBar {
    fn new(tui: &Tui, inner: &Rc<FindInner>) -> Self {
        let app = &tui.app;
        let theme = tui.page();
        let width = app.size().0;
        let padding = if width < 44 { 1 } else { 2 };
        let cursor = crate::features::system_commands::cursor(&tui.config());
        let input = Input::new(app)
            .width(Length::percent(100.0))
            .placeholder("Find in session...")
            .cursor_style(cursor.0, cursor.1);
        input.on_change(bind!(inner, |inner, _, value| {
            let Some(tui) = inner.tui.upgrade() else { return };
            inner.on_input(&tui, value);
        }));
        let counter = Text::new(app, "Find").wrap(WrapMode::None);
        let counter_row = View::new(app).row().shrink(0.0).padding_edge(Edge::Top, 1).child(&counter);
        let body = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .shrink(0.0)
            .width(Length::percent(100.0))
            .padding_edge(Edge::Left, padding)
            .padding_edge(Edge::Right, padding)
            .padding_edge(Edge::Top, 1)
            .child(&input)
            .child(&counter_row);
        let frame = View::new(app)
            .column()
            .width(Length::percent(100.0))
            .shrink(0.0)
            .border_sides(Sides::LEFT)
            .border_chars(Some(border_chars('┃', '╹', ' ')))
            .child(&body);
        let edge = View::new(app).height(1).grow(1.0).basis(Length::Auto).border_sides(Sides::BOTTOM);
        let bottom = View::new(app).row().height(1).shrink(0.0).border_sides(Sides::LEFT).child(&edge);
        let wide = width >= 50;
        let next_hint = Text::new(app, "").wrap(WrapMode::None).shrink(0.0).visible(wide);
        let prev_hint = Text::new(app, "").wrap(WrapMode::None).shrink(0.0).visible(wide);
        let close_hint = Text::new(app, "").wrap(WrapMode::None).shrink(0.0);
        let footer = View::new(app)
            .row()
            .width(Length::percent(100.0))
            .height(1)
            .shrink(0.0)
            .justify(Justify::End)
            .gap(2)
            .child(&next_hint)
            .child(&prev_hint)
            .child(&close_hint);
        inner.root.add(&frame);
        inner.root.add(&bottom);
        inner.root.add(&footer);
        let bar = Self { frame, body, input, counter, bottom, edge, next_hint, prev_hint, close_hint };
        bar.paint(&theme, "", 0, 0);
        bar
    }

    fn paint(&self, theme: &Theme, query: &str, index: usize, count: usize) {
        let background = theme.decrease(&theme.background.raised.base, 1);
        self.frame.border_color(theme.border.base);
        self.body.bg(background);
        self.input
            .colors(theme.text.base, Color::TRANSPARENT)
            .focused_colors(theme.text.base, Color::TRANSPARENT)
            .placeholder_color(theme.text.muted)
            .cursor_color(theme.text.base);
        let opaque = background.a != 0;
        self.bottom.border_color(theme.border.base).border_chars(Some(border_chars(
            if opaque { '╹' } else { ' ' },
            ' ',
            ' ',
        )));
        self.edge.border_color(background).border_chars(Some(border_chars(' ', ' ', if opaque { '▀' } else { ' ' })));
        let muted = Style::new().fg(theme.text.muted);
        self.next_hint.fg(theme.text.base).set_text(vec![Span::raw("enter "), Span::styled("next", muted)]);
        self.prev_hint.fg(theme.text.base).set_text(vec![Span::raw("shift+enter "), Span::styled("previous", muted)]);
        self.close_hint.fg(theme.text.base).set_text(vec![Span::raw("esc "), Span::styled("close", muted)]);
        self.paint_counter(theme, query, index, count);
    }

    fn paint_counter(&self, theme: &Theme, query: &str, index: usize, count: usize) {
        self.counter.fg(theme.text.base);
        if query.is_empty() {
            self.counter.set_text("Find");
            return;
        }
        let status = if count > 0 { format!(" · {} of {count}", index + 1) } else { " · No matches".to_owned() };
        self.counter.set_text(vec![Span::raw("Find"), Span::styled(status, Style::new().fg(theme.text.muted))]);
    }

    fn layout_for_width(&self, width: u16) {
        let padding = if width < 44 { 1 } else { 2 };
        self.body.padding_edge(Edge::Left, padding).padding_edge(Edge::Right, padding);
        let wide = width >= 50;
        self.next_hint.visible(wide);
        self.prev_hint.visible(wide);
    }
}

impl Find {
    pub fn new(
        tui: &Tui,
        transcript: &Transcript,
        scroll: &scroll::Controls,
        on_visibility: impl Fn(&Tui, bool) + 'static,
    ) -> Self {
        let root = View::new(&tui.app).column().width(Length::percent(100.0)).shrink(0.0).visible(false);
        let inner = Rc::new_cyclic(|this| FindInner {
            tui: tui.weak(),
            this: this.clone(),
            transcript: transcript.clone(),
            scroll: Rc::downgrade(&scroll.0),
            root,
            bar: RefCell::new(None),
            parser: RefCell::new(None),
            parsed_cache: RefCell::new(HashMap::new()),
            source_at: RefCell::default(),
            source_scan: Cell::new(0),
            on_visibility: Box::new(on_visibility),
            open: Cell::new(false),
            query: RefCell::new(String::new()),
            pattern: RefCell::new(None),
            selected: RefCell::new(None),
            shown: RefCell::new(HashMap::new()),
            list: RefCell::default(),
            index: Cell::new(0),
            seek: RefCell::new(None),
            spot: RefCell::new(None),
            reconcile_due: Cell::new(false),
            pinning: Cell::new(false),
            parse_epoch: Cell::new(0),
            layers: RefCell::default(),
            resize: Cell::new(None),
            settings: RefCell::default(),
        });
        transcript.set_find(FindHandle(Rc::downgrade(&inner)));
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn is_open(&self) -> bool {
        self.0.open.get()
    }

    pub fn input(&self) -> Option<Input> {
        self.0.bar.borrow().as_ref().map(|bar| bar.input.clone())
    }

    pub fn close(&self, tui: &Tui, restore_prompt: bool) {
        self.0.close(tui, restore_prompt);
    }

    /// Recomputes matches after transcript or session-title updates while Find is open.
    pub fn sync(&self, tui: &Tui, sessions_changed: bool) {
        if !self.0.open.get() {
            return;
        }
        if sessions_changed {
            let (mut cache, mut shown) = (self.0.parsed_cache.borrow_mut(), self.0.shown.borrow_mut());
            let before = cache.len() + shown.len();
            cache.retain(|_, entry| !entry.linked);
            shown.retain(|_, entry| !entry.linked);
            if cache.len() + shown.len() != before {
                self.0.parse_epoch.set(self.0.parse_epoch.get().wrapping_add(1));
            }
        }
        if self.0.pattern.borrow().is_some() {
            self.0.reconcile(tui);
        }
    }

    pub fn restyle(&self, tui: &Tui) {
        self.0.parsed_cache.borrow_mut().clear();
        self.0.parse_epoch.set(self.0.parse_epoch.get().wrapping_add(1));
        if let Some(bar) = self.0.bar.borrow().as_ref() {
            let theme = tui.page();
            bar.paint(&theme, &self.0.query.borrow(), self.0.index.get(), self.0.list.borrow().total());
        }
    }

    pub(super) fn weak(&self) -> Weak<FindInner> {
        Rc::downgrade(&self.0)
    }
}

impl Drop for Find {
    fn drop(&mut self) {
        let layers = std::mem::take(&mut *self.0.layers.borrow_mut());
        let resize = self.0.resize.take();
        *self.0.settings.borrow_mut() = None;
        *self.0.spot.borrow_mut() = None;
        *self.0.parser.borrow_mut() = None;
        self.0.parsed_cache.borrow_mut().clear();
        if let Some(tui) = self.0.tui.upgrade() {
            if let Some(id) = resize {
                tui.app.remove_handler(id);
            }
            if !layers.is_empty() {
                tui.app.defer(move |_| drop(layers));
            }
        }
    }
}

impl FindInner {
    pub(super) fn open(&self, tui: &Tui) {
        let Some(this) = self.this.upgrade() else { return };
        if self.bar.borrow().is_none() {
            let bar = FindBar::new(tui, &this);
            *self.bar.borrow_mut() = Some(bar);
            self.resize.set(Some(tui.app.on_resize(bind!(self.this, |inner, _, width, _| {
                inner.parsed_cache.borrow_mut().retain(|_, entry| !entry.sized);
                inner.parse_epoch.set(inner.parse_epoch.get().wrapping_add(1));
                if let Some(bar) = inner.bar.borrow().as_ref() {
                    bar.layout_for_width(width);
                }
                if inner.open.get()
                    && inner.pattern.borrow().is_some()
                    && let Some(tui) = inner.tui.upgrade()
                {
                    inner.reconcile(&tui);
                }
            }))));
            *self.settings.borrow_mut() = Some(tui.settings.subscribe(bind!(self.this, |inner, tui| {
                let cursor = crate::features::system_commands::cursor(&tui.config());
                if let Some(bar) = inner.bar.borrow().as_ref() {
                    bar.input.cursor_style(cursor.0, cursor.1);
                }
                if inner.open.get() && inner.pattern.borrow().is_some() {
                    inner.reconcile(tui);
                }
            })));
        }
        if !self.open.replace(true) {
            self.root.visible(true);
            (self.on_visibility)(tui, true);
            let active = Condition::when(bind!(tui, |tui| !tui.dialogs.is_open()));
            let mut layers = self.layers.borrow_mut();
            layers.push(tui.keymap.push_mode(FIND_MODE, active));
            let commands = vec![
                TuiCommand::inline(
                    "return,down",
                    bind!(self.this, |inner, _, _| {
                        if let Some(tui) = inner.tui.upgrade() {
                            inner.move_match(&tui, 1);
                        }
                    }),
                )
                .title("Next match")
                .group("Find"),
                TuiCommand::inline(
                    "shift+return,up",
                    bind!(self.this, |inner, _, _| {
                        if let Some(tui) = inner.tui.upgrade() {
                            inner.move_match(&tui, -1);
                        }
                    }),
                )
                .title("Previous match")
                .group("Find"),
                TuiCommand::inline(
                    "escape",
                    bind!(self.this, |inner, _, _| {
                        if let Some(tui) = inner.tui.upgrade() {
                            inner.close(&tui, true);
                        }
                    }),
                )
                .title("Close find")
                .group("Find"),
            ];
            match tui.keymap.layer(KeymapLayer::new(commands).mode(FIND_MODE)) {
                Ok(disposer) => layers.push(disposer),
                Err(error) => log::error!("find keymap layer: {error}"),
            }
            drop(layers);
            self.paint_counter(tui);
        }
        if let Some(bar) = self.bar.borrow().as_ref() {
            tui.app.focus(&bar.input);
        }
    }

    pub(super) fn close(&self, tui: &Tui, restore_prompt: bool) {
        if !self.open.replace(false) {
            return;
        }
        *self.seek.borrow_mut() = None;
        *self.spot.borrow_mut() = None;
        self.query.borrow_mut().clear();
        *self.pattern.borrow_mut() = None;
        *self.selected.borrow_mut() = None;
        // Taken rather than cleared, so their capacity goes as well.
        drop(std::mem::take(&mut *self.shown.borrow_mut()));
        drop(std::mem::take(&mut *self.parsed_cache.borrow_mut()));
        let _ = self.source_at.take();
        self.source_scan.set(self.source_scan.get().wrapping_add(1));
        *self.parser.borrow_mut() = None;
        drop(std::mem::take(&mut *self.list.borrow_mut()));
        self.index.set(0);
        let layers = std::mem::take(&mut *self.layers.borrow_mut());
        if !layers.is_empty() {
            tui.app.defer(move |_| drop(layers));
        }
        if let Some(bar) = self.bar.borrow().as_ref() {
            bar.input.set_value("");
        }
        self.root.visible(false);
        self.transcript.clear_find_pinned(tui);
        self.transcript.refresh_find(tui);
        crate::features::release::freed(&tui.app);
        if restore_prompt {
            (self.on_visibility)(tui, false);
        }
    }

    fn parse_markdown(&self, tui: &Tui, source: &str, conceal: bool) -> ParsedMarkdown {
        let mut slot = self.parser.borrow_mut();
        let parser = match slot.as_mut() {
            Some(parser) => parser,
            None => match MarkdownParser::new(&tui.app) {
                Ok(parser) => slot.insert(parser),
                Err(_) => return ParsedMarkdown::default(),
            },
        };
        let renderers = self.transcript.renderers();
        let syntax = self.transcript.syntax();
        if source.len() < 128 * 1024 {
            parser.parse(&tui.app, source, renderers, conceal, &syntax, |spans, icx| {
                session_links::transform_readonly(tui, spans, icx)
            })
        } else {
            parser.parse_spans(&tui.app, source, renderers, conceal, &syntax, |spans, table_cell| {
                session_links::transform_readonly_spans(tui, spans, conceal, &syntax, table_cell)
            })
        }
    }

    fn cached_count(
        &self,
        key: &FindPartKey,
        text: u64,
        pattern: &FindPattern,
        conceal: bool,
        links: bool,
    ) -> Option<(bool, usize)> {
        self.parsed_cache
            .borrow()
            .get(key)
            .filter(|entry| (entry.text, entry.conceal, entry.hyperlinks) == (text, conceal, links))
            .map(|entry| scan_cached_blocks(&entry.blocks, pattern))
    }

    /// Parse after the store read, before mounting any dynamic code blocks.
    #[allow(clippy::too_many_arguments)]
    fn inspect_unmounted(
        &self,
        tui: &Tui,
        key: &FindPartKey,
        source: &str,
        text: u64,
        physical: Option<MessageKey>,
        pattern: &FindPattern,
        conceal: bool,
        links: bool,
    ) -> (bool, usize) {
        // A repeated transcript anchor may have filled the cache earlier in this pass.
        if let Some(result) = self.cached_count(key, text, pattern, conceal, links) {
            return result;
        }
        let parsed = self.parse_markdown(tui, source, conceal);
        let renderers = self.transcript.renderers();
        let mut sized = false;
        let mut has_claimed_match = false;
        let mut total = 0;
        let blocks = parsed
            .blocks
            .into_iter()
            .filter_map(|block| {
                if !sized {
                    sized = match &block {
                        ShownBlock::Code { kind: CodeBlockKind::Drawn, .. } => true,
                        ShownBlock::Code { kind: CodeBlockKind::Code, language: Some(language), .. } => {
                            renderers.get(language).is_some()
                        }
                        _ => false,
                    };
                }
                let cached = match block {
                    ShownBlock::Code { kind: CodeBlockKind::Drawn, .. } => return None,
                    ShownBlock::Code { kind: CodeBlockKind::Dynamic, text, .. } => CachedBlock { claimed: true, text },
                    ShownBlock::Code { text, .. }
                    | ShownBlock::Prose { text, .. }
                    | ShownBlock::TableCell { text, .. } => CachedBlock { claimed: false, text },
                };
                let count = pattern.count(&cached.text);
                has_claimed_match |= cached.claimed && count > 0;
                total += count;
                Some(cached)
            })
            .collect();
        let result = (has_claimed_match, total);
        let entry = CachedBlocks {
            seen: false,
            count: (self.pattern.borrow().as_ref() == Some(pattern)).then_some(result),
            text,
            physical,
            linked: linked(source),
            sized,
            conceal,
            hyperlinks: links,
            blocks,
        };
        self.parsed_cache.borrow_mut().insert(key.clone(), entry);
        result
    }

    fn on_input(&self, tui: &Tui, value: &str) {
        if !self.open.get() {
            return;
        }
        value.clone_into(&mut self.query.borrow_mut());
        let key = find_key(value);
        if self.pattern.borrow().as_ref().map(|pattern| pattern.key.as_str()) == key.as_deref() {
            // Equivalent edits just change the displayed input; store changes have their own sync.
            self.paint_counter(tui);
            return;
        }
        *self.pattern.borrow_mut() = key.and_then(FindPattern::compile);
        *self.selected.borrow_mut() = None;
        *self.spot.borrow_mut() = None;
        self.shown.borrow_mut().clear();
        reset_counts(&mut self.parsed_cache.borrow_mut());
        self.recompute(tui);
        self.paint_counter(tui);
        self.transcript.refresh_find(tui);
        self.reveal(tui, self.current());
    }

    fn move_match(&self, tui: &Tui, delta: isize) {
        let len = self.list.borrow().total();
        if len == 0 {
            return;
        }
        let next_index = (self.index.get() as isize + delta).rem_euclid(len as isize) as usize;
        let Some(next) = self.list.borrow().get(next_index) else { return };
        *self.selected.borrow_mut() = Some(next.clone());
        self.index.set(next_index);
        *self.spot.borrow_mut() = None;
        self.paint_counter(tui);
        self.transcript.refresh_find(tui);
        self.reveal(tui, Some(next));
    }

    fn current(&self) -> Option<FindMatch> {
        self.list.borrow().get(self.index.get())
    }

    fn recompute(&self, tui: &Tui) {
        let scan = self.source_scan.get().wrapping_add(1);
        self.source_scan.set(scan);
        // Never certify entries from a partial or reentrant scan. The store
        // exposes no cacheable revision while an apply batch is open.
        let source_at = self.transcript.session().zip(tui.data.flushed_revision());
        let previous = self.source_at.take();
        let certified = source_at.is_some() && previous == source_at;
        let pattern = self.pattern.borrow().clone();
        let conceal = self.transcript.conceal();
        let links = hyperlinks(&tui.app);
        let next_list = match pattern.as_ref() {
            Some(pattern) => {
                let mut plan = Vec::new();
                let mut markdown_key = FindPartKey::message(String::new());
                self.transcript.visit_find_parts(tui, |key, source, markdown| {
                    if !markdown {
                        let count = pattern.count(source);
                        if count > 0 {
                            plan.push((key.into_key(), PartCount::Known(count)));
                        }
                        return;
                    }
                    // Most parts may have no hits. Reuse the ID buffer for lookups and own only retained keys.
                    let physical = if source_at.is_some() && source.len() >= 64 * 1024 {
                        key.text_message()
                    } else {
                        None
                    };
                    key.copy_into(&mut markdown_key);
                    let count = markdown_count(
                        source,
                        physical,
                        certified,
                        pattern,
                        conceal,
                        links,
                        self.shown.borrow_mut().get_mut(&markdown_key),
                        self.parsed_cache.borrow_mut().get_mut(&markdown_key),
                    );
                    if !matches!(count, PartCount::Known(0)) {
                        plan.push((markdown_key.clone(), count));
                    }
                });

                finish_window(&mut self.parsed_cache.borrow_mut(), &mut self.shown.borrow_mut());
                let mut pinned = Vec::new();
                let mut resolved_empty = 0;
                for (key, count) in &mut plan {
                    let PartCount::Pending { text, source, physical } = count else { continue };
                    if let Some(source) = source.take()
                        && let (false, n) = self.inspect_unmounted(tui, key, &source, *text, *physical, pattern, conceal, links)
                    {
                        *count = PartCount::Known(n);
                        resolved_empty += usize::from(n == 0);
                        continue;
                    }
                    pinned.push(key.clone());
                }
                self.pinning.set(true);
                self.transcript.pin_find_rows(tui, &pinned);
                self.pinning.set(false);
                // All remaining entries except resolved zeros and unresolved mounted rows are definite hits.
                let minimum_hits = plan.len() - resolved_empty - pinned.len();
                let shown = self.shown.borrow();
                let mut list = std::mem::take(&mut *self.list.borrow_mut());
                list.replace_counts(
                    minimum_hits,
                    plan.into_iter().map(|(key, count)| {
                        let n = match count {
                            PartCount::Known(n) => n,
                            PartCount::Pending { text, .. } => shown
                                .get(&key)
                                .filter(|entry| entry.matches(pattern, text, conceal, links))
                                .map_or(0, |entry| entry.count),
                        };
                        (key, n)
                    }),
                );
                list
            }
            None => {
                self.parsed_cache.borrow_mut().clear();
                self.transcript.clear_find_pinned(tui);
                FindList::default()
            }
        };
        let selected = self.selected.borrow().clone();
        let next_index = selected.as_ref().and_then(|wanted| next_list.position(wanted)).unwrap_or(0);
        *self.list.borrow_mut() = next_list;
        self.index.set(next_index);
        if self.source_scan.get() == scan && self.open.get()
            && source_at == self.transcript.session().zip(tui.data.flushed_revision())
            && pattern.is_some()
        {
            *self.source_at.borrow_mut() = source_at;
        } else {
            let _ = self.source_at.take();
        }
    }

    fn paint_counter(&self, tui: &Tui) {
        if let Some(bar) = self.bar.borrow().as_ref() {
            bar.paint_counter(&tui.page(), &self.query.borrow(), self.index.get(), self.list.borrow().total());
        }
    }

    fn reveal(&self, tui: &Tui, target: Option<FindMatch>) {
        *self.seek.borrow_mut() = target.clone();
        if self.pattern.borrow().is_none() {
            return;
        }
        let Some(target) = target else { return };
        self.transcript.mount_find_row(tui, &target.key);
        after_layout(
            &tui.app,
            bind!(self.this, |inner| {
                if let Some(tui) = inner.tui.upgrade() {
                    inner.locate(&tui, target);
                }
            }),
        );
    }

    fn locate(&self, tui: &Tui, target: FindMatch) {
        if self.seek.borrow().as_ref() != Some(&target) {
            return;
        }
        let active_key = self.pattern.borrow().as_ref().map(|pattern| pattern.key.clone());
        let row = self.spot.borrow().as_ref().and_then(|spot| {
            (spot.matched == target && Some(&spot.pattern_key) == active_key.as_ref()).then(|| (spot.row)()).flatten()
        });
        if let Some(screen_y) = row {
            *self.seek.borrow_mut() = None;
            if let Some(scroll) = self.scroll.upgrade() {
                scroll.center_find(tui, target.key.message_id, screen_y);
            }
            return;
        }
        let Some(rect) = self.transcript.find_row_rect(tui, &target.key) else { return };
        let viewport = self.transcript.scroll().rect();
        let clamped =
            rect.screen_y < viewport.screen_y && self.spot.borrow().as_ref().is_some_and(|spot| spot.matched == target);
        let offscreen = rect.screen_y + f64::from(rect.height) <= viewport.screen_y
            || rect.screen_y >= viewport.screen_y + f64::from(viewport.height);
        if rect.height > 0.0
            && (offscreen || clamped)
            && let Some(scroll) = self.scroll.upgrade()
        {
            scroll.center_find(tui, target.key.message_id.clone(), rect.screen_y);
            after_layout(
                &tui.app,
                bind!(self.this, |inner| {
                    let Some(tui) = inner.tui.upgrade() else { return };
                    after_layout(
                        &tui.app,
                        bind!(inner.this, |inner| {
                            if let Some(tui) = inner.tui.upgrade() {
                                inner.locate(&tui, target);
                            }
                        }),
                    );
                }),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn counted(
        &self,
        key: FindPartKey,
        pattern: &FindPattern,
        source: &str,
        conceal: bool,
        links: bool,
        has_claimed: bool,
        count: usize,
    ) {
        let text = digest(source);
        let mut shown = self.shown.borrow_mut();
        let before = shown
            .get(&key)
            .filter(|entry| entry.matches(pattern, text, conceal, links))
            .map(|entry| (entry.has_claimed, entry.count));
        if before == Some((has_claimed, count)) {
            return;
        }
        // A part first counted mounted that the last recompute counted unmounted, to the same total, changes nothing.
        let agrees = before.is_none()
            && !has_claimed
            && self.cached_count(&key, text, pattern, conceal, links) == Some((false, count));
        shown.insert(
            key,
            ShownEntry {
                seen: false,
                pattern_key: pattern.key.clone(),
                text,
                linked: linked(source),
                conceal,
                hyperlinks: links,
                has_claimed,
                count,
            },
        );
        drop(shown);
        if self.pinning.get() || agrees {
            return;
        }
        if !self.reconcile_due.replace(true)
            && let Some(tui) = self.tui.upgrade()
        {
            tui.app.defer(bind!(self.this, |inner, _| {
                // A reconcile since the count was reported already took it in.
                if inner.reconcile_due.get()
                    && let Some(tui) = inner.tui.upgrade()
                {
                    inner.reconcile(&tui);
                }
            }));
        }
    }

    fn reconcile(&self, tui: &Tui) {
        self.reconcile_due.set(false);
        if !self.open.get() {
            return;
        }
        let previous = self.current();
        self.recompute(tui);
        self.paint_counter(tui);
        let next = self.current();
        if next != previous {
            self.transcript.refresh_find(tui);
            if *self.seek.borrow() != next {
                self.reveal(tui, next);
            }
        }
    }

    fn located(&self, matched: FindMatch, pattern_key: &str, row: RowLocator) {
        if self.pattern.borrow().as_ref().is_none_or(|pattern| pattern.key != pattern_key) {
            return;
        }
        *self.spot.borrow_mut() = Some(FindSpot { matched: matched.clone(), pattern_key: pattern_key.to_owned(), row });
        if self.seek.borrow().as_ref() == Some(&matched)
            && let Some(tui) = self.tui.upgrade()
        {
            after_layout(
                &tui.app,
                bind!(self.this, |inner| {
                    if let Some(tui) = inner.tui.upgrade() {
                        inner.locate(&tui, matched);
                    }
                }),
            );
        }
    }
}

/// Attaches Find highlighting, counting, and match-row locating to a transcript `Markdown` widget
/// (`TextPart` and `Compaction`). Allocates nothing while Find is closed.
#[derive(Default)]
pub struct FindMarkdown {
    active: Cell<bool>,
    tagged_plain: Cell<bool>,
    /// The row has no inline hook of its own, so closing Find leaves it without one.
    hook_free: Cell<bool>,
    inner: RefCell<Option<Rc<RefCell<FindMarkdownInner>>>>,
}

// Temporary until the completed render hands it to the deferred row locator.
enum MatchLoc {
    Code { widget: WeakWidget, code: String, byte_offset: usize },
    Prose { top_index: usize, shown: String, byte_offset: usize },
    Table { top_index: usize, row: usize, total_rows: usize },
}

/// Deferred wrapping needs all prior lines and the complete hit line, not later lines.
fn code_locator_text(code: &str, offset: usize) -> String {
    const SEARCH: usize = 4 * 1024;
    const SAVING: usize = 64 * 1024;
    if let Some(tail) = code.as_bytes().get(offset..)
        && tail.len() >= SEARCH + SAVING
        && let Some(line_end) = memchr::memchr(b'\n', &tail[..SEARCH])
    {
        return code[..offset + line_end].to_owned();
    }
    code.to_owned()
}

/// A deferred prose location only needs the complete token containing the match.
/// Wrapping that token may depend on its remaining width, but never on later tokens.
#[inline]
fn prose_locator_text(text: Cow<'_, str>, offset: usize) -> String {
    const SEARCH: usize = 4 * 1024;
    const SAVING: usize = 64 * 1024;
    if text.len().saturating_sub(offset) >= SEARCH + SAVING
        && (matches!(&text, Cow::Borrowed(_)) || offset <= text.len() / 2)
    {
        return long_prose_locator_text(text, offset);
    }
    text.into_owned()
}

#[inline(never)]
fn long_prose_locator_text(text: Cow<'_, str>, offset: usize) -> String {
    let search = &text.as_bytes()[offset..offset + 4 * 1024];
    let end = match search[0] {
        b'\n' => Some(0),
        b' ' | b'\t' => search.iter().position(|b| !matches!(b, b' ' | b'\t')),
        _ => memchr::memchr3(b' ', b'\t', b'\n', search),
    };
    if let Some(end) = end {
        let end = offset + end;
        // An already-owned near-tail hit need not duplicate its large retained prefix.
        if matches!(&text, Cow::Borrowed(_)) || end <= text.len() / 2 {
            return text[..end].to_owned();
        }
    }
    text.into_owned()
}

#[derive(Clone)]
struct CodeSlot {
    drawn: bool,
    /// When `drawn` is false and Find built a custom highlight `View(Text)`, holds `container`
    /// weakly (to verify Markdown still shows it) and `text` for in-place `Text::set_text`.
    highlight: Option<(WeakWidget, Text)>,
}

struct FindMarkdownInner {
    pattern: Option<FindPattern>,
    current: Option<usize>,
    last_source: String,
    last_conceal: bool,
    last_hyperlinks: bool,
    last_colors: (Color, Color, Color),
    last_width: u16,
    last_parse_epoch: u64,
    last_parsed: Option<Rc<ParsedMarkdown>>,
    has_custom: bool,
    has_dynamic: bool,
    theme: Theme,
    syntax: Arc<SyntaxTheme>,
    md_colors: MarkdownColors,
    registered_langs: Vec<String>,
    pass_active: bool,
    actual_total: usize,
    code_slots: Vec<CodeSlot>,
    actual_code_slots: Vec<CodeSlot>,
    prose_plan: VecDeque<(usize, usize)>,
    table_plan: VecDeque<(usize, usize, usize, usize)>,
    code_plan: VecDeque<usize>,
    current_loc: Option<MatchLoc>,
}

/// Checks an append (or no change) against the native document without copying its source.
pub(super) fn raw_prefix(markdown: &Markdown, text: &str) -> Option<usize> {
    markdown.with_markdown(|shown| text.starts_with(shown).then_some(shown.len()))
}

/// Uses a prefix from `raw_prefix` for the same unchanged widget and input text.
pub(super) fn feed_prefixed(markdown: &Markdown, text: &str, prefix: Option<usize>) {
    match prefix {
        Some(len) if len == text.len() => {}
        Some(len) if len != 0 => {
            markdown.append(&text[len..]);
        }
        _ => {
            markdown.set_markdown(text);
        }
    }
}

fn feed_raw(markdown: &Markdown, text: &str) {
    feed_prefixed(markdown, text, raw_prefix(markdown, text));
}

impl FindMarkdown {
    /// For a row that adds its own inline hook only once its text needs one, then calls [`Self::hooked`].
    pub fn hook_free() -> Self {
        Self { hook_free: Cell::new(true), ..Self::default() }
    }

    pub fn is_hook_free(&self) -> bool {
        self.hook_free.get()
    }

    pub fn hooked(&self) {
        self.hook_free.set(false);
    }

    /// Feeds Markdown content into `markdown`. When Find is closed, keeps the exact streaming fast
    /// path with zero extra work. Defer a tagged document if `sync` is handling its update or restore.
    pub fn feed(&self, markdown: &Markdown, text: &str, defer_tagged: bool) {
        if defer_tagged && self.tagged_plain.get() {
            return;
        }
        feed_raw(markdown, text);
    }

    /// Recovers the raw source of a preserved widget when its backing message is unrecognized.
    pub(super) fn copy_source(&self, markdown: &Markdown) -> String {
        if self.tagged_plain.get()
            && let Some(state) = self.inner.borrow().as_ref()
        {
            return state.borrow().last_source.clone();
        }
        markdown.markdown()
    }

    /// Synchronizes Find highlights and counts on `markdown` using the shared native Markdown parser.
    pub fn sync(
        &self,
        cx: &Context<'_>,
        markdown: &Markdown,
        links: &Rc<Links>,
        message_id: &str,
        part: FindPartId,
        source: &str,
    ) {
        let Some(active) = cx.find else {
            if self.active.replace(false) {
                self.clear(cx.tui, markdown, links, cx.renderers, source);
            }
            return;
        };
        let part_key = FindPartKey { message_id: message_id.to_owned(), part };
        let colors = (cx.theme.find.text.current, cx.theme.find.background.r#match, cx.theme.find.background.current);
        let has_links = hyperlinks(cx.app);
        let my_current = active.current_occurrence(&part_key);
        let fresh_empty = markdown.with_markdown(str::is_empty);
        let pre_parsed = if !self.active.get() && !fresh_empty {
            let parsed = Rc::new(active.parse_markdown(cx.tui, source, cx.conceal));
            let any_match = parsed.blocks.iter().any(|block| {
                !matches!(block, ShownBlock::Code { kind: CodeBlockKind::Drawn, .. })
                    && active.pattern.is_match(block.text())
            });
            if !any_match {
                active.counted(part_key, source, cx.conceal, has_links, false, 0);
                return;
            }
            Some(parsed)
        } else {
            None
        };
        let state = {
            let mut slot = self.inner.borrow_mut();
            slot.get_or_insert_with(|| {
                Rc::new(RefCell::new(FindMarkdownInner {
                    pattern: None,
                    current: None,
                    last_source: String::new(),
                    last_conceal: cx.conceal,
                    last_hyperlinks: has_links,
                    last_colors: colors,
                    last_width: cx.content,
                    last_parse_epoch: active.parse_epoch,
                    last_parsed: None,
                    has_custom: false,
                    has_dynamic: false,
                    theme: cx.theme.clone(),
                    syntax: cx.syntax.clone(),
                    md_colors: opencode_ui::markdown::view_colors(cx.theme, cx.syntax),
                    registered_langs: Vec::new(),
                    pass_active: false,
                    actual_total: 0,
                    code_slots: Vec::new(),
                    actual_code_slots: Vec::new(),
                    prose_plan: VecDeque::new(),
                    table_plan: VecDeque::new(),
                    code_plan: VecDeque::new(),
                    current_loc: None,
                }))
            })
            .clone()
        };
        let was_active = self.active.replace(true);
        let unchanged = {
            let inner = state.borrow();
            was_active
                && inner.pattern.as_ref() == Some(&active.pattern)
                && inner.current == my_current
                && inner.last_source == source
                && inner.last_conceal == cx.conceal
                && inner.last_hyperlinks == has_links
                && inner.last_colors == colors
                && inner.last_parse_epoch == active.parse_epoch
                && (!inner.has_custom || inner.last_width == cx.content)
        };
        if unchanged {
            return;
        }
        let reuse_parsed = {
            let inner = state.borrow();
            was_active
                && !fresh_empty
                && inner.last_source == source
                && inner.last_conceal == cx.conceal
                && inner.last_hyperlinks == has_links
                && inner.last_parse_epoch == active.parse_epoch
                && inner.last_parsed.is_some()
        };
        let parsed: Rc<ParsedMarkdown> = if reuse_parsed {
            state.borrow().last_parsed.clone().unwrap()
        } else {
            let parsed = pre_parsed.unwrap_or_else(|| Rc::new(active.parse_markdown(cx.tui, source, cx.conceal)));
            state.borrow_mut().last_parsed = Some(parsed.clone());
            parsed
        };
        let tagged = if reuse_parsed { None } else { tag_untagged_code_blocks(source, &parsed, PLAIN_FENCE_LANG) };
        if !fresh_empty && !reuse_parsed {
            if let Some(tagged) = &tagged {
                feed_raw(markdown, tagged);
                self.tagged_plain.set(true);
            } else if self.tagged_plain.replace(false) {
                feed_raw(markdown, source);
            }
        }
        // The parser emits document preorder: one top-level block's descendants are contiguous.
        // If it owns both code and inline content, rerunning the inline hook rebuilds its code too.
        let (mut code_top, mut inline_top) = (None, None);
        let (mut has_custom, mut has_dynamic, mut nested_code_with_inline) = (false, false, false);
        let mut code_count = 0;
        let mut needed = Vec::new();
        for block in &parsed.blocks {
            let lang = match block {
                ShownBlock::Code { top_index, language, has_info, .. } => {
                    code_top = Some(*top_index);
                    code_count += 1;
                    has_custom |= block.has_custom_renderer();
                    has_dynamic |= block.is_dynamic_claimed();
                    language.as_deref().or((!*has_info).then_some(PLAIN_FENCE_LANG))
                }
                ShownBlock::Prose { top_index, .. } | ShownBlock::TableCell { top_index, .. } => {
                    inline_top = Some(*top_index);
                    None
                }
            };
            nested_code_with_inline |= code_top == inline_top;
            if let Some(lang) = lang
                && !needed.contains(&lang)
            {
                needed.push(lang);
            }
        }
        for lang in needed {
            if state.borrow().registered_langs.iter().any(|known| known == lang) {
                continue;
            }
            let original = cx.renderers.get(lang).cloned();
            let state_ref = state.clone();
            markdown.code_block_renderer(lang, move |block: &CodeBlock<'_>| {
                if !state_ref.borrow().pass_active {
                    // During wrapper registration on a non-empty widget, keep any existing custom
                    // widget in place without issuing a duplicate plugin render call.
                    return block.previous.cloned();
                }
                let first = state_ref.borrow_mut().code_plan.pop_front().unwrap_or(0);
                if let Some(original) = &original
                    && let Some(widget) = original(block)
                {
                    state_ref.borrow_mut().actual_code_slots.push(CodeSlot { drawn: true, highlight: None });
                    return Some(widget);
                }
                let mut inner = state_ref.borrow_mut();
                let Some(pattern) = inner.pattern.as_ref() else {
                    inner.actual_code_slots.push(CodeSlot { drawn: false, highlight: None });
                    return None;
                };
                let ranges = find_ranges(block.code, Some(pattern));
                inner.actual_total += ranges.len();
                if ranges.is_empty() {
                    inner.actual_code_slots.push(CodeSlot { drawn: false, highlight: None });
                    return None;
                }
                let lang = (block.language != PLAIN_FENCE_LANG).then_some(block.language);
                let base = highlight_code_spans(block.code, lang, &inner.syntax, inner.md_colors.text);
                let painted = paint_spans(base, &ranges, first, inner.current, &inner.theme);
                let text = Text::new(block.app, painted).fg(inner.md_colors.text).wrap(WrapMode::Word);
                let container = View::new(block.app).bg(inner.md_colors.code_bg).child(&text);
                inner
                    .actual_code_slots
                    .push(CodeSlot { drawn: false, highlight: Some((container.downgrade(), text.clone())) });
                if let Some(occ) = inner.current
                    && occ >= first
                    && occ < first + ranges.len()
                {
                    let range = ranges[occ - first];
                    inner.current_loc = Some(MatchLoc::Code {
                        widget: text.downgrade(),
                        code: code_locator_text(block.code, range.start),
                        byte_offset: range.start,
                    });
                }
                Some(container.as_any())
            });
            state.borrow_mut().registered_langs.push(lang.to_owned());
        }
        // Replacing a hook builds every block again, but OpenTUI keeps unchanged code blocks when a first hook arrives:
        // a row without one gets a pass-through hook, so the counting hook below replaces it and reaches its fences.
        if !was_active && self.hook_free.get() && !fresh_empty {
            markdown.inline_hook(|spans, _| spans);
        }
        let (assumed_drawn, in_place) = {
            let mut inner = state.borrow_mut();
            let source_changed = inner.last_source != source;
            let conceal_changed = inner.last_conceal != cx.conceal;
            let width_changed = has_custom && inner.last_width != cx.content;
            if source_changed {
                inner.code_slots.clear();
            }
            // When our inline_hook is already installed on an unchanged document and every code
            // block that matches `active.pattern` already has a live highlight `Text` widget (or is
            // drawn by a plugin), update prose/tables via `rerun_inline_hook` and code spans via
            // `Text::set_text` without rebuilding sibling plugin-drawn fences.
            let in_place = was_active
                && !fresh_empty
                && !source_changed
                && !conceal_changed
                && !width_changed
                && !nested_code_with_inline
                && inner.code_slots.len() == code_count
                && parsed
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ShownBlock::Code { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .enumerate()
                    .all(|(idx, code)| match inner.code_slots.get(idx) {
                        Some(slot) if slot.drawn => true,
                        Some(slot) if slot.highlight.as_ref().is_some_and(|(c, _)| c.upgrade().is_some()) => true,
                        Some(_) => !active.pattern.is_match(code),
                        None => false,
                    });
            inner.pattern = Some(active.pattern.clone());
            inner.current = my_current;
            source.clone_into(&mut inner.last_source);
            inner.last_conceal = cx.conceal;
            inner.last_hyperlinks = has_links;
            inner.last_colors = colors;
            inner.last_width = cx.content;
            inner.last_parse_epoch = active.parse_epoch;
            inner.has_custom = has_custom;
            inner.has_dynamic = has_dynamic;
            inner.theme = cx.theme.clone();
            inner.syntax = cx.syntax.clone();
            inner.md_colors = opencode_ui::markdown::view_colors(cx.theme, cx.syntax);
            (prepare_pass(&mut inner, &parsed, &active.pattern), in_place)
        };
        let install_hook = || {
            let weak_tui = cx.tui.weak();
            let weak_links = Rc::downgrade(links);
            let state_ref = state.clone();
            opencode_ui::markdown::inline_hook(
                markdown,
                cx.renderers,
                move |spans: Vec<InlineSpan>, icx: &InlineContext<'_>| {
                    let spans = match (weak_tui.upgrade(), weak_links.upgrade()) {
                        (Some(tui), Some(links)) => links.transform(&tui, spans, icx),
                        _ => spans,
                    };
                    let mut inner = state_ref.borrow_mut();
                    let Some(pattern) = inner.pattern.as_ref() else {
                        return spans;
                    };
                    // Most plain paragraphs arrive as one span; only the active prose locator needs owned text.
                    let joined = match spans.as_slice() {
                        [span] => Cow::Borrowed(span.span.content.as_ref()),
                        _ => Cow::Owned(spans.iter().map(|span| span.span.content.as_ref()).collect::<String>()),
                    };
                    let ranges = find_ranges(&joined, Some(pattern));
                    if !inner.pass_active {
                        return paint_inline_spans(spans, &ranges, 0, None, &inner.theme);
                    }
                    inner.actual_total += ranges.len();
                    if icx.table_cell {
                        let (top_index, row, total_rows, first) = inner.table_plan.pop_front().unwrap_or((0, 0, 1, 0));
                        if inner.current.is_some_and(|occ| occ >= first && occ < first + ranges.len()) {
                            inner.current_loc = Some(MatchLoc::Table { top_index, row, total_rows });
                        }
                        paint_inline_spans(spans, &ranges, first, inner.current, &inner.theme)
                    } else {
                        let (top_index, first) = inner.prose_plan.pop_front().unwrap_or((0, 0));
                        if let Some(occ) = inner.current.filter(|&occ| occ >= first && occ < first + ranges.len()) {
                            let range = ranges[occ - first];
                            inner.current_loc = Some(MatchLoc::Prose {
                                top_index,
                                shown: prose_locator_text(joined, range.start),
                                byte_offset: range.start,
                            });
                        }
                        paint_inline_spans(spans, &ranges, first, inner.current, &inner.theme)
                    }
                },
            );
        };
        let repaint_in_place = || {
            markdown.rerun_inline_hook(|_| true);
            let mut inner = state.borrow_mut();
            let mut code_idx = 0usize;
            for block in &parsed.blocks {
                let ShownBlock::Code { language, text, .. } = block else { continue };
                let first = inner.code_plan.pop_front().unwrap_or(0);
                let slot = inner.code_slots.get(code_idx).cloned();
                code_idx += 1;
                let Some(slot) = slot else { continue };
                if slot.drawn {
                    continue;
                }
                let ranges = find_ranges(text, Some(&active.pattern));
                inner.actual_total += ranges.len();
                if let Some((_, widget)) = slot.highlight.as_ref().filter(|(c, _)| c.upgrade().is_some()) {
                    let base = highlight_code_spans(text, language.as_deref(), &inner.syntax, inner.md_colors.text);
                    let painted = if ranges.is_empty() {
                        base
                    } else {
                        paint_spans(base, &ranges, first, inner.current, &inner.theme)
                    };
                    widget.set_text(painted);
                    if let Some(occ) = inner.current.filter(|&occ| occ >= first && occ < first + ranges.len()) {
                        let at = ranges[occ - first].start;
                        inner.current_loc = Some(MatchLoc::Code {
                            widget: widget.downgrade(),
                            code: code_locator_text(text, at),
                            byte_offset: at,
                        });
                    }
                }
            }
        };
        if in_place {
            repaint_in_place();
        } else {
            install_hook();
            if fresh_empty {
                let shown_text = tagged.as_deref().unwrap_or(source);
                self.tagged_plain.set(tagged.is_some());
                feed_raw(markdown, shown_text);
            }
        }
        let needs_repaint = {
            let mut inner = state.borrow_mut();
            inner.pass_active = false;
            let actual = std::mem::take(&mut inner.actual_code_slots);
            if !in_place {
                inner.code_slots = actual;
            }
            !in_place
                && my_current.is_some()
                && !inner.code_slots.iter().map(|slot| slot.drawn).eq(assumed_drawn.iter().copied())
        };
        if needs_repaint {
            {
                let mut inner = state.borrow_mut();
                prepare_pass(&mut inner, &parsed, &active.pattern);
            }
            if nested_code_with_inline {
                install_hook();
                let mut inner = state.borrow_mut();
                inner.pass_active = false;
                inner.code_slots = std::mem::take(&mut inner.actual_code_slots);
            } else {
                repaint_in_place();
                state.borrow_mut().pass_active = false;
            }
        }
        let (total, has_dynamic, loc) = {
            let mut inner = state.borrow_mut();
            // The scroll callback owns the text used for wrapping after layout.
            // No later paint reads the locator again: prepare_pass replaces it.
            (inner.actual_total, inner.has_dynamic, inner.current_loc.take())
        };
        active.counted(part_key.clone(), source, cx.conceal, has_links, has_dynamic, total);
        if let Some(occurrence) = my_current {
            let md = markdown.clone();
            let row = move || -> Option<f64> {
                match &loc {
                    Some(MatchLoc::Code { widget, code, byte_offset }) => {
                        let widget = widget.upgrade()?;
                        let rect = widget.rect();
                        (rect.height > 0.0)
                            .then(|| rect.screen_y + f64::from(wrapped_row(code, *byte_offset, rect.width as u16)))
                    }
                    Some(MatchLoc::Prose { top_index, shown, byte_offset }) => {
                        let md_rect = md.rect();
                        let rows = md.block_rows();
                        let range = rows.get(*top_index)?;
                        if range.start == 0 && md_rect.screen_y < 0.0 {
                            return None;
                        }
                        let width = md_rect.width as u16;
                        Some(f64::from(range.start) + f64::from(wrapped_row(shown, *byte_offset, width)))
                    }
                    Some(MatchLoc::Table { top_index, row, total_rows }) => {
                        let md_rect = md.rect();
                        let rows = md.block_rows();
                        let range = rows.get(*top_index)?;
                        if range.start == 0 && md_rect.screen_y < 0.0 {
                            return None;
                        }
                        let height = range.end.saturating_sub(range.start);
                        Some(f64::from(range.start + (height * (*row as u32)) / (*total_rows).max(1) as u32))
                    }
                    None => {
                        let rect = md.rect();
                        (rect.height > 0.0).then_some(rect.screen_y)
                    }
                }
            };
            active.located(FindMatch { key: part_key, occurrence }, row);
        }
    }

    fn clear(&self, tui: &Tui, markdown: &Markdown, links: &Rc<Links>, renderers: &CodeBlockRenderers, source: &str) {
        let tagged_plain = self.tagged_plain.replace(false);
        let Some(state) = self.inner.borrow_mut().take() else { return };
        let langs = {
            let mut inner = state.borrow_mut();
            inner.pattern = None;
            inner.current = None;
            inner.pass_active = false;
            inner.code_slots.clear();
            inner.actual_code_slots.clear();
            inner.last_parsed = None;
            std::mem::take(&mut inner.registered_langs)
        };
        for lang in langs {
            if let Some(original) = renderers.get(&lang).cloned() {
                markdown.code_block_renderer(&lang, move |block| original(block));
            } else {
                markdown.remove_code_block_renderer(&lang);
            }
        }
        if tagged_plain {
            markdown.set_markdown(source);
        }
        if self.hook_free.get() {
            markdown.remove_inline_hook();
            return;
        }
        let weak_tui = tui.weak();
        let weak_links = Rc::downgrade(links);
        opencode_ui::markdown::inline_hook(markdown, renderers, move |spans, icx| {
            match (weak_tui.upgrade(), weak_links.upgrade()) {
                (Some(tui), Some(links)) => links.transform(&tui, spans, icx),
                _ => spans,
            }
        });
    }
}

fn scan_cached_blocks(blocks: &[CachedBlock], pattern: &FindPattern) -> (bool, usize) {
    let mut has_claimed_match = false;
    let mut total = 0usize;
    for block in blocks {
        let count = pattern.count(&block.text);
        if block.claimed && count > 0 {
            has_claimed_match = true;
        }
        total += count;
    }
    (has_claimed_match, total)
}

fn highlight_code_spans(code: &str, language: Option<&str>, syntax: &SyntaxTheme, fg: Color) -> Vec<Span<'static>> {
    if let Some(language) = language
        && let Some(captures) = opentui::syntax::highlights(code, language)
    {
        opentui::syntax::spans(code, &captures, syntax)
    } else {
        vec![Span::styled(code.to_owned(), Style::new().fg(fg))]
    }
}

/// Populates the preorder occurrence queues for a `FindMarkdown` pass using the last known
/// per-code-block `code_slots` outcomes (defaulting claimed fences to drawn on the first pass).
fn prepare_pass(inner: &mut FindMarkdownInner, parsed: &ParsedMarkdown, pattern: &FindPattern) -> Vec<bool> {
    inner.pass_active = true;
    inner.actual_total = 0;
    inner.actual_code_slots.clear();
    inner.prose_plan.clear();
    inner.table_plan.clear();
    inner.code_plan.clear();
    inner.current_loc = None;
    let mut cursor = 0usize;
    let mut code_index = 0usize;
    let mut assumed = Vec::new();
    for block in &parsed.blocks {
        match block {
            ShownBlock::Prose { top_index, text } => {
                let count = pattern.count(text);
                inner.prose_plan.push_back((*top_index, cursor));
                cursor += count;
            }
            ShownBlock::TableCell { top_index, row, total_rows, text } => {
                let count = pattern.count(text);
                inner.table_plan.push_back((*top_index, *row, *total_rows, cursor));
                cursor += count;
            }
            ShownBlock::Code { kind, text, .. } => {
                let drawn = match kind {
                    CodeBlockKind::Code => false,
                    CodeBlockKind::Drawn => true,
                    CodeBlockKind::Dynamic => inner.code_slots.get(code_index).is_none_or(|slot| slot.drawn),
                };
                assumed.push(drawn);
                code_index += 1;
                inner.code_plan.push_back(cursor);
                if !drawn {
                    cursor += pattern.count(text);
                }
            }
        }
    }
    assumed
}

fn border_chars(vertical: char, bottom_left: char, horizontal: char) -> [char; 11] {
    [' ', ' ', bottom_left, ' ', horizontal, vertical, ' ', ' ', ' ', ' ', ' ']
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::routes::session::find::find_pattern;

    fn block(source: &str, claimed: bool) -> CachedBlocks {
        CachedBlocks {
            seen: false,
            count: None,
            text: digest(source),
            physical: None,
            linked: false,
            sized: false,
            conceal: true,
            hyperlinks: false,
            blocks: vec![CachedBlock { text: source.to_owned(), claimed }],
        }
    }

    #[test]
    fn deferred_code_location_keeps_the_hit_line_and_its_wrap() {
        let text = format!("old\r\n\tα 🍄 before needle-and-the-same-word\n{}", "unused\r\n".repeat(10_000));
        let at = text.find("needle").unwrap();
        let snapshot = code_locator_text(&text, at);
        assert_eq!(snapshot, "old\r\n\tα 🍄 before needle-and-the-same-word");
        for width in [0, 1, 12, 24, 80] {
            assert_eq!(wrapped_row(&snapshot, at, width), wrapped_row(&text, at, width));
        }
        let long_word = "a".repeat(100_000);
        assert_eq!(code_locator_text(&long_word, 3), long_word);
    }


    #[test]
    fn deferred_prose_location_keeps_the_hit_token_and_exact_wrapping() {
        let suffix = " very long remainder that never precedes the hit".repeat(3000);
        for prefix in ["alpha needle-tail", "α 🧭 before needle-tail", "first\n\tneedle-tail", "needle-tail\t", "word  \tneedle-tail"] {
            let text = format!("{prefix}{suffix}");
            for at in prefix.char_indices().map(|(at, _)| at).chain([prefix.len()]) {
                let borrowed = prose_locator_text(Cow::Borrowed(&text), at);
                let owned = prose_locator_text(Cow::Owned(text.clone()), at);
                assert_eq!(borrowed, owned);
                assert!(borrowed.len() < 100);
                assert!(owned.capacity() < 100);
                for width in [0, 1, 2, 12, 24, 80, u16::MAX] {
                    assert_eq!(wrapped_row(&borrowed, at, width), wrapped_row(&text, at, width));
                }
            }
        }
        let unbroken = "a".repeat(100_000);
        let ptr = unbroken.as_ptr();
        let unbroken = prose_locator_text(Cow::Owned(unbroken), 3);
        assert_eq!(unbroken.as_ptr(), ptr);
        assert_eq!(unbroken.len(), 100_000);
    }

    #[test]
    fn search_keeps_only_the_loaded_window_including_zero_hits() {
        let pattern = find_pattern("absent").unwrap();
        let mut parsed = HashMap::new();
        let mut shown = HashMap::new();
        for index in 0..100 {
            let key = FindPartKey::text(format!("message-{index}"), 0);
            parsed.insert(key.clone(), block("body", false));
            shown.insert(
                key.clone(),
                ShownEntry {
                    seen: false,
                    pattern_key: pattern.key.clone(),
                    text: digest("body"),
                    linked: false,
                    conceal: true,
                    hyperlinks: false,
                    has_claimed: false,
                    count: 0,
                },
            );
            let result = markdown_count("body", None, false, &pattern, true, false, shown.get_mut(&key), parsed.get_mut(&key));
            assert!(matches!(result, PartCount::Known(0)));
            finish_window(&mut parsed, &mut shown);
            assert_eq!((parsed.len(), shown.len()), (1, 1));
            assert!(parsed.contains_key(&key) && shown.contains_key(&key));
        }
    }

    #[test]
    fn cached_digest_is_reusable_only_for_the_same_certified_text_row() {
        let source = format!("{} needle", "α ".repeat(40_000));
        let edited = format!("{} other!", "α ".repeat(40_000));
        assert_eq!(source.len(), edited.len());
        let key = MessageKey(1);
        let other_key = MessageKey(2);
        let needle = find_pattern("needle").unwrap();
        let other = find_pattern("other!").unwrap();
        let mut entry = block(&source, false);
        entry.physical = Some(key);
        assert!(matches!(
            markdown_count(&source, Some(key), true, &needle, true, false, None, Some(&mut entry)),
            PartCount::Known(1)
        ));
        entry.count = None;
        assert!(matches!(
            markdown_count(&source, Some(key), true, &other, true, false, None, Some(&mut entry)),
            PartCount::Known(0)
        ));
        // Same logical anchor, different physical data. A warm session cannot conflate duplicates.
        assert!(matches!(
            markdown_count(&edited, Some(other_key), true, &needle, true, false, None, Some(&mut entry)),
            PartCount::Pending { source: Some(text), physical: Some(id), .. } if text == edited && id == other_key
        ));
        // Same physical row, but an edit, batch, or rebind invalidated the completed source scan.
        assert!(matches!(
            markdown_count(&edited, Some(key), false, &needle, true, false, None, Some(&mut entry)),
            PartCount::Pending { source: Some(text), .. } if text == edited
        ));
        // Uncertifiable parts (including compaction) always use the source digest.
        assert!(matches!(
            markdown_count(&edited, None, true, &needle, true, false, None, Some(&mut entry)),
            PartCount::Pending { source: Some(text), .. } if text == edited
        ));
        // Parse settings have the same invalidation semantics.
        assert!(matches!(
            markdown_count(&source, Some(key), true, &needle, false, false, None, Some(&mut entry)),
            PartCount::Pending { source: Some(text), .. } if text == source
        ));
    }

    #[test]
    fn search_recounts_changed_queries_and_reparses_edits() {
        let key = FindPartKey::text("a", 0);
        let mut parsed = HashMap::from([(key.clone(), block("needle", true))]);
        let first = find_pattern("other").unwrap();
        let result = markdown_count("needle", None, false, &first, true, false, None, parsed.get_mut(&key));
        assert!(matches!(result, PartCount::Known(0)));
        assert_eq!(parsed[&key].count, Some((false, 0)));
        reset_counts(&mut parsed);
        let next = find_pattern("needle").unwrap();
        let result = markdown_count("needle", None, false, &next, true, false, None, parsed.get_mut(&key));
        assert!(matches!(result, PartCount::Pending { source: None, .. }));
        let result = markdown_count("edited", None, false, &next, true, false, None, parsed.get_mut(&key));
        assert!(matches!(result, PartCount::Pending { source: Some(source), .. } if source == "edited"));
    }
}
