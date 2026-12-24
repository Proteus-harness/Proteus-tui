//! Session route: transcript, docks, prompts, and sidebar.

pub mod actions;
pub mod find;
pub mod find_view;
pub mod form;
pub mod grouping;
pub mod history;
pub mod messages;
pub mod navigation;
pub mod permission;
pub mod queued;
pub mod scroll;
pub(crate) mod shell_output;
pub mod sidebar;
pub mod tools;

use opencode_api::generated::SessionMessageAssistantContentItem;
use opencode_store::Task;
use std::collections::BTreeSet;

use super::RouteView;
use messages::list::TAIL_ROWS;

use crate::prelude::*;

pub struct Session {
    id: SessionID,
    frame: crate::frame::SessionFrame,
    sidebar: sidebar::Sidebar,
    transcript: messages::list::Transcript,
    scroll: scroll::Controls,
    find: find_view::Find,
    _actions: actions::Actions,
    queued: queued::Queued,
    slot: RefCell<opencode_plugin::SlotMount>,
    composer_top: View,
    composer: crate::composer::Composer,
    permission: permission::Permission,
    form: form::SessionForms,
    location: crate::routes::location_missing::LocationMissing,
    prompt: crate::prompt::editor::Prompt,
    blocked_by_request: Rc<Cell<bool>>,
    parent_link: Text,
    /// The grammars of the first page are still to prewarm, once its read settles.
    prewarm: Cell<bool>,
}

