//! Dispatch tool calls by canonical name to their inline or block views.

use opencode_api::generated::{
    SessionMessageAssistant, SessionMessageAssistantTool, SessionMessageAssistantToolState, ToolContent,
};
use opencode_plugin::claim;
use opencode_ui::motion::Spinner;
use std::borrow::Cow;

use indexmap::IndexMap;
use opencode_ui::tool_info::{ToolInput, ToolKind, tool_display_content, tool_metadata};
use unicode_width::UnicodeWidthStr;

use super::{edit, execute, generic, patch, question, read, shell, subagent, todo, write};
use crate::dialogs::open::truncate_file_path;
use crate::prelude::*;
use crate::routes::session::messages::images::Images;
use crate::routes::session::messages::list::{Context, RowEvent, Switch};
use crate::routes::session::permission;
use opentui::input::strip_ansi_sequences;

/// `INLINE_TOOL_ICON_WIDTH`.
pub const ICON_WIDTH: u16 = 2;

/// A tool call's row: created once per call, updated whenever its message changes.
pub struct Tool {
    root: View,
    body: View,
    view: RefCell<Option<(ToolKind, Box<dyn ToolView>)>>,
    /// Claim mount and whether its tree replaces the normal tool view.
    claim: Rc<RefCell<Option<(claim::Mount, bool)>>>,
    /// `ToolImages`: the call's image results under its row.
    images: Images,
}

/// A tool view: what [`Tool`] mounts and updates for the call's display name.
pub(super) trait ToolView {
    fn root(&self) -> &View;
    fn update(&self, cx: &Context<'_>, props: &Props<'_>);
    /// Takes the theme of `cx` in place; the update that follows paints what the view left to it.
    fn restyle(&self, cx: &Context<'_>);
}

macro_rules! tool_views {
    ($($view:ty),*) => {$(
        impl ToolView for $view {
            fn root(&self) -> &View {
                <$view>::root(self)
            }

            fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
                <$view>::update(self, cx, props)
            }

            fn restyle(&self, cx: &Context<'_>) {
                <$view>::restyle(self, cx)
            }
        }
    )*};
}

tool_views!(
    shell::Shell,
    read::Read,
    write::Write,
    edit::Edit,
    subagent::Subagent,
    execute::Execute,
    patch::Patch,
    todo::Todo,
    question::Question,
    generic::Generic
);

