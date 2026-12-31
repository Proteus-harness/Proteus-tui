//! Session commands are global for palette and slash completion; their keyboard bindings are base-mode only.

use std::{collections::HashMap, future::Future, io::Write};

use futures_util::{StreamExt, stream};

use opencode_api::client::Client;
use opencode_api::generated::{
    ExperimentalMediaGetInput, ExperimentalSessionExportInput, ExperimentalSessionWaitInput, FileNotFoundError,
    MediaHash, MessageListInputType, ModelRef, PromptAgentAttachment, PromptFileAttachment, PromptFileSource,
    PromptMention, PromptSkillAttachment, ProviderID, SessionInboxCancelInput, SessionInboxInfo, SessionInfo,
    SessionInterruptInput, SessionMessageAssistantContentItem, SessionMessageCompaction, SessionMessageID,
    SessionMessageUser, SessionRevertClearInput, SessionRevertStageInput, SessionUpdateInput,
};
use opencode_ui::keymap::Slash;

use super::find_view::{self, FindInner};
use super::history::{self, Scan};
use super::scroll;
use crate::dialogs::{export, fork, rename, timeline};
use crate::media::model::{attachment_uri, media_hash};
use crate::prelude::*;
use crate::prompt::draft::Draft;

pub struct Actions(Rc<Inner>);

struct Inner {
    tui: Weak<Tui>,
    session: SessionID,
    scroll: Weak<scroll::Inner>,
    find: Weak<FindInner>,
    layers: RefCell<Vec<Disposer>>,
}

type Run = fn(&Inner, &Tui, Option<&str>);

impl Actions {
    pub fn new(
        tui: &Tui,
        session: &SessionID,
        scroll: &scroll::Controls,
        find: &find_view::Find,
        prompt_available: impl Fn() -> bool + 'static,
    ) -> Self {
        let inner = Rc::new(Inner {
            tui: tui.weak(),
            session: session.clone(),
            scroll: Rc::downgrade(&scroll.0),
            find: find.weak(),
            layers: RefCell::default(),
        });
        inner.register(tui, &inner, prompt_available);
        Self(inner)
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // A command may drop the view while the keymap runs it (fork and parent navigate), so the layers go
        // afterwards.
        let layers = std::mem::take(&mut *self.0.layers.borrow_mut());
        if let Some(tui) = self.0.tui.upgrade() {
            tui.app.defer(move |_| drop(layers));
        }
    }
}

impl Inner {
    fn register(&self, tui: &Tui, this: &Rc<Inner>, prompt_available: impl Fn() -> bool + 'static) {
        let command = |id: &str, title: &str, run: Run| {
            TuiCommand::new(
                id,
                bind!(this, |inner, input, _| {
                    let Some(tui) = inner.tui.upgrade() else { return };
                    run(&inner, &tui, input);
                }),
            )
            .title(title)
            .group("Session")
            .bind(Bind::Off)
        };
        let slash = |name: &str, arguments: bool| Slash { arguments, ..Slash::new(name) };
        let routed = |tui: &Tui, session: &SessionID, check: fn(&SessionInfo) -> bool| {
            *tui.route() == (Route::Session { id: session.clone() })
                && tui.data.read(|state| state.session(session).is_some_and(check))
        };
        let reverted = {
            let session = self.session.clone();
            Condition::when(bind!(tui, |tui| routed(&tui, &session, |info| info.revert.is_some())))
        };
        let child = {
            let session = self.session.clone();
            Condition::when(bind!(tui, |tui| routed(&tui, &session, |info| info.parent_id.is_some())))
        };
        let find_enabled = {
            let session = self.session.clone();
            Condition::when(bind!(tui, |tui| {
                matches!(&*tui.route(), Route::Session { id } if *id == session)
                    && tui.settings.experiment("session-find")
                    && prompt_available()
            }))
        };
        let media = {
            let session = self.session.clone();
            Condition::when(bind!(tui, |tui| {
                matches!(&*tui.route(), Route::Session { id } if *id == session)
                    && crate::media::has_media(&tui, &session)
            }))
        };
        let commands = vec![
            command("session.rename", "Rename session", Inner::rename).palette().slash(slash("rename", true)),
            command("session.timeline", "Jump to message", Inner::timeline).palette().slash(slash("timeline", false)),
            command("session.find", "Find in session", Inner::find)
                .palette()
                .enabled(find_enabled)
                .slash(slash("find", false)),
            command("session.fork", "Fork session", Inner::fork).palette().slash(slash("fork", false)),
            command("session.compact", "Compact session", Inner::compact).palette().slash(slash("compact", false)),
            command("session.undo", "Undo previous message", Inner::undo).palette().slash(slash("undo", false)),
            command("session.redo", "Redo", Inner::redo).palette().enabled(reverted).slash(slash("redo", false)),
            command("messages.copy", "Copy last assistant message", Inner::copy_last)
                .palette()
                .slash(slash("copy", false)),
            command("session.copy.id", "Copy session ID", Inner::copy_id).palette(),
            command("session.copy", "Copy session transcript", Inner::copy_transcript).palette(),
            command("session.export", "Export session transcript", Inner::export)
                .palette()
                .slash(slash("export", false)),
            command("session.parent", "Go to parent session", Inner::parent).enabled(child),
            command("session.media.view", "View media", Inner::media).palette().enabled(media),
        ];
        let bindings: Vec<String> = commands.iter().filter_map(|command| command.id.clone()).collect();
        for layer in [KeymapLayer::global(commands), KeymapLayer::default().bindings(bindings)] {
            match tui.keymap.layer(layer) {
                Ok(disposer) => self.layers.borrow_mut().push(disposer),
                Err(error) => log::error!("session actions keymap layer: {error}"),
            }
        }
    }

    /// `session.media.view`: the viewer over the session's media, each file once, at the last.
    fn media(&self, tui: &Tui, _: Option<&str>) {
        let Some(tui) = tui.weak().upgrade() else { return };
        tui.dialogs.clear();
        crate::media::open_gallery(&tui, &self.session, None);
    }

    /// `session.rename`: the dialog from the palette or a key; `/rename <title>` renames at once, and a bare
    /// `/rename` asks the server for a new title.
    fn rename(&self, tui: &Tui, input: Option<&str>) {
        let Some(input) = input else {
            let title = tui.data.read(|state| state.session(&self.session).and_then(|info| info.title.clone()));
            rename::show(tui, self.session.clone(), title);
            return;
        };
        let title = input.trim().to_owned();
        let remote = tui.data.remote();
        let session = self.session.clone();
        let generate = title.is_empty();
        tui.request(
            async move {
                let input = SessionUpdateInput {
                    session_id: session.clone(),
                    title: Some(title),
                    ..SessionUpdateInput::default()
                };
                remote.client().session_update(&input).await.map_err(|error| error.to_string())?;
                if generate {
                    let sync = remote.call(move |data| {
                        data.session_invalidate(&session);
                        data.session_sync(&session, false)
                    });
                    sync.await.map_err(|error| error.to_string())?.await.map_err(|error| error.to_string())?;
                }
                Ok::<_, String>(())
            },
            |_, ()| {},
        );
    }

    fn timeline(&self, tui: &Tui, _: Option<&str>) {
        let scroll = self.scroll.clone();
        timeline::show(tui, self.session.clone(), Rc::new(bind!(scroll, |scroll, tui, id| scroll.jump(tui, id))));
    }

    fn find(&self, tui: &Tui, _: Option<&str>) {
        tui.dialogs.clear();
        if let Some(find) = self.find.upgrade() {
            find.open(tui);
        }
    }

    fn fork(&self, tui: &Tui, _: Option<&str>) {
        let scroll = self.scroll.clone();
        fork::show(
            tui,
            self.session.clone(),
            None,
            Rc::new(move |tui, id| {
                if let (Some(scroll), Some(id)) = (scroll.upgrade(), id) {
                    scroll.jump(tui, id);
                }
            }),
        );
    }

    fn compact(&self, tui: &Tui, _: Option<&str>) {
        let model = tui.local.selection().map(|selection| ModelRef {
            id: selection.model.model_id,
            provider_id: ProviderID(selection.model.provider_id),
            variant: selection.variant,
        });
        tui.request(tui.data.compact(&self.session, model), |_, _| {});
        tui.dialogs.clear();
    }