impl Session {
    pub fn new(tui: &Tui, id: SessionID) -> Self {
        let app = &tui.app;
        let transcript = messages::list::Transcript::new(tui);
        let scroll = scroll::Controls::new(tui, &transcript);
        let permission = permission::Permission::new(tui, &id);
        let form = form::SessionForms::new(tui, &id);
        let location = crate::routes::location_missing::LocationMissing::new(tui, &id);
        let prompt = crate::prompt::editor::mount(tui, Some(&id));
        let blocked_by_request = Rc::new(Cell::new(false));
        let blocked_by_composer = Rc::new(Cell::new(false));
        let find = find_view::Find::new(tui, &transcript, &scroll, {
            let (prompt_root, textarea) = (prompt.root().clone(), prompt.textarea().clone());
            let (req, comp) = (blocked_by_request.clone(), blocked_by_composer.clone());
            move |tui: &Tui, open: bool| {
                if open {
                    prompt_root.visible(false);
                } else if !req.get() && !comp.get() {
                    prompt_root.visible(true);
                    if tui.dialogs.is_open() {
                        tui.dialogs.refocus(&textarea);
                    } else {
                        tui.app.focus(&textarea);
                    }
                }
            }
        });
        let prompt_available = {
            let (req, comp) = (blocked_by_request.clone(), blocked_by_composer.clone());
            move || !req.get() && !comp.get()
        };
        let actions = actions::Actions::new(tui, &id, &scroll, &find, prompt_available);
        scroll.follow_submits(&prompt);
        let queued = queued::Queued::new(tui, &id, prompt.weak());
        let parent_link = Text::new(app, "◀ Родительский чат  ·  Только чтение")
            .fg(tui.page().text.feedback.info.base)
            .wrap(WrapMode::None)
            .truncate(true)
            .selectable(false)
            .mouse_pointer(MousePointer::POINTER)
            .visible(false);
        let child = id.clone();
        let weak = tui.weak();
        parent_link.on_click(move |cx, _| {
            if let Some(tui) = weak.upgrade()
                && let Some(parent) = read_only_parent(&tui, &child)
            {
                cx.stop_propagation();
                tui.app.defer(bind!(tui, |tui, _| {
                    crate::tabs::open(&tui, parent.as_str());
                    tui.show_session(parent);
                }));
            }
        });
        let rest = View::new(app)
            .column()
            .shrink(0.0)
            .child(permission.root())
            .child(form.root())
            .child(location.root())
            .child(find.root())
            .child(&parent_link)
            .child(prompt.root());
        let composer = crate::composer::Composer::new(tui, &id, {
            let (rest, textarea) = (rest.clone(), prompt.textarea().clone());
            let prompt_root = prompt.root().clone();
            let find_weak = find.weak();
            let comp = blocked_by_composer.clone();
            Rc::new(move |tui: &Tui, open: bool| {
                comp.set(open);
                if open && let Some(find) = find_weak.upgrade() {
                    find.close(tui, false);
                }
                rest.visible(!open);
                if open {
                    if tui.app.focused().is_some_and(|widget| widget.id() == textarea.id()) {
                        tui.app.blur();
                    }
                } else if prompt_root.is_visible() {
                    if tui.dialogs.is_open() {
                        tui.dialogs.refocus(&textarea);
                    } else {
                        tui.app.focus(&textarea);
                    }
                }
            })
        });
        let composer_top = View::new(app).column().shrink(0.0);
        let slot = composer_slot(tui, &composer_top, &id);
        let column = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            // A blank row under the footer, as TypeScript's (`packages/tui/src/routes/session/index.tsx:1674`).
            .padding_edge(Edge::Bottom, 1)
            .child(transcript.root())
            .child(queued.root())
            .child(&composer_top)
            .child(composer.root())
            .child(&rest);
        let frame = crate::frame::SessionFrame::new(tui, &id, &column);
        let sidebar = sidebar::mount(tui, &frame.root(), &id);
        let synced = (tui.data.session_sync(&id, true), tui.data.message_sync(&id));
        missing(tui, &id, synced.0.clone());
        // Once the session is read, the running jobs of its tree, for the composer and the prompt footer.
        let read = id.clone();
        tui.app.spawn(
            synced.0.clone(),
            bind!(tui, |tui, _, session: Result<(), opencode_store::Error>| {
                if session.is_ok() {
                    let root = tui.data.read(|state| SessionID::from(state.root(&read)));
                    drop(tui.data.job_sync(&root));
                }
            }),
        );
        load(tui, synced.1.clone());
        // `restoreScrollPosition` waits for the first sync (`synced`, `rowsSynced`).
        tui.app.spawn(
            async move { futures_util::future::join(synced.0, synced.1).await },
            bind!(scroll.0, |inner, _, (session, messages)| {
                let (Ok(()), Ok(())) = (session, messages) else { return };
                if let Some(tui) = inner.tui.upgrade() {
                    scroll::Controls(inner).restore(&tui);
                }
            }),
        );
        Self {
            id,
            frame,
            sidebar,
            transcript,
            scroll,
            find,
            _actions: actions,
            queued,
            slot: RefCell::new(slot),
            composer_top,
            composer,
            permission,
            form,
            location,
            prompt,
            blocked_by_request,
            parent_link,
            prewarm: Cell::new(true),
        }
    }
}

impl RouteView for Session {
    fn root(&self) -> View {
        self.frame.root()
    }