impl Tool {
    pub fn new(cx: &Context<'_>) -> Self {
        let body = View::new(cx.app).column().shrink(0.0);
        let images = Images::new(cx, 3);
        let root = View::new(cx.app).column().shrink(0.0).child(&body).child(images.root());
        let claim: Rc<RefCell<Option<(claim::Mount, bool)>>> = Rc::default();
        // A claimed call changes height when its claim draws more or less, or falls back: the reader stays put.
        let (claimed, events, laid) = (Rc::downgrade(&claim), cx.events.clone(), Cell::new(None));
        root.on_resize(move |_, rect| {
            if let (Some(before), Some(claim)) = (laid.replace(Some(rect.height)), claimed.upgrade())
                && rect.height != before
                && claim.borrow().is_some()
            {
                events.send(RowEvent::Reflowed { top: rect.screen_y, grown: rect.height - before });
            }
        });
        Self { root, body, view: RefCell::default(), claim, images }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    /// Takes the theme of `cx` in place: the view keeps its widgets and their state. The update that follows swaps
    /// the rows if the claim's answer changed.
    pub fn restyle(&self, cx: &Context<'_>) {
        if let Some((mount, _)) = &*self.claim.borrow() {
            mount.restyle();
        }
        if let Some((_, view)) = &*self.view.borrow() {
            view.restyle(cx);
        }
        self.images.restyle(cx.theme);
    }

    pub fn update(&self, cx: &Context<'_>, message: &SessionMessageAssistant, part: &SessionMessageAssistantTool) {
        if self.claimed(cx, message, part) {
            self.update_images(cx, message, part);
            return;
        }
        // `toolDisplay`: every tool without a view of its own shares the generic one.
        let props = Props::new(cx, message, part);
        let kind = match part.name.as_str() {
            "git_diff" => ToolKind::Patch,
            "exec_command" => ToolKind::Shell,
            "read_file" => ToolKind::Read,
            "web_fetch" => ToolKind::WebFetch,
            "web_search" => ToolKind::WebSearch,
            _ => ToolKind::of(&part.name),
        };
        let display = match kind {
            ToolKind::Invalid | ToolKind::Batch | ToolKind::List | ToolKind::Lsp => ToolKind::Other,
            ToolKind::Context | ToolKind::ExternalDirectory | ToolKind::DoomLoop => ToolKind::Other,
            kind => kind,
        };
        let mut view = self.view.borrow_mut();
        if view.as_ref().is_none_or(|(current, _)| *current != display) {
            self.body.clear();
            let body: Box<dyn ToolView> = match display {
                ToolKind::Shell => Box::new(shell::Shell::new(cx)),
                ToolKind::Read => Box::new(read::Read::new(cx)),
                ToolKind::Write => Box::new(write::Write::new(cx)),
                ToolKind::Edit => Box::new(edit::Edit::new(cx)),
                ToolKind::Subagent => Box::new(subagent::Subagent::new(cx)),
                ToolKind::Execute => Box::new(execute::Execute::new(cx)),
                ToolKind::Patch => Box::new(patch::Patch::new(cx)),
                ToolKind::Todo => Box::new(todo::Todo::new(cx)),
                ToolKind::Question => Box::new(question::Question::new(cx)),
                _ => Box::new(generic::Generic::for_kind(cx, display)),
            };
            self.body.add(body.root());
            *view = Some((display, body));
        }
        view.as_ref().expect("tool view").1.update(cx, &props);
        drop(view);
        self.update_images(cx, message, part);
    }

    /// `ToolImages`: the call's images, or with rich media its images and videos as tiles.
    fn update_images(&self, cx: &Context<'_>, message: &SessionMessageAssistant, part: &SessionMessageAssistantTool) {
        self.images.update_tool(cx, &message.id.0, part);
    }

    /// Shows the call with the plugin that claims its tool, while the claim accepts it; false when the view must.
    fn claimed(&self, cx: &Context<'_>, message: &SessionMessageAssistant, part: &SessionMessageAssistantTool) -> bool {
        let mut claim = self.claim.borrow_mut();
        if claim.is_none() {
            let Some(found) = cx.claims.find(&part.name) else { return false };
            let mount = found.mount(cx.app, &part.id, cx.content);
            if let Some(key) = cx.lookup.key(message.id.as_str()) {
                let events = cx.events.clone();
                mount.on_switch(move || events.send(RowEvent::Switched(key)));
            }
            *claim = Some((mount, false));
        }
        let Some((mount, shown)) = claim.as_mut() else { return false };
        mount.width(cx.content);
        let state = match &part.state {
            SessionMessageAssistantToolState::Streaming(_) => Some(claim::State::Pending),
            SessionMessageAssistantToolState::Running(_) => Some(claim::State::Running),
            SessionMessageAssistantToolState::Completed(_) => Some(claim::State::Completed),
            SessionMessageAssistantToolState::Error(_) => Some(claim::State::Error),
            // A state this client does not know is the host's to show.
            SessionMessageAssistantToolState::Unknown(_) => None,
        };
        let shows = state.is_some_and(|state| {
            mount.show_tool(
                cx.session.as_str(),
                message.id.as_str(),
                state,
                permission::tool_pending(cx.tui, cx.state, cx.session, &part.id),
                part,
            )
        });
        if shows != *shown {
            self.body.clear();
            self.view.take();
            if shows {
                self.body.add(mount.root());
            }
            *shown = shows;
        }
        shows
    }
}

/// `ToolProps`: what every view reads from the call, borrowed from the store: a message's every change updates each
/// of its rows, and most of them show none of the output.
pub struct Props<'a> {
    /// The ID of the call's message.
    pub message: &'a str,
    pub part: &'a SessionMessageAssistantTool,
    /// The input, or empty while it streams as text.
    pub input: ToolInput<'a>,
    pub metadata: Cow<'a, IndexMap<String, Value>>,
    /// The content items, `None` while the input streams. Joined only when asked: most updates change none of them.
    content: Option<Cow<'a, [ToolContent]>>,
    /// The session's first permission request waits on this call (`useToolPermission`).
    pub permission: bool,
}

impl<'a> Props<'a> {
    fn new(cx: &Context<'_>, message: &'a SessionMessageAssistant, part: &'a SessionMessageAssistantTool) -> Self {
        let streaming = matches!(part.state, SessionMessageAssistantToolState::Streaming(_));
        Self {
            message: message.id.as_str(),
            part,
            input: ToolInput::of(&part.state),
            metadata: tool_metadata(&part.state),
            content: (!streaming).then(|| tool_display_content(&part.state)),
            permission: permission::tool_pending(cx.tui, cx.state, cx.session, &part.id),
        }
    }

