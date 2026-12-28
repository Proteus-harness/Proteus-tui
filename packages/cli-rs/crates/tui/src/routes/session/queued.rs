//! Session inbox dock and actions on queued prompts.

use opencode_api::generated::{
    SessionInboxCancelInput, SessionInboxDelivery, SessionInboxInfo, SessionInboxUpdateInput, SessionInboxUser,
    SessionMessageID,
};
use opencode_store::State;
use unicode_segmentation::UnicodeSegmentation;

use crate::prelude::*;
use crate::prompt::editor::{Inner as PromptInner, Mode};

/// What a pending action does to an inbox item (`PendingAction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Steer,
    Queue,
    Cancel,
}

/// The session's queued prompts in admission order, as `(id, text)` (`queuedPrompts`).
pub fn prompts(state: &State, session: &SessionID) -> Vec<(String, String)> {
    users(state, session).map(|user| (user.id.0.clone(), user.payload.text.clone())).collect()
}

/// The IDs of the session's queued prompts, in admission order.
pub fn ids<'a>(state: &'a State, session: &SessionID) -> impl Iterator<Item = &'a str> + use<'a> {
    users(state, session).map(|user| user.id.as_str())
}

pub(crate) fn users<'a>(
    state: &'a State,
    session: &SessionID,
) -> impl Iterator<Item = &'a SessionInboxUser> + Clone + use<'a> {
    state.pending(session).iter().filter_map(user)
}

pub(crate) fn user(item: &SessionInboxInfo) -> Option<&SessionInboxUser> {
    match item {
        SessionInboxInfo::User(user) if user.delivery == SessionInboxDelivery::Queue => Some(user),
        _ => None,
    }
}

/// The ids of the queued user prompts (`queuedPrompts`).
pub fn queued_ids(state: &State, session: &SessionID) -> std::collections::HashSet<String> {
    users(state, session).map(|user| user.id.0.clone()).collect()
}

/// The delivery of a pending user prompt (`pendingDelivery`).
pub fn delivery(state: &State, session: &SessionID, message: &str) -> Option<SessionInboxDelivery> {
    state.pending(session).iter().find_map(|item| match item {
        SessionInboxInfo::User(user) if user.id.0 == message => Some(user.delivery.clone()),
        _ => None,
    })
}

/// `mutatePending`: steers, queues, or cancels an inbox item, then calls `done` with whether it worked. A failure
/// shows "Failed to <label> pending prompt". Returns false, without calling `done`, while another action on the
/// item is in flight in this TUI (`createSingleFlight`, `Tui::pending_actions`).
pub fn mutate(
    tui: &Tui,
    session: &SessionID,
    action: Action,
    inbox: &str,
    failure: Option<&'static str>,
    done: impl FnOnce(&Tui, bool) + 'static,
) -> bool {
    if !tui.pending_actions.borrow_mut().insert(inbox.to_owned()) {
        return false;
    }
    let client = tui.data.client().clone();
    let (session, id) = (session.clone(), SessionMessageID(inbox.to_owned()));
    let weak = tui.weak();
    let key = inbox.to_owned();
    tui.app.spawn(
        async move {
            let delivery = match action {
                Action::Steer => SessionInboxDelivery::Steer,
                Action::Queue => SessionInboxDelivery::Queue,
                Action::Cancel => {
                    let input = SessionInboxCancelInput { session_id: session, inbox_id: id };
                    return client.session_inbox_cancel(&input).await;
                }
            };
            let input = SessionInboxUpdateInput { session_id: session, inbox_id: id, delivery };
            client.session_inbox_update(&input).await
        },
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            tui.pending_actions.borrow_mut().remove(&key);
            if let Err(error) = &result {
                let label = failure.unwrap_or(match action {
                    Action::Steer => "steer",
                    Action::Queue => "queue",
                    Action::Cancel => "delete",
                });
                tui.toasts.show(
                    ToastOptions::new(Variant::Error, error.to_string())
                        .title(format!("Failed to {label} pending prompt")),
                );
            }
            done(&tui, result.is_ok());
        },
    );
    true
}

/// The dock is a single-line preview, not the searchable list or the prompt itself.
const DOCK_PREVIEW_BYTES: usize = 1024;

