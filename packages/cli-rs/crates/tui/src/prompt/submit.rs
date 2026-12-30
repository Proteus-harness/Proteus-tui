//! Submit, queue, and steer prompts. Restore the snapshot on failure only if the user has not started a new draft.

use indexmap::IndexMap;
use opencode_api::client::Client;
use opencode_api::generated::{
    AbsolutePath, AgentID, LocationPublicRef, ModelRef, SessionCommandInput, SessionInboxDelivery, SessionInboxInfo,
    SessionPromptInput, SessionRevertCommitInput, SessionSwitchAgentInput, SessionSwitchModelInput,
    SessionSyntheticInput,
};
use opencode_store::Gate;
use opencode_store::{CreateSession, Error, Prompt};

use super::autocomplete::parts;
use super::draft::Draft;
use super::editor::{Inner, Mode};

use crate::features::commands::{self, Submission};
use crate::prelude::*;

pub fn submit(prompt: &Rc<Inner>, delivery: SessionInboxDelivery) -> bool {
    let Some(tui) = prompt.tui.upgrade() else { return false };
    // A second Enter while one submit runs must not send the cleared prompt.
    if prompt.submitting.replace(true) {
        return false;
    }
    let handled = run(&tui, prompt, delivery);
    prompt.submitting.set(false);
    handled
}

