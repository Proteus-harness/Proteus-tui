//! Window the transcript from the tail. A store update refreshes the rows owned by changed messages; scrolling toward
//! the head loads older pages.
//!
//! The window is bounded on both sides: a move that mounts rows on one side of the view drops the rows more than
//! [`MARGIN`] past the other side, so memory follows the rows near the view, not every row the reader passed.
//! What the reader opened in a row stays in [`Toggles`], so a dropped row comes back as they left it.
//!
//! What the transcript remembers is one [`Model`]. A render plans over the model and the store, applies the plan to
//! the widgets with the model not borrowed, so a widget callback that re-enters finds no borrow, then commits it.

use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use opencode_api::generated::{
    AgentInfo, ModelInfo, ModelRef, SessionInboxInfo, SessionInfo, SessionInfoOutcome, SessionMessageAssistant,
    SessionMessageAssistantContentItem, SessionMessageAssistantFinish, SessionMessageAssistantToolState,
    SessionMessageCompaction, SessionStructuredError,
};
use opencode_local::cli_config::{Markdown as MarkdownMode, Resolved, TurnTokens, Visibility};
use opencode_plugin::claim::ToolClaims;
use opencode_store::location::{Catalog, Location};
use opencode_store::{Keep, LoadMore, MessageKey, Parts, SessionStatus, State, Window};
use opencode_ui::markdown::CodeBlockRenderers;
use opencode_ui::theme::ThemeMode;
use opencode_ui::tool_info::ToolKind;
use opentui::input::MouseEventKind;
use opentui::syntax::SyntaxTheme;
use opentui::widget::{ScrollCause, ScrollEdge};

use super::super::find::{self, FindPart, FindPartId, FindPartKey};
use super::super::find_view::{FindHandle, FindSnapshot};
use super::super::tools;
use super::{assistant, background, compaction, errors, footer, reasoning, revert, shell, skill, user};
use crate::prelude::*;
use crate::routes::session::grouping;

pub const TAIL_ROWS: usize = 40;
pub const BACKFILL_CHUNK: usize = 60;
/// The rows, by weight, the window keeps past the edge of the view it moves away from.
pub const MARGIN: usize = BACKFILL_CHUNK;
/// Older pages a turn cut by the oldest page boundary reads before it gives up on its prompt.
const BOUNDARY_PAGES: u8 = 3;

#[derive(Clone)]
pub struct Transcript(Rc<Inner>);

/// The row a tab keeps while the reader is away from the bottom. Its message is kept by ID: the session may be read
/// again under new keys before the tab shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollAnchor {
    pub message: String,
    pub row: RowKey,
    pub screen_y: f64,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct RowSettings {
    conceal: bool,
    tps: bool,
    turn_tokens: Option<TurnTokens>,
    image_preview: bool,
    /// The `rich_media` flag.
    rich_media: bool,
    hide_thinking: bool,
}

impl RowSettings {
    fn read(config: &Resolved, rich_media: bool) -> Self {
        let session = config.info.session.clone().unwrap_or_default();
        Self {
            conceal: session.markdown.unwrap_or(MarkdownMode::Rendered) == MarkdownMode::Rendered,
            tps: config.tps,
            turn_tokens: config
                .info
                .debug
                .as_ref()
                .and_then(|debug| debug.turn_tokens)
                .filter(|tokens| *tokens != TurnTokens::Enabled(false)),
            image_preview: crate::media::transcript_media(&config.info, rich_media),
            rich_media,
            hide_thinking: session.thinking.unwrap_or(Visibility::Hide) == Visibility::Hide,
        }
    }
}

struct Inner {
    root: View,
    scroll: ScrollBox,
    hint: Text,
    hint_row: View,
    background: background::Hint,
    revert: revert::Banner,
    /// The open group's header over the first line, while the real one is above the view.
    stuck: grouping::Stuck,
    limits: errors::LimitWatch,
    tui: Weak<Tui>,
    this: Weak<Inner>,
    renderers: CodeBlockRenderers,
    claims: ToolClaims,
    groups: Rc<grouping::Settings>,
    toggles: Toggles,
    model: RefCell<Model>,
    look: RefCell<Look>,
    /// The mounted rows by key: a render's plan builds and drops them.
    rows: RefCell<HashMap<RowKey, Row>>,
    /// Off-window rows pinned while Find has an active query matching a plugin-claimed fence,
    /// adopted into `rows` when the window moves over them and dropped when Find closes.
    find_pinned: RefCell<HashMap<RowKey, Row>>,
    find_pinned_keys: RefCell<HashSet<RowKey>>,
    hooks: RefCell<Hooks>,
    find: RefCell<FindHandle>,
}

/// What the transcript registered, released when it drops.
#[derive(Default)]
struct Hooks {
    layer: Option<Disposer>,
    settings: Option<Disposer>,
    /// The terminal resize handler, which pins the reader's row before the layout.
    resize: Option<HandlerId>,
    /// The layout handler, which places the pinned group header.
    layout: Option<HandlerId>,
    /// The plugin viewport.
    published: Option<opencode_plugin::behave::Publication>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let hooks = self.hooks.get_mut();
        if let Some(tui) = self.tui.upgrade() {
            dispose(&tui, hooks.layer.take());
            for id in [hooks.resize.take(), hooks.layout.take()].into_iter().flatten() {
                tui.app.remove_handler(id);
            }
            tui.media.forget_scroll(self.scroll.id());
            let dropped = self.rows.get_mut().len() + self.find_pinned.get_mut().len();
            self.find_pinned.get_mut().clear();
            crate::features::release::dropped(&tui.app, dropped);
        }
    }
}

/// Unregisters the transcript's layer. A command may drop the view while the keymap runs it, so the layer goes
/// afterwards.
fn dispose(tui: &Tui, layer: Option<Disposer>) {
    if let Some(layer) = layer {
        tui.app.defer(move |_| drop(layer));
    }
}

/// What the transcript remembers between renders.
#[derive(Default)]
struct Model {
    session: Option<SessionID>,
    location: Option<Location>,
    settings: RowSettings,
    /// The rows, oldest first. Shared, so rows update from them while the model is not borrowed.
    specs: Rc<Vec<Spec>>,
    weights: Vec<usize>,
    /// Store flush whose structure this projection represents. A certified adjacent append can advance it.
    projected_at: Option<u64>,
    /// Each visible message's key and [`shape`] at the last render, by position.
    shapes: Vec<(MessageKey, u64)>,
    /// The visible messages have no idle marker (`legacy`), at the last render.
    legacy: bool,
    /// The keys of the scroll box's children, in order.
    mounted: Vec<RowKey>,
    /// Their range in the committed specs, independent of a requested window not yet rendered.
    mounted_window: Range<usize>,
    /// The rows of each message, by index in the specs.
    refs: HashMap<MessageKey, RowRefs>,
    start: Start,
    /// Resolved starts and named ends of the current projection. A scroll step often reads both several times.
    start_index: Cell<Option<(Start, usize)>>,
    end_index: Cell<Option<(End, usize)>>,
    /// Where the mounted window ends when it stops before the newest row (`visibleRowsEnd`): `session.first` mounts
    /// the head only, and a move up drops the rows far below the view.
    end: Option<End>,
    /// Set when rows mount above the window, so the reader's rows stay in place.
    pin: Option<Pin>,
    /// Set when the terminal resizes away from the bottom, holding the reader's top row through layout and refit.
    resize: Option<ResizePin>,
    /// Monotonic counter identifying the active [`ResizePin`] across `after_layout` callbacks.
    resize_gen: u64,
    /// Counts the times a toggle stopped following, so only the latest one's release after layout follows again.
    holds: u64,
    /// The height of the rows dropped and of the bodies of groups closed since the last layout, and the frame number
    /// then. The content's rect still counts them, so a pin set before the next layout takes them off.
    dropped: Option<(u64, f32)>,
    /// The height of the rows dropped above the view since the last layout, and the frame number then, so a same-frame
    /// resize anchors against the kept rows' future positions.
    dropped_above: Option<(u64, f32)>,
    /// An older page is loading.
    loading_older: bool,
    /// The newer read loading, and the callers waiting for its page.
    loading_newer: Option<(u64, Vec<Waiter>)>,
    /// Counts the newer reads, so one a cancel ended does nothing when it lands.
    newer_reads: u64,
    /// Counts the moves of the window to another page (`Home`) or to the tail: an older page that lands after one is not
    /// the window's to mount.
    moves: u64,
    /// The move the older page loading serves.
    older_move: u64,
    /// The loaded messages stop short of the newest, at the last render: the window's end is not the tail.
    detached: bool,
    /// Message navigation or its slack holds the view, so the bottom it reaches is not the tail.
    navigating: bool,
    /// Message count at the last group-boundary page request.
    boundary: Option<usize>,
    /// Group-boundary pages read since the oldest row last was not a group.
    boundary_pages: u8,
    width: Option<u16>,
    /// Counts the renders.
    revision: u64,
    /// Number of preceding messages at this window start and revision.
    above: Option<(u64, Start, u32)>,
    /// The row indices a patch updates, kept between patches for their buffer.
    stale: Vec<usize>,
}

/// A caller waiting for the newer page loading, told whether it published.
type Waiter = Box<dyn FnOnce(&Tui, bool)>;

/// What rows paint with: the theme's colors and syntax, and the shortcuts read at the keymap revision kept beside them.
struct Look {
    paint: Rc<Paint>,
    keys: (u64, Rc<Keys>),
}

/// A window move borrows the committed projection through its existing shared handle. A full render
/// owns the replacement until the widgets have been updated, with the model not borrowed.
enum Rows {
    Current(Rc<Vec<Spec>>),
    New { specs: Vec<Spec>, weights: Vec<usize>, revision: u64 },
}

impl Rows {
    fn specs(&self) -> &[Spec] {
        match self {
            Self::Current(specs) => specs,
            Self::New { specs, .. } => specs,
        }
    }
}

/// A render's outcome, worked out from the model and the store before any widget is touched.
struct Plan {
    rows: Rows,
    legacy: bool,
    /// The mounted rows, as a range of `specs`.
    window: Range<usize>,
    /// The keys of a changed window. The same committed projection and interval already have their members.
    wanted: Option<HashSet<RowKey>>,
    /// Set when rows mount above the first mounted one.
    pin: Option<Pin>,
}

/// What rows ask of the transcript.
pub enum RowEvent {
    /// A claim's view at a paint changed which row shows one of the message's parts: its rows render again.
    Switched(MessageKey),
    /// A claimed row whose top is at `top` on screen changed height by `grown`.
    Reflowed { top: f64, grown: f32 },
    /// The reader opened or closed a group, whose header keeps its line if `held` gives it. A group that closed takes
    /// `closed` rows of body with it.
    Toggled { held: Option<grouping::GroupId>, closed: f32 },
    /// A top-level group's body was laid out, so the group's header and body have their places in this layout round.
    Placed,
}

/// Where rows send their [`RowEvent`]s.
#[derive(Clone)]
pub struct Events(Weak<Inner>);

impl Events {
    /// Keep the reader's position while an explicit disclosure changes a row's height.
    pub fn hold_for_disclosure(&self) {
        let Some(inner) = self.0.upgrade() else { return };
        if let Some(tui) = inner.tui.upgrade() {
            inner.stop_following(&tui);
        }
    }

    pub fn send(&self, event: RowEvent) {
        if let Some(inner) = self.0.upgrade() {
            inner.receive(event);
        }
    }
}

/// What the reader opened in the session's rows, by a key each widget takes from what it shows, so that a row the
/// window drops and builds again opens as they left it. Groups keep theirs in [`grouping::Settings`].
#[derive(Clone, Default)]
pub struct Toggles(Rc<RefCell<HashSet<String>>>);

impl Toggles {
    pub(crate) fn details(&self, message: &str, tool: &str) -> Switch {
        let state = self.switch();
        state.key(format!("details {message} {tool}"));
        state
    }

    /// A closed switch, until it has a key the reader opened.
    pub fn switch(&self) -> Switch {
        Switch { toggles: self.clone(), key: RefCell::default() }
    }
}

/// One widget's open state in [`Toggles`].
pub struct Switch {
    toggles: Toggles,
    key: RefCell<String>,
}

impl Switch {
    /// Names what the widget shows, once it knows: a tool call's ID, a message's, with what it opens.
    pub fn key(&self, key: String) {
        if *self.key.borrow() != key {
            *self.key.borrow_mut() = key;
        }
    }

    pub fn get(&self) -> bool {
        let key = self.key.borrow();
        !key.is_empty() && self.toggles.0.borrow().contains(key.as_str())
    }

    /// Opens a closed switch or closes an open one, and returns whether it is open. A switch without a key stays shut.
    pub fn flip(&self) -> bool {
        let key = self.key.borrow();
        if key.is_empty() {
            return false;
        }
        let mut open = self.toggles.0.borrow_mut();
        if open.remove(key.as_str()) {
            return false;
        }
        open.insert(key.clone());
        true
    }
}

struct Paint {
    theme: Theme,
    syntax: Arc<SyntaxTheme>,
    thinking_syntax: Arc<SyntaxTheme>,
}

impl Paint {
    fn new(theme: Theme) -> Self {
        let syntax = opencode_ui::code::syntax_theme(&theme);
        Self { thinking_syntax: Arc::new(thinking_syntax(&syntax, theme.text.muted)), syntax, theme }
    }
}

/// The content height before rows mounted above, and the frame it is from.
struct Pin {
    height: f32,
    frame: u64,
}

impl Pin {
    /// Whether the frame that lays out the new rows is still to come or running.
    fn live(&self, frame: u64) -> bool {
        frame <= self.frame + 1
    }
}

/// The row held at the top of the view through a terminal resize (`ScrollBox.anchor`).
///
/// The resize's layout and the deferred `refit` after it rewrap rows above and at the anchor; `ScrollBox` clamps the
/// offset to the new content height before child resize handlers run, so holding the anchor scrolls to its absolute
/// target rather than applying incremental deltas.
struct ResizePin {
    anchor: RowKey,
    /// `anchor` top minus `scroll_top` before the resize: `>= 0` when the row starts at or below the viewport top,
    /// `< 0` when scrolled `-screen_y` rows into the row.
    screen_y: f64,
    /// `anchor`'s height before the resize, to keep proportional position when a mid-row scroll rewraps.
    height: f32,
    /// `anchor`'s latest `y` in `content`, snapped on `anchor`'s resize and shifted by height changes of rows above.
    y: f64,
    /// `anchor`'s latest height, paired with `y` when a row above changes without `anchor` itself resizing.
    current_height: f32,
    /// Mounted rows above `anchor`, for `refit` frames where a row above changes height without `anchor` resizing.
    above: HashSet<RowKey>,
    frame: u64,
    generation: u64,
}

impl ResizePin {
    /// Whether the resize's layout and deferred `refit` frames are still to come or running.
    fn live(&self, frame: u64) -> bool {
        frame <= self.frame + 2
    }

    /// Scroll offset that keeps `anchor` at its pre-resize viewport row, scaling a mid-row scroll proportionally when
    /// the anchor row itself rewraps.
    fn target(&self, y: f64, height: f32) -> f64 {
        let offset = if self.screen_y < 0.0 && self.height > 0.0 && height != self.height {
            let into = (-self.screen_y * f64::from(height) / f64::from(self.height)).round();
            -into.min(f64::from((height - 1.0).max(0.0)))
        } else {
            self.screen_y
        };
        (y - offset).max(0.0)
    }
}

/// The end of a window that stops before the newest row. It follows its last row by key, since an older page or a
/// regrouping moves the rows' indices.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// Before the row at this index of the rows the next render plans.
    Index(usize),
    /// After this row; the index after it at the last render stands in while the row is gone.
    After(RowKey, usize),
}

