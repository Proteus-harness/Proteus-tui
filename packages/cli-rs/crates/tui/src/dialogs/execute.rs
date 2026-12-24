//! Code-mode execution details and nested tool calls.

use std::borrow::Cow;
use std::sync::Arc;

use opencode_api::generated::{SessionMessageAssistantTool, SessionMessageAssistantToolState};
use opencode_ui::dialog::{DIALOG_INSET, DialogCx, FooterAction, FooterProps, footer};
use opencode_ui::tool_info::{ToolInput, tool_metadata};
use opentui::syntax::SyntaxTheme;

use opencode_ui::locale::duration;
use opentui::input::strip_ansi_sequences;

use crate::prelude::*;
use crate::routes::session::tools::text::{self, Files};

pub struct Live {
    part: RefCell<Option<SessionMessageAssistantTool>>,
    /// A body and output given whole, such as an automation's, shown in place of the tool call's.
    given: Option<Shown>,
    /// What escape and the close label run in place of closing, to go back to the dialog this one opened from.
    back: Option<Rc<dyn Fn()>>,
    copied: Cell<Option<Copied>>,
    draw: RefCell<Option<Rc<dyn Fn()>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Copied {
    Code,
    Output,
}

impl Live {
    pub fn set(&self, part: SessionMessageAssistantTool) {
        self.set_part(Cow::Owned(part));
    }

    pub(crate) fn set_borrowed(&self, part: &SessionMessageAssistantTool) {
        self.set_part(Cow::Borrowed(part));
    }

    fn set_part(&self, part: Cow<'_, SessionMessageAssistantTool>) {
        if self.part.borrow().as_ref() == Some(part.as_ref()) {
            return;
        }
        *self.part.borrow_mut() = Some(part.into_owned());
        self.redraw();
    }

    fn shown(&self) -> Cow<'_, Shown> {
        if let Some(given) = &self.given {
            return Cow::Borrowed(given);
        }
        let part = self.part.borrow();
        let part = part.as_ref().expect("a dialog holds a tool call or a given body");
        Cow::Owned(Shown::new(part))
    }

    fn redraw(&self) {
        let draw = self.draw.borrow().clone();
        if let Some(draw) = draw {
            draw();
        }
    }
}

