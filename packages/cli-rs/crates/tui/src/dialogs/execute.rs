//! Code-mode execution details and nested tool calls.

use std::borrow::Cow;
use std::sync::Arc;

use opencode_api::generated::{SessionMessageAssistantTool, SessionMessageAssistantToolState};
use opencode_ui::dialog::{DIALOG_INSET, DialogCx, FooterAction, FooterProps, footer};
use opencode_ui::tool_info::ToolInput;
use opentui::syntax::SyntaxTheme;

use opencode_ui::locale::duration;
use opentui::input::strip_ansi_sequences;

use crate::prelude::*;
use crate::routes::session::tools::text::{self, Files};

pub struct Live {
    snapshot: RefCell<Option<Snapshot>>,
    /// A body and output given whole, such as an automation's, shown in place of the tool call's.
    given: Option<Shown>,
    /// What escape and the close label run in place of closing, to go back to the dialog this one opened from.
    back: Option<Rc<dyn Fn()>>,
    copied: Cell<Option<Copied>>,
    draw: RefCell<Option<Rc<dyn Fn(Draw)>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Copied {
    Code,
    Output,
}

/// A clipboard action owns only what cannot safely remain borrowed.
/// The live code already has an immutable owner; retain it just for the action
/// instead of cloning its entire contents or holding a snapshot borrow.
enum CopyText<'a> {
    Borrowed(&'a str),
    Shared(Rc<String>),
    Owned(String),
}

impl CopyText<'_> {
    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(text) => text,
            Self::Shared(text) => text.as_str(),
            Self::Owned(text) => text.as_str(),
        }
    }
}

#[derive(Clone, Copy)]
enum Draw {
    All,
    Footer,
}

impl Live {
    pub(crate) fn set_borrowed(&self, part: &SessionMessageAssistantTool) {
        let phase = Phase::of(part);
        let mut slot = self.snapshot.borrow_mut();
        if let Some(snapshot) = slot.as_mut() {
            if !snapshot.refresh(&part.state, phase) {
                return;
            }
        } else {
            *slot = Some(Snapshot::project(&part.state, phase));
        }
        drop(slot);
        self.redraw(Draw::All);
    }

    fn shown(&self) -> Cow<'_, Shown> {
        if let Some(given) = &self.given {
            return Cow::Borrowed(given);
        }
        let snapshot = self.snapshot.borrow();
        let snapshot = snapshot.as_ref().expect("a dialog holds tool details or a given body");
        Cow::Owned(Shown::new(snapshot))
    }

    fn redraw(&self, region: Draw) {
        let draw = self.draw.borrow().clone();
        if let Some(draw) = draw {
            draw(region);
        }
    }

    fn copy_text(&self, kind: Copied) -> Option<CopyText<'_>> {
        if let Some(given) = &self.given {
            return match kind {
                Copied::Code => given.code.as_deref().map(String::as_str),
                Copied::Output => given.text.as_deref(),
            }
            .map(CopyText::Borrowed);
        }
        let snapshot = self.snapshot.borrow();
        let snapshot = snapshot.as_ref()?;
        // Copy needs only one source field, not the displayed code, pretty JSON and its layout.
        match kind {
            Copied::Code => snapshot.code.clone().map(CopyText::Shared),
            Copied::Output => snapshot.cleaned_output().map(CopyText::Owned),
        }
    }
}

/// Opens the prepared display snapshot; the store borrow must already have ended.
pub(crate) fn show(tui: &Tui, snapshot: Snapshot) -> Weak<Live> {
    open(
        tui,
        Live {
            snapshot: RefCell::new(Some(snapshot)),
            given: None,
            back: None,
            copied: Cell::new(None),
            draw: RefCell::default(),
        },
    )
}

/// A body and its output given whole, for [`show_given`].
#[derive(Clone)]
pub struct Given {
    pub title: String,
    pub status: String,
    /// The body's heading, such as `Code` or `Prompt`.
    pub label: &'static str,
    /// The body's language; prose, such as a prompt, has none and wraps by word.
    pub filetype: Option<&'static str>,
    pub body: String,
    pub output: Option<String>,
    pub failed: bool,
}

