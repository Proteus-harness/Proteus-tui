//! Persistent prompt stash shared across sessions.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use opencode_local::jsonl::{self, MAX_STASH_ENTRIES};
use opencode_local::lock;
use opencode_local::serial::Serial;
use opencode_ui::dialog::FocusId;
use tokio::sync::oneshot;

use super::editor::{Inner, Mode, StartupPrune, has_text};

use crate::prelude::*;

/// The app's stash: `{prompt, timestamp}` entries, oldest first. Without a state directory it lives in
/// memory only.
#[derive(Clone, Default)]
pub struct Stash {
    entries: Rc<RefCell<Vec<Entry>>>,
    file: Option<(PathBuf, Serial)>,
}

/// The UI can take an entry before its write starts. The ordered writer still owns the
/// exact disk representation, including any media converted to a file URI.
#[derive(Clone)]
pub(crate) struct Entry(Arc<Mutex<Stored>>);

struct Stored {
    value: Arc<Value>,
    saved: bool,
}

// The picker identifies rows by the original entry, even if indexes shift or persistence updates the payload.
impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.same(other)
    }
}

impl Entry {
    fn new(value: Value, saved: bool) -> Self {
        Self(Arc::new(Mutex::new(Stored { value: Arc::new(value), saved })))
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn value(&self) -> Arc<Value> {
        opencode_util::lock(&self.0).value.clone()
    }
}

impl Stash {
    /// Load the stash on a worker. Keep entries added during the read after the entries from disk.
    pub fn load(app: &App, state: Option<PathBuf>) -> Self {
        Self::load_with_prune(app, state, StartupPrune::default())
    }

    pub(super) fn load_with_prune(app: &App, state: Option<PathBuf>, prune: StartupPrune) -> Self {
        let Some(state) = state else { return Self::default() };
        let writer = Serial::new("prompt-stash.jsonl");
        let (send, receive) = oneshot::channel();
        let file = state.clone();
        writer.run(move || {
            let entries = jsonl::Stash::load(&file).into_entries();
            prune.loaded(&file);
            let _ = send.send(entries);
        });
        let stash = Self { entries: Rc::default(), file: Some((state, writer)) };
        let entries = stash.entries.clone();
        app.spawn(async move { receive.await.ok() }, move |_, loaded| {
            let Some(loaded) = loaded else { return };
            // Their writes are queued after the load, so the file gets them in the same order.
            let mut entries = entries.borrow_mut();
            let early = std::mem::take(&mut *entries);
            entries.extend(loaded.into_iter().map(|value| Entry::new(value, true)));
            entries.extend(early);
            let excess = entries.len().saturating_sub(MAX_STASH_ENTRIES);
            entries.drain(..excess);
        });
        stash
    }

    pub fn list(&self) -> Vec<Value> {
        self.entries.borrow().iter().map(|entry| entry.value().as_ref().clone()).collect()
    }

    pub(crate) fn read<R>(&self, read: impl FnOnce(&[Entry]) -> R) -> R {
        read(&self.entries.borrow())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.borrow().is_empty()
    }

    /// Timestamp and append a prompt, evicting the oldest entries beyond the limit. Report persistence errors.
    pub fn push(&self, tui: &Tui, prompt: Value) {
        let entry = Entry::new(jsonl::stash_entry(prompt, opencode_util::time::now_ms()), false);
        {
            let mut entries = self.entries.borrow_mut();
            entries.push(entry.clone());
            let excess = entries.len().saturating_sub(MAX_STASH_ENTRIES);
            entries.drain(..excess);
        }
        // Both this write and a quick pop/delete follow each other on the same worker.
        let server = super::media::prompt_server(tui.data.client().base_url());
        let saved = self.write(move |state| {
            let original = entry.value();
            let persisted = match super::media::persistable_stash(&original, state, &server) {
                Cow::Borrowed(_) => original,
                Cow::Owned(persisted) => Arc::new(persisted),
            };
            let result = jsonl::save_stash(state, &persisted);
            *opencode_util::lock(&entry.0) = Stored { value: persisted, saved: result.is_ok() };
            result
        });
        if let Some(saved) = saved {
            tui.request(async move { saved.await.unwrap_or(Ok(())) }, |_, ()| {});
        }
    }

    pub fn pop(&self, _app: &App) -> Option<Value> {
        let entry = self.entries.borrow_mut().pop()?;
        Some(Arc::unwrap_or_clone(self.consume(entry)))
    }

    pub fn remove(&self, _app: &App, index: usize) {
        self.take(index);
    }

    pub(crate) fn take(&self, index: usize) -> Option<Arc<Value>> {
        let entry = {
            let mut entries = self.entries.borrow_mut();
            if index >= entries.len() {
                return None;
            }
            entries.remove(index)
        };
        Some(self.consume(entry))
    }

    /// A deferred restore removes the selected entry, not whatever later occupies its index.
    pub(crate) fn take_entry(&self, selected: &Entry) -> Option<Arc<Value>> {
        let index = self.entries.borrow().iter().position(|entry| entry.same(selected))?;
        self.take(index)
    }

    fn consume(&self, entry: Entry) -> Arc<Value> {
        let visible = entry.value();
        self.write(move |state| {
            let saved = {
                let stored = opencode_util::lock(&entry.0);
                stored.saved.then(|| stored.value.clone())
            };
            saved.map_or(Ok(()), |value| jsonl::delete_stash(state, &value))
        });
        visible
    }

