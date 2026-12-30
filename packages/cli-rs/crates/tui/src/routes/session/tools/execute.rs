//! Expandable nested calls and code-mode execution results.

use opencode_api::generated::{SessionID, SessionMessageAssistantContentItem, SessionMessageInfo};
use opencode_ui::tool_info::{ExecuteCall, ExecuteCallRef, ExecuteStatus, execute_call_refs, execute_call_summary};

use super::dispatch::{BlockTool, ICON_WIDTH, Inline, InlineTool, Props, Status, content_width};
use super::output::Panel;
use super::patch;
use crate::dialogs::execute::{self, Live};
use crate::prelude::*;
use crate::routes::session::messages::list::{Context, Switch};

pub struct Execute(Rc<Inner>);

struct Inner {
    app: App,
    theme: opencode_ui::theme::Live,
    root: View,
    inline: InlineTool,
    calls: View,
    rows: RefCell<Vec<Call>>,
    output: Panel,
    /// The files the script changed, one block per change, in order.
    files: View,
    file_blocks: RefCell<Vec<BlockTool>>,
    shown_files: RefCell<Option<ShownFiles>>,
    paints: Paints,
    /// The call's session, message and ID, which the dialog opens with as the store has it.
    call: RefCell<Option<(SessionID, String, String)>>,
    /// The open dialog, which follows the call while it runs.
    dialog: RefCell<Weak<Live>>,
}

impl Execute {
    pub fn new(cx: &Context<'_>) -> Self {
        let inline = InlineTool::new(cx);
        let calls = View::new(cx.app).column();
        let output = Panel::new(cx);
        let files = View::new(cx.app).column().gap(1).margin_edge(Edge::Top, 1).visible(false);
        let root = View::new(cx.app)
            .column()
            .shrink(0.0)
            .child(inline.root())
            .child(&calls)
            .child(output.root())
            .child(&files);
        let inner = Rc::new(Inner {
            app: cx.app.clone(),
            theme: cx.tui.live_theme(),
            root,
            inline,
            calls,
            rows: RefCell::default(),
            output,
            files,
            file_blocks: RefCell::default(),
            shown_files: RefCell::default(),
            paints: Paints::default(),
            call: RefCell::default(),
            dialog: RefCell::default(),
        });
        let (weak, tui): (Weak<Inner>, Weak<Tui>) = (Rc::downgrade(&inner), cx.tui.weak());
        inner.inline.on_click(move || {
            let (Some(inner), Some(tui)) = (weak.upgrade(), tui.upgrade()) else { return };
            let Some((session, message, id)) = inner.call.borrow().clone() else { return };
            let snapshot = tui.data.read(|state| match state.message(&session, &message)? {
                SessionMessageInfo::Assistant(message) => message.content.iter().find_map(|item| match item {
                    SessionMessageAssistantContentItem::Tool(tool) if tool.id == id => {
                        Some(execute::Snapshot::capture(tool))
                    }
                    _ => None,
                }),
                _ => None,
            });
            let Some(snapshot) = snapshot else { return };
            let weak = Rc::downgrade(&inner);
            let tui_weak = tui.weak();
            tui.app.defer(move |_| {
                let (Some(inner), Some(tui)) = (weak.upgrade(), tui_weak.upgrade()) else { return };
                *inner.dialog.borrow_mut() = execute::show(&tui, snapshot);
            });
        });
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        let inner = &self.0;
        inner.inline.restyle();
        for block in inner.file_blocks.borrow().iter() {
            block.restyle();
        }
        inner.paints.restyle(cx.theme);
        for row in inner.rows.borrow().iter() {
            row.0.paint_border();
            row.0.paint();
        }
        inner.output.restyle();
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let inner = &self.0;
        let status = props.status();
        let failed = props.metadata.get("error") == Some(&Value::Bool(true)) || status == Status::Error;
        inner.inline.set(Inline {
            color: failed.then_some(cx.theme.text.feedback.error.base),
            spinner: matches!(status, Status::Streaming | Status::Running),
            text: "execute".to_owned(),
            clickable: true,
            error_click: true,
            ..Inline::new(
                props,
                if failed {
                    "✗"
                } else if status == Status::Completed {
                    "✓"
                } else {
                    "│"
                },
                "execute",
                true,
            )
        });

        let calls = execute_call_refs(props.metadata.get("toolCalls"));
        let mut rows = inner.rows.borrow_mut();
        let mut shown = 0;
        for (index, call) in calls.enumerate() {
            match rows.get(index) {
                Some(row) => row.set(call),
                None => {
                    let expanded = cx.toggles.switch();
                    expanded.key(format!("execute {} {index}", props.part.id));
                    let row = Call::new(&inner.app, &inner.theme, call.into_owned(), expanded, cx.events.clone());
                    inner.calls.add(row.root());
                    rows.push(row);
                }
            }
            shown = index + 1;
        }
        // Rows are retained by position; a shorter list only removes its obsolete suffix.
        for row in rows.drain(shown..) {
            row.root().detach();
        }
        drop(rows);

        // Keep the code dialog and nested calls. A result is useful independently
        // of the dialog, including successful calls and failed calls with stdout.
        inner.output.show_tool(cx.content_width(), props, failed, None);

        // One block per change a script made, in order, also while it runs. A change past the size cap or to a binary
        // file has no patch. Its error and permission request stay on its own row, so its changes take no part.
        let files = patch::parse_script_changes(props.metadata.get("files"));
        let (view, wrap) = patch::diff_layout(cx, content_width(cx));
        let shown = ShownFiles { files: patch::files_fingerprint(&files), view, wrap, width: content_width(cx) };
        if inner.shown_files.borrow().as_ref() != Some(&shown) {
            inner.files.clear();
            inner.paints.clear();
            let blocks = patch::file_blocks(cx, &files, view, wrap, false, shown.width, &inner.paints);
            for block in &blocks {
                inner.files.add(block.root());
            }
            inner.files.visible(!blocks.is_empty());
            *inner.file_blocks.borrow_mut() = blocks;
            *inner.shown_files.borrow_mut() = Some(shown);
        }

        if inner.call.borrow().as_ref().is_none_or(|(_, _, id)| *id != props.part.id) {
            *inner.call.borrow_mut() = Some((cx.session.clone(), props.message.to_owned(), props.part.id.clone()));
        }
        if let Some(dialog) = inner.dialog.borrow().upgrade() {
            dialog.set_borrowed(props.part);
        }
    }
}