/// Opens the dialog for `given`, such as an automation's script and last output. Escape runs `back`.
pub fn show_given(tui: &Tui, given: Given, back: Rc<dyn Fn()>) {
    let text = given.output.filter(|text| !text.trim().is_empty());
    let shown = Shown {
        highlighted: text.as_deref().and_then(highlighted),
        code: Some(given.body).filter(|body| !body.is_empty()).map(Rc::new),
        text,
        failed: given.failed,
        completed: true,
        status: given.status,
        title: given.title,
        label: given.label,
        filetype: given.filetype,
    };
    let live = Live {
        snapshot: RefCell::new(None),
        given: Some(shown),
        back: Some(back),
        copied: Cell::new(None),
        draw: RefCell::default(),
    };
    open(tui, live);
}

fn open(tui: &Tui, live: Live) -> Weak<Live> {
    let live = Rc::new(live);
    let handle = Rc::downgrade(&live);
    let weak = tui.weak();
    let keep = live.clone();
    tui.dialogs.replace(
        move |cx| view(cx, weak.clone(), &live, cx.theme.page()),
        Some(Box::new(move || drop(keep))),
        DialogOptions::new(DialogSize::XLarge).key("execute"),
    );
    tui.dialogs.set_centered(true);
    handle
}

fn view(cx: &Rc<DialogCx>, tui: Weak<Tui>, live: &Rc<Live>, page: Theme) -> View {
    let app = &cx.app;
    let syntax = opencode_ui::code::syntax_theme(&page);
    let max_height = (u32::from(app.size().1) * 7 / 10).saturating_sub(6).max(3);

    let copy: Rc<dyn Fn(Copied)> = {
        let (tui, live) = (tui.clone(), Rc::downgrade(live));
        Rc::new(move |kind| {
            let (Some(tui), Some(live)) = (tui.upgrade(), live.upgrade()) else { return };
            let Some(text) = live.copy_text(kind) else { return };
            if !crate::features::selection::put(&tui.app, text.as_str()) {
                tui.toasts.error("Failed to copy to clipboard");
                return;
            }
            live.copied.set(Some(kind));
            // A footer action runs inside the footer it replaces, so the redraw waits.
            let live = Rc::downgrade(&live);
            tui.app.defer(bind!(live, |live, _| live.redraw(Draw::Footer)));
        })
    };

    let (label, title) = live.given.as_ref().map_or(("Code", "execute"), |shown| (shown.label, shown.title.as_str()));
    let title =
        Text::new(app, title).fg(cx.theme.text.base).bold().grow(1.0).min_width(0).wrap(WrapMode::None).truncate(true);
    let status = Text::new(app, "").shrink(0.0);
    let head = header(
        cx,
        HeaderProps {
            title_view: Some(View::new(app).row().gap(2).grow(1.0).min_width(0).child(&title).child(&status).as_any()),
            gap: Some(2),
            on_close: live.back.clone(),
            ..HeaderProps::default()
        },
    );
    let scroll = cx.scroll_box().scrollbars(false);
    let body = View::new(app)
        .bg(page.background.raised.high)
        .margin_edge(Edge::Left, -(DIALOG_INSET as i32))
        .margin_edge(Edge::Right, -(DIALOG_INSET as i32))
        .child(&scroll);
    let foot = View::new(app);

    let draw: Rc<dyn Fn(Draw)> = {
        let (cx, live) = (Rc::downgrade(cx), Rc::downgrade(live));
        let (scroll, foot, copy) = (scroll.clone(), foot.clone(), copy.clone());
        // Scoped to this dialog build, including its page and syntax theme.
        let code_pane = RefCell::new(None);
        Rc::new(move |region| {
            let (Some(cx), Some(live)) = (cx.upgrade(), live.upgrade()) else { return };
            if matches!(region, Draw::All) {
                let shown = live.shown();
                status.set_text(shown.status.clone());
                status.fg(if shown.failed { cx.theme.text.feedback.error.base } else { cx.theme.text.muted });
                let width = cx
                    .dialogs
                    .size()
                    .width()
                    .min(u32::from(cx.width()).saturating_sub(2))
                    .saturating_sub(2 * DIALOG_INSET)
                    .max(20) as usize;
                let digits = shown.digits();
                scroll.height(shown.height(width, digits, max_height as usize) as u32);
                scroll.content_view().clear();
                scroll.content_view().add(&content(
                    &cx.app,
                    &page,
                    &syntax,
                    &shown,
                    width,
                    digits,
                    &mut code_pane.borrow_mut(),
                ));
            }
            foot.clear();
            foot.add(&footer(
                &cx,
                FooterProps {
                    primary: [
                        (Copied::Code, format!("copy {}", label.to_lowercase()), "c"),
                        (Copied::Output, "copy output".to_owned(), "o"),
                    ]
                    .into_iter()
                    .map(|(kind, title, key)| {
                        let mut action = if live.copied.get() == Some(kind) {
                            let mut action = FooterAction::new("✓ copied");
                            action.color = Some(cx.theme.text.feedback.success.base);
                            action
                        } else {
                            FooterAction::new(title).key(key)
                        };
                        let copy = copy.clone();
                        action.on_trigger = Some(Rc::new(move || copy(kind)));
                        action
                    })
                    .collect(),
                    ..FooterProps::default()
                },
            ));
        })
    };
    *live.draw.borrow_mut() = Some(draw.clone());
    draw(Draw::All);
    cx.keep_scroll(&scroll);

    let copy_command = |kind: Copied| {
        let copy = copy.clone();
        move |_: Option<&str>, _: Option<&KeyEvent>| copy(kind)
    };
    let [up, down, previous, next] =
        super::scroll_steps(&scroll, ["up", "down"], "Execute", move || f64::from(max_height));
    let [home, end] = super::scroll_edges(&scroll, "Execute");
    cx.layer(KeymapLayer::new(vec![
        up.title("Scroll up"),
        down.title("Scroll down"),
        previous.title("Previous page"),
        next.title("Next page"),
        home.title("Scroll to code"),
        end.title("Scroll to output"),
        TuiCommand::inline("c", copy_command(Copied::Code))
            .title(format!("Copy {}", label.to_lowercase()))
            .group("Execute"),
        TuiCommand::inline("o", copy_command(Copied::Output)).title("Copy output").group("Execute"),
    ]));
    if let Some(back) = live.back.clone() {
        cx.layer(KeymapLayer::new(vec![
            TuiCommand::inline("escape", move |_, _| back()).title("Back").group("Dialog"),
        ]));
    }

    opencode_ui::dialog::layout_view(cx, &head, &body, Some(&foot), DIALOG_INSET, 0)
}