    /// `session.undo`: takes back the last prompt. A prompt still in the inbox is cancelled; a delivered one is
    /// interrupted, waited for, and reverted to. Either way its text goes back into the composer.
    fn undo(&self, tui: &Tui, _: Option<&str>) {
        let scan = tui.data.read(|state| Scan::of(state, &self.session, prompt, Some(pending_prompt)));
        tui.dialogs.clear();
        let session = self.session.clone();
        let kind = Some(MessageListInputType::User);
        history::answer(tui, &self.session, scan, kind, prompt, move |tui, message| take_back(tui, session, message));
    }

    fn redo(&self, tui: &Tui, _: Option<&str>) {
        let client = tui.data.client().clone();
        let session = self.session.clone();
        let input = SessionRevertClearInput { session_id: session.clone() };
        tui.app.spawn(
            async move { client.session_revert_clear(&input).await },
            bind!(tui, |tui, _, result| {
                if let Err(error) = result {
                    tui.toasts.show(
                        ToastOptions::new(Variant::Error, error.tui_message()).duration(Duration::from_millis(5000)),
                    );
                } else {
                    tui.prompt.drafts.clear_restored(&tui, &session);
                }
                tui.dialogs.clear();
            }),
        );
    }

    /// `messages.copy`: the last reply's text, or the last completed compaction's summary.
    fn copy_last(&self, tui: &Tui, _: Option<&str>) {
        let scan = tui.data.read(|state| Scan::of(state, &self.session, reply, None));
        tui.dialogs.clear();
        history::answer(tui, &self.session, scan, None, reply, |tui, text| {
            let message = match text {
                None => Err("No assistant messages found"),
                Some(text) if text.is_empty() => Err("No text content found in last assistant message"),
                Some(text) if tui.app.copy_to_clipboard(&text) => Ok("Message copied to clipboard!"),
                Some(_) => Err("Failed to copy to clipboard"),
            };
            toast(tui, message);
        });
    }

    fn copy_id(&self, tui: &Tui, _: Option<&str>) {
        let message = if tui.app.copy_to_clipboard(self.session.as_str()) {
            Ok("Session ID copied to clipboard!")
        } else {
            Err("Failed to copy session ID")
        };
        toast(tui, message);
        tui.dialogs.clear();
    }

    fn copy_transcript(&self, tui: &Tui, _: Option<&str>) {
        if !self.known(tui) {
            return;
        }
        tui.dialogs.clear();
        // An explicit repeat asks for a fresh snapshot too. Abort the older read/UI completion, even when
        // the app changed sessions. Formatting already on a blocking thread may still finish, without publishing.
        if let Some(old) = tui.transcript_copy.take() {
            old.abort();
        }
        let fetch = transcript(tui, &self.session, TranscriptRead::Markdown { thinking: true, tools: true });
        let copy = tui.app.spawn(
            async move {
                let transcript = fetch.await.ok()?;
                let format = move || written(|out| markdown(transcript, true, true, out));
                tokio::task::spawn_blocking(format).await.ok().flatten()
            },
            bind!(tui, |tui, _, result: Option<String>| {
                tui.transcript_copy.take();
                let copied = result.is_some_and(|text| tui.app.copy_to_clipboard(&text));
                crate::features::release::freed(&tui.app);
                toast(
                    &tui,
                    if copied {
                        Ok("Session transcript copied to clipboard!")
                    } else {
                        Err("Failed to copy session transcript")
                    },
                );
            }),
        );
        *tui.transcript_copy.borrow_mut() = Some(copy);
    }

    fn export(&self, tui: &Tui, _: Option<&str>) {
        if !self.known(tui) {
            return;
        }
        let session = self.session.clone();
        export::owned_options(
            tui,
            true,
            Rc::new(move |tui, choice, pending| {
                let json = choice.format == export::Format::Json;
                let read = if json {
                    TranscriptRead::Json { sanitize: choice.sanitize }
                } else {
                    TranscriptRead::Markdown { thinking: choice.thinking, tools: choice.tools }
                };
                let fetch = transcript(tui, &session, read);
                // Formats on a blocking thread, straight into the file or into one string: a slow disk must not hold up
                // the runtime that reads the event stream.
                let job = async move {
                    let transcript = fetch.await.ok()?;
                    tokio::task::spawn_blocking(move || save(transcript, choice)).await.ok().flatten()
                };
                tui.app.spawn(
                    job,
                    bind!(tui, |tui, _, result| {
                        let outcome = result.ok_or(()).and_then(|exported| match exported {
                            Exported::Copy(text) => tui.app.copy_to_clipboard(&text).then_some(None).ok_or(()),
                            Exported::Saved(path) => Ok(Some(path)),
                        });
                        crate::features::release::freed(&tui.app);
                        export::finish(&tui, &pending, outcome);
                    }),
                );
            }),
        );
    }

    fn parent(&self, tui: &Tui, _: Option<&str>) {
        let parent = tui.data.read(|state| state.session(&self.session).and_then(|info| info.parent_id.clone()));
        tui.dialogs.clear();
        if let Some(parent) = parent {
            tui.navigate(Route::Session { id: parent });
        }
    }

    fn known(&self, tui: &Tui) -> bool {
        tui.data.read(|state| state.session(&self.session).is_some())
    }
}

/// The prompt `session.undo` takes back: a user message with text.
pub(super) fn prompt(message: &SessionMessageInfo) -> Option<SessionMessageUser> {
    match message {
        SessionMessageInfo::User(user) if !user.text.trim().is_empty() => Some(user.clone()),
        _ => None,
    }
}

fn pending_prompt(item: &SessionInboxInfo) -> Option<SessionMessageUser> {
    if !matches!(item, SessionInboxInfo::User(user) if !user.payload.text.trim().is_empty()) {
        return None;
    }
    match opencode_store::inbox::row(item) {
        Some(SessionMessageInfo::User(user)) => Some(user),
        _ => None,
    }
}

/// Takes back `message`, the last prompt before the staged revert, if any.
fn take_back(tui: &Tui, session: SessionID, message: Option<SessionMessageUser>) {
    let Some(message) = message else {
        tui.toasts.show(ToastOptions::new(Variant::Error, "Nothing to undo").duration(Duration::from_millis(3000)));
        return;
    };
    let prompt = restored(
        &tui.app,
        projected_owned(message.text, message.files, message.agents, message.skills),
    );
    // A cancel or a committed revert releases the prompt's `media:` files, and a redo must not race their reads: the
    // bytes are read back before anything changes, and the prompt goes back at once when it does.
    read_back(tui, prompt, true, move |tui, prompt| take_back_resolved(tui, session, message.id, prompt));
}

fn take_back_resolved(tui: &Tui, session: SessionID, id: SessionMessageID, prompt: Value) {
    let pending = tui.data.read(|state| {
        state.pending(&session).iter().any(|item| matches!(item, SessionInboxInfo::User(user) if user.id == id))
    });
    let client = tui.data.client().clone();
    let target = session.clone();
    // The completion runs once: hand off the payload already read back, including inline media.
    if pending {
        tui.app.spawn(
            async move {
                let input = SessionInboxCancelInput { session_id: session, inbox_id: id };
                client.session_inbox_cancel(&input).await
            },
            bind!(tui, |tui, _, result| {
                match result {
                    Ok(()) => append_prompt(&tui, &target, prompt, false),
                    Err(error) => tui.toasts.show(
                        ToastOptions::new(Variant::Error, error.to_string()).title("Failed to delete pending prompt"),
                    ),
                }
            }),
        );
        return;
    }
    tui.app.spawn(
        async move {
            client.session_interrupt(&SessionInterruptInput { session_id: session.clone(), resume: None }).await?;
            client.experimental_session_wait(&ExperimentalSessionWaitInput { session_id: session.clone() }).await?;
            client
                .session_revert_stage(&SessionRevertStageInput { session_id: session, message_id: id, files: None })
                .await
        },
        bind!(tui, |tui, _, result| {
            match result {
                Ok(_) => append_prompt(&tui, &target, prompt, true),
                Err(error) => tui
                    .toasts
                    .show(ToastOptions::new(Variant::Error, error.tui_message()).duration(Duration::from_millis(5000))),
            }
        }),
    );
}