fn dock_preview(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let clipped = text.len() > DOCK_PREVIEW_BYTES;
    let prefix = if clipped {
        let bounded = &text[..text.floor_char_boundary(DOCK_PREVIEW_BYTES)];
        // The last cluster may continue outside this bounded slice.
        let end = bounded.grapheme_indices(true).next_back().map_or(0, |(at, _)| at);
        &bounded[..end]
    } else {
        text
    };
    let separator = " · ";
    let ellipsis = if clipped { "…" } else { "" };
    let capacity = separator.len() + prefix.len() + ellipsis.len();
    if prefix.len() < 16 {
        let mut preview = String::with_capacity(capacity);
        preview.push_str(separator);
        preview.extend(prefix.chars().map(|ch| if ch == '\n' { ' ' } else { ch }));
        preview.push_str(ellipsis);
        return Some(preview);
    }

    let mut preview = Vec::with_capacity(capacity);
    preview.extend_from_slice(separator.as_bytes());
    preview.extend_from_slice(prefix.as_bytes());
    for byte in &mut preview[separator.len()..] {
        *byte = if *byte == b'\n' { b' ' } else { *byte };
    }
    preview.extend_from_slice(ellipsis.as_bytes());
    // Replacing one ASCII byte with another cannot change UTF-8 boundaries.
    Some(String::from_utf8(preview).expect("queued preview replaces only ASCII line feeds"))
}

pub struct Queued(Rc<Inner>);

pub(crate) struct Inner {
    tui: Weak<Tui>,
    pub(crate) session: SessionID,
    root: View,
    label: Text,
    /// The number of queued prompts the dock shows.
    count: Cell<usize>,
    prompt: Weak<PromptInner>,
    layers: RefCell<Vec<Disposer>>,
    paints: Paints,
}

impl Queued {
    pub fn new(tui: &Tui, session: &SessionID, prompt: Weak<PromptInner>) -> Self {
        let app = &tui.app;
        let theme = tui.page();
        let label = Text::new(app, "").wrap(WrapMode::None).truncate(true).grow(1.0).shrink(1.0).min_width(0);
        let body = View::new(app)
            .row()
            .width(Length::Percent(100.0))
            .padding_edge(Edge::Top, 1)
            .padding_edge(Edge::Bottom, 1)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            .child(&label);
        let root = View::new(app)
            .column()
            .shrink(0.0)
            .margin_edge(Edge::Bottom, 1)
            .border(BorderStyle::Heavy)
            .border_sides(Sides::LEFT)
            .visible(false)
            .child(&body);
        let hover = Rc::new(Cell::new(false));
        let paint_body = {
            let (body, hover) = (body.clone(), hover.clone());
            move |theme: &Theme| {
                let raised = &theme.background.raised.base;
                body.bg(if hover.get() { theme.decrease(raised, 1) } else { *raised });
            }
        };
        let paints = Paints::default();
        paints.add(&theme, {
            let (label, root, paint_body) = (label.clone(), root.clone(), paint_body.clone());
            move |theme| {
                label.fg(theme.text.muted);
                root.border_color(theme.border.base);
                paint_body(theme);
            }
        });
        let live = tui.live_theme();
        root.on_hover(move |_, hovered| {
            hover.set(hovered);
            paint_body(&live.get());
        });
        let inner = Rc::new(Inner {
            tui: tui.weak(),
            session: session.clone(),
            root,
            label,
            count: Cell::new(0),
            prompt,
            layers: RefCell::default(),
            paints,
        });
        inner.root.mouse_pointer(MousePointer::POINTER).on_click(bind!(inner, |inner, _, _| inner.open()));
        inner.register(tui);
        inner.update(tui);
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn restyle(&self, tui: &Tui) {
        self.0.paints.restyle(&tui.page());
        self.0.update(tui);
    }

    /// Follows the session's inbox. `blocked` is true while a permission or form replaces the prompt, which hides
    /// the dock as well (`disabled()`).
    pub fn sync(&self, tui: &Tui, changes: &Changes, blocked: bool) {
        if changes.has(&self.0.session, Touched::PENDING) {
            self.0.update(tui);
        }
        self.0.root.visible(self.0.count.get() > 0 && !blocked);
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        // The command may run while the view drops, so the layers go afterwards.
        let layers = std::mem::take(&mut *self.0.layers.borrow_mut());
        if let Some(tui) = self.0.tui.upgrade() {
            tui.app.defer(move |_| drop(layers));
        }
    }
}

impl Inner {
    fn register(self: &Rc<Self>, tui: &Tui) {
        // The count of the last update: keymap conditions must not lock the store.
        let queued = Condition::when(bind!(self, |inner| inner.count.get() > 0));
        let command = TuiCommand::new("session.queued_prompts", bind!(self, |inner, _, _| inner.open()))
            .title("View queued prompts")
            .group("Prompt")
            .bind(Bind::Off)
            .palette()
            .enabled(queued);
        for layer in [KeymapLayer::global(vec![command]), KeymapLayer::default().bindings(["session.queued_prompts"])] {
            match tui.keymap.layer(layer) {
                Ok(disposer) => self.layers.borrow_mut().push(disposer),
                Err(error) => log::error!("queued prompts keymap layer: {error}"),
            }
        }
    }