#[derive(Clone)]
struct Shown {
    title: String,
    /// The body's heading and language.
    label: &'static str,
    filetype: Option<&'static str>,
    code: Option<Rc<String>>,
    text: Option<String>,
    /// The output split into its JSON result and the warnings and logs after it.
    highlighted: Option<(String, Option<std::ops::Range<usize>>)>,
    failed: bool,
    completed: bool,
    status: String,
}

impl Shown {
    fn new(snapshot: &Snapshot) -> Self {
        let text = snapshot.cleaned_output();
        let (status, failed, completed) = snapshot.phase.caption();
        Self {
            title: "execute".to_owned(),
            label: "Code",
            filetype: Some("typescript"),
            highlighted: text.as_deref().and_then(highlighted),
            code: snapshot.code.clone(),
            text,
            failed,
            completed,
            status,
        }
    }

    fn highlighted_output(&self) -> Option<(&str, Option<&str>)> {
        let (json, tail) = self.highlighted.as_ref()?;
        let tail = tail.as_ref().and_then(|range| self.text.as_deref()?.get(range.clone()));
        Some((json.as_str(), tail))
    }

    fn digits(&self) -> usize {
        let lines = |text: Option<&str>| text.map_or(0, |text| memchr::memchr_iter(b'\n', text.as_bytes()).count() + 1);
        let longest = lines(self.code.as_deref().map(String::as_str))
            .max(lines(self.highlighted.as_ref().map(|(json, _)| json.as_str())))
            .max(1);
        longest.ilog10() as usize + 1
    }