    /// The text of the content items, one per line: a file by its name, else its URI. A single item is borrowed.
    pub fn output(&self) -> Option<Cow<'_, str>> {
        Some(super::text::joined(self.content.as_deref()?, super::text::Files::Label))
    }

    /// Whether [`Self::output`] is `shown`, compared item by item without joining them.
    pub fn output_is(&self, shown: Option<&str>) -> bool {
        let (Some(content), Some(shown)) = (self.content.as_deref(), shown) else {
            return self.content.is_none() && shown.is_none();
        };
        super::text::joined_is(super::text::parts(content, super::text::Files::Label), shown)
    }

    /// Reusing a shown string saves a join only when there are multiple displayed parts. Check the tail first,
    /// so a changed suffix does not also compare the entire unchanged prefix before joining it.
    pub(super) fn joined_output_is(&self, shown: &str) -> bool {
        let Some(content) = self.content.as_deref() else { return false };
        let mut parts = super::text::parts(content, super::text::Files::Label);
        let Some(last) = parts.next_back() else { return false };
        let Some(lead_bytes) = shown.len().checked_sub(last.len()) else { return false };
        let mut prefix = parts.peekable();
        // A cleaned ANSI result is usually shorter than the raw join. Reject it without comparing any payload.
        prefix.peek().is_some()
            && prefix.clone().try_fold(lead_bytes, |left, part| left.checked_sub(part.len() + 1)) == Some(0)
            && shown
                .strip_suffix(last)
                .and_then(|text| text.strip_suffix('\n'))
                .is_some_and(|text| super::text::joined_is(prefix, text))
    }

    pub fn status(&self) -> Status {
        match &self.part.state {
            SessionMessageAssistantToolState::Streaming(_) => Status::Streaming,
            SessionMessageAssistantToolState::Running(_) => Status::Running,
            SessionMessageAssistantToolState::Completed(_) => Status::Completed,
            SessionMessageAssistantToolState::Error(_) => Status::Error,
            SessionMessageAssistantToolState::Unknown(_) => Status::Unknown,
        }
    }

    /// The error message of a failed call.
    pub fn error(&self) -> Option<&str> {
        match &self.part.state {
            SessionMessageAssistantToolState::Error(state) => Some(state.error.message.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Streaming,
    Running,
    Completed,
    Error,
    Unknown,
}

/// `usePathFormatter().format`: relative to the session's directory, with `~` for the home directory.
pub fn format_path(cx: &Context<'_>, input: Option<&str>) -> String {
    path_formatter(cx.directory)(input.unwrap_or_default())
}

pub(super) fn path_formatter(directory: Option<&str>) -> impl Fn(&str) -> String + '_ {
    let cwd =
        directory.is_none_or(str::is_empty).then(|| std::env::current_dir().unwrap_or_default()).unwrap_or_default();
    let home = std::env::home_dir();
    move |path| opencode_ui::path::format(path, directory, &cwd, home.as_deref())
}

/// The width tool rows lay out in (`ctx.width`).
pub fn content_width(cx: &Context<'_>) -> i64 {
    cx.content_width() as i64
}

/// A fingerprint of what a block shows. A block keeps it to skip an update that changes nothing, instead of a second
/// copy of text the store already holds.
pub fn fingerprint(shown: &impl std::hash::Hash) -> u64 {
    use std::hash::{DefaultHasher, Hasher};
    let mut hasher = DefaultHasher::new();
    shown.hash(&mut hasher);
    hasher.finish()
}

/// A number as JavaScript prints it.
pub fn number(value: f64) -> String {
    opencode_api::query::js_string(&Value::from(value))
}

/// `finiteNumber(value)`, when it is not 0 (`finiteNumber(x) || …`).
pub fn finite(value: Option<&Value>) -> Option<f64> {
    value.and_then(opencode_ui::tool_info::finite_number).filter(|number| *number != 0.0)
}

/// What an [`InlineTool`] shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Inline {
    /// The call's ID, which keeps the error open or closed when the row is built again.
    pub id: String,
    pub icon: &'static str,
    /// The `color` prop: overrides every other color.
    pub color: Option<Color>,
    pub complete: bool,
    pub pending: String,
    pub spinner: bool,
    pub text: String,
    pub permission: bool,
    /// The call's error, unless it is still running.
    pub error: Option<String>,
    /// A click does something besides expanding the error.
    pub clickable: bool,
    /// The `status` prop: a [`status_badge`] after the text.
    pub badge: Option<String>,
    /// Only controls that expand in place receive a disclosure marker.
    pub disclosure: Option<bool>,
    /// File additions and deletions on the same line as the tool name.
    pub counts: Option<(usize, usize)>,
    /// `onErrorClick`: a click on a failed call runs the click handler instead of expanding the error.
    pub error_click: bool,
}

impl Inline {
    pub fn new(props: &Props<'_>, icon: &'static str, pending: &str, complete: bool) -> Self {
        Self::with_error(props, icon, pending, complete, props.error().map(strip_ansi_sequences))
    }

    /// Generic tool rows display only the first 512 cleaned bytes of the error. The full error
    /// stays available on the tool and in its expanded output panel.
    pub(super) fn new_preview(props: &Props<'_>, icon: &'static str, pending: &str, complete: bool) -> Self {
        Self::with_error(props, icon, pending, complete, props.error().map(inline_error_preview))
    }

    fn with_error(
        props: &Props<'_>,
        icon: &'static str,
        pending: &str,
        complete: bool,
        error: Option<String>,
    ) -> Self {
        Self {
            id: props.part.id.clone(),
            icon,
            color: None,
            complete,
            pending: pending.to_owned(),
            spinner: false,
            text: String::new(),
            permission: props.permission,
            error,
            clickable: false,
            badge: None,
            counts: None,
            disclosure: None,
            error_click: false,
        }
    }
}