#[derive(PartialEq)]
struct ShownFiles {
    /// The changes by [`patch::files_fingerprint`].
    files: u64,
    view: opentui::widget::DiffView,
    wrap: WrapMode,
    width: i64,
}

struct Call(Rc<CallInner>);

struct CallInner {
    app: App,
    theme: opencode_ui::theme::Live,
    root: View,
    icon: Text,
    text: Text,
    details: View,
    call: RefCell<ExecuteCall>,
    expanded: Switch,
    hover: Cell<bool>,
}

impl Call {
    fn new(
        app: &App,
        theme: &opencode_ui::theme::Live,
        call: ExecuteCall,
        expanded: Switch,
        events: crate::routes::session::messages::list::Events,
    ) -> Self {
        let icon = Text::new(app, "").width(ICON_WIDTH).shrink(0.0);
        let text = Text::new(app, "").grow(1.0).wrap(WrapMode::None).truncate(true);
        let details = View::new(app)
            .column()
            .padding_edge(Edge::Left, 1)
            .border(BorderStyle::Heavy)
            .border_sides(Sides::LEFT)
            .visible(false);
        let root = View::new(app)
            .column()
            .padding_edge(Edge::Left, 3)
            .child(&View::new(app).row().child(&icon).child(&text))
            .child(&details);
        let inner = Rc::new(CallInner {
            app: app.clone(),
            theme: theme.clone(),
            root,
            icon,
            text,
            details,
            call: RefCell::new(call),
            expanded,
            hover: Cell::new(false),
        });
        inner.root.on_hover(bind!(inner, |inner, _, hovered| inner.paint_hover(hovered)));
        inner.root.on_click(bind!(inner, |inner, cx, _| {
            if !inner.expandable() || cx.app().selected_text().is_some_and(|text| !text.is_empty()) {
                return;
            }
            events.hold_for_disclosure();
            inner.expanded.flip();
            inner.paint();
        }));
        inner.paint_border();
        inner.paint();
        Self(inner)
    }