    /// The scroll box's capped viewport height, not the entire scrollable content.
    fn height(&self, width: usize, digits: usize, cap: usize) -> usize {
        let code_width = width.saturating_sub(digits + 1).max(1);
        let mut height = 5.min(cap);
        let mut add = |text, width, min| {
            let room = cap - height;
            if room != 0 {
                height += wrapped_rows(text, width, room).max(min);
            }
        };
        add(self.code.as_deref().map(String::as_str), code_width, 1);
        match self.highlighted_output() {
            Some((json, rest)) => {
                add(Some(json), code_width, 0);
                add(rest, code_width, 0);
            }
            None => add(self.text.as_deref(), width, 1),
        }
        height
    }
}

fn tool_code(state: &SessionMessageAssistantToolState) -> Option<&str> {
    ToolInput::of(state).get("code").non_empty()
}

/// Exactly the data the Execute dialog uses. Nested calls, inputs other than code, file
/// attachments and change metadata stay in the transcript instead of being cloned into the dialog.
pub(crate) struct Snapshot {
    code: Option<Rc<String>>,
    output: Option<String>,
    phase: Phase,
}

impl Snapshot {
    pub(crate) fn capture(part: &SessionMessageAssistantTool) -> Self {
        Self::project(&part.state, Phase::of(part))
    }

    fn project(state: &SessionMessageAssistantToolState, phase: Phase) -> Self {
        Self { code: tool_code(state).map(|code| Rc::new(code.to_owned())), output: Self::output(state), phase }
    }

    fn output(state: &SessionMessageAssistantToolState) -> Option<String> {
        match state {
            SessionMessageAssistantToolState::Error(state) => Some(state.error.message.clone()),
            SessionMessageAssistantToolState::Completed(state) => {
                Some(text::joined(&state.content, Files::Omit).into_owned())
            }
            _ => None,
        }
    }

    /// A phase/output change does not replace the exact immutable code owner.
    fn refresh(&mut self, state: &SessionMessageAssistantToolState, phase: Phase) -> bool {
        let code = tool_code(state);
        let same_code = self.code.as_deref().map(String::as_str) == code;
        let same_output = match state {
            SessionMessageAssistantToolState::Error(state) => {
                self.output.as_deref() == Some(state.error.message.as_str())
            }
            SessionMessageAssistantToolState::Completed(state) => {
                self.output.as_deref().is_some_and(|shown| text::matches_join(&state.content, Files::Omit, shown))
            }
            _ => self.output.is_none(),
        };
        if self.phase == phase && same_code && same_output {
            return false;
        }
        if !same_code {
            self.code = code.map(|code| Rc::new(code.to_owned()));
        }
        if !same_output {
            self.output = Self::output(state);
        }
        self.phase = phase;
        true
    }

    fn cleaned_output(&self) -> Option<String> {
        let raw = self.output.as_deref()?;
        let raw = if matches!(self.phase, Phase::Finished { completed: true, .. }) { raw.trim() } else { raw };
        Some(strip_ansi_sequences(raw)).filter(|text| !text.is_empty())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Receiving,
    Running { failed: bool },
    Finished { failed: bool, completed: bool, took_ms: Option<f64> },
}

impl Phase {
    fn of(part: &SessionMessageAssistantTool) -> Self {
        use SessionMessageAssistantToolState::*;
        let (failed, completed) = match &part.state {
            Streaming(_) => return Self::Receiving,
            Running(state) => return Self::Running { failed: state.metadata.get("error") == Some(&Value::Bool(true)) },
            Error(_) => (true, false),
            Completed(state) => {
                (state.metadata.as_ref().and_then(|data| data.get("error")) == Some(&Value::Bool(true)), true)
            }
            Unknown(state) => {
                let failed = state
                    .get("status")
                    .and(state.get("metadata"))
                    .and_then(Value::as_object)
                    .and_then(|data| data.get("error"))
                    == Some(&Value::Bool(true));
                (failed, false)
            }
        };
        let took_ms =
            part.time.completed.filter(|&end| end != 0.0).map(|end| end - part.time.ran.unwrap_or(part.time.created));
        Self::Finished { failed, completed, took_ms }
    }