/// The text `messages.copy` copies from `message`: a reply's text, maybe empty, or a completed compaction's summary.
pub(super) fn reply(message: &SessionMessageInfo) -> Option<String> {
    match message {
        SessionMessageInfo::Assistant(assistant) => {
            Some(join_reply(assistant.content.iter().filter_map(|item| match item {
                SessionMessageAssistantContentItem::Text(text) => Some(text.text.as_str()),
                _ => None,
            })))
        }
        SessionMessageInfo::Compaction(SessionMessageCompaction::Completed(compaction))
            if !compaction.summary.trim().is_empty() =>
        {
            Some(compaction.summary.trim().to_owned())
        }
        _ => None,
    }
}

// Trim at the borrowed edges, retaining the exact separators and whitespace between nonblank parts.
fn join_reply<'a>(mut parts: impl DoubleEndedIterator<Item = &'a str> + Clone) -> String {
    let Some(first) = parts.find(|part| !part.trim().is_empty()) else { return String::new() };
    let first = first.trim_start();
    let Some(last) = parts.rfind(|part| !part.trim().is_empty()) else { return first.trim_end().to_owned() };
    let last = last.trim_end();
    let capacity = parts.clone().fold(first.len() + last.len() + 1, |sum, part| sum + part.len() + 1);
    let mut text = String::with_capacity(capacity);
    text.push_str(first);
    for part in parts {
        text.push('\n');
        text.push_str(part);
    }
    text.push('\n');
    text.push_str(last);
    text
}

/// Append the restored input to the composer or, when unmounted, to its saved draft.
pub(crate) fn append_prompt(tui: &Tui, session: &SessionID, prompt: Value, redoable: bool) {
    if has_refs(&prompt) {
        let session = session.clone();
        return read_back(tui, prompt, false, move |tui, prompt| {
            // A redo while the files were read back has put the prompt back in the transcript.
            let reverted = tui.data.read(|state| state.session(&session).is_some_and(|info| info.revert.is_some()));
            if reverted || !redoable {
                append_prompt(tui, &session, prompt, redoable);
            }
        });
    }
    let drafts = &tui.prompt.drafts;
    let mounted = tui.prompt.current.borrow().upgrade().filter(|inner| inner.session.as_ref() == Some(session));
    let before =
        mounted.as_ref().map(|inner| inner.snapshot()).or_else(|| drafts.take(Some(session)).map(|d| d.prompt));
    let text = before.as_ref().and_then(|draft| draft["text"].as_str()).unwrap_or_default();
    if redoable {
        drafts.record(session, text, prompt["text"].as_str().unwrap_or_default());
    }
    let end = before.as_ref().map_or(0, |_| opencode_ui::prompt_input::parse::measure(&tui.app, text));
    let prompt = match before {
        Some(before) => append(before, prompt, end),
        None => prompt,
    };
    if let Some(inner) = mounted {
        inner.history.reset();
        inner.restore(prompt);
        inner.textarea.set_cursor_offset(inner.text_end());
    } else {
        drafts.save(Some(session), Draft { prompt, cursor: u32::MAX });
    }
}

fn has_refs(prompt: &Value) -> bool {
    prompt["files"]
        .as_array()
        .is_some_and(|files| files.iter().any(|file| file["uri"].as_str().is_some_and(|uri| media_hash(uri).is_some())))
}

const DEFAULT_MEDIA_MIME: &str = "application/octet-stream";
// The fast path carries one MIME string across the worker boundary. Leave
// unusual large legacy metadata on the existing path rather than copying it.
const MAX_DIRECT_MIME_BYTES: usize = 256;

struct MediaRead {
    hash: String,
    // A shared blob may have been recorded with different MIME types. Only
    // such a read needs a bare Base64 string instead of the final URI.
    mime: Option<String>,
}

fn media_read_plan(files: &[Value]) -> (Vec<MediaRead>, Vec<usize>) {
    let mut slots: HashMap<&str, usize> = HashMap::new();
    let mut reads: Vec<MediaRead> = Vec::new();
    let mut occurrences = Vec::new();
    for file in files {
        let Some(hash) = file["uri"].as_str().and_then(media_hash) else { continue };
        let mime = file["mime"].as_str().unwrap_or(DEFAULT_MEDIA_MIME);
        let next = reads.len();
        let slot = *slots.entry(hash).or_insert(next);
        if slot == next {
            reads.push(MediaRead {
                hash: hash.to_owned(),
                mime: (mime.len() <= MAX_DIRECT_MIME_BYTES).then(|| mime.to_owned()),
            });
        } else if reads[slot].mime.as_deref() != Some(mime) {
            reads[slot].mime = None;
        }
        occurrences.push(slot);
    }
    (reads, occurrences)
}

enum EncodedMedia {
    Uri(String),
    Base64(String),
}

fn encode_media(mime: Option<&str>, bytes: &[u8]) -> EncodedMedia {
    use base64::Engine;
    match mime {
        Some(mime) => EncodedMedia::Uri(opencode_ui::prompt_input::attach::inline_data_uri(mime, bytes)),
        None => EncodedMedia::Base64(base64::engine::general_purpose::STANDARD.encode(bytes)),
    }
}

fn apply_media_files<E>(files: &mut Vec<Value>, mut read: Vec<Result<EncodedMedia, E>>, occurrences: Vec<usize>) {
    let mut remaining = vec![0; read.len()];
    for &slot in &occurrences {
        remaining[slot] += 1;
    }
    let mut occurrences = occurrences.into_iter();
    files.retain_mut(|file| {
        if file["uri"].as_str().and_then(media_hash).is_none() {
            return true;
        }
        let Some(slot) = occurrences.next() else { return false };
        let Some(media) = read.get_mut(slot).and_then(|entry| entry.as_mut().ok()) else { return false };
        remaining[slot] -= 1;
        let last = remaining[slot] == 0;
        let mime = file.as_object_mut().and_then(|file| file.remove("mime"));
        let mime = mime.as_ref().and_then(Value::as_str).unwrap_or(DEFAULT_MEDIA_MIME);
        let uri = match media {
            EncodedMedia::Uri(uri) if last => std::mem::take(uri),
            EncodedMedia::Uri(uri) => uri.clone(),
            EncodedMedia::Base64(data) => {
                let uri = format!("data:{mime};base64,{data}");
                if last {
                    *data = String::new();
                }
                uri
            }
        };
        file["uri"] = Value::String(uri);
        true
    });
}

// An old message can point to many attachments. Keep only a few response bodies in flight,
// and preserve request order because the attachment occurrences index this result.
async fn collect_media_reads<T>(reads: impl Iterator<Item = impl Future<Output = T>>) -> Vec<T> {
    const IN_FLIGHT: usize = 4;
    stream::iter(reads).buffered(IN_FLIGHT).collect().await
}

/// Calls `then` with `prompt` once each of its `media:` files is read back into a `data:` URI (`restoredPromptInput`):
/// a draft then keeps its bytes after the server releases the blob (an inbox cancel, or a committed revert), and the
/// composer previews and resends it like a pasted image. A file the server no longer has (`FileNotFoundError`) is left
/// out with a warning. Any other failed read may leave a file that still exists: a `strict` caller, which has changed
/// nothing yet, stops instead, to retry (`usePromptRestore`); the others leave the file out too.
pub(crate) fn read_back(tui: &Tui, mut prompt: Value, strict: bool, then: impl FnOnce(&Tui, Value) + 'static) {
    let (refs, occurrences) = media_read_plan(prompt["files"].as_array().map(Vec::as_slice).unwrap_or_default());
    if refs.is_empty() {
        return then(tui, prompt);
    }
    let client = tui.data.client().clone();
    let reads = refs.into_iter().map(move |MediaRead { hash, mime }| {
        let client = client.clone();
        async move {
            let bytes = client.experimental_media_get(&ExperimentalMediaGetInput { hash: MediaHash(hash) }).await;
            bytes.map(|bytes| encode_media(mime.as_deref(), &bytes))
        }
    });
    tui.app.spawn(
        collect_media_reads(reads),
        bind!(tui, |tui, _, read: Vec<Result<EncodedMedia, opencode_api::error::Error>>| {
            let missing = |error: &opencode_api::error::Error| {
                error.declared().is_some_and(|declared| declared.is::<FileNotFoundError>())
            };
            let failed = read.iter().find_map(|read| read.as_ref().err().filter(|error| !missing(error)));
            if let Some(error) = failed.filter(|_| strict) {
                tui.toasts.error(error.tui_message());
                return;
            }
            let message = match occurrences.iter().filter(|&&slot| read[slot].is_err()).count() {
                0 => None,
                1 => Some("An image in this message is no longer stored, so it can't be restored".to_owned()),
                lost => Some(format!("{lost} images in this message are no longer stored, so they can't be restored")),
            };
            if let Some(message) = message {
                tui.toasts.show(ToastOptions::new(Variant::Warning, message));
            }
            if let Some(files) = prompt["files"].as_array_mut() {
                apply_media_files(files, read, occurrences);
            }
            then(&tui, prompt)
        }),
    );
}