impl End {
    fn index(self, specs: &[Spec]) -> usize {
        match self {
            Self::Index(index) => index,
            Self::After(key, index) => specs.iter().position(|spec| spec.key() == key).map_or(index, |at| at + 1),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Start {
    /// The newest [`TAIL_ROWS`], following appends while the reader stays at the bottom.
    #[default]
    Tail,
    Top,
    Row(RowKey),
}

impl Transcript {
    pub fn new(tui: &Tui) -> Self {
        let app = &tui.app;
        let theme = tui.page();
        let scroll = ScrollBox::new(app)
            .grow(1.0)
            .basis(Length::Auto)
            .sticky(true)
            .sticky_start(ScrollEdge::Bottom)
            .scrollbars(false)
            // The rows are a plain column (no grow, auto margin, or percent height), so a frame lays out only the rows
            // that changed.
            .layout_mode(LayoutMode::List);
        crate::media::Media::watch_scroll(tui, &scroll);
        let hint = Text::new(app, "Loading session history…").fg(theme.text.feedback.info.base).visible(false);
        let status = View::new(app).row().height(1).shrink(0.0).justify(Justify::End).child(&hint);
        let root = View::new(app).column().grow(1.0).basis(Length::Auto).min_height(0).child(&scroll).child(&status);
        let background = background::Hint::new(app, &theme);
        let revert = revert::Banner::new(tui, &theme);
        scroll.add(background.root());
        scroll.add(revert.root());
        // In the box's wrapper, which does not scroll: the wheel over it still reaches the box.
        let stuck = grouping::Stuck::new(app, tui.live_theme());
        scroll.wrapper_view().add(stuck.root());
        let inner = Rc::new_cyclic(|this| Inner {
            root,
            scroll,
            hint,
            hint_row: status.clone(),
            background,
            revert,
            stuck,
            limits: errors::LimitWatch::default(),
            tui: tui.weak(),
            this: this.clone(),
            renderers: crate::plugins::host::code_blocks(tui),
            claims: crate::plugins::host::tool_claims(tui),
            groups: {
                let resolved = tui.config();
                grouping::Settings::new(&resolved.info)
            },
            toggles: Toggles::default(),
            model: RefCell::new(Model {
                settings: RowSettings::read(&tui.config(), tui.rich_media()),
                ..Model::default()
            }),
            look: RefCell::new(Look { paint: Rc::new(Paint::new(theme)), keys: (u64::MAX, Rc::default()) }),
            rows: RefCell::default(),
            find_pinned: RefCell::default(),
            find_pinned_keys: RefCell::default(),
            hooks: RefCell::default(),
            find: RefCell::default(),
        });
        inner.install(tui);
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn sync(&self, tui: &Tui, session: &SessionID, changes: &Changes) {
        if self.0.model.borrow().session.as_ref() != Some(session) {
            let mut model = self.0.model.borrow_mut();
            model.session = Some(session.clone());
            model.projected_at = None;
            drop(model);
            self.0.limits.forget_snapshot();
            self.0.background.forget_snapshot();
            *self.0.groups.expanded.borrow_mut() = tui.tabs.expanded_groups(&session.0);
            self.0.toggles.0.borrow_mut().clear();
            self.clear_find_pinned(tui);
        }
        self.0.locate(tui, session);
        // The rows read the location's agents and models, what the local selection reads, and, a shell's rows, its
        // shells.
        let catalogs = self.0.model.borrow().location.as_ref().is_some_and(|location| {
            changes.location_parts(location, crate::local::READS)
                || changes.location_parts(location, Parts::catalogs(&[Catalog::Shell]))
                    && tui.data.read(|state| reads_shells(state.messages(session)))
        });
        let pending = changes.has(session, Touched::PENDING);
        // A tool row waiting on a permission request takes the warning color.
        let permissions = changes.has(session, Touched::PERMISSIONS);
        // A subagent row spins while its child session runs.
        let children = changes.any(Touched::STATUS)
            && tui
                .data
                .read(|state| state.family(session).iter().any(|id| id != session && changes.has(id, Touched::STATUS)));
        let force = changes.has(session, Touched::SHAPE | Touched::INFO | Touched::STATUS)
            || catalogs
            || pending
            || permissions
            || children;
        if force && changes.usage_only(session) && self.0.reuse_usage_projection(tui) {
            // Session cost and token totals do not participate in the transcript
            // structure. Reuse only the adjacent projection, but keep the full
            // existing mounted-row refresh, callbacks and trailing checks.
            self.0.render_window(tui, |_| true);
            return;
        }
        if !force && !changes.has(session, Touched::SHAPE | Touched::CONTENT) {
            return;
        }
        if !force && self.0.patch(tui, session, changes) {
            return;
        }
        let changed: Vec<MessageKey> = tui.data.read(|state| changes.message_keys(state, session).collect());
        self.0.render(tui, |message| force || changed.contains(&message));
    }

    /// Near the top of the mounted rows, mounts older ones, or loads an older page, and drops the rows far below the
    /// view.
    pub fn reveal_older(&self, tui: &Tui) -> bool {
        let inner = &self.0;
        let (_, top) = inner.scroll.scroll_position();
        if top > f64::from(inner.scroll.rect().height) {
            return false;
        }
        if inner.grow(tui, false) {
            // A page ahead loads while the reader reads the rows that mounted, so reaching the top does not wait for it.
            let model = inner.model.borrow();
            let near = grouping::rows_before(&model.weights, model.window_start(), BACKFILL_CHUNK) == 0;
            drop(model);
            if near {
                inner.load_older(tui, true);
            }
            return true;
        }
        inner.load_older(tui, false)
    }

    /// Publishes the transcript with `scroll` as its mover. Its moves, whatever moved it, and its resizes run the
    /// host's behaviors; a pointer that only moves over it does not.
    pub fn publish(&self, tui: &Tui, scroll: Rc<dyn Fn(&opencode_plugin::abi::v2::Scroll)>) {
        let read = bind!(self.0.this.clone(), |inner| inner.viewport());
        let published = opencode_plugin::behave::Published { read: Rc::new(read), scroll };
        let published = opencode_plugin::behave::publish_transcript(&tui.app, published);
        self.0.hooks.borrow_mut().published = Some(published);
        let app = tui.app.clone();
        self.0.scroll.on_scroll(move |_, _| opencode_plugin::behave::transcript_moved(&app));
        for resized in [self.0.scroll.as_any(), self.0.scroll.content_view().as_any()] {
            let app = tui.app.clone();
            resized.on_resize(move |_, _| opencode_plugin::behave::transcript_moved(&app));
        }
    }

    pub fn scroll(&self) -> &ScrollBox {
        &self.0.scroll
    }

    pub(in crate::routes::session) fn fixed_header(&self) -> &View {
        self.0.stuck.root()
    }

    /// The row under the transcript that holds the history hint.
    pub fn status(&self) -> &View {
        &self.0.hint_row
    }

    pub fn hint(&self) -> &Text {
        &self.0.hint
    }

    pub fn session(&self) -> Option<SessionID> {
        self.0.model.borrow().session.clone()
    }

    pub fn set_find(&self, handle: FindHandle) {
        *self.0.find.borrow_mut() = handle;
    }

    pub fn conceal(&self) -> bool {
        self.0.model.borrow().settings.conceal
    }

    pub fn renderers(&self) -> &CodeBlockRenderers {
        &self.0.renderers
    }

    pub fn syntax(&self) -> Arc<SyntaxTheme> {
        self.0.look.borrow().paint.syntax.clone()
    }

    /// Searchable transcript parts across all loaded rows (mounted and unmounted) in transcript order.
    pub fn find_parts(&self, tui: &Tui) -> Vec<FindPart> {
        let mut parts = Vec::new();
        self.visit_find_parts(tui, |key, text, markdown| {
            parts.push(FindPart { key: key.into_key(), text: text.to_owned(), markdown })
        });
        parts
    }

    /// The callback runs inside the store read. No parser, plugin or mounting calls here.
    pub(in crate::routes::session) fn visit_find_parts(
        &self,
        tui: &Tui,
        visit: impl FnMut(find::FindPartRef<'_>, &str, bool),
    ) {
        let Some(session) = self.session() else { return };
        let specs = self.0.model.borrow().specs.clone();
        tui.data.read(|state| find::visit_parts(&specs, Visible::of(state, &session).lookup, visit))
    }

    /// Refreshes Find highlights on mounted searchable rows (`User`, `TextPart`, `Compaction`).
    pub fn refresh_find(&self, tui: &Tui) {
        self.0.each_row(tui, Row::update_find, false);
    }

    /// Mounts `BACKFILL_CHUNK` rows on each side of the row owning `key`, unless already mounted.
    pub fn mount_find_row(&self, tui: &Tui, key: &FindPartKey) -> bool {
        self.clear_resize_pin();
        let Some(target) = self.find_key(tui, key) else { return false };
        self.jump_to(tui, |spec| spec.key() == target)
    }

    fn find_key(&self, tui: &Tui, key: &FindPartKey) -> Option<RowKey> {
        let session = self.session()?;
        tui.data.read(|state| RowKey::find(state.transcript(&session)?, key))
    }

    /// Ensures every row in `keys` is mounted (in `rows` or in `find_pinned`) and updated with
    /// active Find state, dropping any previously pinned rows no longer in `keys`.
    pub fn pin_find_rows(&self, tui: &Tui, keys: &[FindPartKey]) {
        if keys.is_empty() {
            self.clear_find_pinned(tui);
            return;
        }
        let Some(session) = self.session() else { return };
        let wanted: HashSet<RowKey> = tui.data.read(|state| {
            let Some(transcript) = state.transcript(&session) else { return HashSet::new() };
            keys.iter().filter_map(|key| RowKey::find(transcript, key)).collect()
        });
        *self.0.find_pinned_keys.borrow_mut() = wanted.clone();
        // Drop any previously pinned rows no longer needed for this query.
        let dropped = {
            let mut pinned = self.0.find_pinned.borrow_mut();
            let before = pinned.len();
            let rows = self.0.rows.borrow();
            pinned.retain(|key, _| wanted.contains(key) && !rows.contains_key(key));
            before - pinned.len()
        };
        if dropped > 0 {
            crate::features::release::dropped(&tui.app, dropped);
        }
        let (paint, key_shortcuts) = self.0.look(tui);
        let find = self.0.find.borrow().snapshot();
        let (specs, legacy) = {
            let model = self.0.model.borrow();
            (model.specs.clone(), model.legacy)
        };
        tui.data.read(|state| {
            let visible = Visible::of(state, &session);
            let cx = self.0.context(tui, state, &visible, (&paint, &key_shortcuts), legacy, find.as_ref());
            for spec in specs.iter() {
                let key = spec.key();
                if !wanted.contains(&key) {
                    continue;
                }
                if let Some(row) = self.0.rows.borrow().get(&key) {
                    row.update_find(&cx, spec);
                    continue;
                }
                if let Some(row) = self.0.find_pinned.borrow().get(&key) {
                    row.update_find(&cx, spec);
                    continue;
                }
                let row = Row::new(&cx, spec);
                self.0.hold(&row.wrapper, key);
                row.update(&cx, spec);
                self.0.find_pinned.borrow_mut().insert(key, row);
            }
        });
    }

    /// Drops all off-window rows pinned by Find.
    pub fn clear_find_pinned(&self, tui: &Tui) {
        // A search can mount many off-window rows. Give back their tables even if a later query
        // already removed the last entries.
        let keys = std::mem::take(&mut *self.0.find_pinned_keys.borrow_mut());
        let pinned = std::mem::take(&mut *self.0.find_pinned.borrow_mut());
        let count = pinned.len();
        drop(keys);
        drop(pinned);
        if count > 0 {
            crate::features::release::dropped(&tui.app, count);
        }
    }

    /// Screen rect of the mounted row for `key`, if currently mounted.
    pub fn find_row_rect(&self, tui: &Tui, key: &FindPartKey) -> Option<Rect> {
        let target = self.find_key(tui, key)?;
        self.0.rows.borrow().get(&target).map(|row| row.wrapper.rect())
    }

    /// The rows outside the window are not built, so they mount in the new theme.
    pub fn restyle(&self, tui: &Tui) {
        let paint = Rc::new(Paint::new(tui.page()));
        self.0.look.borrow_mut().paint = paint.clone();
        self.0.hint.fg(paint.theme.text.feedback.info.base);
        self.0.background.restyle(&paint.theme);
        self.0.revert.restyle(&paint.theme);
        self.0.stuck.restyle();
        self.0.each_row(tui, Row::restyle, false);
    }

    /// Whether message navigation holds the view: the window then stays where it is, also at the bottom.
    pub fn navigating(&self, navigating: bool) {
        let mut model = self.0.model.borrow_mut();
        model.navigating = navigating;
        if navigating {
            model.start = model.held();
        }
    }

    /// Whether a terminal resize anchor is currently holding the view.
    pub fn resizing(&self) -> bool {
        self.0.resizing()
    }

    /// Releases any active resize anchor when the reader explicitly moves the view.
    pub fn clear_resize_pin(&self) {
        if self.0.model.borrow().resize.is_none() {
            return;
        }
        let restore = {
            let mut model = self.0.model.borrow_mut();
            model.resize.take().is_some() && model.at_end() && !model.navigating
        };
        if restore {
            self.0.scroll.sticky(true);
        }
    }

    /// Pins or follows the window after the view moved (`updateAwayFromBottom`).
    pub fn follow(&self, tui: &Tui, down: bool) {
        let inner = &self.0;
        // Newly mounted rows contribute to content size only after layout.
        if inner.mount_pinned() {
            return;
        }
        let (_, top) = inner.scroll.scroll_position();
        let content = inner.scroll.content_view().rect().height;
        let bottom = f64::from((content - inner.scroll.rect().height).max(0.0));
        let model = inner.model.borrow();
        // Only a step down reaches the bottom; after a step up the content's size may be a frame old.
        // The end of a head window is not the bottom, and nor is a navigation's slack.
        let tail = down && top >= bottom && model.at_end() && !model.navigating;
        let (next, end) = (if tail { Start::Tail } else { model.held() }, model.end);
        if model.start == next {
            return;
        }
        drop(model);
        inner.show(tui, next, end);
    }

    /// Mounts the oldest [`BACKFILL_CHUNK`] rows only, after `session.first` loaded the history; newer
    /// rows mount as the reader scrolls down.
    pub fn mount_head(&self, tui: &Tui) {
        self.clear_resize_pin();
        self.0.show(tui, Start::Top, Some(End::Index(BACKFILL_CHUNK)));
    }

    /// Mounts [`BACKFILL_CHUNK`] rows on each side of the first row of message `id`, unless that row is mounted
    /// already, for a jump to it. Returns whether the message has a row.
    pub fn mount_message(&self, tui: &Tui, id: &str) -> bool {
        self.clear_resize_pin();
        let inner = &self.0;
        // Use the store's rows even if the next sync has yet to paint them.
        inner.render_window(tui, |_| false);
        let Some(session) = self.session() else { return false };
        let Some(key) = tui.data.read(|state| state.transcript(&session)?.key(id)) else { return false };
        // A single folded group can hold many parts. Stop as soon as it shows the message.
        self.jump_to(tui, |spec| spec.any_message(&mut |message| message == key))
    }

    /// Leave a mounted row alone. Only a jump outside the current window releases sticky scrolling.
    fn jump_to(&self, tui: &Tui, matches: impl FnMut(&Spec) -> bool) -> bool {
        let (start, end) = {
            let model = self.0.model.borrow();
            let Some(index) = model.specs.iter().position(matches) else { return false };
            if model.window_start() <= index && index < model.window_end() {
                return true;
            }
            model.around(index)
        };
        self.0.scroll.sticky(false);
        self.0.show(tui, start, end);
        true
    }

    /// Mounts [`BACKFILL_CHUNK`] more rows below the window, or above it, dropping the rows far on the other side of
    /// the view, for a message navigation that found nothing among the mounted rows. Returns whether there were rows
    /// to mount.
    pub fn extend(&self, tui: &Tui, down: bool) -> bool {
        self.0.grow(tui, down)
    }

    /// The oldest and newest message of the mounted rows (see [`opencode_store::LoadMore::keep`]).
    pub fn keep(&self, tui: &Tui) -> Option<Keep> {
        self.0.keep(tui)
    }

    pub fn to_tail(&self, tui: &Tui) {
        self.clear_resize_pin();
        // The store has already retired the old window read when starting message_latest.
        self.cancel_newer();
        self.0.model.borrow_mut().moves += 1;
        self.0.hint.visible(false);
        self.0.show(tui, Start::Tail, None);
        self.0.scroll.sticky(true);
        self.0.scroll.scroll_to_bottom();
    }

    pub fn at_end(&self) -> bool {
        self.0.model.borrow().at_end()
    }

    /// Whether the first line shows an open group's header, which [`Self::collapse_group`] closes.
    pub fn collapsible(&self) -> bool {
        self.0.stuck.group().is_some()
    }

    /// Closes the open group the first line shows, as a click on that line does.
    pub fn collapse_group(&self, tui: &Tui) {
        self.0.unstick(tui);
    }

    /// Near the bottom of the mounted rows, mounts newer ones and drops the rows far above the view. Short of the tail, a
    /// newer page loads once the window comes near the last loaded row.
    pub fn reveal_newer(&self, tui: &Tui) -> bool {
        let inner = &self.0;
        let (_, top) = inner.scroll.scroll_position();
        let viewport = f64::from(inner.scroll.rect().height);
        let content = f64::from(inner.scroll.content_view().rect().height);
        if top + viewport < content - viewport {
            return false;
        }
        let grew = inner.grow(tui, true);
        let model = inner.model.borrow();
        let near = grouping::rows_after(&model.weights, model.window_end(), BACKFILL_CHUNK) >= model.specs.len();
        drop(model);
        if near {
            inner.load_newer(tui, None::<fn(&Tui, bool)>);
        }
        grew
    }

    /// Loads the next newer page while the loaded messages stop short of the tail, or waits for the one loading, then
    /// runs `done` with whether it published. Returns whether a page loads.
    pub fn load_newer(&self, tui: &Tui, done: impl FnOnce(&Tui, bool) + 'static) -> bool {
        self.0.load_newer(tui, Some(done))
    }

    /// Forgets the newer read a cancel ended, and the callers waiting for it, so the next [`Self::load_newer`] reads.
    pub fn cancel_newer(&self) {
        self.0.model.borrow_mut().loading_newer = None;
    }

    /// First mounted anchor for each message key, in screen order. The caller resolves only the keys it reads.
    /// Footers and token usage do not anchor.
    pub(in crate::routes::session) fn anchors(&self) -> impl Iterator<Item = (MessageKey, f64)> + use<> {
        let mut first = HashMap::new();
        let mut sequence = 0;
        self.each_anchor(|key, y| {
            let previous = first.entry(key).or_insert((y, sequence));
            if y.total_cmp(&previous.0).is_lt() {
                *previous = (y, sequence);
            }
            sequence += 1;
        });
        let origin = self.0.scroll.content_view().rect().screen_y;
        let mut out: Vec<_> = first.into_iter().collect();
        // Match the stable sort of all anchors, even when two messages occupy the same screen row.
        out.sort_unstable_by(|(_, (a, order_a)), (_, (b, order_b))| a.total_cmp(b).then(order_a.cmp(order_b)));
        out.into_iter().map(move |(key, (y, _))| (key, y - origin))
    }

    /// The first mounted row for this ID in the same screen order as [`Self::anchors`], without building its list.
    pub fn message_y(&self, tui: &Tui, id: &str) -> Option<f64> {
        let session = self.session()?;
        let origin = self.0.scroll.content_view().rect().screen_y;
        tui.data.read(|state| {
            let transcript = state.transcript(&session)?;
            let mut first = None;
            // Expanded assistant rows often share a key, one anchor per part.
            let mut previous = None;
            self.each_anchor(|key, y| {
                let matches = match previous {
                    Some((last, matches)) if last == key => matches,
                    _ => transcript.by_key(key).is_some_and(|message| message.id() == id),
                };
                previous = Some((key, matches));
                if matches && first.is_none_or(|top| y.total_cmp(&top).is_lt()) {
                    first = Some(y);
                }
            });
            first.map(|y| y - origin)
        })
    }

    fn each_anchor(&self, mut visit: impl FnMut(MessageKey, f64)) {
        let rows = self.0.rows.borrow();
        for key in self.0.model.borrow().mounted.iter() {
            let row = &rows[key];
            match (key, &row.body) {
                (_, Body::Group(group)) => group.each_anchor(&mut visit),
                (RowKey::Message(message) | RowKey::Part(message, _), _) => {
                    visit(*message, row.wrapper.rect().screen_y)
                }
                _ => {}
            }
        }
    }

    /// The row `saveScrollAnchor` keeps: the lowest one that starts at or above the view's top, or one
    /// row below it for a reply part or a group, else the first mounted row. Footers and token usage do not
    /// anchor.
    pub fn anchor(&self, tui: &Tui) -> Option<ScrollAnchor> {
        let (row, screen_y) = self.0.anchor()?;
        let session = self.session()?;
        let message =
            tui.data.read(|state| Some(state.transcript(&session)?.by_key(row.message()?)?.id().to_owned()))?;
        Some(ScrollAnchor { message, row, screen_y })
    }

    /// The row of `anchor` in the messages shown now.
    fn row(&self, tui: &Tui, anchor: &ScrollAnchor) -> Option<RowKey> {
        let session = self.session()?;
        tui.data.read(|state| state.transcript(&session)?.key(&anchor.message)).map(|key| anchor.row.with(key))
    }

    pub fn row_y(&self, tui: &Tui, anchor: &ScrollAnchor) -> Option<f64> {
        self.0.row_y(&self.row(tui, anchor)?)
    }

    /// Mounts [`BACKFILL_CHUNK`] rows on each side of the anchor's row (`restoreScrollPosition`). Returns whether
    /// the row exists.
    pub fn mount_around(&self, tui: &Tui, anchor: &ScrollAnchor) -> bool {
        self.clear_resize_pin();
        // Use the store's rows even if the next sync has yet to paint them.
        self.0.render_window(tui, |_| false);
        let Some(key) = self.row(tui, anchor) else { return false };
        let window = {
            let model = self.0.model.borrow();
            model.specs.iter().position(|spec| spec.key() == key).map(|index| model.around(index))
        };
        let Some((start, end)) = window else { return false };
        self.0.show(tui, start, end);
        true
    }

    /// Mounts [`BACKFILL_CHUNK`] more rows below the window and keeps the rest, for a restore or an alignment whose
    /// view must reach past the window's end before it can move. Returns whether there were rows to mount.
    pub fn mount_newer(&self, tui: &Tui) -> bool {
        let model = self.0.model.borrow();
        if model.rows_end() {
            return false;
        }
        let next = grouping::rows_after(&model.weights, model.window_end(), BACKFILL_CHUNK);
        let (start, end) = (model.start, (next < model.specs.len()).then_some(End::Index(next)));
        drop(model);
        self.0.show(tui, start, end);
        true
    }

    /// Moves the loaded messages to the first page (`session.first`), or to the page that holds message `around`,
    /// unless they hold it already. The window stays until `done` mounts what loaded; a failure reaches it as the
    /// error's message alone (`toast.error`).
    pub fn load_window(
        &self,
        tui: &Tui,
        around: Option<String>,
        done: impl FnOnce(&Tui, Result<bool, String>) + 'static,
    ) {
        let Some(session) = self.session() else { return };
        let window = around.map_or(Window::First, Window::Around);
        let loaded = tui.data.read(|state| match &window {
            Window::Around(id) => state.message(&session, id).is_some(),
            _ => !state.has_more_messages(&session),
        });
        self.0.model.borrow_mut().moves += 1;
        if loaded {
            return done(tui, Ok(true));
        }
        tui.app.spawn(
            tui.data.message_window(&session, window, None),
            bind!(self.0.this, |inner, _, result| {
                let Some(tui) = inner.tui.upgrade() else { return };
                done(&tui, result.map_err(|error| error.tui_message()));
            }),
        );
    }
}

#[cfg(test)]
thread_local! {
    static USAGE_LAYOUT_PROBE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

impl Model {
    /// A certified append can reuse the current projection only if it belongs to this mounted
    /// transcript. A session switch invalidates projected_at before replacing its local message keys.
    fn certifies_append(&self, lookup: Messages<'_>, message: MessageKey) -> bool {
        self.projected_at.is_some()
            && self.shapes.len() == lookup.visible.len()
            && lookup.position(message).is_some_and(|at| self.shapes[at].0 == message)
    }

    /// An adjacent, already-applied text append changed neither the projected rows nor their weights.
    /// Do not certify a gap: an earlier broad content patch might have left the projection stale.
    fn promote_append_projection(&mut self, revision: Option<u64>) {
        if let (Some(projected), Some(revision)) = (self.projected_at, revision)
            && projected.checked_add(1) == Some(revision)
        {
            self.projected_at = Some(revision);
        }
    }

    /// Find, message jumps and tab restoration center on the same weighted interval. Only restoration
    /// must also center a row that is already mounted.
    fn around(&self, index: usize) -> (Start, Option<End>) {
        let start = grouping::rows_before(&self.weights, index, BACKFILL_CHUNK);
        let end = grouping::rows_after(&self.weights, index, BACKFILL_CHUNK);
        let start = if start == 0 { Start::Top } else { Start::Row(self.specs[start].key()) };
        (start, (end < self.specs.len()).then_some(End::Index(end)))
    }

    fn window_start(&self) -> usize {
        window_index(&self.start_index, self.start, || window_start(&self.start, &self.specs, &self.weights))
    }

    /// The row after the last mounted one.
    fn window_end(&self) -> usize {
        let end = self.end.map(|end| match end {
            End::Index(index) => index,
            End::After(..) => window_index(&self.end_index, end, || end.index(&self.specs)),
        });
        window_end(end, self.window_start(), self.specs.len())
    }

    /// The window reaches the newest row, and the loaded messages reach the tail.
    fn at_end(&self) -> bool {
        !self.detached && self.rows_end()
    }

    /// The window reaches the newest loaded row.
    fn rows_end(&self) -> bool {
        self.end.is_none() || self.window_end() >= self.specs.len()
    }

    fn content_width(&self, tui: &Tui) -> u16 {
        self.width.unwrap_or_else(|| tui.app.size().0.saturating_sub(tui.frame.rail_width(tui)).saturating_sub(4))
    }

    /// The window's start, fixed at its first row while it follows the tail.
    fn held(&self) -> Start {
        match self.start {
            Start::Tail => match self.window_start() {
                0 => Start::Top,
                index => Start::Row(self.specs[index].key()),
            },
            start => start,
        }
    }

    /// Bumps the generation of a live [`ResizePin`], optionally extending its frame window, and returns the new
    /// generation.
    fn rearm_resize(&mut self, frame: u64, extend: bool) -> Option<u64> {
        if !self.resize.as_ref().is_some_and(|pin| pin.live(frame)) {
            return None;
        }
        self.resize_gen += 1;
        let generation = self.resize_gen;
        if let Some(pin) = self.resize.as_mut() {
            if extend {
                pin.frame = frame;
            }
            pin.generation = generation;
        }
        Some(generation)
    }

    /// The rows of the visible messages, and the window over them. `layout` is the content's height and the frame
    /// number, for the pin rows mounting above the window set.
    fn plan(
        &self,
        state: &State,
        visible: &Visible<'_>,
        groups: &grouping::Settings,
        toggles: &Toggles,
        layout: (f32, u64),
        revision: u64,
    ) -> Plan {
        if self.projected_at == Some(revision) {
            return self.window(Rows::Current(self.specs.clone()), self.legacy, layout);
        }
        #[cfg(test)]
        USAGE_LAYOUT_PROBE.with(|probe| {
            let (plans, rows) = probe.get();
            probe.set((plans + 1, rows));
        });
        let lookup = visible.lookup;
        // Queued prompts belong to the dock rather than the transcript.
        let queued: HashSet<MessageKey> =
            crate::routes::session::queued::ids(state, visible.session).filter_map(|id| lookup.key(id)).collect();
        let complete_tail = !self.detached && state.status(visible.session) == SessionStatus::Idle;
        let (mut rows, legacy) = project_window(lookup, self.settings.turn_tokens.is_some(), complete_tail, &queued);
        let blocked: HashSet<&str> = state
            .permissions(visible.session)
            .into_iter()
            .filter_map(|request| request.source.as_ref().filter(|source| source.r#type == "tool"))
            .map(|source| source.id.as_str())
            .collect();
        groups.nest(&mut rows, lookup, toggles, &blocked);
        let mut specs = grouping::project(rows, lookup, groups.verbosity.get());
        grouping::partition_pending(&mut specs, &blocked, lookup);
        // Compactions waiting in the inbox go last (`createSessionRows`).
        specs.extend(state.pending(visible.session).iter().filter_map(|item| match item {
            SessionInboxInfo::Compaction(compaction) => Some(Spec::CompactionQueued(compaction.id.0.clone())),
            _ => None,
        }));
        let weights = groups.weights(&specs, self.settings.hide_thinking, &lookup);
        self.window(Rows::New { specs, weights, revision }, legacy, layout)
    }

    fn window(&self, rows: Rows, legacy: bool, layout: (f32, u64)) -> Plan {
        let specs = rows.specs();
        let window = match &rows {
            Rows::Current(_) => self.window_start()..self.window_end(),
            Rows::New { weights, .. } => {
                let start = window_start(&self.start, specs, weights);
                start..window_end(self.end.map(|end| end.index(specs)), start, specs.len())
            }
        };
        if matches!(&rows, Rows::Current(current) if Rc::ptr_eq(current, &self.specs))
            && window == self.mounted_window
            && window.len() == self.mounted.len()
            && self.mounted.first().copied() == specs[window.clone()].first().map(Spec::key)
        {
            // The first row is already mounted here, so the plan cannot need an above-window pin.
            return Plan { rows, legacy, window, wanted: None, pin: None };
        }
        let start = window.start;
        let wanted: HashSet<RowKey> = specs[window.clone()].iter().map(Spec::key).collect();
        // Rows mounting above the first mounted one would push the reader's rows down; the next layout scrolls by
        // what they add (`pinAbove`).
        let first = self.mounted.iter().find(|key| wanted.contains(key));
        let above = first.is_some_and(|first| specs[start].key() != *first);
        let dropped = self.dropped.filter(|(frame, _)| *frame == layout.1).map_or(0.0, |(_, height)| height);
        let pin = (above && !self.pin.as_ref().is_some_and(|pin| pin.live(layout.1)))
            .then_some(Pin { height: layout.0 - dropped, frame: layout.1 });
        Plan { rows, legacy, window, wanted: Some(wanted), pin }
    }

    /// Takes `plan` as the transcript's rows, with `mounted` as the scroll box's children.
    fn commit(&mut self, plan: Plan, mounted: Vec<RowKey>, lookup: Messages<'_>) {
        if let Rows::New { specs, weights, revision } = plan.rows {
            self.shapes.clear();
            self.shapes
                .extend(lookup.visible.iter().enumerate().map(|(at, message)| (lookup.key_at(at), shape(message))));
            // Reuse the specs' box unless a row update still holds it.
            match Rc::get_mut(&mut self.specs) {
                Some(current) => *current = specs,
                None => self.specs = Rc::new(specs),
            }
            self.weights = weights;
            self.start_index.set(None);
            self.end_index.set(None);
            self.legacy = plan.legacy;
            self.projected_at = Some(revision);
        }
        if plan.wanted.is_some() {
            self.reindex(plan.window.clone());
        }
        if plan.pin.is_some() {
            self.pin = plan.pin;
        }
        // The end follows its last row from now on; a window that reaches the newest row follows new ones.
        let end = plan.window.end;
        self.end =
            self.end.filter(|_| end > 0 && end < self.specs.len()).map(|_| End::After(self.specs[end - 1].key(), end));
        self.mounted = mounted;
        self.mounted_window = plan.window;
        self.revision += 1;
    }

    fn reindex(&mut self, window: Range<usize>) {
        let refs = &mut self.refs;
        refs.values_mut().for_each(RowRefs::clear);
        for index in window {
            let mut previous = None;
            self.specs[index].messages(&mut |message| {
                // Groups can emit many adjacent parts of the same message for a single row.
                if previous.replace(message) == Some(message) {
                    return;
                }
                refs.entry(message).and_modify(|rows| rows.push(index)).or_insert(RowRefs::One(index));
            });
        }
        // Reuse buffers for ordinary window changes, but give back outlier capacity after a large group closes.
        refs.retain(|_, rows| rows.keep());
        if refs.capacity() > refs.len().saturating_mul(4).max(256) {
            refs.shrink_to_fit();
        }
    }
}

// Most distinct messages map to a single row. A message and its footer can both fit inline, too.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowRefs {
    Empty,
    One(usize),
    Two([usize; 2]),
    Many(Vec<usize>),
}

impl RowRefs {
    fn as_slice(&self) -> &[usize] {
        match self {
            Self::Empty => &[],
            Self::One(index) => std::slice::from_ref(index),
            Self::Two(indices) => indices,
            Self::Many(indices) => indices,
        }
    }

    fn clear(&mut self) {
        if let Self::Many(indices) = self {
            indices.clear();
        } else {
            *self = Self::Empty;
        }
    }

    fn push(&mut self, index: usize) {
        match self {
            Self::Empty => *self = Self::One(index),
            Self::One(first) if *first != index => *self = Self::Two([*first, index]),
            Self::Two(indices) if indices[1] != index => {
                let mut rows = Vec::with_capacity(4);
                rows.extend([indices[0], indices[1], index]);
                *self = Self::Many(rows);
            }
            Self::Many(indices) if indices.last() != Some(&index) => indices.push(index),
            _ => {}
        }
    }

    fn keep(&mut self) -> bool {
        match self {
            Self::Empty => false,
            Self::Many(indices) => {
                if indices.is_empty() {
                    return false;
                }
                if indices.capacity() > indices.len().saturating_mul(4).max(64) {
                    indices.shrink_to_fit();
                }
                true
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod row_refs_tests {
    use super::RowRefs;

    #[test]
    fn stored_row_indices_keep_order_through_promotion_and_reuse() {
        let mut refs = RowRefs::Empty;
        for index in [2, 2, 5, 5] {
            refs.push(index);
        }
        assert!(matches!(refs, RowRefs::Two([2, 5])));
        refs.push(11);
        assert_eq!(refs.as_slice(), [2, 5, 11]);
        assert!(refs.keep());
        refs.clear();
        assert!(!refs.keep());
        refs.push(41);
        assert_eq!(refs.as_slice(), [41]);
        assert!(matches!(refs, RowRefs::Many(_)));
    }
}

impl Inner {
    fn receive(&self, event: RowEvent) {
        let Some(tui) = self.tui.upgrade() else { return };
        match event {
            RowEvent::Switched(key) => self.render(&tui, |shown| shown == key),
            RowEvent::Reflowed { top, grown } => {
                // At the tail the transcript follows the bottom; away from it, a row above the reader's that grows or
                // shrinks would move the rows below it on screen (`pinAbove` for a change in place). A resize's pin
                // already holds the reader's row.
                let away = self.model.borrow().start != Start::Tail && top < self.scroll.rect().screen_y;
                if away && !self.resizing() {
                    self.scroll.scroll_by(0.0, f64::from(grown));
                }
            }
            RowEvent::Toggled { held, closed } => {
                if let Some(session) = self.model.borrow().session.as_ref() {
                    tui.tabs.set_expanded_groups(&session.0, self.groups.expanded.borrow().clone());
                }
                // The closed body leaves in this render, which may also mount rows above as the group's weight falls.
                self.dropped(&tui, closed);
                if let Some(group) = held {
                    self.keep_header(&tui, group);
                }
                self.render(&tui, |_| true);
            }
            RowEvent::Placed => self.update_stuck(),
        }
    }

    /// Keeps a toggled group's header on its line through the render that opens or closes it (`scroll.anchor`): the
    /// view stops following the bottom, so the body opens below the header, and the window stops following the tail,
    /// whose start moves with the group's weight and would drop the rows above. Once that is laid out, a view left at
    /// the bottom follows it again, as the anchor's release does. A group that ends the transcript, while the reader
    /// follows the bottom, opens there instead, followed.
    fn keep_header(&self, tui: &Tui, group: grouping::GroupId) {
        let model = self.model.borrow();
        let last = model.specs.iter().rfind(|spec| !matches!(spec, Spec::Footer(_) | Spec::TurnUsage { .. }));
        let ending = last.is_some_and(|spec| spec.key() == RowKey::Group(group));
        let (_, top) = self.scroll.scroll_position();
        let bottom = f64::from((self.scroll.content_view().rect().height - self.scroll.rect().height).max(0.0));
        if ending && top >= bottom.floor() && model.at_end() && !model.navigating {
            return;
        }
        drop(model);
        self.stop_following(tui);
    }

    /// Stops following the bottom and the tail until the next layout, after which a view at the bottom follows again.
    fn stop_following(&self, tui: &Tui) {
        let mut model = self.model.borrow_mut();
        model.start = model.held();
        model.holds += 1;
        let hold = model.holds;
        drop(model);
        self.scroll.sticky(false);
        crate::routes::session::scroll::after_layout(
            &tui.app,
            bind!(self.this, |inner| {
                let Some(tui) = inner.tui.upgrade() else { return };
                if inner.model.borrow().holds != hold {
                    return;
                }
                Transcript(inner.clone()).follow(&tui, true);
                if inner.model.borrow().start == Start::Tail && !inner.resizing() {
                    inner.scroll.sticky(true);
                }
            }),
        );
    }

    /// Shows the open group whose header is above the view and whose body reaches into it on the first line, or hides
    /// the line. The rows are in order, so the walk stops at the first group row that starts in the view.
    fn update_stuck(&self) {
        let (_, top) = self.scroll.scroll_position();
        let origin = self.scroll.content_view().rect().screen_y;
        let rows = self.rows.borrow();
        let model = self.model.borrow();
        let groups = model.mounted.iter().filter(|key| matches!(key, RowKey::Group(_))).filter_map(|key| rows.get(key));
        let mut stuck = None;
        for row in groups {
            if row.wrapper.rect().screen_y - origin > top {
                break;
            }
            let Body::Group(view) = &row.body else { continue };
            if let Some(open) = view.open_across(origin, top) {
                stuck = Some(open);
                break;
            }
        }
        let left = self.scroll.wrapper_view().rect().screen_x;
        self.stuck.show(stuck.map(|open| {
            let indent = open.x - left;
            (open, indent)
        }));
    }

    /// Closes the group the first line shows, with its header on that line: the view moves to the header before the
    /// body goes, so it clamps only when too little follows the header to fill the view.
    fn unstick(&self, tui: &Tui) {
        let Some(group) = self.stuck.group() else { return };
        let view = match self.rows.borrow().get(&RowKey::Group(group)).map(|row| &row.body) {
            Some(Body::Group(view)) => view.clone(),
            _ => return,
        };
        let Some(open) = view.open() else { return };
        self.stop_following(tui);
        self.scroll.scroll_to(0.0, open.top - self.scroll.content_view().rect().screen_y);
        view.close();
    }

    /// The row `saveScrollAnchor` keeps and its distance below the view's top.
    fn anchor(&self) -> Option<(RowKey, f64)> {
        let (_, top) = self.scroll.scroll_position();
        let mut first = None;
        let mut anchor: Option<(RowKey, f64)> = None;
        for key in self.model.borrow().mounted.iter() {
            let inset = match key {
                RowKey::Message(_) => 0.0,
                RowKey::Part(..) | RowKey::Group(_) => 1.0,
                _ => continue,
            };
            let Some(y) = self.row_y(key) else { continue };
            let item = (*key, y - top);
            if item.1 <= inset && anchor.is_none_or(|anchor| item.1 > anchor.1) {
                anchor = Some(item);
            }
            first.get_or_insert(item);
        }
        anchor.or(first)
    }

    /// The row's top in the content, while it is mounted and laid out. The rows map holds the mounted rows only.
    fn row_y(&self, key: &RowKey) -> Option<f64> {
        let rect = self.rows.borrow().get(key)?.wrapper.rect();
        (rect.height > 0.0).then(|| rect.screen_y - self.scroll.content_view().rect().screen_y)
    }

    /// Scrolls by what the rows mounted above added to the content, now `height` tall (`pinAbove`).
    fn release(&self, pin: &Pin, height: f32) {
        let grown = height - pin.height;
        if grown > 0.0 {
            self.scroll.scroll_by(0.0, f64::from(grown));
        }
    }

    /// Whether a live mount-above [`Pin`] holds the view.
    fn mount_pinned(&self) -> bool {
        let model = self.model.borrow();
        let Some(pin) = model.pin.as_ref() else { return false };
        self.tui.upgrade().is_some_and(|tui| pin.live(tui.app.frame_number()))
    }

    /// Whether a live [`ResizePin`] holds the reader's row across a resize.
    fn resizing(&self) -> bool {
        let model = self.model.borrow();
        let Some(pin) = model.resize.as_ref() else { return false };
        self.tui.upgrade().is_some_and(|tui| pin.live(tui.app.frame_number()))
    }

    /// The first laid-out mounted row that overlaps the viewport (or the first laid-out row if all start below), with
    /// its content `y`, its viewport offset `y - top`, and its height. Subtracts rows dropped above in `frame` so a
    /// same-frame resize anchors against the kept rows' future positions.
    fn resize_anchor(&self, frame: u64) -> Option<(RowKey, f64, f64, f32)> {
        let (_, top) = self.scroll.scroll_position();
        let origin = self.scroll.content_view().rect().screen_y;
        let model = self.model.borrow();
        let dropped = model.dropped_above.filter(|(at, _)| *at == frame).map_or(0.0, |(_, height)| f64::from(height));
        let rows = self.rows.borrow();
        let mut first = None;
        for key in model.mounted.iter() {
            let Some(rect) = rows.get(key).map(|row| row.wrapper.rect()).filter(|rect| rect.height > 0.0) else {
                continue;
            };
            let y = rect.screen_y - origin - dropped;
            let item = (*key, y, y - top, rect.height);
            if y + f64::from(rect.height) > top {
                return Some(item);
            }
            first.get_or_insert(item);
        }
        first
    }

    /// Scrolls directly to `target` during a resize. While `!at_end`, stops one cell shy of `max_y` so OpenTUI does
    /// not record an `INFINITY` end-target that would jump past rows mounted by [`Self::reanchor`].
    fn scroll_to_resize(&self, target: f64, at_end: bool) {
        let content = f64::from(self.scroll.content_view().rect().height);
        let viewport = f64::from(self.scroll.rect().height);
        let max_y = (content - viewport).max(0.0).floor();
        let y = if !at_end && target >= max_y { (max_y - 1.0).max(0.0) } else { target };
        self.scroll.scroll_to(0.0, y);
    }

    /// Re-anchors the reader's row after a resize's layout settles, mounting newer rows if the resized viewport would
    /// otherwise clamp against the artificial end of the bounded window.
    fn reanchor(&self, tui: &Tui, generation: u64) {
        crate::routes::session::scroll::after_layout(
            &tui.app,
            bind!(self.this, |inner| {
                let Some(tui) = inner.tui.upgrade() else { return };
                let (target, at_end, navigating) = {
                    let model = inner.model.borrow();
                    let Some(pin) = model.resize.as_ref().filter(|pin| pin.generation == generation) else {
                        return;
                    };
                    let (at_end, navigating) = (model.at_end(), model.navigating);
                    let Some(y) = inner.row_y(&pin.anchor) else {
                        drop(model);
                        inner.model.borrow_mut().resize = None;
                        if at_end && !navigating {
                            inner.scroll.sticky(true);
                        }
                        return;
                    };
                    let height = inner
                        .rows
                        .borrow()
                        .get(&pin.anchor)
                        .map_or(pin.current_height, |row| row.wrapper.rect().height);
                    (pin.target(y, height), at_end, navigating)
                };
                let content = f64::from(inner.scroll.content_view().rect().height);
                let viewport = f64::from(inner.scroll.rect().height);
                let max_y = (content - viewport).max(0.0).floor();
                if target > max_y && !at_end && Transcript(inner.clone()).mount_newer(&tui) {
                    if let Some(pin) =
                        inner.model.borrow_mut().resize.as_mut().filter(|pin| pin.generation == generation)
                    {
                        pin.frame = tui.app.frame_number();
                    }
                    inner.reanchor(&tui, generation);
                    return;
                }
                inner.scroll_to_resize(target, at_end);
                inner.model.borrow_mut().resize = None;
                if at_end && !navigating {
                    inner.scroll.sticky(true);
                }
            }),
        );
    }

    /// Reads the session's location once its info is known, with the location's agents and models, whose names and
    /// colors the footer and user rows show (`local.agent.color`, `ctx.models`).
    fn locate(&self, tui: &Tui, session: &SessionID) {
        if self.model.borrow().location.is_some() {
            return;
        }
        let location =
            tui.data.read(|state| state.session(session).map(|info| Location::new(info.location.directory.as_str())));
        let Some(location) = location else { return };
        for catalog in [Catalog::Agent, Catalog::Model] {
            drop(tui.data.catalog_sync(catalog, Some(&location)));
        }
        // Queued compactions are pending inbox items (`createSessionRows` syncs them on connect).
        drop(tui.data.pending_sync(session));
        self.model.borrow_mut().location = Some(location);
    }

    /// The paint and the shortcuts rows read, the shortcuts read again once the keymap changed.
    fn look(&self, tui: &Tui) -> (Rc<Paint>, Rc<Keys>) {
        let revision = tui.keymap.keymap().revision();
        if self.look.borrow().keys.0 != revision {
            let keys = Rc::new(Keys::read(tui));
            self.look.borrow_mut().keys = (revision, keys);
        }
        let look = self.look.borrow();
        (look.paint.clone(), look.keys.1.clone())
    }

    fn install(&self, tui: &Tui) {
        let weak = self.this.clone();
        let settings = tui.settings.subscribe(bind!(weak, |inner, tui| {
            let view = RowSettings::read(&tui.config(), tui.rich_media());
            let before = std::mem::replace(&mut inner.model.borrow_mut().settings, view);
            let groups = inner.groups.read(&tui.config().info);
            if before.hide_thinking != view.hide_thinking {
                let layer = inner.hooks.borrow_mut().layer.take();
                dispose(tui, layer);
                inner.register(tui);
            }
            if groups || before != view {
                inner.render(tui, |_| true);
            }
        }));
        self.hooks.borrow_mut().settings = Some(settings);
        let weak = self.this.clone();
        self.root.on_resize(bind!(weak, |inner, cx, rect| {
            let Some(tui) = inner.tui.upgrade() else { return };
            let width = rect.width as u16;
            let same = inner.model.borrow().content_width(&tui) == width;
            inner.model.borrow_mut().width = Some(width);
            if same {
                return;
            }
            cx.defer(bind!(inner.this.clone(), |inner, _| {
                if let Some(tui) = inner.tui.upgrade() {
                    inner.refit(&tui);
                }
            }));
        }));
        // Before the layout, while the rows have their old places: away from the bottom (or before the window reaches
        // the newest row), anchor the reader's top row through layout and refit (see `ResizePin`). A resize while one
        // holds extends it without losing the original anchor.
        let resize = tui.app.on_resize(bind!(self.this, |inner, cx, _, _| {
            let Some(tui) = inner.tui.upgrade() else { return };
            let frame = cx.app().frame_number();
            if let Some(generation) = inner.model.borrow_mut().rearm_resize(frame, true) {
                inner.scroll.sticky(false);
                inner.reanchor(&tui, generation);
                return;
            }
            let (_, top) = inner.scroll.scroll_position();
            let (content, viewport) = (inner.scroll.content_view().rect().height, inner.scroll.rect().height);
            if top >= f64::from((content - viewport).max(0.0)).floor() && inner.model.borrow().at_end() {
                return;
            }
            let Some((anchor, y, screen_y, height)) = inner.resize_anchor(frame) else { return };
            let generation = {
                let mut model = inner.model.borrow_mut();
                model.resize_gen += 1;
                let generation = model.resize_gen;
                let above = model.mounted.iter().take_while(|key| **key != anchor).copied().collect();
                model.resize =
                    Some(ResizePin { anchor, screen_y, height, y, current_height: height, above, frame, generation });
                generation
            };
            inner.scroll.sticky(false);
            inner.reanchor(&tui, generation);
        }));
        self.hooks.borrow_mut().resize = Some(resize);
        let weak = self.this.clone();
        self.scroll.content_view().on_resize(bind!(weak, |inner, cx, rect| {
            let mut model = inner.model.borrow_mut();
            let Some(pin) = model.pin.take() else { return };
            // Only the frames that lay the new rows out move the view.
            if !pin.live(cx.app().frame_number()) {
                return;
            }
            drop(model);
            inner.release(&pin, rect.height);
        }));
        // The pinned header follows what the view shows: after a frame's layout changed (rows mounted, opened, closed or
        // grown, the view followed new rows, the terminal resized), on a scroll below, and when a group's body is laid
        // out (`RowEvent::Placed`). The first two can run in a layout round before a group that grew has its new place,
        // and the round may end without another layout change, so the group's own resize places it too.
        let layout = tui.app.on_layout_changed(bind!(self.this, |inner, _, _, _| inner.update_stuck()));
        self.hooks.borrow_mut().layout = Some(layout);
        let weak = self.this.clone();
        self.stuck.root().on_click(bind!(weak, |inner, cx, _| {
            if cx.app().selected_text().is_some_and(|text| !text.is_empty()) {
                return;
            }
            if let Some(tui) = inner.tui.upgrade() {
                inner.unstick(&tui);
            }
        }));
        // Explicit user moves via scrollbar or box keys release any active resize anchor.
        let weak = self.this.clone();
        self.scroll.on_scroll(bind!(weak, |inner, _, event| {
            inner.update_stuck();
            if matches!(event.cause, ScrollCause::Wheel | ScrollCause::Key | ScrollCause::Pointer) {
                Transcript(inner).clear_resize_pin();
            }
        }));
        // The wheel moves the view before this runs, so the window checks after it.
        let weak = self.this.clone();
        self.scroll.on_mouse(move |cx, event| {
            let up = match event.kind {
                MouseEventKind::ScrollUp => true,
                MouseEventKind::ScrollDown => false,
                _ => return,
            };
            if let Some(inner) = weak.upgrade() {
                Transcript(inner).clear_resize_pin();
            }
            cx.set_timeout(
                Duration::ZERO,
                bind!(weak, |inner, _| {
                    let Some(tui) = inner.tui.upgrade() else { return };
                    let transcript = Transcript(inner);
                    if up && transcript.reveal_older(&tui) || !up && transcript.reveal_newer(&tui) {
                        return;
                    }
                    transcript.follow(&tui, !up);
                }),
            );
        });
        self.register(tui);
    }

    fn viewport(&self) -> opencode_plugin::abi::v2::TranscriptView {
        // Counted again only when the specs or the window's start change: a key or a wheel step costs nothing
        // proportional to the history.
        let above = {
            let mut model = self.model.borrow_mut();
            let at = (model.revision, model.start);
            match model.above {
                Some((revision, start, above)) if (revision, start) == at => above,
                _ => {
                    // A group counts once, apart from its messages.
                    let above: HashSet<RowKey> = model.specs[..model.window_start()]
                        .iter()
                        .map(|spec| match spec.key() {
                            RowKey::Part(key, _) | RowKey::Footer(key) | RowKey::TurnUsage(key) => RowKey::Message(key),
                            key => key,
                        })
                        .collect();
                    let above = above.len() as u32;
                    model.above = Some((at.0, at.1, above));
                    above
                }
            }
        };
        let origin = self.scroll.content_view().rect().screen_y;
        let (model, rows) = (self.model.borrow(), self.rows.borrow());
        // The rows leave the process by message and tool call ID; a group by its name, a queued compaction by its
        // inbox ID.
        let name = |state: &State, key: &RowKey| -> Option<(String, Option<String>)> {
            let session = model.session.as_ref()?;
            let lookup = Messages { transcript: state.transcript(session), visible: state.messages(session) };
            match key {
                RowKey::Group(id) => return Some((id.name(&lookup), None)),
                RowKey::CompactionQueued(_) => {
                    let id = model.specs.iter().find_map(|spec| match spec {
                        Spec::CompactionQueued(id) if spec.key() == *key => Some(id.clone()),
                        _ => None,
                    });
                    return id.map(|id| (id, None));
                }
                _ => {}
            }
            let message = lookup.get(key.message()?)?;
            let tool = match (key, message) {
                (RowKey::Part(_, part @ Part::Tool(_)), SessionMessageInfo::Assistant(assistant)) => {
                    match part.resolve(assistant)? {
                        SessionMessageAssistantContentItem::Tool(tool) => Some(tool.id.clone()),
                        _ => None,
                    }
                }
                _ => None,
            };
            Some((message.id().to_owned(), tool))
        };
        let published: Vec<opencode_plugin::abi::v2::TranscriptRow> = match self.tui.upgrade() {
            Some(tui) => tui.data.read(|state| {
                model
                    .mounted
                    .iter()
                    .filter_map(|key| {
                        let row = rows.get(key)?;
                        let rect = row.wrapper.rect();
                        if !(rect.height > 0.0) {
                            return None;
                        }
                        let (message, part) = name(state, key).unwrap_or_default();
                        let kind = match &row.body {
                            Body::User(_) => "user",
                            Body::Text(_) => "text",
                            Body::Reasoning(_) => "reasoning",
                            Body::Tool(_) | Body::Shell(_) => "tool",
                            Body::Group(_) => "group",
                            _ => "other",
                        };
                        Some(opencode_plugin::abi::v2::TranscriptRow {
                            kind: kind.to_owned(),
                            message,
                            part,
                            row: (rect.screen_y - origin).round() as i32,
                            height: rect.height.round() as i32,
                        })
                    })
                    .collect()
            }),
            None => Vec::new(),
        };
        let mut revision = DefaultHasher::new();
        published.hash(&mut revision);
        opencode_plugin::abi::v2::TranscriptView {
            offset: self.scroll.scroll_position().1.round() as i32,
            viewport: self.scroll.rect().height as i32,
            extent: self.scroll.content_view().rect().height as i32,
            revision: revision.finish(),
            above,
            rows: published,
        }
    }

    fn register(&self, tui: &Tui) {
        let hidden = self.model.borrow().settings.hide_thinking;
        let toggle = TuiCommand::new(
            "session.toggle.thinking",
            bind!(self.this, |inner, _, _| {
                let Some(tui) = inner.tui.upgrade() else { return };
                let hidden = inner.model.borrow().settings.hide_thinking;
                let next = if hidden { Visibility::Show } else { Visibility::Hide };
                crate::dialogs::settings::update(&tui, move |draft| {
                    crate::dialogs::settings::set_path(draft, &["session", "thinking"], next.as_str().into());
                });
                tui.dialogs.clear();
            }),
        )
        .title(if hidden { "Expand thinking" } else { "Collapse thinking" })
        .group("Session");
        let layer = KeymapLayer::new(vec![toggle]);
        match tui.keymap.layer(layer) {
            Ok(disposer) => self.hooks.borrow_mut().layer = Some(disposer),
            Err(error) => log::error!("transcript keymap layer: {error}"),
        }
    }

    fn reuse_usage_projection(&self, tui: &Tui) -> bool {
        if !tui.synced() || !self.find_pinned.borrow().is_empty() || self.find.borrow().snapshot().is_some() {
            return false;
        }
        let Some(revision) = tui.data.flushed_revision() else { return false };
        let mut model = self.model.borrow_mut();
        if model.projected_at.and_then(|prior| prior.checked_add(1)) != Some(revision) {
            return false;
        }
        model.projected_at = Some(revision);
        true
    }

    /// A store sync or a local change (settings, group disclosure, tool claims) can change row structure
    /// even without a new store flush. Only a window move can reuse the last projection.
    fn render(&self, tui: &Tui, changed: impl Fn(MessageKey) -> bool) {
        self.model.borrow_mut().projected_at = None;
        self.render_window(tui, changed);
    }

    fn render_window(&self, tui: &Tui, changed: impl Fn(MessageKey) -> bool) {
        let Some(session) = self.model.borrow().session.clone() else { return };
        let (paint, keys) = self.look(tui);
        let find = self.find.borrow().snapshot();
        let layout = (self.scroll.content_view().rect().height, tui.app.frame_number());
        let stops = tui.data.read(|state| {
            let visible = Visible::of(state, &session);
            let detached = state.has_newer_messages(&session);
            let plan = {
                let mut model = self.model.borrow_mut();
                if model.detached != detached {
                    model.detached = detached;
                    model.projected_at = None;
                }
                model.plan(state, &visible, &self.groups, &self.toggles, layout, tui.data.revision())
            };
            let mut mounted = std::mem::take(&mut self.model.borrow_mut().mounted);
            let cx = self.context(tui, state, &visible, (&paint, &keys), plan.legacy, find.as_ref());
            self.apply(&cx, &plan, changed, &mut mounted);
            self.model.borrow_mut().commit(plan, mounted, visible.lookup);
            self.trailing(tui, &visible, &keys);
            self.limits.check(visible.lookup.visible, tui.data.flushed_revision(), &|id| state.has_input(&session, id))
        });
        for stop in stops {
            stop.run(tui);
        }
        self.complete_group_boundary(tui);
    }

    /// Puts `plan`'s window in the scroll box: drops the rows that left it, builds the new ones, updates those whose
    /// messages `changed`, and orders them. `mounted` holds the children's keys before and after.
    fn apply(&self, cx: &Context<'_>, plan: &Plan, changed: impl Fn(MessageKey) -> bool, mounted: &mut Vec<RowKey>) {
        let mut rows = self.rows.borrow_mut();
        let mut pinned = self.find_pinned.borrow_mut();
        if let Some(wanted) = &plan.wanted {
            let pinned_keys = self.find_pinned_keys.borrow();
            let mut dropped_count = 0;
            for (key, row) in rows.extract_if(|key, _| !wanted.contains(key)) {
                row.wrapper.detach();
                if !pinned_keys.is_empty() && pinned_keys.contains(&key) {
                    pinned.insert(key, row);
                } else {
                    dropped_count += 1;
                }
            }
            if dropped_count > 0 {
                crate::features::release::dropped(cx.app, dropped_count);
            }
            mounted.retain(|key| wanted.contains(key));
        }
        let specs = plan.rows.specs();
        let window = &specs[plan.window.clone()];
        for spec in window {
            let key = spec.key();
            let touched = || spec.any_message(&mut |message| changed(message));
            let entry = match rows.entry(key) {
                std::collections::hash_map::Entry::Occupied(row) => {
                    if touched() {
                        row.get().update(cx, spec);
                    }
                    continue;
                }
                std::collections::hash_map::Entry::Vacant(entry) => entry,
            };
            if let Some(row) = pinned.remove(&key) {
                let touched = touched();
                let row = entry.insert(row);
                if touched {
                    row.update(cx, spec);
                } else {
                    row.update_find(cx, spec);
                }
            } else {
                // A newly built row gets a full update regardless of change tracking.
                let row = Row::new(cx, spec);
                self.hold(&row.wrapper, key);
                entry.insert(row).update(cx, spec);
            }
        }
        // Window-only moves reuse the same specs. Every pinned row already belongs to them,
        // and their contents did not change.
        if !pinned.is_empty() && matches!(&plan.rows, Rows::New { .. }) {
            // Only pinned keys can survive this reconciliation. Do not index the entire transcript to keep them.
            let mut valid = HashSet::with_capacity(pinned.len());
            let mut updates = Vec::new();
            for spec in specs {
                let key = spec.key();
                if !pinned.contains_key(&key) {
                    continue;
                }
                valid.insert(key);
                if spec.any_message(&mut |message| changed(message)) {
                    updates.push((key, spec));
                }
            }
            let before = pinned.len();
            pinned.retain(|key, _| valid.contains(key));
            if before > pinned.len() {
                crate::features::release::dropped(cx.app, before - pinned.len());
            }
            for (key, spec) in updates {
                pinned[&key].update(cx, spec);
            }
        }
        let unique = plan.wanted.as_ref().is_some_and(|wanted| wanted.len() == window.len());
        order_mounted(window, mounted, unique, |index, key| {
            self.scroll.insert(index, &rows[&key].wrapper);
        });
    }

    /// Updates the rows of the messages changed in place; false when the transcript must render.
    fn patch(&self, tui: &Tui, session: &SessionID, changes: &Changes) -> bool {
        if self.model.borrow().settings.turn_tokens.is_some() {
            return false;
        }
        if !self.find_pinned.borrow().is_empty()
            && tui.data.read(|state| {
                let pinned = self.find_pinned.borrow();
                pinned_messages_changed(
                    changes.message_keys(state, session),
                    pinned.keys().copied().map(RowKey::message),
                )
            })
        {
            return false;
        }
        let (paint, keys) = self.look(tui);
        let find = self.find.borrow().snapshot();
        tui.data.read(|state| {
            let visible = Visible::of(state, session);
            let lookup = visible.lookup;
            let append = changes.text_append(state, session);
            // A single fine-grained batch changes neither row membership nor any shape hash.
            // Keep the existing sibling refresh when those widgets are mounted; in particular, tool
            // claims and asynchronous media may have other reasons to repaint during an update.
            if let Some((message, index, ordinal)) = append {
                let model = self.model.borrow();
                if !model.certifies_append(lookup, message) {
                    return false;
                }
                let part = Part::Text(ordinal);
                let key = RowKey::Part(message, part);
                let sole = model.refs.get(&message).is_none_or(|refs| {
                    let rows = refs.as_slice();
                    rows.is_empty() || (rows.len() == 1 && model.specs[rows[0]].key() == key)
                });
                if sole && find.is_none() && self.find_pinned.borrow().is_empty() {
                    let legacy = model.legacy;
                    drop(model);
                    let cx = self.context(tui, state, &visible, (&paint, &keys), legacy, None);
                    if let Some(row) = self.rows.borrow().get(&key) {
                        let Some(assistant) = cx.assistant(message) else { return false };
                        let Some(SessionMessageAssistantContentItem::Text(text)) = assistant.content.get(index) else {
                            return false;
                        };
                        let Body::Text(view) = &row.body else { return false };
                        view.update(&cx, assistant, ordinal, text);
                    }
                    self.trailing(tui, &visible, &keys);
                    self.promote_append_projection(tui);
                    return true;
                }
            }

            let (specs, legacy, mut stale) = {
                let mut model = self.model.borrow_mut();
                // Each changed message is where the last render saw it, in the same shape.
                let same = append.is_some()
                    || (model.shapes.len() == lookup.visible.len()
                        && changes.message_keys(state, session).all(|key| {
                            lookup.position(key).is_some_and(|at| model.shapes[at] == (key, shape(&lookup.visible[at])))
                        }));
                if !same {
                    return false;
                }
                let mut stale = std::mem::take(&mut model.stale);
                let rows =
                    changes.message_keys(state, session).filter_map(|key| model.refs.get(&key).map(RowRefs::as_slice));
                stale.extend(rows.flatten());
                (model.specs.clone(), model.legacy, stale)
            };
            stale.sort_unstable();
            stale.dedup();
            let mut cx = self.context(tui, state, &visible, (&paint, &keys), legacy, find.as_ref());
            // The same message's tools did not change. Keep its sibling row
            // refresh (claims, media, permissions and headings); individual
            // content projections can reuse only an adjacent validated source.
            if tui.synced() {
                cx.text_append_message = append.map(|(message, _, _)| message);
            }
            self.update(&cx, stale.iter().map(|index| &specs[*index]), Row::update);
            self.trailing(tui, &visible, &keys);
            stale.clear();
            self.model.borrow_mut().stale = stale;
            if append.is_some() {
                self.promote_append_projection(tui);
            }
            true
        })
    }

    /// No other store writes may be awaiting this view. A later window-only move can then keep the
    /// specs and weights, just as it would after an append that did not create a new flush.
    fn promote_append_projection(&self, tui: &Tui) {
        if tui.synced() {
            self.model.borrow_mut().promote_append_projection(tui.data.flushed_revision());
        }
    }

    /// Renders the window at a new width. A row's spec does not depend on the width, so while the store holds nothing
    /// the transcript has not seen and the window is the one mounted, the rows update in place; otherwise the
    /// transcript renders.
    fn refit(&self, tui: &Tui) {
        let current = tui.synced() && {
            let model = self.model.borrow();
            let window = &model.specs[model.window_start()..model.window_end()];
            model.mounted.iter().copied().eq(window.iter().map(Spec::key))
        };
        if !current {
            self.render(tui, |_| true);
        } else {
            for stop in self.each_row(tui, Row::update, true) {
                stop.run(tui);
            }
            self.complete_group_boundary(tui);
        }
        if let Some(generation) = self.model.borrow_mut().rearm_resize(tui.app.frame_number(), false) {
            self.reanchor(tui, generation);
        }
    }

    /// Runs `each` on every mounted row, then updates the trailing hint and banner; with `check`, runs the limit checks
    /// as a render does.
    fn each_row(&self, tui: &Tui, each: fn(&Row, &Context<'_>, &Spec), check: bool) -> Vec<errors::Stop> {
        let Some(session) = self.model.borrow().session.clone() else { return Vec::new() };
        let (paint, keys) = self.look(tui);
        let find = self.find.borrow().snapshot();
        let (specs, mounted, legacy) = {
            let model = self.model.borrow();
            (model.specs.clone(), model.mounted_window.clone(), model.legacy)
        };
        // A normal resize or theme update only visits the widgets that were actually mounted.
        // Find can keep additional widgets outside that window; preserve their transcript order.
        let refresh = if self.find_pinned.borrow().is_empty() { &specs[mounted] } else { specs.as_slice() };
        tui.data.read(|state| {
            let visible = Visible::of(state, &session);
            let cx = self.context(tui, state, &visible, (&paint, &keys), legacy, find.as_ref());
            self.update(&cx, refresh.iter(), each);
            self.trailing(tui, &visible, &keys);
            let check = check.then(|| {
                self.limits
                    .check(visible.lookup.visible, tui.data.flushed_revision(), &|id| state.has_input(&session, id))
            });
            check.unwrap_or_default()
        })
    }

    /// Runs `each` on the mounted (and Find-pinned) rows of `specs`, in order.
    fn update<'s>(&self, cx: &Context<'_>, specs: impl Iterator<Item = &'s Spec>, each: fn(&Row, &Context<'_>, &Spec)) {
        let rows = self.rows.borrow();
        let pinned = self.find_pinned.borrow();
        let has_pinned = !pinned.is_empty();
        for spec in specs {
            let key = spec.key();
            if let Some(row) = rows.get(&key) {
                each(row, cx, spec);
            } else if has_pinned && let Some(row) = pinned.get(&key) {
                each(row, cx, spec);
            }
        }
    }

    /// The background hint and the revert banner after the rows.
    fn trailing(&self, tui: &Tui, visible: &Visible<'_>, keys: &Keys) {
        self.background.update(
            visible.lookup.visible,
            keys.background.as_deref(),
            || tui.data.flushed_revision(),
            errors::now(),
        );
        // Short of the tail, the banner shows only when the loaded messages reach what a staged revert takes back, and
        // counts those as the least it takes back.
        let detached = self.model.borrow().detached;
        let revert = visible
            .info
            .and_then(|info| info.revert.as_ref())
            .filter(|_| !detached || visible.reverted.is_some())
            .map(|revert| (visible.reverted.unwrap_or_default(), revert.files.as_deref().unwrap_or_default()));
        let width = usize::from(self.model.borrow().content_width(tui));
        self.revert.update(visible.session, revert, detached, keys.redo.as_deref(), width);
    }

    fn context<'a>(
        &'a self,
        tui: &'a Tui,
        state: &'a State,
        visible: &Visible<'a>,
        (paint, keys): (&'a Paint, &'a Keys),
        legacy: bool,
        find: Option<&'a FindSnapshot>,
    ) -> Context<'a> {
        let model = self.model.borrow();
        let view = model.settings;
        let info = visible.info;
        let catalogs = model.location.as_ref().and_then(|location| state.location(Some(location)));
        Context {
            tui,
            state,
            keys,
            directory: info.map(|info| info.location.directory.as_str()),
            image_preview: view.image_preview,
            rich_media: view.rich_media,
            session: visible.session,
            agents: catalogs.and_then(|data| data.agent.as_deref()).unwrap_or_default(),
            models: catalogs.and_then(|data| data.model.as_deref()).unwrap_or_default(),
            app: &tui.app,
            theme: &paint.theme,
            syntax: &paint.syntax,
            thinking_syntax: &paint.thinking_syntax,
            renderers: &self.renderers,
            claims: &self.claims,
            events: Events(self.this.clone()),
            conceal: view.conceal,
            hide_thinking: view.hide_thinking,
            groups: &self.groups,
            toggles: &self.toggles,
            tps: view.tps,
            verbose_tokens: view.turn_tokens == Some(TurnTokens::Verbose),
            mode: tui.theme.borrow().mode(),
            width: tui.app.size().0,
            content: model.content_width(tui),
            session_agent: info.and_then(|info| info.agent.as_ref()).map(|agent| agent.as_str()),
            lookup: visible.lookup,
            legacy,
            find,
            text_append_message: None,
        }
    }

    /// `completeGroupBoundary`: a page boundary can cut the oldest group in half, so while the oldest row is a
    /// group, older pages load until something precedes it, at most [`BOUNDARY_PAGES`] of them (a deviation: TS reads
    /// on). The footer's turn duration needs that turn's prompt.
    fn complete_group_boundary(&self, tui: &Tui) {
        let mut model = self.model.borrow_mut();
        // Short of the tail, the oldest rows are pages the window dropped, not a cut turn the footer needs.
        if model.loading_older || model.detached {
            return;
        }
        if !matches!(model.specs.first(), Some(Spec::Group(_))) {
            model.boundary_pages = 0;
            return;
        }
        let Some(session) = model.session.clone().filter(|_| model.boundary_pages < BOUNDARY_PAGES) else { return };
        drop(model);
        let count = tui.data.read(|state| state.has_more_messages(&session).then(|| state.messages(&session).len()));
        // A page that adds nothing would otherwise load again forever.
        let Some(count) = count.filter(|count| self.model.borrow().boundary != Some(*count)) else { return };
        let mut model = self.model.borrow_mut();
        (model.boundary, model.loading_older) = (Some(count), true);
        model.boundary_pages += 1;
        drop(model);
        tui.app.spawn(
            tui.data.message_load_more(&session, LoadMore::default()),
            bind!(self.this, |inner, _, result| {
                inner.model.borrow_mut().loading_older = false;
                if let Err(error) = result {
                    log::error!("Failed to load older messages: {error}");
                }
                if let Some(tui) = inner.tui.upgrade() {
                    inner.complete_group_boundary(&tui);
                }
            }),
        );
    }

    /// While a [`ResizePin`] holds the reader's row, updates the scroll target from `anchor`'s own settled geometry or
    /// shifts it when a row above changes height during `refit`, scrolling to the absolute target so an earlier clamp
    /// by `ScrollBox` never double-shifts the view. The window's first row, laid out for the first time, takes a
    /// [`Pin`] that the content's resize, which comes before it, left.
    fn hold(&self, wrapper: &View, key: RowKey) {
        let laid = Cell::new(None);
        wrapper.on_resize(bind!(self.this, |inner, cx, rect| {
            let before = laid.replace(Some(rect.height));
            // Rows mounted above as tall as a body closed below leave the content's size, so it does not resize.
            if before.is_none() && inner.model.borrow().mounted.first() == Some(&key) {
                let pin = inner.model.borrow_mut().pin.take_if(|pin| pin.live(cx.app().frame_number()));
                if let Some(pin) = pin {
                    inner.release(&pin, inner.scroll.content_view().rect().height);
                }
            }
            if inner.model.borrow().resize.is_none() {
                return;
            }
            let frame = cx.app().frame_number();
            let target = {
                let mut model = inner.model.borrow_mut();
                let Some(pin) = model.resize.as_mut().filter(|pin| pin.live(frame)) else { return };
                if pin.anchor == key && rect.height > 0.0 {
                    let y = rect.screen_y - inner.scroll.content_view().rect().screen_y;
                    pin.y = y;
                    pin.current_height = rect.height;
                    Some(pin.target(y, rect.height))
                } else if pin.above.contains(&key)
                    && let Some(before) = before.filter(|before| *before != rect.height)
                {
                    pin.y += f64::from(rect.height - before);
                    Some(pin.target(pin.y, pin.current_height))
                } else {
                    None
                }
            };
            if let Some(target) = target {
                let at_end = inner.model.borrow().at_end();
                inner.scroll_to_resize(target, at_end);
            }
        }));
    }

    /// Moves the window to start at `start` and end at `end`.
    fn show(&self, tui: &Tui, start: Start, end: Option<End>) {
        let mut model = self.model.borrow_mut();
        (model.start, model.end) = (start, end);
        drop(model);
        self.render_window(tui, |_| false);
    }

    /// Mounts [`BACKFILL_CHUNK`] more rows past the window's end (`down`) or before its start, and drops the rows more
    /// than [`MARGIN`] past the view on the other side. Returns false when the window already reaches the last loaded
    /// row that way.
    fn grow(&self, tui: &Tui, down: bool) -> bool {
        let model = self.model.borrow();
        if if down { model.rows_end() } else { model.window_start() == 0 } {
            return false;
        }
        drop(model);
        if down {
            let above = self.drop_above(tui);
            let model = self.model.borrow();
            let next = grouping::rows_after(&model.weights, model.window_end(), BACKFILL_CHUNK);
            let start = above.map_or(model.start, |(start, _)| start);
            let end = (next < model.specs.len()).then_some(End::Index(next));
            drop(model);
            self.scroll.sticky(false);
            self.show(tui, start, end);
            // The rows on screen move up by what dropped above them; the next frame's layout takes it with the move
            // that asked for the rows.
            if let Some((_, height)) = above {
                self.scroll.scroll_by(0.0, -f64::from(height));
                self.dropped(tui, height);
                self.dropped_above(tui, height);
            }
            if end.is_none() {
                self.restore_sticky_after_layout(tui);
            }
            return true;
        }
        let model = self.model.borrow();
        let start = match grouping::rows_before(&model.weights, model.window_start(), BACKFILL_CHUNK) {
            0 => Start::Top,
            next => Start::Row(model.specs[next].key()),
        };
        let end = model.end;
        drop(model);
        self.scroll.sticky(false);
        self.show(tui, start, end);
        self.drop_below_later(tui);
        true
    }

    /// Re-enables sticky scrolling once the newly mounted rows are laid out, so OpenTUI's `sticky(true)` edge check
    /// sees the updated `max_y` instead of sticking against the pre-mount bottom.
    fn restore_sticky_after_layout(&self, tui: &Tui) {
        crate::routes::session::scroll::after_layout(
            &tui.app,
            bind!(self.this, |inner| {
                let model = inner.model.borrow();
                if model.at_end() && !model.navigating && !inner.resizing() {
                    drop(model);
                    inner.scroll.sticky(true);
                }
            }),
        );
    }

    /// Drops the rows far below the view once the rows mounted above are laid out. The rows mounted above hold the
    /// view by how much the content grows (`Pin`); rows dropped below in the same frame would take from that, and
    /// could cancel it out.
    fn drop_below_later(&self, tui: &Tui) {
        crate::routes::session::scroll::after_layout(
            &tui.app,
            bind!(self.this, |inner| {
                let Some(tui) = inner.tui.upgrade() else { return };
                let Some((end, height)) = inner.drop_below(&tui) else {
                    let model = inner.model.borrow();
                    if model.at_end() && !model.navigating && !inner.resizing() {
                        drop(model);
                        inner.scroll.sticky(true);
                    }
                    return;
                };
                inner.model.borrow_mut().end = Some(end);
                inner.render_window(&tui, |_| false);
                inner.dropped(&tui, height);
            }),
        );
    }

    /// The window's start once the rows more than [`MARGIN`] above the view drop, and the height they take with them;
    /// None when no row is that far, or while the rows must stay (see [`Self::visible`]).
    fn drop_above(&self, tui: &Tui) -> Option<(Start, f32)> {
        let visible = self.visible(tui)?;
        let model = self.model.borrow();
        let (start, keep) = (model.window_start(), grouping::rows_before(&model.weights, visible.start, MARGIN));
        if keep <= start {
            return None;
        }
        // Both rows were laid out in an earlier frame: only rows past the window's end are new. Either may be empty,
        // with no height, and still has its place.
        let top = |index: usize| {
            let content = self.scroll.content_view().rect().screen_y;
            Some(self.rows.borrow().get(&model.specs[index].key())?.wrapper.rect().screen_y - content)
        };
        let height = top(keep)? - top(start)?;
        Some((Start::Row(model.specs[keep].key()), height as f32))
    }

    /// The window's end once the rows more than [`MARGIN`] below the view drop, and the height they take with them;
    /// None when no row is that far, or while the rows must stay (see [`Self::visible`]).
    fn drop_below(&self, tui: &Tui) -> Option<(End, f32)> {
        let visible = self.visible(tui)?;
        let model = self.model.borrow();
        let (end, keep) = (model.window_end(), grouping::rows_after(&model.weights, visible.end, MARGIN));
        if keep >= end {
            return None;
        }
        let bottom = |index: usize| {
            let rect = self.rows.borrow().get(&model.specs[index].key())?.wrapper.rect();
            Some(rect.screen_y + f64::from(rect.height))
        };
        let height = bottom(end - 1)? - bottom(keep - 1)?;
        Some((End::After(model.specs[keep - 1].key(), keep), height as f32))
    }

    /// Notes rows of `height` dropped before the next layout (see `Model::dropped`).
    fn dropped(&self, tui: &Tui, height: f32) {
        let frame = tui.app.frame_number();
        let mut model = self.model.borrow_mut();
        let before = model.dropped.filter(|(at, _)| *at == frame).map_or(0.0, |(_, before)| before);
        model.dropped = Some((frame, before + height));
        // A pin set earlier in this frame measured the content with them.
        if let Some(pin) = model.pin.as_mut().filter(|pin| pin.frame == frame) {
            pin.height -= height;
        }
    }

    /// Notes rows of `height` dropped above the kept rows before the next layout (see `Model::dropped_above`).
    fn dropped_above(&self, tui: &Tui, height: f32) {
        let frame = tui.app.frame_number();
        let mut model = self.model.borrow_mut();
        let before = model.dropped_above.filter(|(at, _)| *at == frame).map_or(0.0, |(_, before)| before);
        model.dropped_above = Some((frame, before + height));
    }

    /// The mounted rows on screen, as a range of the rows, while rows may drop. They may not before the rows are laid
    /// out, while a resize or rows mounted above hold the view, or while the reader selects text: the selection holds
    /// its rows until it clears, which any key does.
    fn visible(&self, tui: &Tui) -> Option<Range<usize>> {
        if self.mount_pinned() || self.resizing() || tui.app.is_selecting() || tui.app.selected_text().is_some() {
            return None;
        }
        let (_, top) = self.scroll.scroll_position();
        let bottom = top + f64::from(self.scroll.rect().height);
        let model = self.model.borrow();
        let start = model.window_start();
        let rows = self.rows.borrow();
        let mut origin = None;
        let mut visible: Option<Range<usize>> = None;
        for (offset, key) in model.mounted.iter().enumerate() {
            let Some(rect) = rows.get(key).map(|row| row.wrapper.rect()).filter(|rect| rect.height > 0.0) else {
                continue;
            };
            // Geometry belongs to the same frame throughout this read-only visit.
            let y = rect.screen_y - *origin.get_or_insert_with(|| self.scroll.content_view().rect().screen_y);
            let height = f64::from(rect.height);
            if y + height > top && y < bottom {
                let index = start + offset;
                visible = Some(visible.map_or(index, |visible| visible.start)..index + 1);
            }
        }
        visible
    }

    /// Loads an older page, which mounts at once unless it is a `prefetch` the window reaches later. Past
    /// [`opencode_store::MAX_MESSAGES`], the newest pages a page below the mounted rows drop.
    fn load_older(&self, tui: &Tui, prefetch: bool) -> bool {
        let Some(session) = self.model.borrow().session.clone() else { return false };
        if !tui.data.read(|state| state.has_more_messages(&session)) {
            return false;
        }
        let keep = self.keep(tui);
        let mut model = self.model.borrow_mut();
        if !prefetch {
            // A page already loading mounts when it lands, also one an earlier window asked for.
            model.start = Start::Top;
            model.older_move = model.moves;
            self.hint.visible(true);
        }
        if std::mem::replace(&mut model.loading_older, true) {
            return false;
        }
        model.older_move = model.moves;
        drop(model);
        tui.app.spawn(
            tui.data.message_load_more(&session, LoadMore { keep, ..LoadMore::default() }),
            bind!(self.this, |inner, _, result| {
                let mut model = inner.model.borrow_mut();
                model.loading_older = false;
                // `Home` or `End` moved the window meanwhile, and owns the hint and the rows now.
                if model.moves != model.older_move {
                    return;
                }
                drop(model);
                inner.hint.visible(false);
                let Some(tui) = inner.tui.upgrade() else { return };
                match result {
                    Ok(_) => {
                        inner.complete_group_boundary(&tui);
                        inner.drop_below_later(&tui);
                    }
                    Err(error) => tui.toasts.error(error.tui_message()),
                }
            }),
        );
        true
    }

    /// Loads the next newer page while the loaded messages stop short of the tail, or waits for the one loading, then
    /// runs `done` with whether it published (`End`, a cancel or another window read ends it). Returns whether a page
    /// loads. Past [`opencode_store::MAX_MESSAGES`], the oldest pages a page above the mounted rows drop.
    fn load_newer(&self, tui: &Tui, done: Option<impl FnOnce(&Tui, bool) + 'static>) -> bool {
        let Some(session) = self.model.borrow().session.clone() else { return false };
        if !tui.data.read(|state| state.has_newer_messages(&session)) {
            return false;
        }
        if let Some((_, waiters)) = &mut self.model.borrow_mut().loading_newer {
            // Scroll prefetches have no continuation; do not retain one for every input tick.
            if let Some(done) = done {
                waiters.push(Box::new(done));
            }
            return true;
        }
        let keep = self.keep(tui);
        let mut model = self.model.borrow_mut();
        model.newer_reads += 1;
        let read = model.newer_reads;
        let waiters = done.into_iter().map(|done| Box::new(done) as Waiter).collect();
        model.loading_newer = Some((read, waiters));
        // The page mounts as the reader moves on, not all at once; rows that drop above the window move the index of
        // its end, so the end holds by its row.
        let end = model.window_end();
        if let Some(last) = end.checked_sub(1).and_then(|last| model.specs.get(last)) {
            model.end = Some(End::After(last.key(), end));
        }
        drop(model);
        tui.app.spawn(
            tui.data.message_window(&session, Window::Newer, keep),
            bind!(self.this, |inner, _, result| {
                let loading = inner.model.borrow_mut().loading_newer.take_if(|(at, _)| *at == read);
                let (Some((_, waiters)), Some(tui)) = (loading, inner.tui.upgrade()) else { return };
                if let Err(error) = &result {
                    tui.toasts.error(error.tui_message());
                }
                let published = result.is_ok_and(|published| published);
                waiters.into_iter().for_each(|waiter| waiter(&tui, published));
            }),
        );
        true
    }

    /// The oldest and newest message of the mounted rows: a page that loads drops pages only past these.
    fn keep(&self, tui: &Tui) -> Option<Keep> {
        let model = self.model.borrow();
        let session = model.session.as_ref()?;
        tui.data.read(|state| {
            let transcript = state.transcript(session)?;
            let mut span: Option<(usize, usize)> = None;
            for spec in &model.specs[model.window_start()..model.window_end()] {
                spec.messages(&mut |key| {
                    if let Some(at) = transcript.position(key) {
                        span = Some(span.map_or((at, at), |(first, last)| (first.min(at), last.max(at))));
                    }
                });
            }
            let (first, last) = span?;
            let id = |at: usize| transcript.items()[at].id().to_owned();
            Some(Keep { oldest: id(first), newest: id(last) })
        })
    }
}

/// Keep the already-mounted middle in place on a large prepend or append. Uniqueness
/// makes the new rows outside that middle disjoint from every existing widget.
fn order_mounted(window: &[Spec], mounted: &mut Vec<RowKey>, unique: bool, mut insert: impl FnMut(usize, RowKey)) {
    let kept = mounted.len();
    let added = window.len().saturating_sub(kept);
    if unique && kept >= TAIL_ROWS && added >= 8 {
        let first = mounted[0];
        if let Some(before) = window[..=added].iter().position(|spec| spec.key() == first)
            && window[before..before + kept].iter().map(Spec::key).eq(mounted.iter().copied())
        {
            let after = before + kept;
            mounted.resize(window.len(), first);
            if before != 0 {
                mounted.copy_within(..kept, before);
            }
            for index in (0..before).chain(after..window.len()) {
                let key = window[index].key();
                insert(index, key);
                mounted[index] = key;
            }
            return;
        }
    }
    for (index, key) in window.iter().map(Spec::key).enumerate() {
        if mounted.get(index) == Some(&key) {
            continue;
        }
        if let Some(position) = mounted.iter().position(|other| *other == key) {
            mounted.remove(position);
        }
        insert(index, key);
        mounted.insert(index, key);
    }
}

#[cfg(test)]
mod mounted_order_tests {
    use super::*;

    #[test]
    fn mounting_around_a_retained_middle_does_not_reinsert_it() {
        let specs: Vec<_> = (0..150).map(|i| Spec::Message(MessageKey(i))).collect();
        let mut mounted: Vec<_> = specs[60..130].iter().map(Spec::key).collect();
        let mut operations = Vec::new();
        order_mounted(&specs, &mut mounted, true, |at, key| operations.push((at, key)));
        assert!(mounted.iter().copied().eq(specs.iter().map(Spec::key)));
        assert!(operations.into_iter().eq((0..60).chain(130..150).map(|at| (at, specs[at].key()))));
    }
}

/// Match a changed message against the off-window rows Find has mounted.
fn pinned_messages_changed(
    mut changed: impl Iterator<Item = MessageKey>,
    pinned: impl ExactSizeIterator<Item = Option<MessageKey>>,
) -> bool {
    let Some(first) = changed.next() else { return false };
    let Some(second) = changed.next() else { return pinned.flatten().any(|key| key == first) };
    if pinned.len() <= 4 {
        // When only a few rows are pinned, a large batch need not allocate an
        // index of all its changes just to test these few keys.
        let mut keys = [first; 4];
        let mut count = 0;
        for key in pinned.flatten() {
            if key == first || key == second {
                return true;
            }
            keys[count] = key;
            count += 1;
        }
        return count != 0 && changed.any(|key| keys[..count].contains(&key));
    }
    let Some(third) = changed.next() else {
        return pinned.flatten().any(|key| key == first || key == second);
    };
    let changed: HashSet<_> = [first, second, third].into_iter().chain(changed).collect();
    pinned.flatten().any(|key| changed.contains(&key))
}

#[cfg(test)]
mod pinned_delta_tests {
    use super::*;

    #[test]
    fn pinned_updates_keep_the_same_intersection_on_both_sides_of_the_bounds() {
        let keys = [MessageKey(24), MessageKey(6), MessageKey(13), MessageKey(42)];
        for count in 0..=keys.len() {
            for pins in [
                vec![None],
                vec![Some(keys[2]), None, Some(keys[2]), Some(keys[3])],
                vec![None, Some(keys[1]), Some(keys[1]), None, Some(keys[2])],
                vec![Some(MessageKey(100)); 24],
            ] {
                let expected = pins.iter().flatten().any(|key| keys[..count].contains(key));
                assert_eq!(pinned_messages_changed(keys[..count].iter().copied(), pins.into_iter()), expected);
            }
        }
    }
}

fn window_index<K: Copy + PartialEq>(cache: &Cell<Option<(K, usize)>>, key: K, find: impl FnOnce() -> usize) -> usize {
    if let Some((last, index)) = cache.get()
        && last == key
    {
        return index;
    }
    let index = find();
    cache.set(Some((key, index)));
    index
}

/// The first mounted row: the tail, or earlier while the reader is away from the bottom.
fn window_start(start: &Start, specs: &[Spec], weights: &[usize]) -> usize {
    let tail = grouping::rows_before(weights, specs.len(), TAIL_ROWS);
    match start {
        Start::Tail => tail,
        Start::Top => 0,
        Start::Row(key) => specs.iter().position(|spec| spec.key() == *key).map_or(tail, |index| index.min(tail)),
    }
}

/// The row after the last mounted one (`visibleEnd`): never before the window's start.
fn window_end(end: Option<usize>, start: usize, rows: usize) -> usize {
    end.map_or(rows, |end| end.min(rows)).max(start)
}

/// Shortcuts rows show, read before the store is locked.
#[derive(Default)]
pub struct Keys {
    pub background: Option<String>,
    pub redo: Option<String>,
    pub model_list: Option<String>,
}

impl Keys {
    /// The keymap's conditions read the store, so this must run before it is locked.
    fn read(tui: &Tui) -> Self {
        Self {
            background: tui.keymap.shortcut("session.background"),
            redo: tui.keymap.shortcut("session.redo"),
            model_list: tui.keymap.shortcut("model.list"),
        }
    }
}

struct Visible<'a> {
    session: &'a SessionID,
    info: Option<&'a SessionInfo>,
    /// The suffix from the exact revert boundary, if it is loaded. An ID fallback does not locate that boundary.
    reverted: Option<&'a [SessionMessageInfo]>,
    /// Visible messages before the revert boundary.
    lookup: Messages<'a>,
}

impl<'a> Visible<'a> {
    fn of(state: &'a State, session: &'a SessionID) -> Self {
        let transcript = state.transcript(session);
        let all = transcript.map(opencode_store::Transcript::items).unwrap_or_default();
        let info = state.session(session);
        let boundary = info.and_then(|info| info.revert.as_ref()).map(|revert| revert.message_id.as_str());
        let (messages, reverted) =
            revert_window(all, boundary, |id| transcript.and_then(|transcript| transcript.first_id_position(id)));
        let lookup = Messages { transcript, visible: messages };
        Self { session, info, reverted, lookup }
    }
}

fn revert_window<'a>(
    all: &'a [SessionMessageInfo],
    boundary: Option<&str>,
    locate: impl FnOnce(&str) -> Option<usize>,
) -> (&'a [SessionMessageInfo], Option<&'a [SessionMessageInfo]>) {
    let Some(boundary) = boundary else { return (all, None) };
    // IDs don't follow transcript order; only an unloaded boundary falls back to comparing them.
    if let Some(position) = locate(boundary) {
        let (visible, reverted) = all.split_at(position);
        return (visible, Some(reverted));
    }
    let end = all.iter().position(|message| message.id() >= boundary).unwrap_or(all.len());
    (&all[..end], None)
}

/// The visible messages, found by key.
#[derive(Clone, Copy)]
pub struct Messages<'a> {
    /// `None` for messages outside the store, whose keys are their positions.
    transcript: Option<&'a opencode_store::Transcript>,
    pub visible: &'a [SessionMessageInfo],
}

impl<'a> Messages<'a> {
    /// Messages outside the store, keyed by their positions.
    pub fn of(visible: &'a [SessionMessageInfo]) -> Self {
        Self { transcript: None, visible }
    }

    pub fn key_at(&self, position: usize) -> MessageKey {
        self.transcript.map_or(MessageKey(position as u32), |transcript| transcript.keys()[position])
    }

    /// Where the message of `key` is, while it is visible.
    pub fn position(&self, key: MessageKey) -> Option<usize> {
        let position = match self.transcript {
            Some(transcript) => transcript.position(key)?,
            None => key.0 as usize,
        };
        (position < self.visible.len()).then_some(position)
    }

    pub fn get(&self, key: MessageKey) -> Option<&'a SessionMessageInfo> {
        self.position(key).map(|position| &self.visible[position])
    }

    pub fn assistant(&self, key: MessageKey) -> Option<&'a SessionMessageAssistant> {
        match self.get(key)? {
            SessionMessageInfo::Assistant(assistant) => Some(assistant),
            _ => None,
        }
    }

    /// The key of visible message `id`.
    pub fn key(&self, id: &str) -> Option<MessageKey> {
        let key = match self.transcript {
            Some(transcript) => transcript.key(id)?,
            None => MessageKey(self.visible.iter().position(|message| message.id() == id)? as u32),
        };
        self.position(key).map(|_| key)
    }
}

/// What `reduce` and `grouping::project` read from a message, hashed: while it stays the same, a change to
/// the message changes no row's shape, only the content of its rows. `debug.turn_tokens` is left out, so its
/// usage rows always take a full render.
fn shape(message: &SessionMessageInfo) -> u64 {
    let mut hasher = DefaultHasher::new();
    std::mem::discriminant(message).hash(&mut hasher);
    message.id().hash(&mut hasher);
    fn error(error: &SessionStructuredError) -> (&str, &str) {
        (&error.r#type, &error.message)
    }
    match message {
        SessionMessageInfo::Assistant(assistant) => {
            let terminal = terminal(assistant);
            let check_tools = terminal && assistant.retry.is_none() && assistant.error.is_none();
            let mut unfinished = false;
            let (mut texts, mut reasonings) = (0usize, 0usize);
            for item in &assistant.content {
                match item {
                    SessionMessageAssistantContentItem::Text(text) => {
                        texts += 1;
                        if !blank(&text.text) {
                            (0u8, texts).hash(&mut hasher);
                        }
                    }
                    SessionMessageAssistantContentItem::Reasoning(reasoning) => {
                        reasonings += 1;
                        if !blank(&reasoning.text) {
                            let done = reasoning.time.as_ref().is_some_and(|time| time.completed.is_some());
                            (1u8, reasonings, done).hash(&mut hasher);
                        }
                    }
                    SessionMessageAssistantContentItem::Tool(tool) => {
                        (2u8, &tool.id, &tool.name, grouping::parent(tool)).hash(&mut hasher);
                        unfinished = unfinished || (check_tools && unfinished_tool(&tool.state));
                    }
                    SessionMessageAssistantContentItem::Unknown(_) => {}
                }
            }
            (
                terminal,
                settled_with(assistant, terminal, || unfinished),
                assistant.retry.is_some(),
                assistant.error.as_ref().map(error),
            )
                .hash(&mut hasher);
        }
        SessionMessageInfo::Idle(idle) => {
            (idle.error.as_ref().map(error), idle.outcome == SessionInfoOutcome::Interrupted).hash(&mut hasher);
        }
        SessionMessageInfo::Synthetic(synthetic) => {
            synthetic.description.as_deref().is_none_or(blank).hash(&mut hasher);
            let paths = grouping::instruction_path_refs(Some(message));
            // Keep the slice hash without allocating owned path strings.
            paths.clone().count().hash(&mut hasher);
            for path in paths {
                path.hash(&mut hasher);
            }
        }
        SessionMessageInfo::Compaction(compaction) => {
            std::mem::discriminant(compaction).hash(&mut hasher);
            if let SessionMessageCompaction::Failed(failed) = compaction {
                error(&failed.error).hash(&mut hasher);
            }
        }
        _ => {}
    }
    hasher.finish()
}

/// Only a row's presence is needed. A nonblank part needs no scan of trailing whitespace.
fn blank(text: &str) -> bool {
    text.trim_start().is_empty()
}

fn terminal(assistant: &SessionMessageAssistant) -> bool {
    assistant.finish.as_ref().is_some_and(|finish| {
        !matches!(finish, SessionMessageAssistantFinish::ToolCalls | SessionMessageAssistantFinish::Unknown2)
    }) || assistant.error.is_some()
}

/// A saved fragment can already say `stop` while a tool is awaiting approval
/// and the session's running status has not arrived yet.
pub(super) fn settled(assistant: &SessionMessageAssistant) -> bool {
    settled_with(assistant, terminal(assistant), || {
        assistant.content.iter().any(|part| {
            let SessionMessageAssistantContentItem::Tool(tool) = part else { return false };
            unfinished_tool(&tool.state)
        })
    })
}

fn unfinished_tool(state: &SessionMessageAssistantToolState) -> bool {
    matches!(state, SessionMessageAssistantToolState::Streaming(_) | SessionMessageAssistantToolState::Running(_))
}

fn settled_with(assistant: &SessionMessageAssistant, terminal: bool, unfinished: impl FnOnce() -> bool) -> bool {
    terminal && assistant.retry.is_none() && (assistant.error.is_some() || !unfinished())
}

/// What rows read while they render.
#[derive(Clone)]
pub struct Context<'a> {
    /// Rows render under `tui.data.read`; a nested read reuses its guard, and a store write from a row panics.
    pub tui: &'a Tui,
    /// The store, locked while rows render.
    pub state: &'a State,
    pub keys: &'a Keys,
    pub session: &'a SessionID,
    pub app: &'a App,
    pub theme: &'a Theme,
    pub syntax: &'a Arc<SyntaxTheme>,
    /// Syntax theme for reasoning text, with all tokens muted.
    pub thinking_syntax: &'a Arc<SyntaxTheme>,
    /// The categorical colors agents take by position.
    pub renderers: &'a CodeBlockRenderers,
    pub claims: &'a ToolClaims,
    pub events: Events,
    pub conceal: bool,
    /// `session.thinking` is `hide`.
    pub hide_thinking: bool,
    pub groups: &'a Rc<grouping::Settings>,
    pub toggles: &'a Toggles,
    pub tps: bool,
    /// `debug.turn_tokens` is `verbose`.
    pub verbose_tokens: bool,
    /// Whether the transcript shows images, and with rich media the files tools return (`useTranscriptMedia`).
    pub image_preview: bool,
    /// The `rich_media` flag: images and videos show as media tiles.
    pub rich_media: bool,
    pub directory: Option<&'a str>,
    pub mode: ThemeMode,
    pub width: u16,
    /// The session pane's width less its padding (`contentWidth`).
    pub content: u16,
    pub session_agent: Option<&'a str>,
    /// The location's agents, hidden ones included.
    pub agents: &'a [AgentInfo],
    pub models: &'a [ModelInfo],
    /// The visible messages, oldest first.
    pub lookup: Messages<'a>,
    pub legacy: bool,
    /// Active Find state when Find is open with a query; `None` while closed.
    pub find: Option<&'a FindSnapshot>,
    /// Only the fine text-append sibling refresh in an already synced view.
    pub(crate) text_append_message: Option<MessageKey>,
}

impl Context<'_> {
    pub(crate) fn indented(&self, cells: u16) -> Self {
        Self { content: self.content.saturating_sub(cells), width: self.width.saturating_sub(cells), ..self.clone() }
    }

    pub fn content_width(&self) -> usize {
        usize::from(self.content)
    }

    pub fn message(&self, key: MessageKey) -> Option<&SessionMessageInfo> {
        self.lookup.get(key)
    }

    pub fn assistant(&self, key: MessageKey) -> Option<&SessionMessageAssistant> {
        self.lookup.assistant(key)
    }

    /// `local.agent.color`: the agent's own color, else the categorical color at its position among
    /// the visible agents; an agent the location does not list takes the first.
    pub fn agent_color(&self, agent: &str) -> Color {
        let mut visible = self.agents.iter().filter(|item| !item.hidden).enumerate();
        let palette = self.theme.agent_palette();
        let Some((index, item)) = visible.find(|(_, item)| item.id.as_str() == agent) else { return palette[0] };
        let own = item.color.as_ref().and_then(|color| Color::parse(color.as_str()));
        own.unwrap_or(palette[index % palette.len()])
    }

    pub fn model_name(&self, model: &ModelRef) -> Cow<'_, str> {
        let item =
            self.tui.local.cached_model_for_catalog(self.models, model.provider_id.as_str(), &model.id).unwrap_or_else(
                || self.models.iter().find(|item| item.provider_id == model.provider_id && item.id == model.id),
            );
        match item {
            Some(item) => Cow::Borrowed(&item.name),
            None => Cow::Owned(format!("{}/{}", model.provider_id.as_str(), model.id)),
        }
    }
}

/// A part of an assistant message: a text or a reasoning by its ordinal among its kind, a tool by its place in the
/// content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Text(usize),
    Reasoning(usize),
    Tool(usize),
}