    fn caption(self) -> (String, bool, bool) {
        match self {
            Self::Receiving => ("Receiving code…".to_owned(), false, false),
            Self::Running { failed } => ("Running".to_owned(), failed, false),
            Self::Finished { failed, completed, took_ms } => {
                let prefix = if failed { "Failed" } else { "Completed" };
                let status = took_ms.map_or_else(|| prefix.to_owned(), |ms| format!("{prefix} · {}", duration(ms)));
                (status, failed, completed)
            }
        }
    }
}

/// The previous code pane belongs to this view build's page and syntax theme.
/// The weak String owner retains only the RC header when the code changes, not its buffer.
struct CodePane {
    source: Option<Weak<String>>,
    label: &'static str,
    filetype: Option<&'static str>,
    width: usize,
    digits: usize,
    view: View,
}

impl CodePane {
    fn matches(&self, shown: &Shown, width: usize, digits: usize) -> bool {
        self.width == width
            && self.digits == digits
            && self.label == shown.label
            && self.filetype == shown.filetype
            && match (&self.source, &shown.code) {
                (Some(old), Some(code)) => old.upgrade().is_some_and(|old| Rc::ptr_eq(&old, code)),
                (None, None) => true,
                _ => false,
            }
    }
}

fn code_pane(
    app: &App,
    theme: &Theme,
    syntax: &Arc<SyntaxTheme>,
    shown: &Shown,
    width: usize,
    digits: usize,
    previous: &mut Option<CodePane>,
) -> View {
    if let Some(pane) = previous.as_ref().filter(|pane| pane.matches(shown, width, digits)) {
        return pane.view.clone();
    }
    // The old pane has already been detached by the caller. Release its
    // widget handles before constructing a replacement.
    *previous = None;
    let code_width = width.saturating_sub(digits + 1).max(1);
    let code = View::new(app).column().child(&Text::new(app, shown.label).fg(theme.text.muted).bold());
    match (&shown.code, shown.filetype) {
        (Some(value), Some(filetype)) => {
            code.add(&guttered(app, theme, syntax, value.as_str(), filetype, digits, code_width))
        }
        (Some(value), None) => {
            code.add(&Text::new(app, value.as_str().to_owned()).fg(theme.text.base).wrap(WrapMode::Word))
        }
        (None, _) => code.add(&Text::new(app, "Waiting for code…").fg(theme.text.muted)),
    };
    *previous = Some(CodePane {
        source: shown.code.as_ref().map(Rc::downgrade),
        label: shown.label,
        filetype: shown.filetype,
        width,
        digits,
        view: code.clone(),
    });
    code
}

fn content(
    app: &App,
    theme: &Theme,
    syntax: &Arc<SyntaxTheme>,
    shown: &Shown,
    width: usize,
    digits: usize,
    previous_code: &mut Option<CodePane>,
) -> View {
    let code_width = width.saturating_sub(digits + 1).max(1);
    // The outer subtree is still removed from the scrollbox before every draw,
    // preserving its previous selection, focus and pointer-capture clearing.
    let code = code_pane(app, theme, syntax, shown, width, digits, previous_code);
    let heading = |label: &str| Text::new(app, label).fg(theme.text.muted).bold();
    let output = View::new(app).column().child(&heading("Output"));
    let text_fg = if shown.failed { theme.text.feedback.error.base } else { theme.text.base };
    match shown.highlighted_output() {
        Some((json, rest)) => {
            output.add(&guttered(app, theme, syntax, json, "json", digits, code_width));
            if let Some(rest) = rest {
                output.add(
                    &View::new(app)
                        .padding_edge(Edge::Left, (digits + 1) as u32)
                        .child(&Text::new(app, rest.to_owned()).fg(text_fg).wrap(WrapMode::Word)),
                );
            }
        }
        None => {
            let (text, fg) = match &shown.text {
                Some(text) => (text.clone(), text_fg),
                None if shown.completed => ("No output".to_owned(), theme.text.muted),
                None => ("Waiting for output…".to_owned(), theme.text.muted),
            };
            output.add(&Text::new(app, text).fg(fg).wrap(WrapMode::Word));
        }
    }
    View::new(app).column().gap(1).padding_x(DIALOG_INSET).padding_y(1).child(&code).child(&output)
}

/// `GutteredCode`: highlighted code, wrapped by character, after one left-aligned gutter of line numbers
/// that leaves continuation rows unnumbered.
pub(crate) fn guttered(
    app: &App,
    theme: &Theme,
    syntax: &Arc<SyntaxTheme>,
    content: &str,
    filetype: &str,
    digits: usize,
    width: usize,
) -> View {
    let gutter = gutter_text(content, digits, width);
    let code = opencode_ui::code::view(app, theme, syntax, Some(filetype), content)
        .wrap(WrapMode::Char)
        .grow(1.0)
        .shrink(1.0)
        .min_width(0);
    View::new(app)
        .row()
        .gap(1)
        .width(Length::Percent(100.0))
        .child(&Text::new(app, gutter).fg(theme.text.muted).shrink(0.0).width(digits as u32))
        .child(&code)
}

fn gutter_text(content: &str, digits: usize, width: usize) -> String {
    use std::fmt::Write as _;

    let blank = " ".repeat(digits);
    let mut gutter = String::new();
    for (index, line) in content.split('\n').enumerate() {
        if index != 0 {
            gutter.push('\n');
        }
        let number = index + 1;
        // Keep incremental padding for wide columns, so a large single push
        // does not change how the gutter buffer grows.
        if digits > 8 {
            let _ = write!(gutter, "{number:<digits$}");
        } else {
            append_gutter_number(&mut gutter, number, &blank);
        }
        let continuation = line.chars().count().div_ceil(width).max(1) - 1;
        for _ in 0..continuation {
            gutter.push('\n');
            gutter.push_str(&blank);
        }
    }
    gutter
}

/// Write a decimal line number, then pad from the existing blank continuation row.
fn append_gutter_number(gutter: &mut String, mut number: usize, blank: &str) {
    let mut digits = [0; usize::MAX.ilog10() as usize + 1];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (number % 10) as u8;
        number /= 10;
        if number == 0 {
            break;
        }
    }
    let number = std::str::from_utf8(&digits[start..]).expect("decimal digits are ASCII");
    gutter.push_str(number);
    gutter.push_str(&blank[..blank.len().saturating_sub(number.len())]);
}

