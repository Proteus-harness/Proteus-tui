//! Browse prompts newest first and jump to the highlighted message.

use std::ops::ControlFlow;

use opencode_api::error::Error;
use opencode_api::generated::{MessageListInputType, SessionInboxInfo, SessionMessageID};
use opencode_store::Window;
use opencode_util::time::Zone;

use crate::prelude::*;
use crate::routes::session::history::{self, Pages};

pub type OnMove = Rc<dyn Fn(&Tui, String)>;

const KEY: &str = "timeline";

/// A prompt as `(id, title, created)`; a title is the text on one line.
pub(crate) type Prompt = (String, String, f64);

pub fn show(tui: &Tui, session: SessionID, on_move: OnMove) {
    let weak = tui.weak();
    with_prompts(tui, &session.clone(), move |tui, prompts| {
        let options = Rc::new(
            prompts
                .into_iter()
                .map(|(id, title, created)| SelectOption::new(title, id).footer(time(created)))
                .collect::<Vec<_>>(),
        );
        // The page of a prompt still loading when the Timeline closes moves nothing.
        let (data, closed) = (tui.data.clone(), session.clone());
        let selection = Rc::new(Cell::new(0));
        let on_close: Box<dyn FnOnce()> = Box::new({
            let selection = selection.clone();
            move || {
                selection.set(selection.get() + 1);
                data.message_window_cancel(&closed);
            }
        });
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Timeline", Vec::new());
                let on_move = on_move.clone();

                props.search_in_title = true;
                props.title_placeholder = Some("Search timeline".to_owned());
                let (session, move_after_pick, selection) = (session.clone(), on_move.clone(), selection.clone());
                props.on_select = Some(Rc::new(bind!(weak, |tui, option: &SelectOption<String>| open(
                    &tui,
                    session.clone(),
                    option.value.clone(),
                    move_after_pick.clone(),
                    selection.clone()
                ))));
                props.on_move = Some(Rc::new(bind!(weak, |tui, option: &SelectOption<String>| on_move(
                    &tui,
                    option.value.clone()
                ))));
                select::select_shared(cx, props, options.clone()).0
            },
            Some(on_close),
            DialogOptions::new(DialogSize::Large).key(KEY),
        );
    });
}

/// Shows the actions of prompt `message` once the store holds it. A prompt outside the loaded messages loads the page
/// that holds it in their place first, and the transcript then jumps to it (`jump`), as moving onto it would have,
/// unless the Timeline closed meanwhile.
fn open(tui: &Tui, session: SessionID, message: String, on_move: OnMove, selection: Rc<Cell<u64>>) {
    if tui.data.read(|state| state.message(&session, &message).is_some()) {
        crate::dialogs::message::show(tui, session, message);
        return;
    }
    let request = selection.get() + 1;
    selection.set(request);
    tui.app.spawn(
        tui.data.message_window(&session, Window::Around(message.clone()), None),
        bind!(tui, |tui, _, result| {
            // A new Timeline has the same key. Only this instance's latest selection may replace it.
            if selection.get() != request
                || tui.dialogs.key().as_deref() != Some(KEY)
                || !matches!(&*tui.route(), Route::Session { id } if id == &session)
            {
                return;
            }
            match result {
                Ok(true) => {
                    on_move(&tui, message.clone());
                    crate::dialogs::message::show(&tui, session, message);
                }
                Ok(false) => {}
                Err(error) => tui.toasts.error(error.tui_message()),
            }
        }),
    );
}

/// Calls `then` with the prompts of `session`, newest first: at once from the loaded messages when they reach the
/// first one, or once the server has listed the older ones; every one from the server when the loaded messages do
/// not reach the newest.
pub(crate) fn with_prompts(tui: &Tui, session: &SessionID, then: impl FnOnce(&Tui, Vec<Prompt>) + 'static) {
    tui.cancel_timeline_listing();
    let (loaded, cursor) = tui.data.read(|state| match history::reaches_tail(state, session) {
        true => {
            let cursor = state.older_messages(session).map(|(cursor, asc)| Some((cursor.to_owned(), asc)));
            (newest_prompts(state.messages(session)), cursor)
        }
        // The prompts in the inbox come after every listed one, as their rows at the tail do.
        false => (pending_prompts(state.pending(session)), Some(None)),
    });
    let Some(cursor) = cursor else { return then(tui, loaded) };
    // Titles only: the pages keep files as `media:` refs instead of their bytes.
    let (client, session) = (tui.data.remote().media().clone(), session.clone());
    let route = Route::Session { id: session.clone() };
    let shown = (tui.dialogs.len(), tui.dialogs.key());
    let task = tui.app.spawn(
        async move { older_prompts(&client, &session, cursor, loaded).await },
        bind!(tui, |tui, _, result| {
            // Aborting removes the completion; keep the dialog and route checks for work that did finish.
            tui.timeline_listing.borrow_mut().take();
            let current =
                *tui.route() == route && (tui.dialogs.is_empty() || (tui.dialogs.len(), tui.dialogs.key()) == shown);
            match result {
                Ok(prompts) if current => then(&tui, prompts),
                Err(error) if current => tui.toasts.error(error.tui_message()),
                _ => {}
            }
        }),
    );
    *tui.timeline_listing.borrow_mut() = Some(task);
}