/// The native ANSI stripper only appends output as it scans. If a bounded
/// raw prefix supplies the entire visible prefix, later bytes cannot change it.
fn inline_error_preview(raw: &str) -> String {
    use crate::features::terminal_text::strip_ansi;

    const LIMIT: usize = 512;
    let probe = raw.ceil_char_boundary(4 * LIMIT);
    let cleaned = strip_ansi(&raw[..probe]);
    let cleaned = if probe == raw.len() || cleaned.len() >= LIMIT { cleaned } else { strip_ansi(raw) };
    let end = cleaned.floor_char_boundary(LIMIT);
    match cleaned {
        Cow::Borrowed(text) => text[..end].to_owned(),
        Cow::Owned(mut text) => {
            text.truncate(end);
            // Even a prefix containing a long terminal control string must
            // not leave a large allocation behind in the collapsed row.
            if text.capacity() > 2 * LIMIT { text.into_boxed_str().into_string() } else { text }
        }
    }
}

/// The error classification belongs to one immutable painted Inline. UI
/// callbacks need its meaning, not another search through the error text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    None,
    Denied,
    Failed,
}

impl ErrorKind {
    fn of(error: Option<&str>) -> Self {
        let Some(error) = error.filter(|error| !error.is_empty()) else { return Self::None };
        if ["QuestionRejectedError", "rejected permission", "specified a rule", "user dismissed"]
            .iter()
            .any(|needle| error.contains(needle))
        {
            Self::Denied
        } else {
            Self::Failed
        }
    }
}

struct InlineState {
    inline: Inline,
    error: ErrorKind,
}

impl InlineState {
    fn new(inline: Inline) -> Self {
        let error = ErrorKind::of(inline.error.as_deref());
        Self { inline, error }
    }

    fn denied(&self) -> bool {
        self.error == ErrorKind::Denied
    }

    fn failed(&self) -> bool {
        self.error == ErrorKind::Failed
    }
}

/// `InlineTool`: one line, `icon text` once complete, else a spinner with the pending label; a click
/// on a failed call shows its error.
pub struct InlineTool(Rc<InlineInner>);

struct InlineInner {
    app: App,
    theme: Live,
    root: View,
    error: View,
    state: RefCell<Option<InlineState>>,
    /// The status badge beside a running call's spinner.
    badge: RefCell<Option<Text>>,
    hover: Cell<bool>,
    expanded: Switch,
    painted: RefCell<Painted>,
    click: RefCell<Option<Rc<dyn Fn()>>>,
}

enum Painted {
    None,
    Spinner(Spinner),
    /// A bare spinner before the text and a badge.
    Labeled(Spinner, Text),
    /// The icon and the text.
    Row(Text, Text),
}