    fn root(&self) -> &View {
        &self.0.root
    }

    fn set(&self, call: ExecuteCallRef<'_>) {
        let update = update_call(&mut self.0.call.borrow_mut(), call);
        match update {
            CallUpdate::Unchanged => {}
            CallUpdate::Status if self.0.details.is_visible() == self.0.expanded.get() => {
                self.0.paint_status(&self.0.theme.get(), &self.0.call.borrow(), self.0.expanded.get());
            }
            _ => self.0.paint(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CallUpdate {
    Unchanged,
    Status,
    Content,
}

/// Retain the argument buffer only when it would paint the same text.
fn update_call(current: &mut ExecuteCall, next: ExecuteCallRef<'_>) -> CallUpdate {
    if current.tool == next.tool && same_arguments(current, next) {
        if current.status == next.status {
            return CallUpdate::Unchanged;
        }
        current.status = next.status;
        CallUpdate::Status
    } else {
        *current = next.into_owned();
        CallUpdate::Content
    }
}

fn same_arguments(current: &ExecuteCall, next: ExecuteCallRef<'_>) -> bool {
    match (current.input.as_ref(), next.input) {
        (None, None) => true,
        (Some(old), Some(new)) if old.len() == new.len() => {
            let mut pairs = old.iter().zip(new);
            // Check ordered shape before comparing a potentially large
            // string. A real edit often changes the length or final bytes.
            pairs.clone().all(|((left, a), (right, b))| {
                left == right && match (a, b) {
                    (Value::String(a), Value::String(b)) => {
                        let tail = a.len().saturating_sub(16);
                        a.len() == b.len() && a.as_bytes()[tail..] == b.as_bytes()[tail..]
                    }
                    (Value::Bool(_), Value::Bool(_)) | (Value::Null, Value::Null) => true,
                    (Value::Number(_), Value::Number(_))
                    | (Value::Array(_), Value::Array(_))
                    | (Value::Object(_), Value::Object(_)) => true,
                    _ => false,
                }
            }) && pairs.all(|((_, a), (_, b))| same_display(a, b))
        }
        _ => false,
    }
}

// Map equality ignores order and float equality can merge distinct text
// (-0.0). Both are visible even if the call status has not changed.
fn same_display(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|((k, v), (l, w))| k == l && same_display(v, w))
        }
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(v, w)| same_display(v, w)),
        (Value::Number(a), Value::Number(b)) if a.is_f64() && b.is_f64() => {
            a.as_f64().map(f64::to_bits) == b.as_f64().map(f64::to_bits)
        }
        _ => a == b,
    }
}

impl CallInner {
    fn paint_border(&self) {
        let theme = self.theme.get();
        self.details.border_color(theme.decrease(&theme.text.muted, 1));
    }

    fn expandable(&self) -> bool {
        self.call.borrow().input.as_ref().is_some_and(|input| !input.is_empty())
    }

    fn paint_hover(&self, hovered: bool) {
        let expandable = self.expandable();
        self.root.mouse_pointer(opencode_ui::click_pointer(expandable));
        let hovered = hovered && expandable;
        let changed = self.hover.replace(hovered) != hovered;
        let expanded = self.expanded.get();
        if self.details.is_visible() != expanded {
            // A switch restored by another mount still needs the full projection.
            self.paint();
        } else if changed {
            // Moving over an open row only changes the header color. Keep the
            // mounted details (and any text selection), not a new JSON render.
            self.paint_color(&self.theme.get(), self.call.borrow().status, expanded);
        }
    }

    fn paint_color(&self, theme: &Theme, status: ExecuteStatus, expanded: bool) {
        let color = if status == ExecuteStatus::Error {
            theme.text.feedback.error.base
        } else if self.hover.get() {
            theme.text.base
        } else if expanded || status == ExecuteStatus::Interrupted {
            theme.decrease(&theme.text.muted, 1)
        } else {
            theme.text.muted
        };
        self.icon.fg(color);
        self.text.fg(color);
    }