/// Join prompts with a blank line and shift mention ranges by the preceding cursor offset. The result opens in normal
/// mode.
fn append(mut prompt: Value, mut following: Value, end: u32) -> Value {
    let take_text = |value: &mut Value| match value.get_mut("text") {
        Some(Value::String(text)) => std::mem::take(text),
        _ => String::new(),
    };
    let mut text = take_text(&mut prompt);
    let following_text = take_text(&mut following);
    let offset = if text.is_empty() {
        text = following_text;
        0
    } else {
        text.reserve_exact(2 + following_text.len());
        text.push_str("\n\n");
        text.push_str(&following_text);
        drop(following_text);
        end + 2
    };
    let mut merged = Value::Object(serde_json::Map::new());
    merged["text"] = Value::String(text);
    for (key, range) in [("files", "mention"), ("agents", "mention"), ("skills", "mention"), ("pasted", "source")] {
        let mut before = prompt.get_mut(key).and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default();
        let mut after = following.get_mut(key).and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default();
        for part in &mut after {
            for edge in ["start", "end"] {
                if let Some(at) = part[range][edge].as_f64() {
                    part[range][edge] = (at as u64 + u64::from(offset)).into();
                }
            }
        }
        let parts = if before.is_empty() {
            after
        } else {
            before.reserve_exact(after.len());
            before.append(&mut after);
            before
        };
        merged[key] = Value::Array(parts);
    }
    merged
}

/// `promptMentionsToCells`, as `usePromptRestore` reads a sent prompt back: the web composer stores mention ranges
/// as string indexes (UTF-16 units) and the TUI as cells, which differ after a tab or a wide character. A range that
/// does not cover its text in cells but does as string indexes becomes cells.
pub(crate) fn restored(app: &App, mut prompt: Value) -> Value {
    // Keep the same JSON slot and move its String while editing the other fields.
    let source = match prompt.get_mut("text") {
        Some(Value::String(text)) => Some(std::mem::take(text)),
        _ => None,
    };
    let text_source = source.as_deref().unwrap_or_default();
    const KINDS: [&str; 3] = ["files", "agents", "skills"];
    let unicode_offsets = {
        let mut targets = KINDS
            .iter()
            .filter_map(|&key| prompt.get(key).and_then(Value::as_array))
            .flatten()
            .filter_map(|entry| recorded_mention(entry).map(|(start, _)| start))
            .peekable();
        (targets.peek().is_some() && !text_source.is_ascii()).then(|| utf8_offsets(text_source, targets))
    };
    let cells = |byte: usize| opencode_ui::prompt_input::parse::measure(app, &text_source[..byte]);
    for key in KINDS {
        let Some(list) = prompt.get_mut(key).and_then(Value::as_array_mut) else { continue };
        for part in list {
            let Some((start, text)) = recorded_mention(part) else { continue };
            let byte = match &unicode_offsets {
                Some(offsets) => {
                    offsets.binary_search_by_key(&start, |&(units, _)| units).ok().and_then(|i| offsets[i].1)
                }
                None => (start <= text_source.len()).then_some(start),
            };
            let Some(byte) = byte.filter(|&byte| text_source[byte..].starts_with(text)) else { continue };
            // A recorded cell range can also match the same label at a different occurrence when
            // interpreted as UTF-16. Do not convert that already-correct cell range.
            let start_cell = cells(byte);
            if start_cell as usize == start || matching_cell(text_source, text, byte, start, cells) {
                continue;
            }
            let end = cells(byte + text.len());
            part["mention"]["start"] = start_cell.into();
            part["mention"]["end"] = end.into();
        }
    }
    if let Some(source) = source {
        prompt["text"] = Value::String(source);
    }
    prompt
}

fn recorded_mention(part: &Value) -> Option<(usize, &str)> {
    let mention = &part["mention"];
    let start = mention["start"].as_u64()? as usize;
    let end = mention["end"].as_u64()? as usize;
    let text = mention["text"].as_str()?;
    (!text.is_empty() && start <= end && end - start == text.encode_utf16().count()).then_some((start, text))
}

/// Map only requested UTF-16 offsets in one pass, even when the metadata is out of order.
/// A valid needle cannot start or end in the middle of a surrogate pair.
fn utf8_offsets(text: &str, targets: impl Iterator<Item = usize>) -> Vec<(usize, Option<usize>)> {
    let mut offsets: Vec<_> = targets.map(|target| (target, None)).collect();
    offsets.sort_unstable_by_key(|&(target, _)| target);
    offsets.dedup_by_key(|(target, _)| *target);
    let mut chars = text.chars();
    let (mut units, mut bytes) = (0, 0);
    'targets: for (target, byte) in &mut offsets {
        if target.saturating_sub(units) >= 512 {
            let rest = chars.as_str();
            let (skip, used) = utf16_prefix_blocks(rest, *target - units);
            units += used;
            bytes += skip;
            chars = rest[skip..].chars();
        }
        while units < *target {
            let Some(ch) = chars.next() else { break 'targets };
            units += ch.len_utf16();
            bytes += ch.len_utf8();
        }
        if units == *target {
            *byte = Some(bytes);
        }
    }
    offsets
}

#[inline(never)]
fn utf16_prefix_blocks(text: &str, budget: usize) -> (usize, usize) {
    const BLOCK: usize = 64;
    let mut bytes = 0;
    let mut units = 0;
    for block in text.as_bytes().as_chunks::<BLOCK>().0 {
        // Charge the whole scalar at its lead byte. Continuation bytes count zero
        // even when the scalar crosses a block boundary.
        let width =
            block.iter().fold(0u8, |width, &byte| width + u8::from(byte & 0xc0 != 0x80) + u8::from(byte >= 0xf0));
        let width = usize::from(width);
        if width > budget - units {
            break;
        }
        units += width;
        bytes += BLOCK;
        if units == budget {
            break;
        }
    }
    // The last accepted block may end inside an already counted scalar. The
    // original iterator resumes after it and resolves the remaining units exactly.
    (text.ceil_char_boundary(bytes), units)
}

fn matching_cell(source: &str, text: &str, current: usize, cell: usize, cells: impl Fn(usize) -> u32) -> bool {
    let finder = memchr::memmem::Finder::new(text.as_bytes());
    let mut start = 0;
    while let Some(next) = finder.find(&source.as_bytes()[start..]) {
        let byte = start + next;
        if byte != current && cells(byte) as usize == cell {
            return true;
        }
        // The UTF-8 match always starts at a character boundary. Advance one byte, not by the
        // whole label, so a later overlapping occurrence is considered too.
        start = byte + 1;
    }
    false
}

#[cfg(test)]
mod restore_offset_tests {
    use super::*;

    #[test]
    fn unicode_offsets_reject_partial_surrogates_and_accept_unsorted_duplicates() {
        let targets = [6, 2, 3, 1, 3, 7, 0];
        assert_eq!(
            utf8_offsets("a🧪e\u{301}界", targets.into_iter()),
            [(0, Some(0)), (1, Some(1)), (2, None), (3, Some(5)), (6, Some(11)), (7, None)],
        );
    }

    #[test]
    fn byte_blocks_do_not_consume_half_of_a_crossing_scalar() {
        for border in 60..=67 {
            let head = "x".repeat(8 * 64 + border);
            let text = format!("{head}🧪a界");
            let units = head.len();
            let targets = [units + 5, units + 1, units + 2, units, units + 1, units + 4, units + 3];
            assert_eq!(
                utf8_offsets(&text, targets.into_iter()),
                [
                    (units, Some(units)),
                    (units + 1, None),
                    (units + 2, Some(units + 4)),
                    (units + 3, Some(units + 5)),
                    (units + 4, Some(units + 8)),
                    (units + 5, None),
                ],
            );
            assert_eq!(utf8_offsets(&text, std::iter::once(units + 2)), [(units + 2, Some(units + 4))],);
        }
    }

    #[test]
    fn another_cell_match_may_overlap_the_current_label() {
        assert!(matching_cell("界aaaa", "aa", 5, 3, |byte| (byte - 1) as u32));
    }
}

