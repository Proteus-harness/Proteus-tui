//! Transcript rows for running, queued, and completed compactions.

use opencode_api::generated::{SessionMessageCompaction, TokenUsageInfo};
use opencode_ui::motion::Spinner;
use opentui::widget::Markdown;

use super::super::find::FindPartId;
use super::super::find_view::FindMarkdown;
use super::list::Context;
use crate::features::session_links::{self, Links};
use crate::prelude::*;

pub struct Compaction {
    root: View,
    left: View,
    label: View,
    right: View,
    body: View,
    markdown: Markdown,
    _links: Rc<Links>,
    find: FindMarkdown,
    header: RefCell<Option<Header>>,
    stale: Cell<bool>,
}

#[derive(PartialEq)]
struct Header {
    status: Status,
    title: &'static str,
    usage: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl Compaction {
    pub fn new(cx: &Context<'_>) -> Self {
        let (left, label, right) = rule(cx);
        let markdown = opencode_ui::markdown::view(cx.app, cx.theme, cx.syntax, cx.renderers, cx.conceal, true);
        let links = session_links::attach(cx.tui, &markdown, cx.renderers);
        let body =
            View::new(cx.app).padding_edge(Edge::Top, 1).padding_edge(Edge::Left, 3).visible(false).child(&markdown);
        let line = View::new(cx.app).row().align_items(Align::Center).child(&left).child(&label).child(&right);
        let root = View::new(cx.app).column().shrink(0.0).child(&line).child(&body);
        Self {
            root,
            left,
            label,
            right,
            body,
            markdown,
            _links: links,
            find: FindMarkdown::default(),
            header: RefCell::default(),
            stale: Cell::new(false),
        }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        let colors = opencode_ui::markdown::view_colors(cx.theme, cx.syntax);
        opencode_ui::markdown::restyle(&self.markdown, cx.theme, colors, cx.syntax);
        self.stale.set(true);
    }

    pub fn update(&self, cx: &Context<'_>, message_id: &str, message: &SessionMessageCompaction) {
        let (status, tokens, native) = match message {
            SessionMessageCompaction::Running(_) => (Status::Running, None, false),
            SessionMessageCompaction::Completed(done) => (
                Status::Completed,
                done.tokens.as_ref(),
                done.native.as_ref().is_some_and(|native| native.get("messages").is_some_and(truthy)),
            ),
            SessionMessageCompaction::Failed(failed) if failed.error.r#type == "aborted" => {
                (Status::Cancelled, failed.tokens.as_ref(), false)
            }
            SessionMessageCompaction::Failed(failed) => (Status::Failed, failed.tokens.as_ref(), false),
            SessionMessageCompaction::Unknown(_) => return,
        };
        let title = if native { "Provider compaction" } else { "Compaction" };
        let header = Header { status, title, usage: tokens.and_then(usage) };
        self.markdown.conceal(cx.conceal);
        if self.stale.replace(false) || self.header.borrow().as_ref() != Some(&header) {
            let theme = cx.theme;
            let color = if status == Status::Failed { theme.text.feedback.error.base } else { theme.text.muted };
            self.left.border_color(color);
            self.right.border_color(color);
            self.label.clear();
            match status {
                Status::Running => {
                    self.label.add(&Spinner::new(cx.app).color(color));
                }
                Status::Failed => {
                    self.label.add(&Text::new(cx.app, "✗").fg(color));
                }
                _ => {}
            }
            self.label.add(&Text::new(cx.app, title).fg(color));
            if status == Status::Cancelled {
                self.label.add(&Text::new(cx.app, "· cancelled").fg(color));
            }
            if let Some(usage) = &header.usage {
                self.label.add(&Text::new(cx.app, format!("· {usage}")).fg(color));
            }
            // Streams only while it runs, so a finished summary's last line is final (#63989).
            self.markdown.streaming(status == Status::Running);
            *self.header.borrow_mut() = Some(header);
        }
        let content = summary_text(message);
        let visible = !content.is_empty();
        let defer_feed = cx.find.is_some() && visible && self.markdown.with_markdown(str::is_empty);
        if !defer_feed {
            // On a visible row, sync also restores untagged text when Find closes.
            self.find.feed(&self.markdown, content, visible || cx.find.is_some());
        }
        if self.body.is_visible() != visible {
            self.body.visible(visible);
        }
        if visible {
            self.find.sync(cx, &self.markdown, &self._links, message_id, FindPartId::Message, content);
        }
    }

    pub fn update_find(&self, cx: &Context<'_>, message_id: &str, message: &SessionMessageCompaction) {
        if !self.body.is_visible() {
            return;
        }
        let previous;
        let content = if matches!(message, SessionMessageCompaction::Unknown(_)) {
            // Unknown statuses leave the last rendered body alone. Only this exceptional case
            // needs a temporary copy of its source to let Find restore or repaint it.
            previous = self.find.copy_source(&self.markdown);
            &previous
        } else {
            summary_text(message)
        };
        if !content.is_empty() {
            self.find.sync(cx, &self.markdown, &self._links, message_id, FindPartId::Message, content);
        }
    }
}

/// The store owns the raw source displayed and searched by a compaction row.
pub(in crate::routes::session) fn summary_text(message: &SessionMessageCompaction) -> &str {
    match message {
        SessionMessageCompaction::Completed(done) => done.summary.trim(),
        SessionMessageCompaction::Failed(failed) if failed.error.r#type != "aborted" => failed.error.message.trim(),
        _ => "",
    }
}

/// A compaction waiting in the inbox: `◇ Compaction queued` on a rule in the border color.
pub struct Queued {
    root: View,
    rules: [View; 2],
    texts: [Text; 2],
}

impl Queued {
    pub fn new(cx: &Context<'_>) -> Self {
        let (left, label, right) = rule(cx);
        let texts = [Text::new(cx.app, "◇"), Text::new(cx.app, "Compaction queued")];
        texts.iter().for_each(|text| {
            label.add(text);
        });
        let root =
            View::new(cx.app).row().shrink(0.0).align_items(Align::Center).child(&left).child(&label).child(&right);
        let queued = Self { root, rules: [left, right], texts };
        queued.restyle(cx);
        queued
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        self.rules.iter().for_each(|rule| {
            rule.border_color(cx.theme.border.base);
        });
        self.texts.iter().for_each(|text| {
            text.fg(cx.theme.text.muted);
        });
    }

    pub fn root(&self) -> &View {
        &self.root
    }
}

fn rule(cx: &Context<'_>) -> (View, View, View) {
    let line = || View::new(cx.app).border(BorderStyle::Single).border_sides(Sides::TOP).grow(1.0);
    let label = View::new(cx.app).row().gap(1).padding_edge(Edge::Left, 1).padding_edge(Edge::Right, 1);
    (line(), label, line())
}

fn usage(tokens: &TokenUsageInfo) -> Option<String> {
    let input = tokens.input + tokens.cache.read + tokens.cache.write;
    let output = tokens.output + tokens.reasoning;
    (input + output > 0.0).then(|| format!("{} in · {} out", number(input), number(output)))
}

pub fn number(value: f64) -> String {
    if value >= 999_950.0 {
        return format!("{}M", fixed1(value / 1_000_000.0));
    }
    if value >= 1000.0 {
        return format!("{}K", fixed1(value / 1000.0));
    }
    if value.fract() == 0.0 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

fn fixed1(value: f64) -> String {
    format!("{:.1}", (value * 10.0).round() / 10.0)
}

fn truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(value) => *value,
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        serde_json::Value::String(text) => !text.is_empty(),
        _ => true,
    }
}
