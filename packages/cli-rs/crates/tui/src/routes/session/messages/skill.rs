//! Inline transcript notices for skills and session changes.

use std::borrow::Cow;

use opencode_api::generated::{ModelInfo, ModelRef};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::list::Context;
use opencode_ui::locale::titlecase;

use crate::prelude::*;

pub struct Notice(Rc<Inner>);

struct Inner {
    app: App,
    theme: Live,
    tui: Weak<Tui>,
    root: View,
    rendered: RefCell<Option<Line>>,
    heading: RefCell<Option<Text>>,
    hover: Cell<bool>,
}

#[derive(Clone, Debug, PartialEq)]
enum Line {
    Inline { icon: &'static str, text: String },
    Plain(String),
    Moved(String),
    Completion { heading: String, suffix: String, state: Option<String>, child: Option<String> },
}

impl Notice {
    pub fn new(cx: &Context<'_>) -> Self {
        let root = View::new(cx.app).column().shrink(0.0).padding_edge(Edge::Left, 3);
        let inner = Rc::new(Inner {
            app: cx.app.clone(),
            theme: cx.tui.live_theme(),
            tui: cx.tui.weak(),
            root,
            rendered: RefCell::default(),
            heading: RefCell::default(),
            hover: Cell::new(false),
        });
        inner.root.on_hover(bind!(inner, |inner, _, hovered| {
            let child = matches!(&*inner.rendered.borrow(), Some(Line::Completion { child: Some(_), .. }));
            inner.root.mouse_pointer(opencode_ui::click_pointer(child));
            inner.hover.set(hovered);
            inner.paint();
        }));
        inner.root.on_click(bind!(inner, |inner, _, _| {
            let child = match &*inner.rendered.borrow() {
                Some(Line::Completion { child: Some(child), .. }) => child.clone(),
                _ => return,
            };
            if let Some(tui) = inner.tui.upgrade() {
                tui.navigate(Route::Session { id: SessionID(child) });
            }
        }));
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn restyle(&self) {
        self.0.rendered.take();
    }

    pub fn update(&self, cx: &Context<'_>, message: &SessionMessageInfo) {
        let line = line(message, cx.models, cx.content_width());
        if self.0.rendered.borrow().as_ref() == Some(&line) {
            return;
        }
        let theme = &self.0.theme.get();
        let app = &self.0.app;
        let muted = theme.text.muted;
        self.0.root.clear();
        *self.0.heading.borrow_mut() = None;
        match &line {
            Line::Inline { icon, text } => {
                let row = View::new(app)
                    .row()
                    .child(&Text::new(app, *icon).width(2).shrink(0.0).fg(muted))
                    .child(&Text::new(app, text.as_str()).grow(1.0).fg(muted));
                self.0.root.add(&row);
            }
            Line::Plain(text) => {
                self.0.root.add(&Text::new(app, text.as_str()).fg(muted));
            }
            Line::Moved(directory) => {
                self.0.root.add(&Text::new(
                    app,
                    vec![
                        Span::styled("↳ Moved to ", Style::new().fg(muted)),
                        Span::styled(directory.clone(), Style::new().fg(theme.text.feedback.info.base)),
                    ],
                ));
            }
            Line::Completion { .. } => {
                let text = Text::new(app, "").wrap(WrapMode::None);
                self.0.root.add(&text);
                *self.0.heading.borrow_mut() = Some(text);
            }
        }
        *self.0.rendered.borrow_mut() = Some(line);
        self.0.paint();
    }
}

impl Inner {
    fn paint(&self) {
        let Some(Line::Completion { heading, suffix, state, child }) = &*self.rendered.borrow() else { return };
        let theme = &self.theme.get();
        let color = match state.as_deref() {
            Some("error") => theme.text.feedback.error.base,
            Some("cancelled") => theme.text.feedback.warning.base,
            _ if self.hover.get() && child.is_some() => theme.text.base,
            _ => theme.text.feedback.info.base,
        };
        if let Some(text) = &*self.heading.borrow() {
            text.set_text(vec![
                Span::styled(heading.clone(), Style::new().fg(color)),
                Span::styled(suffix.clone(), Style::new().fg(theme.text.muted)),
            ]);
        }
    }
}

fn line(message: &SessionMessageInfo, models: &[ModelInfo], width: usize) -> Line {
    match message {
        SessionMessageInfo::Skill(skill) => {
            Line::Inline { icon: "→", text: format!("Skill {}", skill.name.as_str()) }
        }
        SessionMessageInfo::AgentSwitched(switched) => {
            let agent = titlecase(switched.agent.as_str());
            Line::Plain(match &switched.previous {
                Some(previous) if *previous != switched.agent => {
                    format!("Switched agent from {} to {agent}", titlecase(previous.as_str()))
                }
                _ => format!("Switched agent to {agent}"),
            })
        }
        SessionMessageInfo::ModelSwitched(switched) => {
            Line::Plain(switch_label(&switched.model, models, switched.previous.as_ref()))
        }
        SessionMessageInfo::LocationSwitched(switched) => Line::Moved(switched.location.directory.to_string()),
        SessionMessageInfo::System(system) => Line::Inline {
            icon: "◈",
            text: system.description.clone().unwrap_or_else(|| "Instructions updated".to_owned()),
        },
        SessionMessageInfo::Synthetic(synthetic) => {
            let text = synthetic.description.as_deref().unwrap_or_default();
            let meta = |key: &str| {
                synthetic.metadata.as_ref().and_then(|metadata| metadata.get(key)).and_then(serde_json::Value::as_str)
            };
            let source = meta("source");
            if !matches!(source, Some("subagent" | "shell" | "codemode")) {
                return Line::Inline {
                    icon: if source == Some("goal") { "◎" } else { "◈" }, text: text.to_owned()
                };
            }
            let shell = source == Some("shell");
            let script = source == Some("codemode");
            let state = meta("state");
            let actor = match source {
                Some("shell") => "Shell".to_owned(),
                Some("codemode") => "Script".to_owned(),
                _ => titlecase(meta("agent").unwrap_or("Subagent")),
            };
            let status = match state {
                Some("completed") | None => "finished",
                Some("error") => "failed",
                Some(other) => other,
            };
            let mark = if state == Some("completed") { "↳" } else { "!" };
            let heading = format!("{mark} {actor} {status}");
            let description = if script { meta("jobID").unwrap_or_default() } else { text };
            let suffix = completion_suffix(description, width.saturating_sub(3 + heading.width()), shell);
            let child = if source == Some("subagent") { meta("childID").map(str::to_owned) } else { None };
            Line::Completion { heading, suffix, state: state.map(str::to_owned), child }
        }
        _ => Line::Plain(String::new()),
    }
}

fn switch_label(model: &ModelRef, models: &[ModelInfo], previous: Option<&ModelRef>) -> String {
    if let Some(previous) = previous
        && previous.provider_id == model.provider_id
        && previous.id == model.id
    {
        return format!("Switched variant to {}", model.variant.as_deref().unwrap_or("default"));
    }
    let Some(display) = models.iter().find(|item| item.provider_id == model.provider_id && item.id == model.id) else {
        let mut parts = vec![model.provider_id.as_str(), model.id.as_str()];
        parts.extend(model.variant.as_deref());
        return format!("Switched model to {}", parts.join("/"));
    };
    let variant = match model.variant.as_deref() {
        Some(variant) if variant != "default" => format!(" ({variant})"),
        _ => String::new(),
    };
    format!("Switched model to {}{variant}", display.name)
}

const COMPLETION_SEPARATOR: &str = " · ";
const COMPLETION_COLUMNS: usize = 256;

fn completion_suffix(description: &str, width: usize, collapse: bool) -> String {
    if width == 0 {
        return String::new();
    }
    if description.len() >= COMPLETION_COLUMNS
        && (4..=COMPLETION_COLUMNS).contains(&width)
        && let Some(suffix) = ascii_completion_suffix(description, width, collapse)
    {
        return suffix;
    }
    // Both the probe and the normalizer can start at the same first non-space word.
    let description = if collapse && description.len() >= 1024 { description.trim_start() } else { description };
    // The localized proof has no fixed-size ASCII output array and can cover wider terminals.
    if description.len() >= 1024
        && (4..=2 * COMPLETION_COLUMNS).contains(&width)
        && let Some(suffix) = bounded_completion_suffix(description, width, collapse)
    {
        return suffix;
    }
    let description =
        if collapse { Cow::Owned(opencode_ui::locale::single_line(description)) } else { Cow::Borrowed(description) };
    if description.len() >= 1024 && width >= 4 {
        // The final ASCII space in the separator isolates the description's width
        // context. Format only the start that survives the same scalar clipping.
        let budget = width - 3;
        if description.width() <= budget {
            return format_completion_suffix(&description, false);
        }
        let end = completion_scalar_cut(&description, budget).unwrap_or(description.len());
        return format_completion_suffix(&description[..end], true);
    }
    truncate_width(&format!("{COMPLETION_SEPARATOR}{description}"), width)
}

fn ascii_completion_suffix(description: &str, width: usize, collapse: bool) -> Option<String> {
    // Long whitespace-only or non-ASCII openings can go straight to the normalizer.
    if collapse && !description.as_bytes()[..16].iter().any(u8::is_ascii_graphic) {
        return None;
    }
    let budget = width - 3; // " · " occupies three cells.
    let until = description.floor_char_boundary(width * 8);
    let mut prefix = [b' '; COMPLETION_COLUMNS];
    let (mut len, mut gap, mut overflow) = (0, false, false);
    for ch in description[..until].chars() {
        if collapse && ch.is_whitespace() {
            gap = len != 0;
            continue;
        }
        if ch != ' ' && !ch.is_ascii_graphic() {
            return None;
        }
        len += usize::from(gap);
        gap = false;
        if len < budget {
            prefix[len] = ch as u8;
        }
        len += 1;
        // A trailing plain ASCII letter/space resets Unicode width context. The
        // preceding printable cells alone already overflow, regardless of the tail.
        if len > budget + 1 && (ch == ' ' || ch.is_ascii_alphabetic()) {
            overflow = true;
            break;
        }
    }
    if !overflow && until < description.len() {
        return None;
    }
    let clipped = len > budget;
    let count = if clipped { budget - 1 } else { len };
    let text = std::str::from_utf8(&prefix[..count]).ok()?;
    let ellipsis = if clipped { "…" } else { "" };
    let mut suffix = String::with_capacity(COMPLETION_SEPARATOR.len() + text.len() + ellipsis.len());
    suffix.push_str(COMPLETION_SEPARATOR);
    suffix.push_str(text);
    suffix.push_str(ellipsis);
    Some(suffix)
}

// Keep this less common proof out of the usual short/ASCII path and the original fallback.
#[inline(never)]
fn bounded_completion_suffix(description: &str, width: usize, collapse: bool) -> Option<String> {
    let bytes = width * 4;
    if let Some(suffix) = completion_sample(description, width, collapse, bytes) {
        return Some(suffix);
    }
    // A normalizer can consume many bytes before reaching a visible column.
    // Try a single wider window only for collapsed captions.
    if collapse && description.len() > bytes {
        completion_sample(description, width, collapse, width * 16)
    } else {
        None
    }
}

fn completion_sample(description: &str, width: usize, collapse: bool, bytes: usize) -> Option<String> {
    let sample = &description[..description.floor_char_boundary(bytes)];
    // Either include a literal ASCII space, or normalize only whole words. In the latter
    // case any continuation starts with the ASCII space inserted by single_line().
    // The space separates Unicode width context, so the tail cannot shrink this prefix.
    let prefix = if collapse {
        let end = sample.rfind(char::is_whitespace)?;
        Cow::Owned(opencode_ui::locale::single_line(&sample[..end]))
    } else {
        let end = sample.rfind(' ')? + 1;
        Cow::Borrowed(&sample[..end])
    };
    let budget = width - 3; // " · " occupies three cells.
    if prefix.width() <= budget {
        return None;
    }

    // The existing truncator checks string width, but clips by scalar widths.
    // Require that scalar clipping also finishes inside this prefix.
    let end = completion_scalar_cut(&prefix, budget)?;
    Some(format_completion_suffix(&prefix[..end], true))
}

fn completion_scalar_cut(text: &str, budget: usize) -> Option<usize> {
    let mut used = 0;
    text.char_indices().find_map(|(at, ch)| {
        used += ch.width().unwrap_or(0);
        (used >= budget).then_some(at)
    })
}

fn format_completion_suffix(text: &str, clipped: bool) -> String {
    let ellipsis = if clipped { "…" } else { "" };
    let mut suffix = String::with_capacity(COMPLETION_SEPARATOR.len() + text.len() + ellipsis.len());
    suffix.push_str(COMPLETION_SEPARATOR);
    suffix.push_str(text);
    suffix.push_str(ellipsis);
    suffix
}

pub fn truncate_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 1 {
        return "…".to_owned();
    }
    let mut used = 0;
    let mut out = String::new();
    for character in text.chars() {
        let next = character.width().unwrap_or(0);
        if used + next > width - 1 {
            break;
        }
        used += next;
        out.push(character);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod bounded_completion_tests {
    use super::*;

    fn unbounded(description: &str, width: usize, collapse: bool) -> String {
        let description = if collapse {
            Cow::Owned(opencode_ui::locale::single_line(description))
        } else {
            Cow::Borrowed(description)
        };
        truncate_width(&format!("{COMPLETION_SEPARATOR}{description}"), width)
    }

    #[test]
    fn bounded_completion_preserves_unicode_and_word_spacing() {
        for (text, collapse) in [
            ("Проверка \u{2003} прошла \u{85} данные готовы \r\n", true),
            ("Проверка 👩🏽‍🔧 ᨕᨗ‍ᨐ ⵏ⵿ⴾ “\u{fe01} 🇦🇷 运行\n", false),
        ] {
            let text = text.repeat(160);
            for width in [22, 57, 92, 256] {
                let old = unbounded(&text, width, collapse);
                assert_eq!(bounded_completion_suffix(&text, width, collapse), Some(old.clone()));
                assert_eq!(completion_suffix(&text, width, collapse), old);
            }
        }
    }

    #[test]
    fn bounded_completion_falls_back_when_context_or_scalar_fit_is_uncertain() {
        let no_anchor = "👩🏽‍🔧".repeat(2000);
        assert!(bounded_completion_suffix(&no_anchor, 80, false).is_none());
        // The width table counts NUL inside strings, but not as an individual character.
        // Even if the sample is contextually wide, do not cut before later scalar overflow.
        let controls = format!("{} {}", "\0".repeat(450), "界".repeat(540));
        assert!(bounded_completion_suffix(&controls, 70, false).is_none());
        for text in [&no_anchor, &controls] {
            assert_eq!(completion_suffix(text, 80, false), unbounded(text, 80, false));
        }
    }
}