impl Part {
    pub fn resolve<'a>(&self, message: &'a SessionMessageAssistant) -> Option<&'a SessionMessageAssistantContentItem> {
        self.resolve_indexed(message).map(|(_, item)| item)
    }

    fn resolve_indexed<'a>(
        &self,
        message: &'a SessionMessageAssistant,
    ) -> Option<(usize, &'a SessionMessageAssistantContentItem)> {
        let (want_text, ordinal) = match self {
            Self::Tool(index) => {
                return message
                    .content
                    .get(*index)
                    .filter(|item| matches!(item, SessionMessageAssistantContentItem::Tool(_)))
                    .map(|item| (*index, item));
            }
            Self::Text(ordinal) => (true, *ordinal),
            Self::Reasoning(ordinal) => (false, *ordinal),
        };
        message
            .content
            .iter()
            .enumerate()
            .filter(|(_, item)| match item {
                SessionMessageAssistantContentItem::Text(_) => want_text,
                SessionMessageAssistantContentItem::Reasoning(_) => !want_text,
                _ => false,
            })
            .nth(ordinal)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Spec {
    Message(MessageKey),
    Part {
        message: MessageKey,
        part: Part,
    },
    Footer(MessageKey),
    TurnUsage {
        messages: Vec<MessageKey>,
        previous: Option<footer::CacheUsage>,
    },
    Group(grouping::Group),
    /// A compaction waiting in the inbox, by inbox ID.
    CompactionQueued(String),
}

/// Which row a widget shows: the same key keeps the widget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Message(MessageKey),
    Part(MessageKey, Part),
    Footer(MessageKey),
    TurnUsage(MessageKey),
    Group(grouping::GroupId),
    /// A queued compaction, by a hash of its inbox ID.
    CompactionQueued(u64),
}