/// `highlightedOutput` (`formatExecuteOutput`): a JSON result, indented because code mode returns it compact,
/// optionally followed by `Warnings:` and `Logs:` sections.
fn highlighted(text: &str) -> Option<(String, Option<std::ops::Range<usize>>)> {
    if !text.starts_with('{') && !text.starts_with('[') {
        return None;
    }
    let end = json_end(text);
    let json = serde_json::from_str::<Value>(&text[..end]).ok()?;
    let tail = text[end..].trim_start();
    let rest = tail.trim_end();
    let start = text.len() - tail.len();
    Some((opencode_local::jsonc::stringify_pretty(&json), (!rest.is_empty()).then_some(start..start + rest.len())))
}

fn json_end(text: &str) -> usize {
    // Code mode normally emits compact JSON. Both trailers start with a
    // newline; neither search needs to traverse the JSON before the first LF.
    let tail = if text.len() >= 256 {
        let Some(first) = text.find('\n') else { return text.len() };
        &text[first..]
    } else {
        text
    };
    let end =
        ["\n\nWarnings:\n", "\n\nLogs:\n"].iter().filter_map(|marker| tail.find(marker)).min().unwrap_or(tail.len());
    text.len() - tail.len() + end
}

fn wrapped_rows(text: Option<&str>, width: usize, cap: usize) -> usize {
    let Some(text) = text.filter(|text| !text.is_empty()) else { return 0 };
    let width = width.max(1);
    // A row fits at most `width` four-byte scalars, plus a newline.
    // Fewer than `cap` rows cannot hold this many bytes: the last row
    // has no newline separator.
    let bytes_per_row = width.saturating_mul(4).saturating_add(1);
    if text.len() >= bytes_per_row.saturating_mul(cap.saturating_sub(1)) {
        return cap;
    }
    let mut rows = 0;
    for line in text.split('\n') {
        let next = line.chars().count().div_ceil(width).max(1);
        if next >= cap - rows {
            return cap;
        }
        rows += next;
    }
    rows
}