    fn paint_status(&self, theme: &Theme, call: &ExecuteCall, expanded: bool) {
        self.paint_color(theme, call.status, expanded);
        self.icon.set_text(if call.status == ExecuteStatus::Error {
            "✗"
        } else if call.input.as_ref().is_some_and(|input| !input.is_empty()) {
            opencode_ui::disclosure(expanded)
        } else {
            "·"
        });
    }

    fn paint(&self) {
        let call = self.call.borrow();
        let theme = &self.theme.get();
        let expanded = self.expanded.get();
        self.paint_status(theme, &call, expanded);
        self.text.set_text(if expanded { call.tool.clone() } else { execute_call_summary(&call) });
        self.details.clear();
        self.details.visible(expanded);
        if !expanded {
            return;
        }
        for (key, value) in call.input.iter().flatten() {
            let value = match value {
                Value::String(text) => text.clone(),
                value => serde_json::to_string_pretty(value).unwrap_or_default(),
            };
            self.details.add(
                &View::new(&self.app)
                    .row()
                    .child(&Text::new(&self.app, format!("{key}: ")).shrink(0.0).fg(theme.text.muted))
                    .child(&Text::new(&self.app, value).grow(1.0).wrap(WrapMode::Word).fg(theme.text.base)),
            );
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn execute_status_reuses_only_arguments_with_the_same_display_order() {
        let text = "patch line\\n".repeat(10_000);
        let fields = json!({"patch": text, "limit": 10});
        let fields = fields.as_object().unwrap();
        let mut call =
            ExecuteCallRef { tool: "apply_patch", status: ExecuteStatus::Running, input: Some(fields) }.into_owned();
        let source = call.input.as_ref().unwrap()["patch"].as_str().unwrap().as_ptr();
        let changed = ExecuteCallRef { tool: "apply_patch", status: ExecuteStatus::Completed, input: Some(fields) };
        assert_eq!(update_call(&mut call, changed), CallUpdate::Status);
        assert_eq!(call.input.as_ref().unwrap()["patch"].as_str().unwrap().as_ptr(), source);
        assert_eq!(call.status, ExecuteStatus::Completed);
        assert_eq!(update_call(&mut call, changed), CallUpdate::Unchanged);

        let reordered = json!({"limit": 10, "patch": text});
        let reordered = reordered.as_object().unwrap();
        let running = ExecuteCallRef { status: ExecuteStatus::Running, ..changed };
        let mut active = running.into_owned();
        let reordering = ExecuteCallRef { input: Some(reordered), ..running };
        assert_eq!(update_call(&mut active, reordering), CallUpdate::Content);
        assert_eq!(update_call(&mut active, reordering), CallUpdate::Unchanged);
        assert!(!same_display(&json!([{"a": 1, "b": 2}]), &json!([{"b": 2, "a": 1}])));
        assert!(!same_display(&json!(-0.0), &json!(0.0)));
        let next = ExecuteCallRef { status: ExecuteStatus::Error, input: Some(reordered), ..changed };
        assert_eq!(update_call(&mut call, next), CallUpdate::Content);
        assert_eq!(call.input.as_ref().unwrap().keys().map(String::as_str).collect::<Vec<_>>(), ["limit", "patch"]);

        let shape = json!({"map": {"a": 1, "b": 2}, "number": -0.0});
        let shape = shape.as_object().unwrap();
        let expected = ExecuteCallRef { status: ExecuteStatus::Running, input: Some(shape), ..changed };
        call = expected.into_owned();
        let altered = json!({"map": {"b": 2, "a": 1}, "number": 0.0});
        let altered = altered.as_object().unwrap();
        let next = ExecuteCallRef { status: ExecuteStatus::Interrupted, input: Some(altered), ..changed };
        assert_eq!(update_call(&mut call, next), CallUpdate::Content);
        assert_eq!(serde_json::to_string(call.input.as_ref().unwrap()).unwrap(), serde_json::to_string(altered).unwrap());
    }
}