impl RowKey {
    fn find(transcript: &opencode_store::Transcript, key: &FindPartKey) -> Option<Self> {
        let message = transcript.key(&key.message_id)?;
        Some(match key.part {
            FindPartId::Message => Self::Message(message),
            FindPartId::Text(ordinal) => Self::Part(message, Part::Text(ordinal)),
        })
    }

    /// The message the row shows, or starts with.
    fn message(self) -> Option<MessageKey> {
        match self {
            Self::Message(key) | Self::Part(key, _) | Self::Footer(key) | Self::TurnUsage(key) => Some(key),
            Self::Group(id) => Some(id.message),
            Self::CompactionQueued(_) => None,
        }
    }

    /// The same row of the message `key`.
    fn with(self, key: MessageKey) -> Self {
        match self {
            Self::Message(_) => Self::Message(key),
            Self::Part(_, part) => Self::Part(key, part),
            Self::Footer(_) => Self::Footer(key),
            Self::TurnUsage(_) => Self::TurnUsage(key),
            Self::Group(id) => Self::Group(grouping::GroupId { message: key, ..id }),
            Self::CompactionQueued(_) => self,
        }
    }
}

impl Spec {
    fn key(&self) -> RowKey {
        match self {
            Self::Message(key) => RowKey::Message(*key),
            Self::Part { message, part } => RowKey::Part(*message, *part),
            Self::Footer(key) => RowKey::Footer(*key),
            Self::TurnUsage { messages, .. } => RowKey::TurnUsage(messages.first().copied().unwrap_or(NO_MESSAGE)),
            Self::Group(group) => RowKey::Group(group.id(0).unwrap_or(grouping::GroupId {
                message: NO_MESSAGE,
                part: None,
                kind: group.kind,
                level: 0,
            })),
            Self::CompactionQueued(id) => {
                let mut hasher = DefaultHasher::new();
                id.hash(&mut hasher);
                RowKey::CompactionQueued(hasher.finish())
            }
        }
    }