    /// `<count> queued · <first prompt on one line>`, or nothing without queued prompts.
    fn update(&self, tui: &Tui) {
        let (count, preview) = tui.data.read(|state| {
            let mut users = users(state, &self.session);
            let first = users.next();
            let count = usize::from(first.is_some()) + users.count();
            (count, first.and_then(|user| dock_preview(&user.payload.text)))
        });
        self.count.set(count);
        if count == 0 {
            self.label.set_text("");
            return;
        }
        let theme = tui.page();
        let mut spans = vec![Span::styled(format!("{count} queued"), Style::new().fg(theme.text.base))];
        if let Some(preview) = preview {
            spans.push(Span::raw(preview));
        }
        self.label.set_text(spans);
    }

    fn open(self: &Rc<Self>) {
        if let Some(tui) = self.tui.upgrade() {
            crate::dialogs::queued::show(&tui, self);
        }
    }

    /// `queued_prompt.undo`: takes a queued prompt back into the composer, unless the composer is in shell mode
    /// with text. Recover media before canceling; restore the draft only after cancellation succeeds.
    pub(crate) fn undo(&self, tui: &Tui, inbox: &str, close_owned: impl FnOnce(&Tui) -> bool + 'static) {
        let Some(prompt) = self.prompt.upgrade() else { return };
        let Some(restored) = tui.data.read(|state| {
            users(state, &self.session).find(|user| user.id.as_str() == inbox).map(|user| {
                let payload = &user.payload;
                super::actions::projected(
                    &payload.text,
                    payload.files.as_deref(),
                    payload.agents.as_deref(),
                    payload.skills.as_deref(),
                )
            })
        }) else {
            return;
        };
        if prompt.mode.get() == Mode::Shell && !prompt.textarea.text().is_empty() {
            tui.toasts.show(ToastOptions::new(Variant::Error, "Leave shell mode before undoing a queued prompt"));
            return;
        }
        let (session, prompt, inbox) = (self.session.clone(), Rc::downgrade(&prompt), inbox.to_owned());
        super::actions::read_back(tui, restored, true, move |tui, restored| {
            // The prompt might have started steering while its attachments were being restored.
            if !tui.data.read(|state| ids(state, &session).any(|id| id == inbox)) {
                return;
            }
            if prompt
                .upgrade()
                .is_some_and(|prompt| prompt.mode.get() == Mode::Shell && !prompt.textarea.text().is_empty())
            {
                tui.toasts.show(ToastOptions::new(Variant::Error, "Leave shell mode before undoing a queued prompt"));
                return;
            }
            let target = session.clone();
            mutate(tui, &session, Action::Cancel, &inbox, Some("undo"), move |tui, undone| {
                if !undone {
                    return;
                }
                super::actions::append_prompt(tui, &target, restored, false);
                if close_owned(tui)
                    && *tui.route() == (crate::routes::Route::Session { id: target })
                    && let Some(prompt) = prompt.upgrade()
                {
                    tui.app.focus(&prompt.textarea);
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::dock_preview;

    #[test]
    fn dock_preview_replaces_only_lf_at_every_byte_boundary() {
        assert_eq!(dock_preview(""), None);
        assert_eq!(dock_preview("a\r\n末\n🧭\u{2028}").as_deref(), Some(" · a\r 末 🧭\u{2028}"));

        for size in 0..=96 {
            let suffix = "x\n\r\ń末";
            let prompt = format!("{}{suffix}", "w".repeat(size));
            let expected = format!(" · {}x \r ́末", "w".repeat(size));
            assert_eq!(dock_preview(&prompt).as_deref(), Some(expected.as_str()));
        }

        // The visible prefix may end where a grapheme continues outside the byte limit.
        for (prefix, ending) in [(1020, "👩‍🚀\nx"), (1022, "\r\nx"), (1022, "e\u{0301}\nx")] {
            let plain = "w".repeat(prefix);
            assert_eq!(dock_preview(&format!("{plain}{ending}")), Some(format!(" · {plain}…")));
        }
    }
}