/// Opens the dialog for `part` in place of any open dialog. The handle lives while the dialog is open.
pub fn show(tui: &Tui, part: SessionMessageAssistantTool) -> Weak<Live> {
    open(
        tui,
        Live {
            part: RefCell::new(Some(part)),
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
        code: Some(given.body).filter(|body| !body.is_empty()),
        text,
        failed: given.failed,
        completed: true,
        status: given.status,
        title: given.title,
        label: given.label,
        filetype: given.filetype,
    };
    let live = Live {
        part: RefCell::new(None),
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
            let shown = live.shown();
            let Some(text) = (match kind {
                Copied::Code => shown.code.as_deref(),
                Copied::Output => shown.text.as_deref(),
            }) else {
                return;
            };
            if !crate::features::selection::put(&tui.app, text) {
                tui.toasts.error("Failed to copy to clipboard");
                return;
            }
            live.copied.set(Some(kind));
            // A footer action runs inside the footer it replaces, so the redraw waits.
            let live = Rc::downgrade(&live);
            tui.app.defer(bind!(live, |live, _| live.redraw()));
        })
    };

    let (label, title) = {
        let shown = live.shown();
        (shown.label, shown.title.clone())
    };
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

    let draw: Rc<dyn Fn()> = {
        let (cx, live) = (Rc::downgrade(cx), Rc::downgrade(live));
        let (status, scroll, foot, copy) = (status.clone(), scroll.clone(), foot.clone(), copy.clone());
        Rc::new(move || {
            let (Some(cx), Some(live)) = (cx.upgrade(), live.upgrade()) else { return };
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
            scroll.height(shown.height(width).min(max_height as usize) as u32);
            scroll.content_view().clear();
            scroll.content_view().add(&content(&cx.app, &page, &syntax, &shown, width));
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
    draw();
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
    code: Option<String>,
    text: Option<String>,
    /// The output split into its JSON result and the warnings and logs after it.
    highlighted: Option<(String, Option<std::ops::Range<usize>>)>,
    failed: bool,
    completed: bool,
    status: String,
}

impl Shown {
    fn new(part: &SessionMessageAssistantTool) -> Self {
        let state = &part.state;
        let code = ToolInput::of(state).get("code").non_empty().map(str::to_owned);
        let text = match state {
            SessionMessageAssistantToolState::Error(state) => {
                Some(strip_ansi_sequences(&state.error.message)).filter(|text| !text.is_empty())
            }
            SessionMessageAssistantToolState::Completed(state) => {
                Some(strip_ansi_sequences(text::joined(&state.content, Files::Omit).trim()))
                    .filter(|text| !text.is_empty())
            }
            _ => None,
        };
        let failed = match state {
            SessionMessageAssistantToolState::Error(_) => true,
            SessionMessageAssistantToolState::Streaming(_) => false,
            state => tool_metadata(state).get("error") == Some(&Value::Bool(true)),
        };
        let took = part
            .time
            .completed
            .filter(|completed| *completed != 0.0)
            .map(|completed| format!(" · {}", duration(completed - part.time.ran.unwrap_or(part.time.created))))
            .unwrap_or_default();
        let status = match state {
            SessionMessageAssistantToolState::Streaming(_) => "Receiving code…".to_owned(),
            SessionMessageAssistantToolState::Running(_) => "Running".to_owned(),
            _ if failed => format!("Failed{took}"),
            _ => format!("Completed{took}"),
        };
        Self {
            title: "execute".to_owned(),
            label: "Code",
            filetype: Some("typescript"),
            highlighted: text.as_deref().and_then(highlighted),
            code,
            text,
            failed,
            completed: matches!(state, SessionMessageAssistantToolState::Completed(_)),
            status,
        }
    }

    fn highlighted_output(&self) -> Option<(&str, Option<&str>)> {
        let (json, tail) = self.highlighted.as_ref()?;
        let tail = tail.as_ref().and_then(|range| self.text.as_deref()?.get(range.clone()));
        Some((json.as_str(), tail))
    }

    fn digits(&self) -> usize {
        let lines = |text: Option<&str>| text.map_or(0, |text| text.split('\n').count());
        lines(self.code.as_deref())
            .max(lines(self.highlighted.as_ref().map(|(json, _)| json.as_str())))
            .max(1)
            .to_string()
            .len()
    }

    /// The scroll box's height before the dialog's cap: code and JSON wrap by character, so it is known.
    fn height(&self, width: usize) -> usize {
        let code_width = width.saturating_sub(self.digits() + 1).max(1);
        let output = match self.highlighted_output() {
            Some((json, rest)) => wrapped_rows(Some(json), code_width) + wrapped_rows(rest, code_width),
            None => wrapped_rows(self.text.as_deref(), width).max(1),
        };
        wrapped_rows(self.code.as_deref(), code_width).max(1) + output + 5
    }
}

fn content(app: &App, theme: &Theme, syntax: &Arc<SyntaxTheme>, shown: &Shown, width: usize) -> View {
    let digits = shown.digits();
    let code_width = width.saturating_sub(digits + 1).max(1);
    let heading = |label: &str| Text::new(app, label).fg(theme.text.muted).bold();
    let code = View::new(app).column().child(&heading(shown.label));
    match (&shown.code, shown.filetype) {
        (Some(value), Some(filetype)) => code.add(&guttered(app, theme, syntax, value, filetype, digits, code_width)),
        (Some(value), None) => code.add(&Text::new(app, value.clone()).fg(theme.text.base).wrap(WrapMode::Word)),
        (None, _) => code.add(&Text::new(app, "Waiting for code…").fg(theme.text.muted)),
    };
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
        let _ = write!(gutter, "{:<digits$}", index + 1);
        let continuation = line.chars().count().div_ceil(width).max(1) - 1;
        for _ in 0..continuation {
            gutter.push('\n');
            gutter.push_str(&blank);
        }
    }
    gutter
}

/// `highlightedOutput` (`formatExecuteOutput`): a JSON result, indented because code mode returns it compact,
/// optionally followed by `Warnings:` and `Logs:` sections.
fn highlighted(text: &str) -> Option<(String, Option<std::ops::Range<usize>>)> {
    if !text.starts_with('{') && !text.starts_with('[') {
        return None;
    }
    let end =
        ["\n\nWarnings:\n", "\n\nLogs:\n"].iter().filter_map(|marker| text.find(marker)).min().unwrap_or(text.len());
    let json = serde_json::from_str::<Value>(&text[..end]).ok()?;
    let tail = text[end..].trim_start();
    let rest = tail.trim_end();
    let start = text.len() - tail.len();
    Some((opencode_local::jsonc::stringify_pretty(&json), (!rest.is_empty()).then_some(start..start + rest.len())))
}

fn wrapped_rows(text: Option<&str>, width: usize) -> usize {
    let Some(text) = text.filter(|text| !text.is_empty()) else { return 0 };
    text.split('\n').map(|line| line.chars().count().div_ceil(width.max(1)).max(1)).sum()
}