    /// The messages whose change re-renders the row: a turn's usage follows its last step, and a
    /// group every row in it.
    fn messages(&self, each: &mut dyn FnMut(MessageKey)) {
        self.any_message(&mut |key| {
            each(key);
            false
        });
    }

    /// Tests a row’s messages in order, stopping at the first match.
    fn any_message(&self, matches: &mut dyn FnMut(MessageKey) -> bool) -> bool {
        fn visit_group(group: &grouping::Group, matches: &mut dyn FnMut(MessageKey) -> bool) -> bool {
            group.children.iter().any(|node| match node {
                grouping::Node::Entry(spec) => spec.any_message(matches),
                grouping::Node::Group(group) => visit_group(group, matches),
            })
        }
        match self {
            Self::Message(key) | Self::Footer(key) | Self::Part { message: key, .. } => matches(*key),
            Self::TurnUsage { messages, .. } => messages.last().is_some_and(|key| matches(*key)),
            Self::Group(group) => visit_group(group, matches),
            // No message: it changes with every row.
            Self::CompactionQueued(_) => matches(NO_MESSAGE),
        }
    }
}

/// The key of no message, for a row that has none.
pub const NO_MESSAGE: MessageKey = MessageKey(u32::MAX);

/// Rows for a complete, settled transcript without grouping or pending inputs.
pub fn reduce(messages: Messages<'_>, turn_tokens: bool) -> Vec<Spec> {
    reduce_window(messages, turn_tokens, true, &HashSet::new())
}