/// Reconstruct the sent prompt with its files and mentions; the message already holds the file bytes.
pub(crate) fn projected(
    text: &str,
    files: Option<&[PromptFileAttachment]>,
    agents: Option<&[PromptAgentAttachment]>,
    skills: Option<&[PromptSkillAttachment]>,
) -> Value {
    projected_parts(
        text.to_owned(),
        files.unwrap_or_default().iter().map(project_file),
        agents.unwrap_or_default().iter().map(project_agent),
        skills.unwrap_or_default().iter().map(project_skill),
    )
}

/// For a detached prompt, retire each input attachment immediately after its
/// projection. The caller no longer needs its text or the old encoded bytes.
pub(crate) fn projected_owned(
    text: String,
    files: Option<Vec<PromptFileAttachment>>,
    agents: Option<Vec<PromptAgentAttachment>>,
    skills: Option<Vec<PromptSkillAttachment>>,
) -> Value {
    projected_parts(
        tight_owned_prompt_string(text),
        files.unwrap_or_default().into_iter().map(project_file_owned),
        agents.unwrap_or_default().into_iter().map(|agent| project_agent(&agent)),
        skills.unwrap_or_default().into_iter().map(|skill| project_skill(&skill)),
    )
}

fn project_part(fields: Vec<(&str, Option<Value>)>, mention: &Option<PromptMention>) -> Value {
    let mut part = serde_json::Map::new();
    for (key, value) in fields {
        if let Some(value) = value {
            part.insert(key.to_owned(), value);
        }
    }
    if let Some(mention) = mention {
        let mention = serde_json::json!({
            "start": mention.start as u64, "end": mention.end as u64, "text": mention.text,
        });
        part.insert("mention".to_owned(), mention);
    }
    Value::Object(part)
}

fn project_file(file: &PromptFileAttachment) -> Value {
    let uri = match &file.source {
        PromptFileSource::Uri(source) => source.uri.clone(),
        _ => attachment_uri(file),
    };
    // A `media:` ref keeps its type for [`read_back`].
    let mime = media_hash(&uri).map(|_| Value::String(file.mime.clone()));
    project_file_fields(uri, mime, file.name.clone(), file.description.clone(), &file.mention)
}

fn project_file_owned(file: PromptFileAttachment) -> Value {
    let uri = match file.source {
        PromptFileSource::Uri(source) => tight_owned_prompt_string(source.uri),
        _ => {
            let mut uri = file.data.0;
            if media_hash(&uri).is_some() {
                tight_owned_prompt_string(uri)
            } else {
                let header = format!("data:{};base64,", file.mime);
                // Avoid retaining unusually overallocated input in the draft.
                if uri.capacity().saturating_sub(uri.len().saturating_add(header.len())) > 64 * 1024 {
                    format!("{header}{uri}")
                } else {
                    uri.reserve_exact(header.len());
                    uri.insert_str(0, &header);
                    uri
                }
            }
        }
    };
    let mime = media_hash(&uri).map(|_| Value::String(tight_owned_prompt_string(file.mime)));
    project_file_fields(
        uri,
        mime,
        file.name.map(tight_owned_prompt_string),
        file.description.map(tight_owned_prompt_string),
        &file.mention,
    )
}

fn tight_owned_prompt_string(text: String) -> String {
    if text.capacity().saturating_sub(text.len()) > 64 * 1024 {
        text.as_str().to_owned()
    } else {
        text
    }
}

fn project_file_fields(
    uri: String,
    mime: Option<Value>,
    name: Option<String>,
    description: Option<String>,
    mention: &Option<PromptMention>,
) -> Value {
    project_part(
        vec![
            ("uri", Some(Value::String(uri))),
            ("mime", mime),
            ("name", name.map(Value::String)),
            ("description", description.map(Value::String)),
        ],
        mention,
    )
}

fn project_agent(agent: &PromptAgentAttachment) -> Value {
    project_part(vec![("name", Some(Value::String(agent.name.clone())))], &agent.mention)
}

fn project_skill(skill: &PromptSkillAttachment) -> Value {
    project_part(vec![("id", Some(Value::String(skill.id.0.clone())))], &skill.mention)
}

fn projected_parts(
    text: String,
    files: impl Iterator<Item = Value>,
    agents: impl Iterator<Item = Value>,
    skills: impl Iterator<Item = Value>,
) -> Value {
    // The projection owns its attachment URIs. Move the arrays into the draft
    // instead of reserializing and copying their inline bytes.
    let mut draft = serde_json::Map::with_capacity(5);
    draft.insert("text".into(), Value::String(text));
    draft.insert("files".into(), Value::Array(files.collect()));
    draft.insert("agents".into(), Value::Array(agents.collect()));
    draft.insert("skills".into(), Value::Array(skills.collect()));
    draft.insert("pasted".into(), Value::Array(Vec::new()));
    Value::Object(draft)
}

/// Markdown consumes only a projection of the export. The levels are envelope,
/// export data, row list, row fields and validated discard. The row keeps the
/// union of keys the writer reads, so duplicate fields and the order of the
/// message's type do not influence admission. JSON keeps its full Value.
struct MarkdownExport<const LEVEL: u8, const THINKING: bool, const TOOLS: bool>(Value);

impl<'de, const LEVEL: u8, const THINKING: bool, const TOOLS: bool> serde::Deserialize<'de>
    for MarkdownExport<LEVEL, THINKING, TOOLS>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{MapAccess, SeqAccess, Visitor};
        struct Project<const LEVEL: u8, const THINKING: bool, const TOOLS: bool>;
        impl<'de, const LEVEL: u8, const THINKING: bool, const TOOLS: bool> Visitor<'de> for Project<LEVEL, THINKING, TOOLS> {
            type Value = MarkdownExport<LEVEL, THINKING, TOOLS>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an export JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = serde_json::Map::new();
                let Some(first) = map.next_key::<String>()? else {
                    return Ok(MarkdownExport(if matches!(LEVEL, 2 | 4) { Value::Null } else { Value::Object(fields) }));
                };
                // serde_json reserves these first map keys for its special Value
                // representations. Replay through its actual visitor instead of
                // interpreting such an object ourselves (including its errors).
                if matches!(first.as_str(), "$serde_json::private::RawValue" | "$serde_json::private::Number") {
                    let value = <Value as serde::Deserialize>::deserialize(
                        serde::de::value::MapAccessDeserializer::new(FirstKey { first: Some(first), map }),
                    )?;
                    return Ok(MarkdownExport(markdown_full::<LEVEL, THINKING, TOOLS>(value)));
                }
                let mut next = Some(first);
                while let Some(key) = next {
                    // Keep last-value-wins semantics for repeated fields, as Value does.
                    match (LEVEL, key.as_str()) {
                        (0, "data") => {
                            let value = map.next_value::<MarkdownExport<1, THINKING, TOOLS>>()?;
                            fields.insert(key, value.0);
                        }
                        (1, "info") => {
                            fields.insert(key, map.next_value::<Value>()?);
                        }
                        (1, "messages") => {
                            let value = map.next_value::<MarkdownExport<2, THINKING, TOOLS>>()?;
                            fields.insert(key, value.0);
                        }
                        (3, "type" | "text" | "command" | "output" | "content") => {
                            fields.insert(key, map.next_value::<Value>()?);
                        }
                        _ => {
                            // Recursively deserialize rather than IgnoredAny: JSON still
                            // validates strings, number ranges, and reserved Value maps,
                            // without keeping their ordinary arrays, strings or objects.
                            map.next_value::<MarkdownExport<4, THINKING, TOOLS>>()?;
                        }
                    }
                    next = map.next_key::<String>()?;
                }
                Ok(MarkdownExport(if matches!(LEVEL, 2 | 4) { Value::Null } else { Value::Object(fields) }))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                if LEVEL == 2 {
                    let mut rows = Vec::new();
                    while let Some(row) = seq.next_element::<MarkdownExport<3, THINKING, TOOLS>>()? {
                        if let Some(row) = markdown_row::<THINKING, TOOLS>(row.0) {
                            rows.push(row);
                        }
                    }
                    Ok(MarkdownExport(Value::Array(rows)))
                } else {
                    while seq.next_element::<MarkdownExport<4, THINKING, TOOLS>>()?.is_some() {}
                    Ok(MarkdownExport(Value::Null))
                }
            }

            // The original envelope check, rather than typed decoding, rejects
            // nonobjects and nonarrays. Keep that path for wrong JSON shapes.
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MarkdownExport(Value::Null))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MarkdownExport(Value::Null))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MarkdownExport(Value::Null))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MarkdownExport(Value::Null))
            }
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MarkdownExport(Value::Null))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(MarkdownExport(Value::Null))
            }
        }
        deserializer.deserialize_any(Project::<LEVEL, THINKING, TOOLS>)
    }
}