fn run(tui: &Tui, prompt: &Rc<Inner>, delivery: SessionInboxDelivery) -> bool {
    // Submit after the staged worktree exists.
    if prompt.staging.creating() {
        return false;
    }
    if prompt.autocomplete.get().is_some_and(|complete| complete.visible().is_some()) {
        return false;
    }
    let text = prompt.textarea.text();
    let trimmed = text.trim();
    let empty = trimmed.is_empty();
    let queue = delivery == SessionInboxDelivery::Queue;
    // A draft restored from older history may still carry the old shell mode.
    if prompt.mode.get() == Mode::Shell {
        warn(tui, "Режим оболочки недоступен. Нажмите Esc, чтобы вернуться к вводу.");
        return false;
    }
    if empty && (prompt.session.is_none() || queue) {
        // An empty Enter in a session steers its first queued prompt.
        return match (&prompt.session, queue) {
            (Some(session), false) => steer_first_queued(tui, session),
            _ => false,
        };
    }
    let exit = matches!(trimmed, "exit" | "quit" | ":q");
    let text = super::paste::expand_input(prompt, text, None);
    let menu = if commands::slash_head(&text).is_some() {
        commands::Menu::new(tui.keymap.commands())
    } else {
        commands::Menu::default()
    };
    let slash = menu.local_action(&text);
    if queue && (exit || slash.is_some()) {
        warn(tui, "This prompt cannot be queued");
        return false;
    }
    if exit {
        tui.keymap.dispatch("app.exit", None);
        return true;
    }
    if let Some((id, input)) = slash {
        prompt.clear(tui);
        tui.prompt.after_interrupts(tui, prompt.session.as_ref(), move |tui| {
            tui.keymap.dispatch(&id, Some(&input));
        });
        return true;
    }
    // Include editor context once, before the prompt.
    let editor = prompt
        .editor_context(tui)
        .filter(|_| tui.prompt.editor.label_state() == super::editor_context::LabelState::Pending);
    if queue && editor.is_some() {
        warn(tui, "Editor context cannot be queued");
        return false;
    }

    let Some(catalog) = prompt.catalog.borrow().clone() else {
        // Retry when catalogs load only if the prompt text still matches.
        *prompt.startup.borrow_mut() = Some((prompt.textarea.text(), delivery));
        return true;
    };
    prompt.startup.take();
    let Some(submission) = menu.submit(&text, &catalog.commands) else {
        warn(tui, "Неизвестная команда. Начните с //, чтобы отправить текст с символом /.");
        return false;
    };
    let session = prompt.session_info(tui);
    let Some(selection) = crate::dialogs::model::prompt_selection_id(tui) else { return false };
    let Some(model) = selection.model.clone() else {
        warn(tui, "Модель не выбрана. Откройте /models или проверьте профиль Proteus.");
        return false;
    };
    if !catalog.available(&model) {
        tui.toasts.show(
            ToastOptions::new(
                Variant::Warning,
                format!("{}/{} is not available in this session's location", model.provider_id, model.model_id),
            )
            .title("Model unavailable"),
        );
        return false;
    }
    // Kept files still being read again go once they are read (`await readKeptAttachments`).
    if prompt.wait_for_kept(&delivery) {
        return true;
    }
    // Files history or the stash kept as local paths go as the bytes read again, never as this machine's paths.
    let local = tui.startup.args.local;
    let server = super::media::prompt_server(tui.data.client().base_url());
    let origin = tui.rich_media().then_some(server.as_str());
    let kept = tui.state_dir().map(|state| super::media::prompt_media_directory(&state));
    // These projections only read the attachment arrays. Keep the live
    // draft until they are prepared, then let history and recovery own it.
    let (files, unreadable, agents, skills) = {
        let live = prompt.prompt.borrow();
        let (files, unreadable) = super::media::sendable_files(&live, local, origin, kept.as_deref());
        (files, unreadable, parts::agents(&live), parts::skills(&live))
    };
    if !unreadable.is_empty() {
        let them = if unreadable.len() == 1 { "it" } else { "them" };
        let message = format!("Could not read {} again, so the prompt was sent without {them}", unreadable.join(", "));
        tui.toasts.show(ToastOptions::new(Variant::Warning, message));
    }
    let files = serde_json::from_value(files).ok();
    // A blank Enter does not reset the input. A real send already replaces
    // the draft; transfer the exact outgoing snapshot rather than cloning it.
    let entry = if empty {
        prompt.snapshot()
    } else {
        let entry = prompt.reset_and_snapshot();
        let hook = prompt.on_submit.borrow().clone();
        if let Some(hook) = hook {
            hook(tui);
        }
        entry
    };
    // Check staging before moving the draft: ordinary first sends need no backup copy.
    if prompt.session.is_none()
        && let Some(name) = prompt.staging.pending_new()
    {
        super::r#move::create(tui, prompt, name, move |tui, prompt, directory| {
            let typed = prompt.textarea.text();
            if !typed.is_empty() {
                // Preserve text typed during worktree creation as the home draft.
                let mut draft = prompt.snapshot();
                draft["text"] = Value::String(typed);
                tui.prompt.drafts.save(None, Draft { prompt: draft, cursor: u32::MAX });
            }
            prompt.restore(entry);
            prompt.textarea.set_cursor_offset(prompt.text_end());
            if directory.is_some() {
                submit(prompt, delivery);
            }
        });
        return true;
    }
    let agent = selection.agent.clone();
    let model = model.model_ref();
    // `--session` with an unknown ID names the first session created here (`takeNewSessionID`).
    let startup_id = prompt.session.is_none().then(|| tui.startup.take_new_session_id()).flatten();
    let (target, creation) = match &prompt.session {
        Some(session) => (session.clone(), None),
        None => {
            let (id, task) = tui.data.session_create(CreateSession {
                id: startup_id.clone(),
                agent: Some(agent.clone()),
                model: Some(model.clone()),
                location: Some(LocationPublicRef {
                    directory: AbsolutePath(
                        prompt.staging.directory().unwrap_or_else(|| prompt.location(tui).directory),
                    ),
                }),
                ..CreateSession::default()
            });
            (id, Some(task))
        }
    };
    let created = creation.is_some();
    // New-session sends wait for creation and the environment upload.
    let environment = created.then(|| tui.startup.args.environment.clone()).flatten();
    let commit = Commit {
        interrupted: tui.prompt.interrupted(&target),
        client: tui.data.client().clone(),
        session: target.clone(),
        environment: environment.clone(),
        switch_agent: session.as_ref().is_some_and(|session| session.agent.as_ref() != Some(&agent)).then_some(agent),
        model,
    };
    tui.local.track_commit(&target, &commit.model, &selection.agent.0);

    if empty {
        // A blank Enter commits the selection, then steers the first queued prompt.
        let (owner, weak) = (tui.weak(), prompt.this.clone());
        tui.app.spawn(async move { commit.run().await }, move |_, result| {
            if let Err(error) = result {
                fail(&owner, &weak, "Failed to prepare session", &error, || entry);
            } else if let Some(tui) = weak.upgrade().and_then(|prompt| prompt.tui.upgrade())
                && let Some(session) = weak.upgrade().and_then(|prompt| prompt.session.clone())
            {
                steer_first_queued(&tui, &session);
            }
        });
        return true;
    }

    // History, its writer, and recovery all retain the same immutable snapshot.
    let entry = RecoveryDraft::new(entry);
    tui.prompt.history.append_shared(entry.clone(), server);
    prompt.history.reset();
    let failure = Failure {
        tui: tui.weak(),
        prompt: prompt.this.clone(),
        session: created.then(|| target.clone()),
        startup_id,
        entry,
    };
    match submission {
        Submission::Command { name, arguments } => {
            let input = SessionCommandInput {
                session_id: target.clone(),
                name: name.to_owned(),
                text: arguments.to_owned(),
                files,
                agents,
                skills,
                delivery: Some(Some(delivery)),
            };
            tui.app.spawn(
                async move {
                    if let Some(creation) = creation {
                        creation.await?;
                    }
                    let client = commit.client.clone();
                    commit.run().await?;
                    client.session_command(&input).await.map_err(Error::new)
                },
                move |_, result| failure.check("Failed to run command", result),
            );
        }
        Submission::Text(submitted) => {
            // Move the unchanged expanded input without keeping spare capacity in the request.
            // The escaped-slash view and any other slice retain the exact copy path.
            let body = if std::ptr::eq(submitted, text.as_str()) && text.capacity() == text.len() {
                text
            } else {
                submitted.to_owned()
            };
            // The store admits the prompt at once and rolls it back if the server rejects it; it
            // waits for a session being created.
            let input = SessionPromptInput {
                session_id: target.clone(),
                text: body,
                files,
                agents,
                skills,
                delivery: Some(Some(delivery)),
                ..SessionPromptInput::default()
            };
            // The context is admitted first, hidden (`resume: false`), after the session exists.
            let gate = editor.as_ref().map(|selection| -> Gate {
                let client = tui.data.client().clone();
                let input = SessionSyntheticInput {
                    session_id: target.clone(),
                    text: selection.reminder(),
                    resume: Some(Some(false)),
                    ..SessionSyntheticInput::default()
                };
                let interrupted = tui.prompt.interrupted(&target);
                Box::pin(async move {
                    interrupted.await;
                    if let Some(creation) = creation {
                        creation.await?;
                    }
                    client.session_synthetic(&input).await.map(drop).map_err(Error::new)
                })
            });
            // Revert and send are sequential. Pass the original recovery snapshot along, never
            // re-read the editor or keep a second copy while the revert is pending.
            let send = move |tui: &Tui, failure: Failure| {
                let task = tui.data.prompt_discard(Prompt {
                    input,
                    gate,
                    prepare: Some(Box::new(move || -> Gate { Box::pin(commit.run()) })),
                });
                tui.app.spawn(task, move |_, result| failure.check("Failed to send prompt", result));
            };
            // A staged revert is committed before the prompt is admitted: the committed event drops every
            // inbox row at or after the boundary, which would include the new prompt.
            if session.as_ref().is_some_and(|info| info.revert.is_some()) {
                let client = tui.data.client().clone();
                let input = SessionRevertCommitInput { session_id: target.clone() };
                // The send follows the TUI, not this composer: leaving the session must not drop it.
                tui.app.spawn(
                    async move { client.session_revert_commit(&input).await.map_err(Error::new) },
                    move |_, result| {
                        let Some(tui) = failure.tui.upgrade() else { return };
                        match result {
                            Ok(()) => send(&tui, failure),
                            Err(error) => {
                                fail(&failure.tui, &failure.prompt, "Failed to commit revert", &error, || {
                                    RecoveryDraft::unwrap_or_clone(failure.entry)
                                })
                            }
                        }
                    },
                );
            } else {
                send(tui, failure);
            }
            if editor.is_some() {
                tui.prompt.editor.mark_sent();
            }
        }
    }
    if created && editor.is_some() {
        tui.prompt.editor.preserve_from_new_session();
    }

    if created {
        prompt.staging.finish(prompt);
        // Navigating replaces this prompt, so it runs after the key that submitted; not once creation failed.
        tui.app.defer(bind!(tui, |tui, _| {
            if tui.data.read(|state| state.session(&target).is_some()) {
                tui.navigate(Route::Session { id: target.clone() });
            }
        }));
    }
    true
}