    /// Queues a write after the load and every earlier write; its failure, as the toast text, arrives on
    /// the receiver.
    fn write(
        &self,
        write: impl FnOnce(&Path) -> Result<(), lock::Error> + Send + 'static,
    ) -> Option<oneshot::Receiver<Result<(), String>>> {
        let (state, writer) = self.file.clone()?;
        let (send, receive) = oneshot::channel();
        writer.run(move || {
            let result = write(&state).map_err(|error| {
                log::warn!("prompt-stash.jsonl: {error}");
                format!("Could not save the stash: {error}")
            });
            let _ = send.send(result);
        });
        Some(receive)
    }
}

pub fn layer(inner: &Rc<Inner>) -> KeymapLayer<FocusId> {
    let when = |check: fn(&Inner, &Tui) -> bool| {
        Condition::when(bind!(inner, |prompt| prompt.tui.upgrade().is_some_and(|tui| check(&prompt, &tui))))
    };
    let run = |action: fn(&Rc<Inner>, &Tui)| {
        bind!(inner, |prompt, _: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = prompt.tui.upgrade() {
                action(&prompt, &tui);
            }
            true
        }, else true)
    };
    let command = |id: &str, title: &str, action: fn(&Rc<Inner>, &Tui)| {
        TuiCommand::new(id, run(action)).title(title).group("Prompt").bind(Bind::Off).palette()
    };
    KeymapLayer::global(vec![
        command("prompt.stash", "Stash prompt", |prompt, tui| stash(prompt, tui))
            .enabled(when(|prompt, _| has_text(&prompt.textarea))),
        command("prompt.stash.pop", "Stash pop", |prompt, tui| {
            if let Some(mut entry) = tui.prompt.stash.pop(&tui.app) {
                show(prompt, entry["prompt"].take());
            }
            tui.dialogs.clear();
        })
        .enabled(when(|_, tui| !tui.prompt.stash.is_empty())),
        command("prompt.stash.list", "Stash list", |prompt, tui| {
            crate::dialogs::stash::show(
                tui,
                Rc::new(bind!(prompt, |prompt, entry: &Value| show(&prompt, entry["prompt"].clone()))),
            );
        })
        .enabled(when(|_, tui| !tui.prompt.stash.is_empty())),
    ])
}

fn stash(prompt: &Inner, tui: &Tui) {
    let text = prompt.textarea.text();
    if text.is_empty() {
        return;
    }
    // The same action resets the composer and retires pending draft work. The
    // stash can own its full paste and attachment metadata instead of copying it.
    let mut entry = prompt.prompt.take();
    entry["text"] = Value::String(text);
    entry["mode"] = Value::String(prompt.mode.get().as_str().to_owned());
    tui.prompt.stash.push(tui, entry);
    prompt.reset();
    prompt.set_mode(Mode::Normal);
    tui.dialogs.clear();
}

/// Puts a stashed prompt in the composer with its parts and mode, cursor at the end (`restoreStash`).
fn show(prompt: &Inner, entry: Value) {
    prompt.history.reset();
    prompt.restore(entry);
    prompt.textarea.set_cursor_offset(prompt.text_end());
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentui::testing::TestApp;

    #[test]
    fn availability_uses_bytes_not_display_cells() {
        let app = TestApp::new(50, 10);
        let textarea = Textarea::new(app.app());
        app.root().add(&textarea);
        for text in ["", " ", "\n", "\r\n", "\u{301}", "\u{200b}", "🙂", "\u{0}", "a\nb"] {
            textarea.set_text(text);
            assert_eq!(has_text(&textarea), !textarea.text().is_empty(), "{text:?}");
        }
    }

    #[test]
    fn clear_gate_preserves_keymap_results_on_unrelated_and_bound_keys() {
        use opentui::input::KeyEvent;
        use opentui::keymap::{Binding, Command, Condition, Keymap, Layer};
        use std::{cell::Cell, rc::Rc};

        let app = TestApp::new(50, 10);
        let textarea = Textarea::new(app.app());
        app.root().add(&textarea);
        let create = |read: fn(&Textarea) -> bool| {
            let map = Keymap::<u32>::new();
            let calls = Rc::new(Cell::new(0));
            let seen = calls.clone();
            map.register_layer(Layer::new().command(Command::new("prompt.clear", move |_| {
                seen.set(seen.get() + 1);
            }))).forget();
            let checks = Rc::new(Cell::new(0));
            let count = checks.clone();
            let input = textarea.clone();
            map.register_layer(
                Layer::new().target(1).enabled(Condition::when(move || {
                    count.set(count.get() + 1);
                    read(&input)
                })).binding(Binding::new("ctrl+l").cmd("prompt.clear")),
            ).forget();
            map.set_focus(vec![1]);
            (map, calls, checks)
        };
        let (old, old_calls, old_checks) = create(|textarea| !textarea.text().is_empty());
        let (new, new_calls, new_checks) = create(has_text);
        for text in ["", " ", "\n", "\r\n", "\u{301}", "\u{200b}", "🙂", "\u{0}", "a\nb", &"long text\n".repeat(24_000)] {
            textarea.set_text(text);
            let before = new_checks.get();
            assert!(!new.handle_key(&KeyEvent::from_shortcut("x").unwrap()).handled);
            assert!(!old.handle_key(&KeyEvent::from_shortcut("x").unwrap()).handled);
            assert!(new_checks.get() > before, "unrelated key reads the clear gate");
            let key = KeyEvent::from_shortcut("ctrl+l").unwrap();
            assert_eq!(old.handle_key(&key).handled, new.handle_key(&key).handled);
            assert_eq!(old_calls.get(), new_calls.get());
            assert_eq!(old_checks.get(), new_checks.get());
        }
    }
}