impl InlineTool {
    pub fn new(cx: &Context<'_>) -> Self {
        let error = View::new(cx.app).padding_edge(Edge::Left, ICON_WIDTH).visible(false);
        let root = View::new(cx.app).column().padding_edge(Edge::Left, 3).shrink(0.0);
        let inner = Rc::new(InlineInner {
            app: cx.app.clone(),
            theme: cx.tui.live_theme(),
            root,
            error,
            state: RefCell::default(),
            badge: RefCell::default(),
            hover: Cell::new(false),
            expanded: cx.toggles.switch(),
            painted: RefCell::new(Painted::None),
            click: RefCell::default(),
        });
        inner.root.on_hover(bind!(inner, |inner, _, hovered| {
            let clickable = inner.state.borrow().as_ref().is_some_and(|state| state.inline.clickable || state.failed());
            inner.root.mouse_pointer(opencode_ui::click_pointer(clickable));
            inner.hover.set(hovered && clickable);
            inner.recolor();
        }));
        inner.root.on_click(bind!(inner, |inner, cx, _| {
            if cx.app().selected_text().is_some_and(|text| !text.is_empty()) {
                return;
            }
            let (failed, error_click) =
                inner.state.borrow().as_ref().map_or((false, false), |state| (state.failed(), state.inline.error_click));
            if failed && !error_click {
                inner.expanded.flip();
                inner.paint_error();
                return;
            }
            let click = inner.click.borrow().clone();
            if let Some(click) = click {
                click();
            }
        }));
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    /// What a click on a call that did not fail does.
    pub fn on_click(&self, click: impl Fn() + 'static) {
        *self.0.click.borrow_mut() = Some(Rc::new(click));
    }

    /// Paints in the live theme again. A running call keeps its spinner, so the spinner keeps its frame.
    pub fn restyle(&self) {
        let inner = &self.0;
        let rebuild = {
            let stored = inner.state.borrow();
            let Some(state) = stored.as_ref() else { return };
            matches!(*inner.painted.borrow(), Painted::Row(..))
                || state.inline.counts.is_some()
                || state.inline.disclosure.is_some()
        };
        if rebuild {
            let state = inner.state.take();
            if let Some(state) = state {
                self.paint(state);
            }
            return;
        }
        inner.recolor();
        if let Some(badge) = &*inner.badge.borrow() {
            paint_badge(badge, &inner.theme.get(), false);
        }
        inner.paint_error();
    }

    pub fn set(&self, inline: Inline) {
        let inner = &self.0;
        if inner.state.borrow().as_ref().is_some_and(|state| state.inline == inline) {
            return;
        }
        self.paint(InlineState::new(inline));
    }

    fn paint(&self, state: InlineState) {
        let inner = &self.0;
        let inline = &state.inline;
        inner.expanded.key(format!("error {}", inline.id));
        inner.root.clear();
        inner.badge.take();
        let theme = &inner.theme.get();
        let fg = inner.fg(&state);
        let error_color = theme.text.feedback.error.base;
        let badge = |app: &App| {
            let badge = inline.badge.as_deref().map(|label| status_badge(app, theme, label, false));
            inner.badge.replace(badge.clone());
            badge
        };
        // `InlineToolLabel`: the text, then the badge, wrapping under it when the row is full.
        let label = |text: &Text, badge: Text| {
            View::new(&inner.app)
                .row()
                .flex_wrap(Wrap::Wrap)
                .column_gap(1)
                .grow(1.0)
                .child(&text.shrink(0.0).grow(0.0).max_width(Length::Percent(100.0)))
                .child(&badge)
        };
        let suffix = |row: &View, text: &Text| {
            if let Some((added, removed)) = inline.counts {
                text.min_width(0).shrink(1.0).grow(0.).wrap(WrapMode::None).truncate(true);
                for (count, sign, color) in
                    [(added, "+", theme.diff.text.added), (removed, "−", theme.diff.text.removed)]
                {
                    if count != 0 {
                        row.add(
                            &Text::new(&inner.app, format!(" {sign}{count}")).fg(color).shrink(0.).selectable(false),
                        );
                    }
                }
            }
            if let Some(open) = inline.disclosure {
                if inline.badge.is_none() {
                    text.min_width(0).shrink(1.0).grow(0.);
                }
                row.add(
                    &Text::new(&inner.app, format!(" {}", opencode_ui::disclosure(open)))
                        .fg(theme.text.muted)
                        .shrink(0.)
                        .selectable(false),
                );
            }
        };
        let painted = if inline.spinner || !(inline.complete || state.failed()) {
            let text = if inline.spinner { inline.text.clone() } else { inline.pending.clone() };
            let spinner = Spinner::new(&inner.app).color(fg);
            match badge(&inner.app).filter(|_| inline.spinner) {
                _ if inline.counts.is_some() || (inline.disclosure.is_some() && inline.badge.is_none()) => {
                    let text = Text::new(&inner.app, text).fg(fg).selectable(false);
                    let row = View::new(&inner.app).row().child(&spinner).child(&text.margin_edge(Edge::Left, 1));
                    suffix(&row, &text);
                    inner.root.add(&row);
                    Painted::Labeled(spinner, text)
                }
                Some(badge) => {
                    let text = Text::new(&inner.app, text).fg(fg);
                    inner.root.add(&View::new(&inner.app).row().gap(1).child(&spinner).child(&label(&text, badge)));
                    Painted::Labeled(spinner, text)
                }
                None => {
                    spinner.set_label(Some(text));
                    inner.root.add(&spinner);
                    Painted::Spinner(spinner)
                }
            }
        } else {
            let failed = state.failed();
            let icon = Text::new(&inner.app, inline.icon)
                .width(ICON_WIDTH)
                .shrink(0.0)
                .selectable(false)
                .fg(inner.icon_color(&state, fg));
            let text = Text::new(&inner.app, inline.text.clone())
                .grow(1.0)
                .selectable(!inline.clickable && !failed)
                .fg(if failed { error_color } else { fg });
            inner.paint_name(&text, &state);
            if state.denied() {
                icon.strikethrough();
                text.strikethrough();
            }
            let row = View::new(&inner.app).row().child(&icon);
            match badge(&inner.app) {
                Some(badge) => row.add(&label(&text, badge)),
                None => row.add(&text),
            };
            suffix(&row, &text);
            inner.root.add(&row);
            Painted::Row(icon, text)
        };
        inner.root.add(&inner.error);
        *inner.painted.borrow_mut() = painted;
        *inner.state.borrow_mut() = Some(state);
        inner.paint_error();
    }
}

impl InlineInner {
    fn fg(&self, state: &InlineState) -> Color {
        if let Some(color) = state.inline.color {
            return color;
        }
        if state.inline.permission {
            return self.theme.get().text.feedback.warning.base;
        }
        if state.failed() {
            return self.theme.get().text.feedback.error.base;
        }
        if self.hover.get() && state.inline.clickable {
            return self.theme.get().text.base;
        }
        let theme = self.theme.get();
        if state.inline.spinner {
            return theme.text.feedback.info.base;
        }
        if state.inline.icon == "✓" {
            return opencode_ui::theme::tint(theme.text.base, theme.text.muted, 0.52);
        }
        theme.text.muted
    }

    fn paint_name(&self, text: &Text, state: &InlineState) {
        if state.inline.icon != "✓"
            || state.inline.color.is_some()
            || state.inline.permission
            || state.failed()
            || state.denied()
        {
            return;
        }
        let theme = self.theme.get();
        let name = if state.inline.text.starts_with("Code Mode") {
            "Code Mode"
        } else {
            state.inline.text.split_whitespace().next().unwrap_or_default()
        };
        let color = if self.hover.get() && state.inline.clickable {
            theme.text.base
        } else {
            match name {
                "exec_command" | "write_stdin" | "Code Mode" | "execute" => theme.syntax.keyword,
                "apply_patch" | "git_diff" => theme.syntax.r#type,
                "web_search" | "web_fetch" => theme.markdown.link_text,
                _ => theme.syntax.function,
            }
        };
        text.set_text(vec![
            Span::styled(name.to_owned(), Style::new().fg(color)),
            Span::raw(state.inline.text[name.len()..].to_owned()),
        ]);
    }