    fn sync(&self, tui: &Tui, changes: &Changes) {
        // Reconnect invalidates cached reads because the client can miss events while disconnected.
        if changes.all() {
            form::quiet(tui, tui.data.session_sync(&self.id, true));
            form::quiet(tui, tui.data.message_sync(&self.id));
            form::quiet(tui, tui.data.pending_sync(&self.id));
        }
        if changes.has(&self.id, Touched::INFO) {
            crate::features::location::session(tui, &self.id);
        }
        if self.prewarm.get() && tui.data.read(|state| state.messages_read(&self.id)) {
            self.prewarm.set(false);
            prewarm(tui, &self.id);
        }
        self.transcript.sync(tui, &self.id, changes);
        if self.find.is_open()
            && (changes.has(&self.id, Touched::SHAPE | Touched::CONTENT | Touched::PENDING | Touched::INFO)
                || changes.any(Touched::INFO))
        {
            self.find.sync(tui, changes.any(Touched::INFO));
        }
        let prompting = self.blocked_by_request.get();
        self.permission.sync(tui, changes);
        self.form.sync(tui, changes, self.permission.active());
        self.location.sync(tui);
        let next_blocked = self.permission.active() || self.form.active() || self.location.active();
        let read_only = read_only_parent(tui, &self.id).is_some();
        self.parent_link.visible(read_only && !next_blocked);
        self.blocked_by_request.set(next_blocked || read_only);
        if next_blocked && self.find.is_open() {
            self.find.close(tui, false);
        }
        // Before the composer follows: a composer that closes as a request shows must not focus the prompt it hides,
        // and one that opens as the last request goes takes the keys from the prompt shown here.
        if self.blocked_by_request.get() != prompting {
            self.prompt.root().visible(prompting && !self.find.is_open());
            if prompting && tui.dialogs.is_open() {
                tui.dialogs.refocus(self.prompt.textarea());
            } else if prompting && !self.composer.open() && !self.find.is_open() {
                self.prompt.focus(tui);
            }
        }
        self.composer.sync(tui, self.form.active(), self.permission.active(), !self.frame.session_active());
        let blocked = self.permission.active() || self.form.active() || self.composer.open();
        self.queued.sync(tui, changes, blocked);
        crate::plugins::host::changed(tui, changes, |changed| self.slot.borrow().sync(tui, changed));
        self.prompt.sync(tui, changes);
        if read_only && tui.app.focused().is_some_and(|widget| widget.id() == self.prompt.textarea().id()) {
            tui.app.blur();
        }
        self.sidebar.sync(tui, changes);
    }

    fn restyle(&self, tui: &Tui) -> bool {
        self.transcript.restyle(tui);
        self.scroll.restyle(tui);
        self.find.restyle(tui);
        self.queued.restyle(tui);
        // Plugin claims take the theme when they render, so the slot renders them again where they are.
        self.composer_top.clear();
        *self.slot.borrow_mut() = composer_slot(tui, &self.composer_top, &self.id);
        self.composer.restyle(tui);
        self.permission.restyle(tui);
        self.form.restyle();
        self.location.restyle(tui);
        self.prompt.restyle(tui);
        self.frame.restyle(tui);
        self.parent_link.fg(tui.page().text.feedback.info.base);
        self.sidebar.restyle(tui);
        true
    }

    fn focus_target(&self) -> Option<AnyWidget> {
        if self.form.active() {
            return self.form.editor().map(|textarea| textarea.as_any());
        }
        if self.find.is_open()
            && let Some(input) = self.find.input()
        {
            return Some(input.as_any());
        }
        (!self.blocked_by_request.get() && !self.composer.open()).then(|| self.prompt.textarea().as_any())
    }
}

fn read_only_parent(tui: &Tui, id: &SessionID) -> Option<SessionID> {
    tui.data.read(|state| {
        let data = state.session(id)?.metadata.as_ref()?.get("proteus")?;
        if !data.get("readOnly")?.as_bool()? {
            return None;
        }
        let parent = data.get("parentSessionID")?.as_str()?;
        (parent != id.as_str() && parent.starts_with("ses_")).then(|| SessionID(parent.to_owned()))
    })
}

fn composer_slot(tui: &Tui, parent: &View, id: &SessionID) -> opencode_plugin::SlotMount {
    crate::plugins::host::slot(
        tui,
        parent,
        opencode_plugin::slot::SESSION_COMPOSER_TOP,
        &opencode_plugin::slot::SlotInput { session_id: Some(id.0.clone()), ..Default::default() },
    )
}

/// Await the initial transcript read and toast its error.
fn load(tui: &Tui, task: Task<()>) {
    tui.app.spawn(
        task,
        opencode_ui::bind!(tui, |tui, _, result| {
            if let Err(error) = result {
                tui.toasts.error(error.tui_message());
            }
        }),
    );
}