/// Append older server prompts to `loaded`, both newest first. Without a cursor this lists the whole stored session.
pub(crate) async fn older_prompts(
    pages: &impl Pages,
    session: &SessionID,
    cursor: Option<(String, bool)>,
    mut loaded: Vec<Prompt>,
) -> Result<Vec<Prompt>, Error> {
    history::older(pages, session, cursor, Some(MessageListInputType::User), |page| {
        loaded.extend(page.into_iter().filter_map(owned_message_prompt));
        ControlFlow::<()>::Continue(())
    })
    .await?;
    Ok(loaded)
}

/// The user messages as [`Prompt`]s, newest first.
pub(crate) fn newest_prompts(messages: &[SessionMessageInfo]) -> Vec<Prompt> {
    messages.iter().rev().filter_map(message_prompt).collect()
}

fn message_prompt(message: &SessionMessageInfo) -> Option<Prompt> {
    match message {
        SessionMessageInfo::User(user) => Some(prompt_title(&user.id, &user.text, user.time.created)),
        _ => None,
    }
}

fn owned_message_prompt(message: SessionMessageInfo) -> Option<Prompt> {
    let SessionMessageInfo::User(user) = message else { return None };
    Some((user.id.0, owned_prompt_title(user.text), user.time.created))
}

fn owned_prompt_title(mut text: String) -> String {
    // Small prompts are cheaper to handle on the original path. Only large,
    // sparsely broken prompts repay checking for the last line break first.
    let ready = if text.len() >= 512 {
        // On failure the sparse probe already found at least three breaks.
        replace_sparse_line_breaks(&mut text)
    } else {
        !text.contains('\n')
    };
    if ready {
        return text;
    }
    let mut bytes = text.into_bytes();
    for byte in &mut bytes {
        if *byte == b'\n' {
            *byte = b' ';
        }
    }
    String::from_utf8(bytes).expect("replacing ASCII preserves UTF-8")
}

#[inline(never)]
fn replace_sparse_line_breaks(text: &mut String) -> bool {
    let mut breaks = memchr::memchr_iter(b'\n', text.as_bytes());
    let Some(first) = breaks.next() else { return true };
    let second = breaks.next();
    // If there are more than two breaks, leave the original text untouched
    // for the dense pass. This probe stops at the third break.
    if second.is_some() && breaks.next().is_some() {
        return false;
    }
    // These ASCII character boundaries and same-size replacements retain the
    // original buffer without validating the rest of the prompt again.
    text.replace_range(first..first + 1, " ");
    if let Some(second) = second {
        text.replace_range(second..second + 1, " ");
    }
    true
}

fn pending_prompts(items: &[SessionInboxInfo]) -> Vec<Prompt> {
    items
        .iter()
        .rev()
        .filter_map(|item| match item {
            SessionInboxInfo::User(user) => Some(prompt_title(&user.id, &user.payload.text, user.time.created)),
            _ => None,
        })
        .collect()
}

fn prompt_title(id: &SessionMessageID, text: &str, created: f64) -> Prompt {
    (id.0.clone(), text.replace('\n', " "), created)
}

/// `Locale.time`: `toLocaleTimeString(undefined, { timeStyle: "short" })` in en-US. Bun's ICU puts a plain space
/// before AM/PM.
pub(crate) fn time(created: f64) -> String {
    Zone::Local.at(created as i64).map(|date| date.short_time()).unwrap_or_default()
}

#[cfg(test)]
mod owned_prompt_title_tests {
    use super::owned_prompt_title;

    #[test]
    fn sparse_and_dense_line_breaks_keep_the_owned_text_buffer() {
        for text in [
            "",
            "status",
            "\n",
            "a\nb",
            "📦\r\nКэш не готов",
            "\n東京\n",
            "a\nβ\n\n\u{2028}d",
            "long\rwithout the line-feed",
        ] {
            for pad in ["".to_owned(), " prefix \u{2028}🧭".repeat(100)] {
                let mut owned = format!("{pad}{text}{pad}");
                let expected = owned.replace('\n', " ");
                owned.reserve(64);
                let original = owned.as_ptr();
                let capacity = owned.capacity();
                let title = owned_prompt_title(owned);
                assert_eq!(title, expected);
                assert_eq!(title.as_ptr(), original);
                assert_eq!(title.capacity(), capacity);
            }
        }
    }
}