/// The selection a submit commits before it sends (`prepareAgent` and `commitModel`).
struct Commit {
    /// The session's pending interrupt requests, answered before anything here is sent.
    interrupted: futures_util::future::BoxFuture<'static, ()>,
    client: Client,
    session: SessionID,
    environment: Option<IndexMap<String, String>>,
    switch_agent: Option<AgentID>,
    model: ModelRef,
}

impl Commit {
    async fn run(self) -> Result<(), Error> {
        self.interrupted.await;
        if let Some(variables) = self.environment {
            opencode_store::environment::upload(&self.client, &self.session, variables).await.map_err(Error::new)?;
        }
        if let Some(agent) = self.switch_agent {
            let input = SessionSwitchAgentInput { session_id: self.session.clone(), agent };
            self.client.session_switch_agent(&input).await.map_err(Error::new)?;
        }
        let input = SessionSwitchModelInput { session_id: self.session, model: self.model };
        self.client.session_switch_model(&input).await.map_err(|error| {
            Error::new(opencode_api::error::Error::Transport(format!("Failed to switch model: {error}")))
        })
    }
}

type RecoveryDraft = std::sync::Arc<Value>;

struct Failure {
    tui: std::rc::Weak<Tui>,
    prompt: std::rc::Weak<Inner>,
    session: Option<SessionID>,
    startup_id: Option<SessionID>,
    entry: RecoveryDraft,
}

