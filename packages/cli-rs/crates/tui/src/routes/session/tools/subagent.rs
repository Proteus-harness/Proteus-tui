//! Subagent tool status and navigation.

use opencode_api::generated::ModelInfo;
use opencode_store::SessionStatus;
use opencode_ui::tool_info::{SubagentInput, titlecase};

use super::dispatch::{Inline, InlineTool, Props, Status};
use crate::prelude::*;
use crate::routes::session::messages::list::Context;

pub struct Subagent {
    inline: InlineTool,
    session: Rc<RefCell<Option<SessionID>>>,
}

/// Only the bridge can map a child thread to a routable session. A tool's
/// input may name a continuation, but is not proof the child was created.
fn child_session(id: &str, parent: &str) -> Option<SessionID> {
    (id != parent
        && (5..=80).contains(&id.len())
        && id.starts_with("ses_")
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then(|| SessionID(id.to_owned()))
}

impl Subagent {
    pub fn new(cx: &Context<'_>) -> Self {
        let inline = InlineTool::new(cx);
        let session: Rc<RefCell<Option<SessionID>>> = Rc::default();
        let tui: Weak<Tui> = cx.tui.weak();
        let target = session.clone();
        inline.on_click(move || {
            let Some(id) = target.borrow().clone() else { return };
            let Some(tui) = tui.upgrade() else { return };
            tui.app.defer(bind!(tui, |tui, _| {
                // Opening a tab is idempotent and does nothing with tabs
                // disabled. Activate the session in both cases.
                crate::tabs::open(&tui, id.as_str());
                tui.show_session(id);
            }));
        });
        Self { inline, session }
    }

    pub fn root(&self) -> &View {
        self.inline.root()
    }

    pub fn restyle(&self, _cx: &Context<'_>) {
        self.inline.restyle();
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let status = props.status();
        let text = |key: &str| props.metadata.get(key).and_then(Value::as_str);
        let input = SubagentInput(props.input);
        let session =
            text("sessionID").or_else(|| text("sessionId")).and_then(|id| child_session(id, cx.session.as_str()));
        let continuation = input.session_id().non_empty().is_some();
        let running = status == Status::Running
            || status == Status::Completed
                && session.as_ref().is_some_and(|id| cx.state.status(id) == SessionStatus::Running);
        let description = input.description().non_empty();
        let agent =
            props.input.get("agent_type").non_empty().or_else(|| input.legacy_agent().non_empty()).unwrap_or("General");
        let title =
            if continuation { "Continue subagent".to_owned() } else { format!("{} Subagent", titlecase(agent)) };
        let find = |provider: &str, model: &str| cx.tui.local.find_model(cx.models, provider, model);
        let model = model_label(input.model().str(), find);
        let icon = match (running, continuation, status) {
            (_, _, Status::Error) => "✗",
            (true, _, _) => "│",
            (_, true, _) => "↳",
            (_, _, Status::Completed) => "✓",
            _ => "·",
        };
        let inline = Inline::new(props, icon, "Delegating…", status != Status::Streaming);
        self.inline.set(Inline {
            spinner: running,
            text: caption(&title, description, model.as_deref(), session.is_some()),
            // A failed call without an address keeps InlineTool's error disclosure.
            clickable: session.is_some(),
            error_click: session.is_some(),
            ..inline
        });
        *self.session.borrow_mut() = session;
    }
}

fn caption(title: &str, description: Option<&str>, model: Option<&str>, linked: bool) -> String {
    const DESCRIPTION: &str = " — ";
    const MODEL: &str = " · ";
    let link = if linked { "  ▶" } else { "" };
    let bytes = title.len()
        + description.map_or(0, |text| DESCRIPTION.len() + text.len())
        + model.map_or(0, |text| MODEL.len() + text.len())
        + link.len();
    let mut result = String::with_capacity(bytes);
    result.push_str(title);
    if let Some(description) = description {
        result.push_str(DESCRIPTION);
        result.push_str(description);
    }
    if let Some(model) = model {
        result.push_str(MODEL);
        result.push_str(model);
    }
    result.push_str(link);
    result
}

/// `find` looks a model up by provider and ID.
pub fn model_label<'m>(value: Option<&str>, find: impl FnOnce(&str, &str) -> Option<&'m ModelInfo>) -> Option<String> {
    let value = value.filter(|value| !value.is_empty())?;
    let (reference, variant) = match value.split_once('#') {
        Some((reference, rest)) => (reference, rest.split('#').next()),
        None => (value, None),
    };
    let (provider, model) = reference.split_once('/').unwrap_or(("", reference));
    let name = find(provider, model).map_or(reference, |item| item.name.as_str());
    Some(match variant.filter(|variant| !variant.is_empty()) {
        Some(variant) => format!("{name} ({variant})"),
        None => name.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::{caption, child_session, model_label};

    #[test]
    fn caption_keeps_empty_optional_markers_and_unicode_bytes() {
        for (title, description, model, linked, expected) in [
            ("Continue subagent", None, None, false, "Continue subagent"),
            ("x", Some(""), Some(""), true, "x —  ·   ▶"),
            ("Разбор", Some("строка\r\n✓"), Some("模型"), true, "Разбор — строка\r\n✓ · 模型  ▶"),
        ] {
            let text = caption(title, description, model, linked);
            assert_eq!(text, expected);
            assert_eq!(text.len(), text.capacity());
        }
    }

    #[test]
    fn child_links_only_accept_bridge_session_ids() {
        let valid = |id: &str| child_session(id, "ses_parent").is_some();
        for id in ["", "ses_", "ses_parent", "thread_123", "ses_a-b", "ses_и", "ses_a/b", "ses_123?x", " ses_a"] {
            assert!(!valid(id), "{id}");
        }
        assert!(valid("ses_0"));
        assert!(valid("ses_sub_123"));
        assert!(valid(&format!("ses_{}", "x".repeat(76))));
        assert!(!valid(&format!("ses_{}", "x".repeat(77))));
    }

    #[test]
    fn model_labels_match_subagent_model_label() {
        assert_eq!(model_label(None, |_, _| None), None);
        assert_eq!(model_label(Some(""), |_, _| None), None);
        assert_eq!(model_label(Some("anthropic/claude#high"), |_, _| None).as_deref(), Some("anthropic/claude (high)"));
        assert_eq!(model_label(Some("gpt"), |_, _| None).as_deref(), Some("gpt"));
    }
}