    fn icon_color(&self, state: &InlineState, fg: Color) -> Color {
        if state.failed() {
            self.theme.get().text.feedback.error.base
        } else if state.inline.icon == "✓" && !state.inline.permission {
            self.theme.get().text.feedback.success.base
        } else {
            fg
        }
    }

    /// Hover only recolors: rebuilding would drop the widget a click is pressing.
    fn recolor(&self) {
        let state = self.state.borrow();
        let Some(state) = state.as_ref() else { return };
        let fg = self.fg(state);
        match &*self.painted.borrow() {
            Painted::Spinner(spinner) => spinner.set_color(fg),
            Painted::Labeled(spinner, text) => {
                spinner.set_color(fg);
                text.fg(fg);
            }
            Painted::Row(icon, text) if !state.failed() => {
                icon.fg(self.icon_color(state, fg));
                text.fg(fg);
                self.paint_name(text, state);
            }
            _ => {}
        }
    }

    fn paint_error(&self) {
        let state = self.state.borrow();
        let error = state
            .as_ref()
            .filter(|state| state.failed() && self.expanded.get())
            .and_then(|state| state.inline.error.clone());
        self.error.clear();
        self.error.visible(error.is_some());
        if let Some(error) = error {
            self.error.add(&Text::new(&self.app, error).fg(self.theme.get().text.feedback.error.base));
        }
    }
}

/// A read-only transcript list. Each tool decides whether an empty result is a list or a summary.
pub(super) struct ResultList<T> {
    pub(super) root: View,
    inline: InlineTool,
    block: BlockTool,
    shown: RefCell<Option<Vec<T>>>,
    appearance_dirty: Cell<bool>,
}

impl<T: PartialEq> ResultList<T> {
    pub(super) fn new(cx: &Context<'_>) -> Self {
        let inline = InlineTool::new(cx);
        let block = BlockTool::new(cx);
        let root = View::new(cx.app).column().shrink(0.0).child(inline.root()).child(block.root());
        Self { root, inline, block, shown: RefCell::default(), appearance_dirty: Cell::new(false) }
    }

    pub(super) fn restyle(&self) {
        self.inline.restyle();
        self.block.restyle();
        self.appearance_dirty.set(true);
    }

    pub(super) fn summary(&self, summary: Inline) {
        self.inline.root().visible(true);
        self.block.root().visible(false);
        if self.shown.take().is_some() {
            self.block.children().clear();
            self.block.show_children(false);
        }
        self.inline.set(summary);
    }

    pub(super) fn show(
        &self,
        cx: &Context<'_>,
        props: &Props<'_>,
        title: &str,
        rows: Vec<T>,
        render: impl FnOnce(&[T]) -> View,
    ) {
        self.show_with(cx, props, title, |shown| (shown != Some(rows.as_slice())).then_some(rows), render);
    }

    /// Refresh the header even when the caller can reuse the existing child rows.
    pub(super) fn show_with(
        &self,
        cx: &Context<'_>,
        props: &Props<'_>,
        title: &str,
        rows: impl FnOnce(Option<&[T]>) -> Option<Vec<T>>,
        render: impl FnOnce(&[T]) -> View,
    ) {
        self.inline.root().visible(false);
        self.block.root().visible(true);
        // The header can change with width, permission or error even if the rows are unchanged.
        self.block.set(Block {
            header: Header::Title(title.to_owned()),
            spinner: false,
            permission: props.permission,
            error: props.error().map(str::to_owned),
            clickable: false,
            width: content_width(cx),
        });
        let dirty = self.appearance_dirty.replace(false);
        let rows = {
            let shown = self.shown.borrow();
            rows(if dirty { None } else { shown.as_deref() })
        };
        let Some(rows) = rows else { return };
        let children = self.block.children();
        children.clear();
        children.add(&render(&rows));
        self.block.show_children(true);
        *self.shown.borrow_mut() = Some(rows);
    }
}

/// `BlockTool`'s header: a title, or a label and a path.
#[derive(Clone, Debug, PartialEq)]
pub enum Header {
    None,
    Title(String),
    Path { label: String, value: String },
}

/// What a [`BlockTool`] shows besides its children.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub header: Header,
    pub spinner: bool,
    pub permission: bool,
    pub error: Option<String>,
    pub clickable: bool,
    /// [`content_width`], which bounds the path.
    pub width: i64,
}

/// `BlockTool`'s `headerColor` and `errorColor`: overrides of the muted header and the error color.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BlockColors {
    pub header: Option<Color>,
    pub error: Option<Color>,
}

/// `BlockTool`: a raised panel with a left rule, a header, the view's children, and the error.
pub struct BlockTool(Rc<BlockInner>);

