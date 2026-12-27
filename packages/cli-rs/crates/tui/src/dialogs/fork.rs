//! Fork a session in full or before a selected prompt.

use opencode_api::generated::{
    PromptAgentAttachment, PromptFileAttachment, PromptSkillAttachment, SessionForkInput, SessionMessageGetInput,
    SessionMessageID,
};
use opencode_ui::dialog::{DIALOG_LIST_INSET, layout_with};
use opencode_ui::motion::Spinner;

use crate::dialogs::timeline::{time, with_prompts};
use crate::prelude::*;

pub type OnMove = Rc<dyn Fn(&Tui, Option<String>)>;

/// `DialogFork`. With `message`, it forks before that prompt at once, as the message actions do.
pub fn show(tui: &Tui, session: SessionID, message: Option<String>, on_move: OnMove) {
    if let Some(message) = message {
        fork(tui, session, Some(message));
        return;
    }
    let weak = tui.weak();
    with_prompts(tui, &session.clone(), move |tui, prompts| {
        let options = Rc::new(
            std::iter::once(SelectOption::new("Full session", None))
                .chain(
                    prompts
                        .into_iter()
                        .map(|(id, title, created)| SelectOption::new(title, Some(id)).footer(time(created))),
                )
                .collect::<Vec<_>>(),
        );
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Fork session", Vec::new());
                let on_move = on_move.clone();

                props.current = Some(None);
                // The selected row already owns its message ID. A shared handler also covers the full-session row.
                props.on_select = Some(Rc::new({
                    let session = session.clone();
                    bind!(weak, |tui, option: &SelectOption<Option<String>>| fork(
                        &tui,
                        session.clone(),
                        option.value.clone()
                    ))
                }));
                props.on_move = Some(Rc::new(bind!(weak, |tui, option: &SelectOption<Option<String>>| on_move(
                    &tui,
                    option.value.clone()
                ))));
                select::select_shared(cx, props, options.clone()).0
            },
            None,
            large(),
        );
    });
}

/// Open the fork with the selected prompt ready to edit. A prompt older than the loaded messages comes from the server
/// first; when it can't, the fork fails as one the server refused does.
fn fork(tui: &Tui, session: SessionID, message: Option<String>) {
    let shown = pending(tui);
    let source = Route::Session { id: session.clone() };
    let loaded = message
        .as_deref()
        .and_then(|message| tui.data.read(|state| state.message(&session, message).map(ForkDraft::from_loaded)));
    let get = message
        .clone()
        .filter(|_| loaded.is_none())
        .map(|message| SessionMessageGetInput { session_id: session.clone(), message_id: SessionMessageID(message) });
    let client = tui.data.client().clone();
    let input = SessionForkInput { session_id: session, before: message.map(SessionMessageID) };
    tui.app.spawn(
        async move {
            let fetched = match get {
                Some(get) => ForkDraft::from_fetched(client.session_message_get(&get).await?),
                None => None,
            };
            client.session_fork(&input).await.map(|info| (info, fetched))
        },
        bind!(tui, |tui, _, result| {
            let shown = shown.get();
            if shown {
                tui.dialogs.clear();
            }
            let (info, fetched) = match result {
                Ok(result) => result,
                Err(error) => {
                    tui.toasts.show(
                        ToastOptions::new(Variant::Error, error.to_string()).duration(Duration::from_millis(5000)),
                    );
                    return;
                }
            };
            let id = info.id.clone();
            tui.data.remember(info);
            // The confirmed fork still exists after dismissal. Don't switch tabs or replace the new draft.
            if shown && *tui.route() == source {
                let prompt = loaded.flatten().or(fetched).map(|draft| draft.restore(&tui.app));
                tui.navigate(Route::Session { id: id.clone() });
                // After the composer mounts: `media:` refs reach it only once their bytes are read back.
                if let Some(prompt) = prompt {
                    crate::routes::session::actions::append_prompt(&tui, &id, prompt, false);
                }
            }
            tui.toasts
                .show(ToastOptions::new(Variant::Success, "Forked session").duration(Duration::from_millis(4000)));
        }),
    );
}

/// Retain only the composer data while the fork request is pending, never the message's unrelated metadata.
struct ForkDraft {
    text: String,
    files: Option<Vec<PromptFileAttachment>>,
    agents: Option<Vec<PromptAgentAttachment>>,
    skills: Option<Vec<PromptSkillAttachment>>,
}

impl ForkDraft {
    fn from_loaded(message: &SessionMessageInfo) -> Option<Self> {
        let SessionMessageInfo::User(user) = message else { return None };
        Some(Self {
            text: user.text.clone(),
            files: user.files.clone(),
            agents: user.agents.clone(),
            skills: user.skills.clone(),
        })
    }

    fn from_fetched(message: SessionMessageInfo) -> Option<Self> {
        let SessionMessageInfo::User(user) = message else { return None };
        Some(Self { text: user.text, files: user.files, agents: user.agents, skills: user.skills })
    }

    fn restore(self, app: &App) -> Value {
        let projected = crate::routes::session::actions::projected(
            &self.text,
            self.files.as_deref(),
            self.agents.as_deref(),
            self.skills.as_deref(),
        );
        crate::routes::session::actions::restored(app, projected)
    }
}

/// The pending view: the header and a spinner, at the list inset.
fn pending(tui: &Tui) -> Rc<Cell<bool>> {
    let shown = Rc::new(Cell::new(true));
    let closed = shown.clone();
    tui.dialogs.replace(
        move |cx| {
            let spinner = Spinner::new(&cx.app).color(cx.theme.text.muted).label("Forking session…");
            layout_with(cx, &header(cx, HeaderProps::new("Fork session")), &spinner, None, DIALOG_LIST_INSET, 1)
        },
        Some(Box::new(move || closed.set(false))),
        large(),
    );
    shown
}

fn large() -> DialogOptions {
    DialogOptions::new(DialogSize::Large)
}