/// Only the reserved-first-key fallback needs to pass the consumed key back to Value.
struct FirstKey<A> {
    first: Option<String>,
    map: A,
}

impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for FirstKey<A> {
    type Error = A::Error;

    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, A::Error> {
        if let Some(first) = self.first.take() {
            seed.deserialize(serde::de::value::StringDeserializer::<A::Error>::new(first)).map(Some)
        } else {
            self.map.next_key_seed(seed)
        }
    }

    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        self.map.next_value_seed(seed)
    }
}

fn markdown_full<const LEVEL: u8, const THINKING: bool, const TOOLS: bool>(mut value: Value) -> Value {
    match LEVEL {
        0 => {
            if let Some(data) = value.get_mut("data") {
                *data = markdown_full::<1, THINKING, TOOLS>(data.take());
            }
        }
        1 => {
            if let Some(rows) = value.get_mut("messages") {
                *rows = markdown_full::<2, THINKING, TOOLS>(rows.take());
            }
        }
        2 => {
            if let Value::Array(rows) = value {
                return Value::Array(rows.into_iter().filter_map(markdown_row::<THINKING, TOOLS>).collect());
            }
        }
        4 => return Value::Null,
        _ => {}
    }
    value
}

fn markdown_fields(value: &mut Value, keys: &[&str]) {
    match value {
        Value::Object(fields) => fields.retain(|key, _| keys.contains(&key.as_str())),
        _ => *value = Value::Null,
    }
}

/// Recognize the frequent two-field text shapes without hashing their keys again.
fn markdown_pair(value: &Value) -> Option<(&str, &str, &Value)> {
    let object = value.as_object()?;
    if object.len() != 2 {
        return None;
    }
    let mut fields = object.iter();
    let (a, first) = fields.next()?;
    let (b, second) = fields.next()?;
    if a == "type" {
        Some((first.as_str()?, b, second))
    } else if b == "type" {
        Some((second.as_str()?, a, first))
    } else {
        None
    }
}