struct BlockInner {
    app: App,
    theme: Live,
    root: View,
    header: View,
    /// The header's spinner and texts, recolored on a restyle.
    header_widgets: RefCell<(Option<Spinner>, Vec<Text>)>,
    /// The view's children, with the panel's gap between them.
    children: View,
    error: Text,
    state: RefCell<Option<Block>>,
    colors: Cell<BlockColors>,
    hover: Cell<bool>,
    click: RefCell<Option<Rc<dyn Fn()>>>,
}

impl BlockTool {
    pub fn new(cx: &Context<'_>) -> Self {
        let theme = cx.theme;
        let header = View::new(cx.app).row().gap(1).min_width(0).visible(false);
        let children = View::new(cx.app).column().gap(1).visible(false);
        let error = Text::new(cx.app, "").fg(theme.text.feedback.error.base).visible(false);
        let root = View::new(cx.app)
            .column()
            .shrink(0.0)
            .gap(1)
            .border(BorderStyle::Heavy)
            .border_sides(Sides::LEFT)
            .border_color(theme.background.base)
            .padding_edge(Edge::Top, 1)
            .padding_edge(Edge::Bottom, 1)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            .bg(theme.background.raised.base)
            .child(&header)
            .child(&children)
            .child(&error);
        let inner = Rc::new(BlockInner {
            app: cx.app.clone(),
            theme: cx.tui.live_theme(),
            root,
            header,
            header_widgets: RefCell::default(),
            children,
            error,
            state: RefCell::default(),
            colors: Cell::default(),
            hover: Cell::new(false),
            click: RefCell::default(),
        });
        inner.root.on_hover(bind!(inner, |inner, _, hovered| {
            let clickable = inner.state.borrow().as_ref().is_some_and(|state| state.clickable);
            inner.root.mouse_pointer(opencode_ui::click_pointer(clickable));
            inner.hover.set(hovered && clickable);
            inner.paint_background();
        }));
        inner.root.on_click(bind!(inner, |inner, cx, _| {
            if cx.app().selected_text().is_some_and(|text| !text.is_empty()) {
                return;
            }
            let clickable = inner.state.borrow().as_ref().is_some_and(|state| state.clickable);
            let click = inner.click.borrow().clone();
            if let (true, Some(click)) = (clickable, click) {
                click();
            }
        }));
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    /// The column the view adds its children to.
    pub fn children(&self) -> &View {
        &self.0.children
    }

    pub fn on_click(&self, click: impl Fn() + 'static) {
        *self.0.click.borrow_mut() = Some(Rc::new(click));
    }

    /// Sets the header and error colors the next [`BlockTool::set`] paints with.
    pub fn colors(&self, colors: BlockColors) {
        if self.0.colors.replace(colors) != colors {
            self.0.state.take();
        }
    }

    /// Sets the header and error colors, keeping what the block shows, for [`Self::restyle`] to paint.
    pub fn recolor(&self, colors: BlockColors) {
        self.0.colors.set(colors);
    }

    /// Shows the children column when it has a visible child (an empty one would add a gap).
    pub fn show_children(&self, visible: bool) {
        self.0.children.visible(visible);
    }

    /// Paints in the live theme again; a spinner in the header keeps its frame.
    pub fn restyle(&self) {
        let inner = &self.0;
        let theme = inner.theme.get();
        inner.root.border_color(theme.background.base);
        inner.paint_background();
        let colors = inner.state.borrow().as_ref().map(|block| inner.header_colors(block));
        let Some((spinner_fg, fg)) = colors else { return };
        let widgets = inner.header_widgets.borrow();
        if let Some(spinner) = &widgets.0 {
            spinner.set_color(spinner_fg);
        }
        widgets.1.iter().for_each(|text| {
            text.fg(fg);
        });
        inner.error.fg(inner.colors.get().error.unwrap_or(theme.text.feedback.error.base));
    }

    pub fn set(&self, block: Block) {
        let inner = &self.0;
        if inner.state.borrow().as_ref() == Some(&block) {
            return;
        }
        let theme = &inner.theme.get();
        if !block.clickable {
            inner.hover.set(false);
        }
        inner.paint_background();
        let colors = inner.colors.get();
        let (spinner_fg, fg) = inner.header_colors(&block);
        let spinner =
            |label: &str| Spinner::new(&inner.app).color(spinner_fg).label(label.strip_prefix("# ").unwrap_or(label));
        inner.header.clear();
        inner.header.visible(block.header != Header::None);
        let mut widgets = (None, Vec::new());
        match &block.header {
            Header::None => {}
            Header::Title(title) if block.spinner => {
                let spinner = spinner(title);
                inner.header.add(&spinner);
                widgets.0 = Some(spinner);
            }
            Header::Title(title) => {
                let text = Text::new(&inner.app, title.clone()).fg(fg);
                inner.header.add(&text);
                widgets.1.push(text);
            }
            Header::Path { label, value } => {
                if block.spinner {
                    let spinner = spinner(label).shrink(0.0);
                    inner.header.add(&spinner);
                    widgets.0 = Some(spinner);
                } else {
                    let text = Text::new(&inner.app, label.clone()).shrink(0.0).fg(fg);
                    inner.header.add(&text);
                    widgets.1.push(text);
                }
                let max = (block.width - 6 - label.width() as i64 - if block.spinner { 2 } else { 0 }).max(2);
                let text =
                    Text::new(&inner.app, truncate_file_path(value, max)).fg(fg).wrap(WrapMode::None).truncate(true);
                inner.header.add(&text);
                widgets.1.push(text);
            }
        }
        *inner.header_widgets.borrow_mut() = widgets;
        let error = block.error.as_deref().map(strip_ansi_sequences).unwrap_or_default();
        inner.error.visible(!error.is_empty());
        inner.error.fg(colors.error.unwrap_or(theme.text.feedback.error.base));
        inner.error.set_text(error);
        *inner.state.borrow_mut() = Some(block);
    }
}

impl BlockInner {
    /// The raised surface, darker under the pointer of a clickable block.
    fn paint_background(&self) {
        let theme = self.theme.get();
        // `decrease` finds the token by reference, so it takes the theme's own field.
        let raised = &theme.background.raised.base;
        self.root.bg(if self.hover.get() { theme.decrease(raised, 1) } else { *raised });
    }