#[cfg(test)]
mod sizing_tests {
    use super::*;

    #[test]
    fn capped_row_bound_preserves_utf8_and_trailing_empty_lines() {
        let below = format!("{}\n{}", "🙂".repeat(5), "🙂".repeat(5));
        assert_eq!(wrapped_rows(Some(&below), 5, 3), 2);
        assert_eq!(wrapped_rows(Some(&format!("{below}\n")), 5, 3), 3);
        assert_eq!(wrapped_rows(Some(&format!("{below}x")), 5, 3), 3);
        assert_eq!(wrapped_rows(Some(&"x".repeat(65_000)), 88, 12), 12);
        assert_eq!(wrapped_rows(Some("not empty"), usize::MAX, 13), 1);
        assert_eq!(wrapped_rows(Some("hello"), 0, 0), 0);
        assert_eq!(wrapped_rows(Some(""), 0, 1), 0);
    }

    #[test]
    fn gutter_numbers_and_continuation_rows_keep_original_padding() {
        assert_eq!(gutter_text("x\nÉ🧪\n\nz", 3, 1), "1  \n2  \n   \n3  \n4  ");
        let text = "\n".repeat(101);
        for digits in [0, 1, 2, 3, 8, 9, 32] {
            let expected = (1..=102).map(|number| format!("{number:<digits$}")).collect::<Vec<_>>().join("\n");
            assert_eq!(gutter_text(&text, digits, 60), expected);
        }
        for number in [1, 9, 10, 99, 100, 999, 1000, usize::MAX] {
            let mut actual = String::new();
            append_gutter_number(&mut actual, number, "     ");
            assert_eq!(actual, format!("{number:<5}"));
        }
    }

    #[test]
    fn execute_draws_share_the_captured_code() {
        let code = Rc::new("// пример 🦀\r\n".repeat(4096));
        let snapshot = Snapshot {
            code: Some(Rc::clone(&code)),
            output: Some("unchanged result".to_owned()),
            phase: Phase::Running { failed: false },
        };
        for shown in [Shown::new(&snapshot), Shown::new(&snapshot)] {
            assert!(Rc::ptr_eq(shown.code.as_ref().unwrap(), &code));
            assert_eq!(shown.text.as_deref(), Some("unchanged result"));
            assert_eq!(shown.status, "Running");
        }
    }

    #[test]
    fn execute_copy_retains_the_exact_code_owner_without_a_snapshot_borrow() {
        let code = Rc::new("const a = 'α';\r\n".repeat(20_000));
        let live = Live {
            snapshot: RefCell::new(Some(Snapshot {
                code: Some(code.clone()),
                output: Some(" \u{1b}[32mresult\u{1b}[0m \n".into()),
                phase: Phase::Finished { failed: false, completed: true, took_ms: None },
            })),
            given: None,
            back: None,
            copied: Cell::new(None),
            draw: RefCell::default(),
        };
        let copied = live.copy_text(Copied::Code).unwrap();
        assert_eq!(copied.as_str().as_ptr(), code.as_ptr());
        assert_eq!(copied.as_str(), code.as_str());
        // A callback may refresh the snapshot while the copy action retains
        // the exact pre-callback text; no cell borrow may remain across it.
        live.snapshot.borrow_mut().as_mut().unwrap().code = Some(Rc::new("updated".into()));
        assert_eq!(copied.as_str(), code.as_str());
        assert_eq!(live.copy_text(Copied::Code).unwrap().as_str(), "updated");
        drop(copied);
        assert_eq!(Rc::strong_count(&code), 1);
        assert_eq!(live.copy_text(Copied::Output).unwrap().as_str(), "result");
        live.snapshot.borrow_mut().take();
        assert!(live.copy_text(Copied::Code).is_none());
        assert!(live.copy_text(Copied::Output).is_none());
    }