/// Compiles likely grammars before the first frame, without making it scan an unbounded reply.
/// Highlighting still loads any grammar the preview does not reach.
fn prewarm(tui: &Tui, id: &SessionID) {
    let state = tui.data.state();
    opencode_ui::grammars::prewarm(prewarm_languages(state.messages(id)));
}

const PREWARM_BYTES: usize = 256 * 1024;
const PREWARM_PARTS: usize = 512;

fn prewarm_languages(messages: &[SessionMessageInfo]) -> BTreeSet<&str> {
    let parts = messages.iter().rev().take(TAIL_ROWS).flat_map(|message| match message {
        SessionMessageInfo::Assistant(assistant) => assistant.content.as_slice(),
        _ => &[],
    });
    let mut remaining = PREWARM_BYTES;
    let mut languages = BTreeSet::new();
    for content in parts.take(PREWARM_PARTS) {
        let text = match content {
            SessionMessageAssistantContentItem::Text(text) => text.text.as_str(),
            SessionMessageAssistantContentItem::Reasoning(reasoning) => reasoning.text.as_str(),
            _ => continue,
        };
        if text.len() > remaining {
            // Never interpret a truncated fence header as the name of a different grammar.
            let prefix = &text[..text.floor_char_boundary(remaining)];
            if let Some(end) = prefix.rfind('\n') {
                languages.extend(opencode_ui::grammars::fence_languages(&prefix[..=end]));
            }
            break;
        }
        languages.extend(opencode_ui::grammars::fence_languages(text));
        remaining -= text.len();
        if remaining == 0 {
            break;
        }
    }
    languages
}

/// Load the session. A missing session closes its tab, or returns home when tabs are off.
fn missing(tui: &Tui, id: &SessionID, task: Task<()>) {
    let id = id.clone();
    tui.app.spawn(
        task,
        opencode_ui::bind!(tui, |tui, _, result| {
            let message = match result {
                Err(error) => {
                    tui.toasts.error(error.tui_message());
                    // Failure to load a tab is not evidence the session was deleted.
                    if !missing_session_error(&error, &id) {
                        return;
                    }
                    None
                }
                Ok(()) if tui.data.read(|state| state.session(&id).is_none()) => {
                    Some(format!("Session not found: {}", id.0))
                }
                Ok(()) => return,
            };
            if *tui.route() != (crate::routes::Route::Session { id: id.clone() }) {
                return;
            }
            if let Some(message) = message {
                tui.toasts.error(message);
            }
            if crate::tabs::Tabs::enabled(&tui) {
                crate::tabs::close(&tui, Some(&id.0));
            } else {
                tui.navigate(crate::routes::Route::Home);
            }
        }),
    );
}

fn missing_session_error(error: &opencode_api::error::Error, id: &SessionID) -> bool {
    error.declared().is_some_and(|error| {
        error.status == 404
            && error.tag.as_deref() == Some("SessionNotFoundError")
            && error.body.get("sessionID").is_none_or(|session| session.as_str() == Some(id.0.as_str()))
    })
}

#[cfg(test)]
mod tests {
    use opencode_api::error::{DeclaredError, Error};
    use serde_json::json;

    use super::*;

    #[test]
    fn only_declared_absence_of_this_session_closes_its_tab() {
        let id = SessionID("open".into());
        let declared = |status, body| Error::Declared(Box::new(DeclaredError::new(status, body)));
        assert!(
            missing_session_error(&declared(404, json!({"_tag":"SessionNotFoundError", "sessionID":"open"})), &id,)
        );
        assert!(!missing_session_error(
            &declared(404, json!({"_tag":"SessionNotFoundError", "sessionID":"another"})),
            &id,
        ));
        assert!(!missing_session_error(&Error::UnexpectedStatus { status: 503 }, &id));
        assert!(!missing_session_error(&Error::UnexpectedStatus { status: 404 }, &id));
    }
}