/// Remove the unneeded fields among the projected row's retained values.
/// Its discarded JSON was validated during deserialization as well.
fn markdown_row<const THINKING: bool, const TOOLS: bool>(mut row: Value) -> Option<Value> {
    match markdown_pair(&row) {
        Some(("user", "text", _)) => return Some(row),
        Some(("assistant", "content", content)) => {
            if let Some([part]) = content.as_array().map(Vec::as_slice)
                && let Some((kind, "text", _)) = markdown_pair(part)
                && (kind == "text" || THINKING && kind == "reasoning")
            {
                return Some(row);
            }
        }
        _ => {}
    }
    match row["type"].as_str() {
        Some("user") => markdown_fields(&mut row, &["type", "text"]),
        Some("shell") => {
            markdown_fields(&mut row, &["type", "command", "output"]);
            if let Some(output) = row.get_mut("output") {
                markdown_fields(output, &["output"]);
            }
        }
        Some("assistant") => {
            markdown_fields(&mut row, &["type", "content"]);
            let content = row.get_mut("content")?.as_array_mut()?;
            content.retain_mut(|item| {
                match item["type"].as_str() {
                    Some("text") => markdown_fields(item, &["type", "text"]),
                    Some("reasoning") if THINKING => markdown_fields(item, &["type", "text"]),
                    Some("reasoning") => return false,
                    _ if TOOLS => {
                        markdown_fields(item, &["type", "name", "state"]);
                        if let Some(state) = item.get_mut("state") {
                            match state["status"].as_str() {
                                Some("error") => {
                                    markdown_fields(state, &["status", "input", "error"]);
                                    if let Some(error) = state.get_mut("error") {
                                        markdown_fields(error, &["message"]);
                                    }
                                }
                                Some("streaming" | "running") => markdown_fields(state, &["status", "input"]),
                                _ => {
                                    markdown_fields(state, &["status", "input", "content"]);
                                    if let Some(entries) = state.get_mut("content").and_then(Value::as_array_mut) {
                                        for entry in entries {
                                            match entry["type"].as_str() {
                                                Some("text") => markdown_fields(entry, &["type", "text"]),
                                                _ if entry["name"].is_string() => {
                                                    markdown_fields(entry, &["type", "name"])
                                                }
                                                _ => markdown_fields(entry, &["type", "uri"]),
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => return false,
                }
                true
            });
            if content.is_empty() {
                return None;
            }
        }
        _ => return None,
    }
    Some(row)
}

enum TranscriptRead {
    Json { sanitize: bool },
    Markdown { thinking: bool, tools: bool },
}

/// `experimental.session.export`, read as the JSON the server sent, so a JSON export keeps its fields and order.
fn transcript(
    tui: &Tui,
    session: &SessionID,
    read: TranscriptRead,
) -> impl std::future::Future<Output = Result<Value, opencode_api::error::Error>> + Send + 'static {
    let client = tui.data.client().clone();
    let session = session.clone();
    async move {
        let sanitize = match &read {
            TranscriptRead::Json { sanitize } => Some(*sanitize),
            TranscriptRead::Markdown { .. } => None,
        };
        let input = ExperimentalSessionExportInput { session_id: session, sanitize };
        let call = Client::experimental_session_export_call(&input)?;
        let mut body: Value = match read {
            TranscriptRead::Json { .. } => client.json(call).await?,
            TranscriptRead::Markdown { thinking: true, tools: true } =>
                client.json::<MarkdownExport<0, true, true>>(call).await?.0,
            TranscriptRead::Markdown { thinking: true, tools: false } =>
                client.json::<MarkdownExport<0, true, false>>(call).await?.0,
            TranscriptRead::Markdown { thinking: false, tools: true } =>
                client.json::<MarkdownExport<0, false, true>>(call).await?.0,
            TranscriptRead::Markdown { thinking: false, tools: false } =>
                client.json::<MarkdownExport<0, false, false>>(call).await?.0,
        };
        // Keep the transfer payload as sent, but don't report success for a missing or malformed envelope.
        let Some(data) = body.get_mut("data").filter(|data| {
            data.get("info").is_some_and(Value::is_object) && data.get("messages").is_some_and(Value::is_array)
        }) else {
            return Err(opencode_api::error::Error::MalformedResponse(
                "session export did not contain session info and messages".into(),
            ));
        };
        Ok(data.take())
    }
}

/// What an export made on its task's thread: the text to copy, or the path of the file it wrote.
enum Exported {
    Copy(String),
    Saved(String),
}

// One-shot wrappers for to_writer_pretty. Keep serde's map and sequence
// formatting, but release each owned row once its clipboard bytes are written.
struct JsonClipboard(RefCell<Value>);

impl serde::Serialize for JsonClipboard {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;

        let value = self.0.take();
        let Value::Object(fields) = value else {
            return value.serialize(serializer);
        };
        let mut map = serializer.serialize_map(Some(fields.len()))?;
        for (key, value) in fields {
            match value {
                Value::Array(rows) if key == "messages" => {
                    map.serialize_entry(&key, &JsonClipboardRows(RefCell::new(rows)))?;
                }
                value => map.serialize_entry(&key, &value)?,
            }
        }
        map.end()
    }
}

struct JsonClipboardRows(RefCell<Vec<Value>>);

impl serde::Serialize for JsonClipboardRows {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;

        let rows = self.0.take();
        let mut seq = serializer.serialize_seq(Some(rows.len()))?;
        for row in rows {
            seq.serialize_element(&row)?;
        }
        seq.end()
    }
}

/// Writes an export of `transcript` as `choice` asks: the text to copy, or the file it saved.
fn save(transcript: Value, choice: export::Choice) -> Option<Exported> {
    let write = |out: &mut dyn Write| match choice.format {
        export::Format::Markdown => markdown(transcript, choice.thinking, choice.tools, out),
        export::Format::Json => {
            if choice.action == export::Action::Copy {
                serde_json::to_writer_pretty(&mut *out, &JsonClipboard(RefCell::new(transcript)))?;
            } else {
                serde_json::to_writer_pretty(&mut *out, &transcript)?;
            }
            out.write_all(b"\n")
        }
    };
    if choice.action == export::Action::Copy {
        return written(write).map(Exported::Copy);
    }
    let extension = if choice.format == export::Format::Json { "json" } else { "md" };
    let directory = match choice.location {
        export::Location::Project => std::env::current_dir().unwrap_or_default(),
        export::Location::Temp => opencode_local::paths::temp(),
    };
    let path = directory.join(format!("session-{}.{extension}", opencode_local::id::v4()));
    let saved = std::fs::File::create(&path).and_then(|file| {
        let mut out = std::io::BufWriter::new(file);
        write(&mut out)?;
        out.flush()
    });
    if saved.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    saved.ok().map(|()| Exported::Saved(path.display().to_string()))
}

/// The text `write` writes, held once.
fn written(write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>) -> Option<String> {
    let mut out = Vec::new();
    write(&mut out).ok()?;
    String::from_utf8(out).ok()
}

/// Writes fields directly into the destination, including large tool output.
fn markdown(mut transcript: Value, thinking: bool, tools: bool, out: &mut dyn Write) -> std::io::Result<()> {
    let mut take = |key| transcript.get_mut(key).map_or(Value::Null, Value::take);
    let info = take("info");
    let messages = take("messages");
    drop(transcript);
    let title = <SessionInfo as serde::Deserialize>::deserialize(&info)
        .map(|info| crate::dialogs::session_list::title(&info))
        .unwrap_or_default();
    let time = |key: &str| locale_string(info["time"][key].as_f64().unwrap_or(f64::NAN));
    write!(
        out,
        "# {title}\n\n**Session ID:** {}\n**Created:** {}\n**Updated:** {}\n\n---\n\n",
        info["id"].as_str().unwrap_or_default(),
        time("created"),
        time("updated"),
    )?;
    drop(info);
    if let Value::Array(messages) = messages {
        let mut has_message = false;
        // The previous rows need not stay resident as a clipboard buffer grows.
        for message in messages {
            write_message_markdown(out, &mut has_message, &message, thinking, tools)?;
        }
    }
    out.write_all(b"\n")
}

#[cfg(test)]
#[test]
fn markdown_export_skips_unselected_rows_without_extra_headings() {
    let transcript = serde_json::json!({
        "info": {"id": "export-me"},
        "messages": [
            {"type": "assistant", "content": [{"type": "reasoning", "text": "not exported"}]},
            {"type": "user", "text": "a \u{1f980}"},
            {"type": "future_message", "text": "not exported"},
            {"type": "assistant", "content": [{"type": "text", "text": "b"}]},
        ]
    });
    let text = written(|out| markdown(transcript, false, false, out)).unwrap();
    assert_eq!(
        text,
        "# \n\n**Session ID:** export-me\n**Created:** Invalid Date\n**Updated:** Invalid Date\n\n---\n\n## User\n\na \u{1f980}\n\n---\n\n## Assistant\n\nb\n"
    );
}

#[cfg(test)]
#[test]
fn markdown_export_projection_preserves_value_validation_and_output() {
    fn rendered<const THINKING: bool, const TOOLS: bool>(raw: &str) {
        fn envelope(mut body: Value) -> Option<Value> {
            body.get_mut("data")
                .filter(|data| {
                    data.get("info").is_some_and(Value::is_object) && data.get("messages").is_some_and(Value::is_array)
                })
                .map(Value::take)
        }
        let previous = <Value as serde::Deserialize>::deserialize(&mut serde_json::Deserializer::from_str(raw));
        let projected = <MarkdownExport<0, THINKING, TOOLS> as serde::Deserialize>::deserialize(
            &mut serde_json::Deserializer::from_str(raw),
        );
        match (previous, projected) {
            (Ok(previous), Ok(projected)) => {
                let render = |body| envelope(body).and_then(|data| written(|out| markdown(data, THINKING, TOOLS, out)));
                assert_eq!(render(previous), render(projected.0), "{raw}");
            }
            (Err(previous), Err(projected)) => {
                assert_eq!(previous.to_string(), projected.to_string(), "{raw}");
            }
            _ => panic!("projected parser disagrees on {raw}"),
        }
    }
    for raw in [
        r#"{"data":{"info":{},"messages":[{"type":"user","text":"hello 🧭","files":[{"uri":"ignored"}]},{"type":"assistant","content":[{"type":"text","text":"answer"},{"type":"reasoning","text":"thought"},{"type":"unknown","name":"tool","state":{"status":"completed","input":{"n":2},"content":[{"type":"file","name":"name","uri":"ignored"},{"type":"file","uri":"visible"},{"type":"text","text":"value"}]}}]}]}}"#,
        r#"{"data":{"messages":[],"info":{},"messages":[{"type":"shell","command":"a","output":{"output":"b","other":3}}]}}"#,
        r#"{"data":{"messages":[{"type":"user","text":"first"}],"info":{}},"data":{"info":{},"messages":[{"type":"assistant","content":[null,{"type":"reasoning","text":"last"}]}]}}"#,
        r#"{"data":{"info":{},"messages":{"$serde_json::private::RawValue":"[{\"type\":\"user\",\"text\":\"raw\"}]"}}}"#,
        r#"{"data":{"info":[],"messages":[]}}"#,
        r#"{"data":{"info":{},"messages":[]},"ignored":1e999}"#,
        r#"{"data":{"info":{},"messages":[]},"ignored":"\ud800"}"#,
        r#"{"data":{"info":{},"messages":[]}} trailing bytes"#,
        r#"{"data":{"info":{},"messages":[]},"unknown":[1,]}"#,
        r#"{"data":{"info":{},"messages":[{"files":[{"data":"ignored"}],"type":"user","text":"first","text":"last"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","files":{"$serde_json::private::RawValue":"not json"},"text":"a"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","files":{"$serde_json::private::RawValue":null},"text":"a"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","files":{"$serde_json::private::RawValue":"[1]","extra":1},"text":"a"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","files":{"first":0,"$serde_json::private::RawValue":"not json"},"text":"a"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"$serde_json::private::RawValue":"{\"type\":\"user\",\"text\":\"raw\"}"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","files":{"$serde_json::private::Number":1e999},"text":"a"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","other":{"a":1,"a":1e999},"text":"a"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","other":"\ud800","text":"a"}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"assistant","type":"user","text":"a","content":[]}]}}"#,
        r#"{"data":{"info":{},"messages":[{"type":"user","text":"a","type":"assistant","content":[{"type":"text","text":"b"}]}]}}"#,
        r#"{"data":{"info":{},"messages":[[],null,1,{"type":"shell","command":"a","output":{"output":"b"}}]}}"#,
    ] {
        rendered::<true, true>(raw);
        rendered::<true, false>(raw);
        rendered::<false, true>(raw);
        rendered::<false, false>(raw);
    }
    for depth in [120, 124, 127, 128, 130] {
        let nested = "[".repeat(depth) + "0" + &"]".repeat(depth);
        let raw = format!(r#"{{"data":{{"info":{{}},"messages":[{{"files":{nested},"type":"user","text":"a"}}]}}}}"#);
        rendered::<false, false>(&raw);
        let nested = "{\"x\":".repeat(depth) + "0" + &"}".repeat(depth);
        let raw = format!(r#"{{"data":{{"info":{{}},"messages":[]}},"ignored":{nested}}}"#);
        rendered::<false, false>(&raw);
    }
    let raw = serde_json::json!({"data":{"info":{},"messages":[{
        "files":[{"data":"A".repeat(4 * 1024 * 1024)}], "text":"keep", "type":"user"
    }]}}).to_string();
    rendered::<false, false>(&raw);
}


fn text_value(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn message_heading(out: &mut dyn Write, has_message: &mut bool, title: &str) -> std::io::Result<()> {
    if *has_message {
        out.write_all(b"\n\n---\n\n")?;
    }
    *has_message = true;
    write!(out, "## {title}\n\n")
}

fn write_message_markdown(
    out: &mut dyn Write,
    has_message: &mut bool,
    message: &Value,
    thinking: bool,
    tools: bool,
) -> std::io::Result<()> {
    match message["type"].as_str() {
        Some("user") => {
            message_heading(out, has_message, "User")?;
            out.write_all(text_value(&message["text"]).as_bytes())
        }
        Some("shell") => {
            message_heading(out, has_message, "Shell")?;
            write!(out, "```\n$ {}\n{}\n```", text_value(&message["command"]), text_value(&message["output"]["output"]),)
        }
        Some("assistant") => {
            let mut visible = message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| match item["type"].as_str() {
                    Some("text") => true,
                    Some("reasoning") => thinking,
                    _ => tools,
                })
                .peekable();
            if visible.peek().is_none() {
                return Ok(());
            }
            message_heading(out, has_message, "Assistant")?;
            for (index, item) in visible.enumerate() {
                if index != 0 {
                    out.write_all(b"\n\n")?;
                }
                match item["type"].as_str() {
                    Some("text") => out.write_all(text_value(&item["text"]).as_bytes())?,
                    Some("reasoning") => write!(out, "_Thinking:_\n\n{}", text_value(&item["text"]))?,
                    _ => write_tool_markdown(out, item)?,
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn write_tool_markdown(out: &mut dyn Write, item: &Value) -> std::io::Result<()> {
    let state = &item["state"];
    write!(out, "**Tool: {}**\n\n**Input:**\n```json\n", text_value(&item["name"]))?;
    match state.get("input") {
        Some(Value::String(input)) => out.write_all(input.as_bytes())?,
        Some(input) => serde_json::to_writer_pretty(&mut *out, input)?,
        None => out.write_all(b"undefined")?,
    }
    out.write_all(b"\n```\n\n")?;
    match state["status"].as_str() {
        Some("error") => out.write_all(text_value(&state["error"]["message"]).as_bytes()),
        Some("streaming" | "running") => Ok(()),
        _ => {
            for (index, entry) in state["content"].as_array().into_iter().flatten().enumerate() {
                if index != 0 {
                    out.write_all(b"\n")?;
                }
                let text = match entry["type"].as_str() {
                    Some("text") => text_value(&entry["text"]),
                    _ => entry["name"].as_str().or_else(|| entry["uri"].as_str()).unwrap_or_default(),
                };
                out.write_all(text.as_bytes())?;
            }
            Ok(())
        }
    }
}

fn locale_string(ms: f64) -> String {
    if !ms.is_finite() {
        return "Invalid Date".to_owned();
    }
    opencode_util::time::Zone::Local
        .at(ms as i64)
        .map_or_else(|| "Invalid Date".to_owned(), |date| date.locale_string())
}

fn toast(tui: &Tui, message: Result<&str, &str>) {
    let (variant, message) = match message {
        Ok(message) => (Variant::Success, message),
        Err(message) => (Variant::Error, message),
    };
    tui.toasts.show(ToastOptions::new(variant, message));
}

#[cfg(test)]
mod media_read_tests {
    use std::cell::{Cell, RefCell};
    use std::future::{Future, poll_fn};
    use std::task::{Context, Poll, Waker};

    use super::{EncodedMedia, apply_media_files, collect_media_reads, encode_media, media_read_plan};
    use serde_json::json;

    #[test]
    fn ordered_media_moves_the_last_compatible_uri_and_keeps_mixed_types() {
        let first = format!("media:{}", "1".repeat(64));
        let shared = format!("media:{}", "2".repeat(64));
        let lost = format!("media:{}", "3".repeat(64));
        let mut files = vec![
            json!({"uri": first, "mime": "image/png", "name": "first"}),
            json!({"uri": shared, "mime": "image/jpeg"}),
            json!({"uri": "file:///fixture/plain.txt", "mime": "text/plain"}),
            json!({"uri": shared, "mime": null}),
            json!({"uri": first, "mime": "image/png", "name": "last"}),
            json!({"uri": lost, "mime": "image/png"}),
        ];
        let (plan, order) = media_read_plan(&files);
        assert_eq!(order, [0, 1, 1, 0, 2]);
        assert_eq!(plan[0].mime.as_deref(), Some("image/png"));
        assert!(plan[1].mime.is_none());
        let encoded = encode_media(plan[0].mime.as_deref(), b"png attachment");
        let EncodedMedia::Uri(uri) = &encoded else { panic!("compatible types should have a URI") };
        let address = uri.as_ptr();
        let expected = uri.clone();
        apply_media_files(&mut files, vec![Ok(encoded), Ok(encode_media(None, b"shared")), Err(())], order);
        assert_eq!(files.len(), 5);
        assert_eq!(files[0], json!({"uri": expected, "name": "first"}));
        assert_eq!(files[1], json!({"uri": "data:image/jpeg;base64,c2hhcmVk"}));
        assert_eq!(files[2]["mime"], "text/plain");
        assert_eq!(files[3], json!({"uri": "data:application/octet-stream;base64,c2hhcmVk"}));
        assert_eq!(files[4], json!({"uri": expected, "name": "last"}));
        assert_eq!(files[4]["uri"].as_str().unwrap().as_ptr(), address);
    }

    #[test]
    fn long_legacy_mime_is_applied_without_staging_its_metadata() {
        let mime = format!("image/png;legacy={}", "u".repeat(1024));
        let mut files = vec![json!({"uri": format!("media:{}", "1".repeat(64)), "mime": mime})];
        let (plan, order) = media_read_plan(&files);
        assert!(plan[0].mime.is_none());
        apply_media_files(&mut files, vec![Ok::<_, ()>(encode_media(None, b"abc"))], order);
        assert_eq!(files, [json!({"uri": format!("data:{mime};base64,YWJj")})]);
    }

    #[test]
    fn read_back_bounds_in_flight_media_and_preserves_order() {
        let started = RefCell::new(Vec::new());
        let released = Cell::new(false);
        let reads = (0..12).map(|index| {
            let mut first = true;
            let (started, released) = (&started, &released);
            poll_fn(move |cx| {
                if first {
                    started.borrow_mut().push(index);
                    first = false;
                }
                if released.get() {
                    Poll::Ready(index)
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
        });
        let mut all = std::pin::pin!(collect_media_reads(reads));
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..12 {
            assert!(all.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(*started.borrow(), [0, 1, 2, 3]);
        released.set(true);
        for _ in 0..12 {
            if let Poll::Ready(result) = all.as_mut().poll(&mut cx) {
                assert_eq!(result, (0..12).collect::<Vec<_>>());
                return;
            }
        }
        panic!("the released reads did not complete");
    }
}

#[cfg(test)]
#[test]
fn owned_prompt_projection_keeps_exact_values_and_moves_text() {
    let text = "Review @note [Image 1] [Image 2]".to_owned();
    let files: Vec<PromptFileAttachment> = serde_json::from_value(serde_json::json!([
        {"data": "", "mime": "text/plain", "name": "note", "source": {"type": "uri", "uri": "file:///test/note"},
         "mention": {"start": 7, "end": 12, "text": "@note"}},
        {"data": "A".repeat(2 * 1024 * 1024), "mime": "image/png", "source": {"type": "inline"},
         "description": "inline", "mention": {"start": 13, "end": 22, "text": "[Image 1]"}},
        {"uri": format!("media:{}", "b".repeat(64)), "bytes": 20, "mime": "image/jpeg",
         "source": {"type": "inline"}, "mention": {"start": 23, "end": 32, "text": "[Image 2]"}},
    ])).unwrap();
    let agents: Vec<PromptAgentAttachment> = serde_json::from_value(serde_json::json!([{"name": "build"}])).unwrap();
    let skills: Vec<PromptSkillAttachment> = serde_json::from_value(serde_json::json!([{"id": "skl_1", "name": "rust", "text": "skill body"}])).unwrap();
    let expected = projected(&text, Some(&files), Some(&agents), Some(&skills));
    let address = text.as_ptr();
    let actual = projected_owned(text, Some(files), Some(agents), Some(skills));
    assert_eq!(actual.to_string(), expected.to_string());
    assert_eq!(actual["text"].as_str().unwrap().as_ptr(), address);
    assert_eq!(projected_owned(String::new(), None, None, None), projected("", None, None, None));
    let mut text = String::with_capacity(1024 * 1024);
    text.push_str("small");
    let mut files: Vec<PromptFileAttachment> = serde_json::from_value(serde_json::json!([
        {"data": "YQ==", "mime": "image/png", "source": {"type": "inline"}}
    ])).unwrap();
    files[0].data.0.reserve(1024 * 1024);
    let expected = projected(&text, Some(&files), None, None);
    let actual = projected_owned(text, Some(files), None, None);
    assert_eq!(actual, expected);
    for value in [&actual["text"], &actual["files"][0]["uri"]] {
        let Value::String(value) = value else { panic!("expected a string") };
        assert!(value.capacity().saturating_sub(value.len()) <= 64 * 1024);
    }
}