    #[test]
    fn execute_refresh_keeps_only_the_exact_code_owner() {
        let state = |code: &str, output: Option<&str>, failed| {
            serde_json::from_value::<SessionMessageAssistantToolState>(if let Some(output) = output {
                json!({"status": "completed", "input": {"code": code}, "metadata": {"error": failed},
                    "content": [{"type": "text", "text": output}]})
            } else {
                json!({"status": "running", "input": {"code": code}, "metadata": {"error": failed}})
            })
            .unwrap()
        };
        let running = Phase::Running { failed: false };
        let finished = Phase::Finished { failed: false, completed: true, took_ms: Some(12.0) };
        let code = "const a = 'α'".repeat(2048);
        let mut snapshot = Snapshot::project(&state(&code, None, false), running);
        let owner = Rc::downgrade(snapshot.code.as_ref().unwrap());
        assert!(!snapshot.refresh(&state(&code, None, false), running));
        assert!(snapshot.refresh(&state(&code, Some("result"), false), finished));
        assert!(Weak::ptr_eq(&owner, &Rc::downgrade(snapshot.code.as_ref().unwrap())));
        assert_eq!(snapshot.output.as_deref(), Some("result"));
        let revised = code.replacen('α', "β", 1);
        assert_eq!(code.len(), revised.len());
        assert!(snapshot.refresh(&state(&revised, Some("result"), false), finished));
        assert!(owner.upgrade().is_none());
        assert_eq!(snapshot.code.as_deref().map(String::as_str), Some(revised.as_str()));
        assert_eq!(snapshot.output.as_deref(), Some("result"));
    }

    #[test]
    fn execute_code_pane_reuses_only_exact_source_and_geometry() {
        let app = opentui::testing::TestApp::new(100, 35);
        let theme =
            opencode_ui::theme::Catalog::default().load("opencode", opencode_ui::theme::ThemeMode::Dark).unwrap().theme;
        let syntax = opencode_ui::code::syntax_theme(&theme);
        let owner = Rc::new(String::from("let a = 1;"));
        let mut shown = Shown {
            title: "execute".to_owned(),
            label: "Code",
            filetype: Some("typescript"),
            code: Some(owner.clone()),
            text: None,
            highlighted: None,
            failed: false,
            completed: false,
            status: "Running".to_owned(),
        };
        let mut previous = None;
        let first = code_pane(&app, &theme, &syntax, &shown, 90, 1, &mut previous).element().id();
        shown.text = Some("new output".to_owned());
        let updated = code_pane(&app, &theme, &syntax, &shown, 90, 1, &mut previous).element().id();
        assert_eq!(first, updated);
        let narrow = code_pane(&app, &theme, &syntax, &shown, 80, 1, &mut previous).element().id();
        assert_ne!(updated, narrow);
        let wide_gutter = code_pane(&app, &theme, &syntax, &shown, 80, 2, &mut previous).element().id();
        assert_ne!(narrow, wide_gutter);
        shown.code = Some(Rc::new("let a = 2;".to_owned()));
        let revised = code_pane(&app, &theme, &syntax, &shown, 80, 2, &mut previous).element().id();
        assert_ne!(wide_gutter, revised);
    }

    #[test]
    fn gutter_digits_count_empty_lines_and_decimal_boundaries() {
        let mut shown = Shown {
            title: String::new(),
            label: "Code",
            filetype: None,
            code: None,
            text: None,
            highlighted: None,
            failed: false,
            completed: true,
            status: String::new(),
        };
        assert_eq!(shown.digits(), 1);
        for (lines, digits) in [(1, 1), (9, 1), (10, 2), (99, 2), (100, 3), (1000, 4), (10_000, 5)] {
            shown.code = Some(Rc::new("\r\n".repeat(lines - 1)));
            shown.highlighted = Some(("{}".into(), None));
            assert_eq!(shown.digits(), digits);
            shown.highlighted = Some(("\n".repeat(lines), None));
            let more = if matches!(lines, 9 | 99) { digits + 1 } else { digits };
            assert_eq!(shown.digits(), more);
        }
    }
}