#[derive(Default)]
struct TurnRows<'a> {
    tail: Option<(&'a SessionMessageAssistant, MessageKey)>,
    last_used: Option<&'a SessionMessageAssistant>,
    usage: Vec<MessageKey>,
    previous: Option<footer::CacheUsage>,
}

impl<'a> TurnRows<'a> {
    fn step(&mut self, assistant: &'a SessionMessageAssistant, key: MessageKey, turn_tokens: bool) {
        self.tail = Some((assistant, key));
        if turn_tokens && footer::total(assistant) > 0.0 {
            self.last_used = Some(assistant);
            self.usage.push(key);
        }
    }

    fn finished(&self) -> bool {
        self.tail.is_some_and(|(assistant, _)| settled(assistant))
    }

    fn flush(&mut self, rows: &mut Vec<Spec>) {
        let Some((_, key)) = self.tail.take() else { return };
        rows.push(Spec::Footer(key));
        if let Some(last) = self.last_used.take() {
            rows.push(Spec::TurnUsage { messages: std::mem::take(&mut self.usage), previous: self.previous.clone() });
            self.previous = Some(footer::CacheUsage::of(last));
        }
    }
}

/// Proteus history can mark every saved fragment (including a tool) as `stop`.
/// Render its content immediately, but defer the metadata until the turn ends.
fn reduce_window(
    messages: Messages<'_>,
    turn_tokens: bool,
    complete_tail: bool,
    queued: &HashSet<MessageKey>,
) -> Vec<Spec> {
    project_window(messages, turn_tokens, complete_tail, queued).0
}