impl Failure {
    fn check<T>(self, title: &str, result: Result<T, Error>) {
        let Err(error) = result else { return };
        let Some(session) = self.session else {
            fail(&self.tui, &self.prompt, title, &error, || RecoveryDraft::unwrap_or_clone(self.entry));
            return;
        };
        let Some(tui) = self.tui.upgrade() else { return };
        let exists = tui.data.read(|state| state.session(&session).is_some());
        let title = if exists { "Failed to set up session" } else { "Creating a session failed" };
        if let Some(id) = self.startup_id.filter(|_| !exists) {
            tui.startup.restore_new_session_id(id);
        }
        tui.toasts.show(ToastOptions::new(Variant::Error, error.tui_message()).title(title));
        let routed = *tui.route() == (Route::Session { id: session.clone() });
        let active =
            tui.prompt.current.borrow().upgrade().filter(|inner| routed && inner.session.as_ref() == Some(&session));
        let typed = active.as_ref().map(|inner| inner.snapshot()).filter(|prompt| prompt["text"] != "");
        let draft = match typed {
            Some(prompt) => Draft { prompt, cursor: u32::MAX },
            None => tui
                .prompt
                .drafts
                .take(Some(&session))
                .unwrap_or_else(|| Draft { prompt: RecoveryDraft::unwrap_or_clone(self.entry), cursor: u32::MAX }),
        };
        tui.prompt.drafts.save(None, draft);
        if let Some(active) = active {
            active.reset();
        }
        if crate::tabs::Tabs::enabled(&tui) {
            crate::tabs::close(&tui, Some(&session.0));
        } else if routed {
            tui.navigate(Route::Home);
        }
    }
}

/// Report submission failure even after unmount; restore the draft only if no new input replaces it.
fn fail(
    tui: &std::rc::Weak<Tui>,
    prompt: &std::rc::Weak<Inner>,
    title: &str,
    error: &Error,
    recover: impl FnOnce() -> Value,
) {
    let Some(tui) = tui.upgrade() else { return };
    tui.toasts.show(ToastOptions::new(Variant::Error, error.tui_message()).title(title));
    let Some(prompt) = prompt.upgrade() else { return };
    let attached = {
        let draft = prompt.prompt.borrow();
        ["files", "agents", "skills", "pasted"]
            .iter()
            .any(|key| draft.get(*key).and_then(Value::as_array).is_some_and(|parts| !parts.is_empty()))
    };
    if !attached && prompt.textarea.text().is_empty() {
        prompt.restore(recover());
        prompt.textarea.set_cursor_offset(prompt.text_end());
    }
}

/// `onEmptySubmit` in a session: steers the first queued prompt, if any.
fn steer_first_queued(tui: &Tui, session: &SessionID) -> bool {
    let queued = tui.data.read(|state| {
        state.pending(session).iter().find_map(|item| match item {
            SessionInboxInfo::User(user) if user.delivery == SessionInboxDelivery::Queue => Some(user.id.clone()),
            _ => None,
        })
    });
    let Some(inbox) = queued else { return false };
    crate::routes::session::queued::mutate(
        tui,
        session,
        crate::routes::session::queued::Action::Steer,
        &inbox.0,
        None,
        |_, _| {},
    );
    true
}

fn warn(tui: &Tui, message: &str) {
    tui.toasts.show(ToastOptions::new(Variant::Warning, message));
}