    /// The header's spinner and text colors.
    fn header_colors(&self, block: &Block) -> (Color, Color) {
        let theme = self.theme.get();
        let header = self.colors.get().header;
        let warning = theme.text.feedback.warning.base;
        if block.permission { (warning, warning) } else { (theme.text.muted, header.unwrap_or(theme.text.muted)) }
    }
}

/// `StatusBadge`: a padded label on a darker background.
pub fn status_badge(app: &App, theme: &Theme, label: &str, raised: bool) -> Text {
    let badge = Text::new(app, format!(" {label} ")).shrink(0.0);
    paint_badge(&badge, theme, raised);
    badge
}

pub fn paint_badge(badge: &Text, theme: &Theme, raised: bool) {
    // `decrease` finds the token by reference, so this borrows the theme's own field.
    let background = if raised { &theme.background.raised.base } else { &theme.background.base };
    badge.bg(theme.decrease(background, 1)).fg(theme.text.muted);
}

#[cfg(test)]
mod tests {
    use super::ErrorKind;

    #[test]
    fn inline_error_kind_matches_exact_denial_markers() {
        let text = "α ordinary failure\n".repeat(8192);
        for marker in ["QuestionRejectedError", "rejected permission", "specified a rule", "user dismissed"] {
            assert_eq!(ErrorKind::of(Some(&format!("{marker}{text}"))), ErrorKind::Denied);
            assert_eq!(ErrorKind::of(Some(&format!("{text}{marker}"))), ErrorKind::Denied);
            assert_eq!(
                ErrorKind::of(Some(&format!("{text}{}{text}", marker.to_uppercase()))),
                ErrorKind::Failed
            );
        }
        assert_eq!(ErrorKind::of(Some(&text)), ErrorKind::Failed);
        assert_eq!(ErrorKind::of(Some(" ")), ErrorKind::Failed);
        assert_eq!(ErrorKind::of(Some("")), ErrorKind::None);
        assert_eq!(ErrorKind::of(None), ErrorKind::None);
    }
}


#[cfg(test)]
mod inline_error_preview_tests {
    use super::*;

    #[test]
    fn bounded_error_matches_the_full_native_ansi_projection() {
        let check = |raw: &str| {
            let mut expected = strip_ansi_sequences(raw);
            expected.truncate(expected.floor_char_boundary(512));
            let actual = inline_error_preview(raw);
            assert_eq!(actual, expected, "error bytes: {}", raw.len());
            assert!(actual.capacity() <= 1024);
        };
        for plain in ["", "plain", "αβ🧭", "©\u{a0}λ", "\r\n\t", "\u{9c}"] {
            for count in [0, 1, 171, 511, 512, 513, 2047, 2048, 2049, 50_000] {
                check(&plain.repeat(count));
            }
        }
        let sequences = [
            "\x1b[31m", "\x1b[0m", "\x1b(0", "\x1b", "\x1b[", "\u{9b}32m",
            "\x1b]title\x07", "\x1b]title\x1b\\", "\u{9d}title\u{9c}",
            "\x1bPpayload\x1b\\", "\x1b]cut", "\x1b[12 α", "\u{90}x\x1b[0m",
        ];
        for sequence in sequences {
            for at in [0, 1, 509, 510, 511, 512, 513, 2045, 2046, 2047, 2048, 2049] {
                let raw = format!("{}{sequence}{}", "q".repeat(at), "🧭x".repeat(1_000));
                check(&raw);
            }
        }
        // A control string can consume the entire bounded probe; read the
        // actual next visible bytes in this case, not an incomplete caption.
        check(&format!("\x1b]{}\x07{}", "x".repeat(100_000), "a".repeat(100_000)));
        check(&format!("\u{9d}{}\u{9c}{}", "x".repeat(100_000), "🧭".repeat(50_000)));
    }
}