fn project_window(
    messages: Messages<'_>,
    turn_tokens: bool,
    complete_tail: bool,
    queued: &HashSet<MessageKey>,
) -> (Vec<Spec>, bool) {
    let mut legacy = true;
    let mut rows = Vec::new();
    let mut running = Vec::new();
    let mut turn = TurnRows::default();
    // An execution failure that repeats the error of the turn's last step or compaction is
    // already on screen.
    let mut shown_error: Option<(&str, &str)> = None;
    for (position, message) in messages.visible.iter().enumerate() {
        legacy = legacy && !matches!(message, SessionMessageInfo::Idle(_));
        let key = messages.key_at(position);
        if queued.contains(&key) {
            continue;
        }
        let assistant = match message {
            SessionMessageInfo::Assistant(assistant) => assistant,
            SessionMessageInfo::Idle(idle) => {
                if let Some(error) = &idle.error
                    && shown_error != Some((error.r#type.as_str(), error.message.as_str()))
                {
                    rows.push(Spec::Message(key));
                }
                shown_error = None;
                if turn.tail.is_none() && idle.outcome == SessionInfoOutcome::Interrupted {
                    rows.push(Spec::Footer(key));
                }
                turn.flush(&mut rows);
                continue;
            }
            SessionMessageInfo::Synthetic(synthetic) if synthetic.description.as_deref().is_none_or(blank) => {
                continue;
            }
            SessionMessageInfo::Compaction(compaction) => {
                match compaction {
                    SessionMessageCompaction::Failed(failed) => {
                        shown_error = Some((failed.error.r#type.as_str(), failed.error.message.as_str()))
                    }
                    SessionMessageCompaction::Completed(_) => {
                        shown_error = None;
                        turn.previous = None;
                    }
                    SessionMessageCompaction::Running(_) => {
                        running.push(key);
                        continue;
                    }
                    _ => {}
                }
                rows.push(Spec::Message(key));
                continue;
            }
            SessionMessageInfo::Unknown(_) => continue,
            _ => {
                // Legacy transcripts lack idle markers. An input after a terminal
                // answer closes it, whereas steering an unfinished step does not.
                if matches!(message, SessionMessageInfo::User(_) | SessionMessageInfo::Synthetic(_)) && turn.finished()
                {
                    turn.flush(&mut rows);
                    shown_error = None;
                }
                rows.push(Spec::Message(key));
                continue;
            }
        };
        turn.step(assistant, key, turn_tokens);
        shown_error = assistant.error.as_ref().map(|error| (error.r#type.as_str(), error.message.as_str()));
        let (mut texts, mut reasonings) = (0, 0);
        for (index, item) in assistant.content.iter().enumerate() {
            let part = match item {
                SessionMessageAssistantContentItem::Text(text) => {
                    texts += 1;
                    if blank(&text.text) {
                        continue;
                    }
                    Part::Text(texts - 1)
                }
                SessionMessageAssistantContentItem::Reasoning(reasoning) => {
                    reasonings += 1;
                    if blank(&reasoning.text) {
                        continue;
                    }
                    Part::Reasoning(reasonings - 1)
                }
                SessionMessageAssistantContentItem::Tool(_) => Part::Tool(index),
                SessionMessageAssistantContentItem::Unknown(_) => continue,
            };
            rows.push(Spec::Part { message: key, part });
        }
        // Keep failures and retry controls next to their step, including steps
        // that will be followed by a successful response.
        if assistant.retry.is_some()
            || assistant.error.as_ref().is_some_and(|error| error.message != "Step interrupted")
        {
            rows.push(Spec::Message(key));
        }
    }
    // Wait for other messages, but keep the running rows before the final turn footer.
    rows.extend(running.into_iter().map(Spec::Message));
    // An older detached page can end in the middle of a turn. The store
    // reprojects it once we load the following page.
    if complete_tail && turn.finished() {
        turn.flush(&mut rows);
    }
    (rows, legacy)
}

/// A row's wrapper (`SessionRowView`: one blank line above) and its content. Groups mount their
/// children as rows too, without the blank line.
pub(crate) struct Row {
    pub(crate) wrapper: View,
    body: Body,
}

enum Body {
    Group(grouping::GroupView),
    User(user::User),
    Text(assistant::TextPart),
    Reasoning(reasoning::Reasoning),
    Tool(tools::dispatch::Tool),
    StepError(errors::StepError),
    Footer(footer::Footer),
    Usage(footer::TurnUsage),
    Notice(skill::Notice),
    Shell(shell::Shell),
    Compaction(compaction::Compaction),
    Queued(compaction::Queued),
    Error(errors::ExecutionError),
}

impl Row {
    pub(crate) fn new(cx: &Context<'_>, spec: &Spec) -> Self {
        let wrapper = View::new(cx.app).column().shrink(0.0).margin_edge(Edge::Top, 1);
        let body = Body::new(cx, spec);
        wrapper.add(body.root());
        Self { wrapper, body }
    }

    fn restyle(&self, cx: &Context<'_>, spec: &Spec) {
        self.restyle_body(cx);
        self.update(cx, spec);
    }

    /// [`Self::restyle`] without the update that paints what the body left to it; a group updates its rows itself.
    pub(crate) fn restyle_body(&self, cx: &Context<'_>) {
        match &self.body {
            Body::Group(view) => view.restyle(cx),
            Body::User(view) => view.restyle(cx),
            Body::Text(view) => view.restyle(cx),
            Body::Reasoning(view) => view.restyle(cx),
            Body::Tool(view) => view.restyle(cx),
            Body::StepError(view) => view.restyle(cx),
            Body::Footer(view) => view.restyle(cx),
            Body::Usage(view) => view.restyle(),
            Body::Notice(view) => view.restyle(),
            Body::Shell(view) => view.restyle(),
            Body::Compaction(view) => view.restyle(cx),
            Body::Queued(view) => view.restyle(cx),
            Body::Error(view) => view.restyle(cx),
        }
    }

    pub(crate) fn update(&self, cx: &Context<'_>, spec: &Spec) {
        #[cfg(test)]
        USAGE_LAYOUT_PROBE.with(|probe| {
            let (plans, rows) = probe.get();
            probe.set((plans, rows + 1));
        });
        match (&self.body, spec) {
            (Body::Group(view), Spec::Group(group)) => view.update(cx, group, group.completed),
            (Body::User(view), Spec::Message(id)) => {
                if let Some(SessionMessageInfo::User(message)) = cx.message(*id) {
                    view.update(cx, message);
                }
            }
            (Body::Notice(view), Spec::Message(id)) => {
                if let Some(message) = cx.message(*id) {
                    view.update(cx, message);
                }
            }
            (Body::Shell(view), Spec::Message(id)) => {
                if let Some(SessionMessageInfo::Shell(message)) = cx.message(*id) {
                    view.update(cx, message);
                }
            }
            (Body::Compaction(view), Spec::Message(id)) => {
                if let Some(info @ SessionMessageInfo::Compaction(message)) = cx.message(*id) {
                    view.update(cx, info.id(), message);
                }
            }
            (Body::Error(view), Spec::Message(id)) => {
                if let Some(message) = cx.message(*id) {
                    view.update(message);
                }
            }
            (Body::Text(view), Spec::Part { message, part }) => {
                if let Part::Text(ordinal) = *part
                    && let Some(assistant) = cx.assistant(*message)
                    && let Some(SessionMessageAssistantContentItem::Text(text)) = part.resolve(assistant)
                {
                    view.update(cx, assistant, ordinal, text);
                }
            }
            (Body::Reasoning(view), Spec::Part { message, part }) => {
                if let Some(assistant) = cx.assistant(*message)
                    && let Some((index, SessionMessageAssistantContentItem::Reasoning(reasoning))) =
                        part.resolve_indexed(assistant)
                {
                    view.update_at(cx, assistant, reasoning, index);
                }
            }
            (Body::Tool(view), Spec::Part { message, part }) => {
                if let Some(assistant) = cx.assistant(*message)
                    && let Some(SessionMessageAssistantContentItem::Tool(tool)) = part.resolve(assistant)
                {
                    let indent = cx.groups.depth(*message, *part) * if cx.content >= 40 { 2 } else { 1 };
                    self.wrapper.padding_edge(Edge::Left, indent);
                    view.update(&cx.indented(indent), assistant, tool);
                }
            }
            (Body::StepError(view), Spec::Message(id)) => {
                if let Some(assistant) = cx.assistant(*id) {
                    view.update(cx, assistant);
                }
            }
            (Body::Footer(view), Spec::Footer(id)) => match cx.message(*id) {
                Some(SessionMessageInfo::Assistant(assistant)) => view.update(cx, assistant),
                Some(SessionMessageInfo::Idle(_)) => view.interrupted(cx),
                _ => {}
            },
            (Body::Usage(view), Spec::TurnUsage { messages, previous }) => {
                view.update(cx, messages, previous.as_ref());
            }
            _ => {}
        }
    }

    pub(crate) fn update_find(&self, cx: &Context<'_>, spec: &Spec) {
        match (&self.body, spec) {
            (Body::User(view), Spec::Message(id)) => {
                if let Some(SessionMessageInfo::User(message)) = cx.message(*id) {
                    view.update_find(cx, message);
                }
            }
            (Body::Compaction(view), Spec::Message(id)) => {
                if let Some(info @ SessionMessageInfo::Compaction(message)) = cx.message(*id) {
                    view.update_find(cx, info.id(), message);
                }
            }
            (Body::Text(view), Spec::Part { message, part }) => {
                if let Part::Text(ordinal) = *part
                    && let Some(assistant) = cx.assistant(*message)
                    && let Some(SessionMessageAssistantContentItem::Text(text)) = part.resolve(assistant)
                {
                    view.update_find(cx, assistant, ordinal, text);
                }
            }
            _ => {}
        }
    }
}

impl Body {
    fn new(cx: &Context<'_>, spec: &Spec) -> Self {
        match spec {
            Spec::Message(id) => match cx.message(*id) {
                Some(SessionMessageInfo::User(_)) => Body::User(user::User::new(cx)),
                Some(SessionMessageInfo::Shell(_)) => Body::Shell(shell::Shell::new(cx, *id)),
                Some(SessionMessageInfo::Compaction(_)) => Body::Compaction(compaction::Compaction::new(cx)),
                Some(SessionMessageInfo::Idle(_)) => Body::Error(errors::ExecutionError::new(cx)),
                Some(SessionMessageInfo::Assistant(_)) => Body::StepError(errors::StepError::new(cx)),
                _ => Body::Notice(skill::Notice::new(cx)),
            },
            Spec::CompactionQueued(_) => Body::Queued(compaction::Queued::new(cx)),
            Spec::Part { part, .. } => match part {
                Part::Text(_) => Body::Text(assistant::TextPart::new(cx)),
                Part::Reasoning(_) => Body::Reasoning(reasoning::Reasoning::new(cx)),
                Part::Tool(_) => Body::Tool(tools::dispatch::Tool::new(cx)),
            },
            Spec::Footer(_) => Body::Footer(footer::Footer::new(cx)),
            Spec::TurnUsage { .. } => Body::Usage(footer::TurnUsage::new(cx)),
            Spec::Group(_) => Body::Group(grouping::GroupView::new(cx, 0)),
        }
    }

    fn root(&self) -> &View {
        match self {
            Body::Group(view) => view.root(),
            Body::User(view) => view.root(),
            Body::Text(view) => view.root(),
            Body::Reasoning(view) => view.root(),
            Body::Tool(view) => view.root(),
            Body::StepError(view) => view.root(),
            Body::Footer(view) => view.root(),
            Body::Usage(view) => view.root(),
            Body::Notice(view) => view.root(),
            Body::Shell(view) => view.root(),
            Body::Compaction(view) => view.root(),
            Body::Queued(view) => view.root(),
            Body::Error(view) => view.root(),
        }
    }
}

fn thinking_syntax(syntax: &SyntaxTheme, foreground: Color) -> SyntaxTheme {
    let mut thinking = SyntaxTheme::new();
    for name in syntax.names() {
        if let Some(style) = syntax.get(name) {
            thinking.set(name, style.fg(foreground));
        }
    }
    thinking
}

/// Whether a row of `messages` reads the shells the store lists: a shell's, or a shell tool's.
fn reads_shells(messages: &[SessionMessageInfo]) -> bool {
    messages.iter().any(|message| match message {
        SessionMessageInfo::Shell(_) => true,
        SessionMessageInfo::Assistant(assistant) => assistant.content.iter().any(|item| {
            matches!(item, SessionMessageAssistantContentItem::Tool(tool) if ToolKind::of(&tool.name) == ToolKind::Shell)
        }),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn blank_row_ignores_unicode_whitespace_without_ignoring_content() {
        for empty in ["", "\t\r\n\u{b}", "\u{85}\u{a0}\u{2003}\u{202f}\u{3000}"] {
            assert!(blank(empty));
        }
        for text in ["\0", "Hello\t\r\n", "\u{a0}日本語\u{202f}", "\u{feff}", "\u{200b}", "[REDACTED]"] {
            assert!(!blank(text));
        }
    }

    fn messages(value: serde_json::Value) -> Vec<SessionMessageInfo> {
        serde_json::from_value(value).unwrap()
    }

    fn assistant(id: &str, content: serde_json::Value, finish: Option<&str>) -> serde_json::Value {
        let mut message = json!({
            "id": id, "type": "assistant", "agent": "build",
            "model": { "providerID": "p", "id": "m" }, "time": { "created": 1 }, "content": content,
        });
        if let Some(finish) = finish {
            message["finish"] = json!(finish);
            message["tokens"] = json!({ "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } });
        }
        message
    }

    #[test]
    fn usage_events_keep_the_projection_but_refresh_the_mounted_rows() {
        use opencode_api::client::Client;
        use opencode_api::generated::V2Event;
        use opencode_api::memory::{Memory, Route as MemoryRoute};
        use opencode_local::cli_config::{Info, Resolved};
        use opentui::testing::TestApp;
        use std::sync::Arc;

        let session = SessionID("ses_usage".into());
        let tokens = json!({ "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } });
        let location = json!({ "directory": "/work", "project": { "id": "project", "directory": "/work", "canonical": "/work" } });
        let info = json!({
            "id": session, "projectID": "project", "cost": 0, "tokens": tokens,
            "time": { "created": 1, "updated": 1 }, "location": { "directory": "/work" },
        });
        let mut content: Vec<_> = (0..300).map(|i| json!({
            "type": "tool", "id": format!("call_usage_{i}"), "name": "read_file",
            "time": { "created": 1, "ran": 1, "completed": 2 }, "executed": true,
            "state": { "status": "completed", "input": { "path": "fixture.txt" },
                       "content": [{ "type": "text", "text": "fixture" }] }
        })).collect();
        content.push(json!({ "type": "text", "text": "visible usage tail" }));
        let mut history = vec![assistant("msg_usage_live", json!(content), None)];
        history.extend((0..59).map(|index| json!({
            "id": format!("msg_usage_{index}"), "type": "user", "text": "previous prompt",
            "time": { "created": 1 }
        })));
        let mut routes = vec![
            MemoryRoute::json("GET", "/api/location", 200, &location),
            MemoryRoute::json("GET", "/api/config", 200, &json!([])),
            MemoryRoute::json("GET", "/api/info", 200,
                &json!({ "version": "test", "pid": 0, "urls": [], "paths": { "tmp": "/tmp" },
                         "capabilities": { "persistentPty": false } })),
            MemoryRoute::json("GET", "/api/experimental/migration/v1", 200, &json!({ "status": "completed" })),
            MemoryRoute::json("GET", "/api/session/active", 200, &json!({ "data": {} })),
            MemoryRoute::json("GET", "/api/session", 200, &json!({"data": [], "cursor": {}})),
            MemoryRoute::json("GET", "/api/session/ses_usage", 200, &json!({"data": info})),
            MemoryRoute::json("GET", "/api/session/ses_usage/message", 200, &json!({"data": history, "cursor": {}})),
        ];
        for path in ["agent", "model", "provider", "integration", "form", "permission/request", "command", "skill", "reference"] {
            routes.push(MemoryRoute::json("GET", &format!("/api/{path}"), 200,
                &json!({"location": location, "data": []})));
        }
        for path in ["inbox", "permission", "form"] {
            routes.push(MemoryRoute::json("GET", &format!("/api/session/ses_usage/{path}"), 200, &json!({"data": []})));
        }
        let app = TestApp::new(100, 30);
        let tui = crate::app::mount(
            &app,
            crate::app::Deps {
                client: Client::with_transport("http://localhost:4096", Arc::new(Memory::new(routes))).unwrap(),
                directory: "/work".into(),
                config: Resolved::new(Info::default(), |_| None),
                roots: None,
                route: Route::Session { id: session.clone() },
                continue_: false,
                events: false,
                builtins: Vec::new(),
            },
        );
        assert!(app.wait_until(Duration::from_secs(5), || {
            tui.synced() && tui.data.read(|state| state.messages(&session).len() == 60)
                && app.render().text().contains("visible usage tail")
        }));
        let usage = |cost: u32| -> V2Event { serde_json::from_value(json!({
            "id": format!("evt_usage_{cost}"), "created": cost + 5, "type": "session.usage.updated",
            "location": { "directory": "/work" },
            "data": { "sessionID": session, "cost": cost, "tokens": tokens }
        })).unwrap() };
        let apply = |batch: Vec<V2Event>| {
            tui.hold_sync(true);
            tui.data.apply(batch);
            tui.hold_sync(false);
            assert!(tui.synced());
        };
        // A preceding unrelated read may have left the projection behind.
        // Warm the usage path once, then update again without another event
        // loop turn; the second handoff is exactly adjacent.
        apply(vec![usage(1)]);
        let before = USAGE_LAYOUT_PROBE.with(Cell::get);
        apply(vec![usage(2)]);
        let after = USAGE_LAYOUT_PROBE.with(Cell::get);
        assert_eq!(after.0, before.0, "usage must not rebuild grouping or shape projection");
        assert!(after.1 > before.1, "mounted rows still receive the full refresh");
        assert_eq!(tui.data.read(|state| state.session(&session).unwrap().cost), 2.0);

        // Another INFO write in the same batch must force the old path.
        let metadata: V2Event = serde_json::from_value(json!({
            "id": "evt_usage_metadata", "created": 8, "type": "session.metadata.updated",
            "durable": { "aggregateID": session, "seq": 100, "version": 1 },
            "location": { "directory": "/work" },
            "data": { "sessionID": session, "metadata": { "fixture": true } }
        })).unwrap();
        apply(vec![usage(3), metadata]);
        assert!(USAGE_LAYOUT_PROBE.with(Cell::get).0 > after.0);
        assert!(app.render().text().contains("visible usage tail"));
    }

    #[test]
    fn certified_append_only_advances_an_adjacent_projection() {
        let mut model = Model::default();
        model.promote_append_projection(Some(1));
        assert_eq!(model.projected_at, None); // unprojected or a session switch
        model.projected_at = Some(7);
        model.promote_append_projection(None);
        assert_eq!(model.projected_at, Some(7)); // no flushed revision
        model.promote_append_projection(Some(7));
        assert_eq!(model.projected_at, Some(7)); // already projected
        model.promote_append_projection(Some(9));
        assert_eq!(model.projected_at, Some(7)); // another revision may not be certified
        model.promote_append_projection(Some(8));
        assert_eq!(model.projected_at, Some(8));
        model.promote_append_projection(Some(9));
        assert_eq!(model.projected_at, Some(9)); // repeated single adjacent appends
        model.projected_at = Some(u64::MAX);
        model.promote_append_projection(Some(0));
        assert_eq!(model.projected_at, Some(u64::MAX));
    }

    #[test]
    fn fine_append_rejects_unprojected_session_with_colliding_message_keys() {
        let previous = messages(json!([assistant("msg_previous", json!([{ "type": "text", "text": "old" }]), None)]));
        let current = messages(json!([assistant("msg_current", json!([{ "type": "text", "text": "new" }]), None)]));
        let key = MessageKey(0);
        assert_eq!(Messages::of(&previous).key_at(0), Messages::of(&current).key_at(0));
        assert_ne!(shape(&previous[0]), shape(&current[0]));
        let mut model = Model {
            projected_at: Some(1),
            shapes: vec![(key, shape(&previous[0]))],
            ..Default::default()
        };
        assert!(model.certifies_append(Messages::of(&previous), key));
        // A route switch first invalidates the projection; it can leave the old shapes and keys here.
        model.projected_at = None;
        assert!(!model.certifies_append(Messages::of(&current), key));
        // Once projected, an ordinary text append can use its precise address again.
        model.shapes[0] = (key, shape(&current[0]));
        model.projected_at = Some(2);
        assert!(model.certifies_append(Messages::of(&current), key));
        assert!(!model.certifies_append(Messages::of(&current), MessageKey(1)));
    }

    #[test]
    fn a_slow_newer_page_keeps_only_real_scroll_continuations() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use opencode_api::client::Client;
        use opencode_api::transport::{BoxFuture, Request, Response, Transport};
        use opencode_local::cli_config::{Info, Resolved};
        use opentui::testing::TestApp;
        use tokio::sync::Semaphore;

        struct Server {
            newer: AtomicUsize,
            gate: Semaphore,
        }
        impl Transport for Server {
            fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
                Box::pin(async move {
                    let mut status = 404;
                    let mut body = json!({ "_tag": "NotFound", "message": "unused fixture route" });
                    if request.method == "GET" && request.url.path() == "/api/session/ses_pages/message" {
                        let page = request
                            .url
                            .query_pairs()
                            .find_map(|(key, value)| (key == "cursor").then(|| value.into_owned()));
                        let start = match page.as_deref() {
                            None => 0,
                            Some("next") => {
                                self.newer.fetch_add(1, Ordering::SeqCst);
                                self.gate.acquire().await.unwrap().forget();
                                opencode_store::PAGE_SIZE
                            }
                            _ => panic!("unexpected page: {page:?}"),
                        };
                        let rows: Vec<_> = (start..start + opencode_store::PAGE_SIZE)
                            .map(|i| {
                                json!({ "id": format!("msg_{i}"), "type": "user",
                                            "text": format!("Row {i}"), "time": { "created": i } })
                            })
                            .collect();
                        let next = if start == 0 { "next" } else { "later" };
                        body = json!({ "data": rows, "cursor": { "next": next } });
                        status = 200;
                    }
                    let bytes = serde_json::to_vec(&body).unwrap();
                    Ok(Response {
                        status,
                        headers: vec![("content-type".into(), "application/json".into())],
                        body: Box::pin(futures_util::stream::once(async move { Ok(bytes.into()) })),
                    })
                })
            }
        }

        let server = Arc::new(Server { newer: AtomicUsize::new(0), gate: Semaphore::new(0) });
        let app = TestApp::new(80, 25);
        let tui = crate::app::mount(
            &app,
            crate::app::Deps {
                client: Client::with_transport("http://localhost:4096", server.clone()).unwrap(),
                directory: "/work".into(),
                config: Resolved::new(Info::default(), |_| None),
                roots: None,
                route: Route::Home,
                continue_: false,
                events: false,
                builtins: Vec::new(),
            },
        );
        // The transcript under test is driven manually, not by a mounted session route.
        // Keep Home's tab retention from evicting its pages between store publications.
        tui.hold_sync(true);
        let session = SessionID("ses_pages".into());
        tui.data.remember(
            serde_json::from_value(json!({
                "id": session, "projectID": "project", "cost": 0,
                "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                "time": { "created": 1, "updated": 1 }, "location": { "directory": "/work" },
            }))
            .unwrap(),
        );
        let window = tui.data.message_window(&session, Window::First, None);
        let opened = Rc::new(Cell::new(false));
        let published = opened.clone();
        app.spawn(window, move |_, outcome| published.set(outcome.unwrap()));
        let wait = Duration::from_secs(5);
        assert!(app.wait_until(wait, || opened.get()), "first page did not publish");
        assert!(tui.data.read(|state| state.has_newer_messages(&session)));

        let transcript = Transcript::new(&tui);
        transcript.0.model.borrow_mut().session = Some(session.clone());
        transcript.0.render_window(&tui, |_| true);
        transcript.reveal_newer(&tui);
        assert!(app.wait_until(wait, || server.newer.load(Ordering::SeqCst) == 1), "next page did not start");

        let continued = Rc::new(RefCell::new(Vec::new()));
        for intent in 0..2 {
            let continued = continued.clone();
            assert!(transcript.load_newer(&tui, move |_, published| continued.borrow_mut().push((intent, published))));
        }
        for _ in 0..4096 {
            transcript.reveal_newer(&tui);
        }
        let pending = transcript.0.model.borrow().loading_newer.as_ref().unwrap().1.len();
        assert_eq!(pending, 2, "prefetch ticks must not retain continuations");

        server.gate.add_permits(1);
        assert!(app.wait_until(wait, || continued.borrow().len() == 2), "the two real continuations did not finish");
        assert_eq!(continued.borrow().as_slice(), [(0, true), (1, true)]);
        assert_eq!(server.newer.load(Ordering::SeqCst), 1);
        assert_eq!(tui.data.read(|state| state.messages(&session).len()), 2 * opencode_store::PAGE_SIZE as usize);
        tui.hold_sync(false);
    }

    #[test]
    fn reduce_splits_assistants_into_parts_and_footers() {
        let list = messages(json!([
            { "id": "msg_1", "type": "user", "text": "hi", "time": { "created": 1 } },
            assistant("msg_2", json!([
                { "type": "reasoning", "text": "  " },
                { "type": "reasoning", "text": "think" },
                { "type": "text", "text": "a" },
                { "type": "tool", "id": "call_1", "name": "read", "state": { "status": "streaming", "input": "" }, "time": { "created": 1 } },
            ]), Some("tool-calls")),
            assistant("msg_3", json!([{ "type": "text", "text": "done" }]), Some("stop")),
            { "id": "msg_4", "type": "synthetic", "text": "hidden", "time": { "created": 1 } },
        ]));
        // Messages outside the store are keyed by their positions.
        let part = |message, part| Spec::Part { message: MessageKey(message), part };
        assert_eq!(
            reduce(Messages::of(&list), false),
            vec![
                Spec::Message(MessageKey(0)),
                part(1, Part::Reasoning(1)),
                part(1, Part::Text(0)),
                part(1, Part::Tool(3)),
                part(2, Part::Text(0)),
                Spec::Footer(MessageKey(2)),
            ]
        );
        let usage = reduce(Messages::of(&list), true);
        assert_eq!(
            usage.last(),
            Some(&Spec::TurnUsage { messages: vec![MessageKey(1), MessageKey(2)], previous: None })
        );
    }

    #[test]
    fn turn_footer_waits_for_a_real_boundary_and_aggregates_the_visible_steps() {
        let list = messages(json!([
            { "id": "msg_0", "type": "user", "text": "read", "time": { "created": 1 } },
            assistant("msg_1", json!([]), Some("stop")),
            assistant("msg_2", json!([]), Some("stop")),
            { "id": "msg_3", "type": "user", "text": "next", "time": { "created": 2 } },
            assistant("msg_4", json!([]), Some("stop")),
        ]));
        let previous_page = Messages::of(&list[..3]);
        assert_eq!(
            reduce_window(previous_page, true, false, &HashSet::new()),
            vec![Spec::Message(MessageKey(0))],
            "a detached page or a busy tail must not close the turn",
        );
        let window = Messages::of(&list);
        let incomplete = reduce_window(window, true, false, &HashSet::new());
        assert_eq!(
            incomplete,
            vec![
                Spec::Message(MessageKey(0)),
                Spec::Footer(MessageKey(2)),
                Spec::TurnUsage { messages: vec![MessageKey(1), MessageKey(2)], previous: None },
                Spec::Message(MessageKey(3)),
            ]
        );
        assert_eq!(
            reduce(window, false),
            vec![
                Spec::Message(MessageKey(0)),
                Spec::Footer(MessageKey(2)),
                Spec::Message(MessageKey(3)),
                Spec::Footer(MessageKey(4)),
            ]
        );
        // A queued prompt in the dock is not an input boundary.
        assert_eq!(
            reduce_window(window, false, true, &HashSet::from([MessageKey(3)])),
            vec![Spec::Message(MessageKey(0)), Spec::Footer(MessageKey(4))],
        );
    }

    #[test]
    fn running_compactions_stay_after_the_messages_and_before_the_visible_tail_footer() {
        let running = |id| {
            json!({
                "id": id, "type": "compaction", "status": "running", "reason": "auto",
                "summary": "", "time": { "created": 1 },
            })
        };
        let list = messages(json!([
            running("msg_0"),
            { "id": "msg_1", "type": "user", "text": "hi", "time": { "created": 1 } },
            running("msg_2"),
            assistant("msg_3", json!([]), Some("stop")),
            running("msg_4"),
        ]));
        let window = Messages::of(&list);
        let queued = HashSet::from([MessageKey(2)]);
        let mut expected =
            vec![Spec::Message(MessageKey(1)), Spec::Message(MessageKey(0)), Spec::Message(MessageKey(4))];
        assert_eq!(reduce_window(window, false, false, &queued), expected);
        expected.push(Spec::Footer(MessageKey(3)));
        assert_eq!(reduce_window(window, false, true, &queued), expected);
    }

    #[test]
    fn turn_footer_waits_for_a_running_tool_even_on_a_saved_stop_fragment() {
        let mut step = assistant(
            "msg_0",
            json!([{
                "type": "tool", "id": "call_1", "name": "read", "time": { "created": 1 },
                "state": { "status": "running", "input": {}, "metadata": {} },
            }]),
            Some("stop"),
        );
        let live = messages(json!([step.clone()]));
        let tool = Spec::Part { message: MessageKey(0), part: Part::Tool(0) };
        assert_eq!(reduce(Messages::of(&live), false), vec![tool.clone()]);
        step["content"][0]["state"] = json!({ "status": "completed", "input": {}, "content": [] });
        let done = messages(json!([step]));
        assert_ne!(shape(&live[0]), shape(&done[0]));
        assert_eq!(reduce(Messages::of(&done), false), vec![tool, Spec::Footer(MessageKey(0))]);
    }

    #[test]
    fn turn_footer_handles_tool_only_and_interruption_before_the_first_step() {
        let list = messages(json!([
            assistant("msg_0", json!([]), Some("tool-calls")),
            { "id": "msg_1", "type": "idle", "outcome": "succeeded", "time": { "created": 2 } },
            { "id": "msg_2", "type": "user", "text": "next", "time": { "created": 3 } },
            { "id": "msg_3", "type": "idle", "outcome": "interrupted", "time": { "created": 4 } },
        ]));
        assert!(reduce(Messages::of(&list[..1]), false).is_empty());
        assert_eq!(
            reduce(Messages::of(&list), false),
            vec![Spec::Footer(MessageKey(0)), Spec::Message(MessageKey(2)), Spec::Footer(MessageKey(3))],
        );
    }

    #[test]
    fn a_shape_changes_with_the_rows_and_not_with_streamed_content() {
        let streaming = assistant(
            "msg_1",
            json!([
                { "type": "reasoning", "text": "think", "time": { "created": 1 } },
                { "type": "text", "text": "a" },
                { "type": "tool", "id": "call_1", "name": "read", "state": { "status": "streaming", "input": "" }, "time": { "created": 1 } },
            ]),
            None,
        );
        let base = shape(&messages(json!([streaming.clone()]))[0]);
        let edit = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut message = streaming.clone();
            change(&mut message);
            shape(&messages(json!([message]))[0])
        };
        assert_eq!(edit(&|m| m["content"][1]["text"] = json!("a longer answer")), base);
        assert_eq!(edit(&|m| m["content"][0]["text"] = json!("thinking more")), base);
        assert_eq!(
            edit(&|m| m["content"][2]["state"] = json!({ "status": "running", "input": {}, "metadata": {} })),
            base
        );
        assert_eq!(edit(&|m| m["content"].as_array_mut().unwrap().push(json!({ "type": "text", "text": "" }))), base);
        let changes: [&dyn Fn(&mut serde_json::Value); 8] = [
            &|m| m["content"][1]["text"] = json!("  "),
            // An empty text before the answer moves its ordinal.
            &|m| m["content"].as_array_mut().unwrap().insert(0, json!({ "type": "text", "text": "" })),
            &|m| m["content"][0]["time"]["completed"] = json!(2),
            &|m| m["content"][2]["name"] = json!("shell"),
            &|m| m["content"].as_array_mut().unwrap().insert(0, json!({ "type": "text", "text": "b" })),
            &|m| m["finish"] = json!("stop"),
            &|m| m["error"] = json!({ "type": "provider", "message": "boom" }),
            &|m| m["retry"] = json!({ "attempt": 1, "at": 2, "error": { "type": "provider", "message": "busy" } }),
        ];
        for change in changes {
            assert_ne!(edit(change), base);
        }
    }

    #[test]
    fn a_revert_id_fallback_filters_messages_without_claiming_the_boundary_was_loaded() {
        let list = messages(json!([
            {"id":"msg_aut_first", "type":"user", "text":"a", "time":{"created":1}},
            {"id":"msg_later", "type":"user", "text":"b", "time":{"created":2}},
            {"id":"msg_earlier", "type":"user", "text":"c", "time":{"created":3}}
        ]));
        let (visible, reverted) = revert_window(&list, Some("msg_earlier"), |_| Some(2));
        assert_eq!(visible, &list[..2]);
        assert_eq!(reverted, Some(&list[2..]));
        let (visible, reverted) = revert_window(&list, Some("msg_earlier"), |_| None);
        assert_eq!(visible, &list[..1]);
        assert!(reverted.is_none());
    }

    #[test]
    fn a_window_move_reindexes_rows_without_reusing_another_page() {
        let state = State::default();
        let session: SessionID = "ses_window".into();
        let list = messages(serde_json::Value::Array(
            (0..160)
                .map(|i| json!({ "id": format!("msg_{i}"), "type": "user", "text": "ok", "time": { "created": i } }))
                .collect(),
        ));
        let lookup = Messages::of(&list);
        let visible = Visible { session: &session, info: None, reverted: None, lookup };
        let groups = grouping::Settings::new(&Default::default());
        let toggles = Toggles::default();
        let plan = |model: &Model, revision| model.plan(&state, &visible, &groups, &toggles, (40., 1), revision);
        let mut model = Model::default();
        let first = plan(&model, 0);
        let keys = |plan: &Plan| plan.rows.specs()[plan.window.clone()].iter().map(Spec::key).collect();
        let tail = keys(&first);
        model.commit(first, tail, lookup);
        assert!(model.refs.contains_key(&MessageKey(159)));
        (model.start, model.end) = model.around(0);
        let moved = plan(&model, 0);
        assert!(matches!(&moved.rows, Rows::Current(rows) if Rc::ptr_eq(rows, &model.specs)));
        let head = keys(&moved);
        model.commit(moved, head, lookup);
        assert_eq!(model.refs.get(&MessageKey(0)).unwrap().as_slice(), &[0]);
        assert!(!model.refs.contains_key(&MessageKey(159)));
        assert_eq!(model.window_end(), BACKFILL_CHUNK);
        let next = Visible::of(&state, &session);
        let empty = model.plan(&state, &next, &groups, &toggles, (40., 2), 1);
        assert!(empty.rows.specs().is_empty());
        assert_eq!(empty.window, 0..0);
    }

    #[test]
    fn same_committed_window_does_not_rebuild_membership_or_refs() {
        let mut model = Model { start: Start::Top, end: Some(End::Index(5)), ..Model::default() };
        let layout = (12., 1);
        let lookup = Messages::of(&[]);
        let specs: Vec<_> = (0..12).map(|i| Spec::Message(MessageKey(i))).collect();
        let first = model.window(Rows::New { specs, weights: vec![1; 12], revision: 1 }, false, layout);
        assert!(first.wanted.is_some());
        let mounted: Vec<_> = first.rows.specs()[first.window.clone()].iter().map(Spec::key).collect();
        model.commit(first, mounted.clone(), lookup);
        let refs = model.refs.clone();

        let stable = model.window(Rows::Current(model.specs.clone()), false, layout);
        assert!(stable.wanted.is_none());
        assert!(stable.pin.is_none());
        model.commit(stable, mounted, lookup);
        assert_eq!(model.refs, refs);

        model.end = Some(End::Index(8));
        let grown = model.window(Rows::Current(model.specs.clone()), false, layout);
        assert!(grown.wanted.is_some());
        let mounted = grown.rows.specs()[grown.window.clone()].iter().map(Spec::key).collect();
        model.commit(grown, mounted, lookup);
        assert_eq!(model.refs.get(&MessageKey(7)).unwrap().as_slice(), &[7]);
    }

    #[test]
    fn anchor_positions_follow_replaced_specs_even_when_anchor_keys_are_unchanged() {
        let mut model = Model {
            start: Start::Row(RowKey::Message(MessageKey(27))),
            end: Some(End::After(RowKey::Message(MessageKey(75)), 76)),
            ..Default::default()
        };
        let specs = |first: u32, end: u32| (first..end).map(|key| Spec::Message(MessageKey(key))).collect::<Vec<_>>();
        let commit = |model: &mut Model, specs: Vec<Spec>, revision: u64, expected: Range<usize>| {
            let weights = vec![1; specs.len()];
            let layout = (40., 1);
            let plan = model.window(Rows::New { specs, weights, revision }, false, layout);
            assert_eq!(plan.window, expected);
            let keys = plan.rows.specs()[expected.clone()].iter().map(Spec::key).collect();
            model.commit(plan, keys, Messages::of(&[]));
            assert_eq!(model.window_start()..model.window_end(), expected);
            let current = model.window(Rows::Current(model.specs.clone()), false, layout);
            assert_eq!(current.window, expected);
        };
        commit(&mut model, specs(0, 160), 1, 27..76);
        let mut prepended = specs(1000, 1010);
        prepended.extend(specs(0, 160));
        commit(&mut model, prepended, 2, 37..86);
        // Remounts within one projection still obey a newly requested start and end.
        model.start = Start::Top;
        model.end = Some(End::Index(20));
        assert_eq!(model.window_start()..model.window_end(), 0..20);
        model.start = Start::Row(RowKey::Message(MessageKey(27)));
        model.end = Some(End::After(RowKey::Message(MessageKey(75)), 76));
        assert_eq!(model.window_start()..model.window_end(), 37..86);
    }

    #[test]
    fn the_window_follows_the_tail_until_pinned() {
        let specs: Vec<Spec> = (0..100).map(|index| Spec::Message(MessageKey(index))).collect();
        let weights = vec![1; 100];
        assert_eq!(window_start(&Start::Tail, &specs, &weights), 100 - TAIL_ROWS);
        assert_eq!(window_start(&Start::Top, &specs, &weights), 0);
        let pinned = Start::Row(RowKey::Message(MessageKey(10)));
        assert_eq!(window_start(&pinned, &specs, &weights), 10);
        // A pinned row inside the tail still mounts the whole tail; a vanished one falls back.
        let late = Start::Row(RowKey::Message(MessageKey(90)));
        assert_eq!(window_start(&late, &specs, &weights), 100 - TAIL_ROWS);
        let gone = Start::Row(RowKey::Message(MessageKey(1000)));
        assert_eq!(window_start(&gone, &specs, &weights), 100 - TAIL_ROWS);
        assert_eq!(window_start(&Start::Tail, &specs[..5], &weights[..5]), 0);
        let mut heavy = weights.clone();
        heavy[95] = 10;
        assert_eq!(window_start(&Start::Tail, &specs, &heavy), 100 - TAIL_ROWS + 9);
    }
}
