//! Shared prompt history and per-editor navigation.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use opencode_local::jsonl::{self, empty_prompt};
use opencode_local::serial::Serial;
use opentui::native::EditorQuery;
use opentui::prelude::*;
use serde_json::Value;
use std::cell::{Cell, RefCell};

use super::editor::{Inner, StartupPrune};

/// The app's prompt history. Without a state directory it lives in memory only.
#[derive(Clone, Default)]
pub struct History {
    memory: Arc<Mutex<jsonl::History>>,
    file: Option<(PathBuf, Serial)>,
}

impl History {
    /// Load history on the worker and preserve entries added during the read.
    pub fn load(app: &App, state: Option<PathBuf>) -> Self {
        Self::load_with_prune(app, state, StartupPrune::default())
    }

    pub(super) fn load_with_prune(_app: &App, state: Option<PathBuf>, prune: StartupPrune) -> Self {
        let Some(state) = state else { return Self::default() };
        let memory = Arc::new(Mutex::new(jsonl::History::default()));
        let writer = Serial::new("prompt-history.jsonl");
        let slot = memory.clone();
        let file = state.clone();
        writer.run(move || {
            let history = jsonl::History::load(&file);
            prune.loaded(&file);
            let Ok(mut memory) = slot.lock() else { return };
            memory.finish_load(history);
        });
        Self { memory, file: Some((state, writer)) }
    }

    pub fn step(&self, cursor: &Cursor, direction: i64, input: &str, current: impl FnOnce() -> Value) -> Option<Value> {
        let memory = self.memory.lock().ok()?;
        cursor.step(memory.entries(), direction, || input.to_owned(), |_| current())
    }

    fn step_editor(&self, prompt: &Inner, direction: i64) -> Option<Value> {
        let memory = self.memory.lock().ok()?;
        prompt.history.step(
            memory.entries(),
            direction,
            || prompt.textarea.text(),
            |text| prompt.park_history_draft(text),
        )
    }

    /// `append(entry)`: in memory at once, and written after the load and every earlier entry. The written entry keeps
    /// its videos as files (`persistablePrompt`), which replaces the one in memory once they are written.
    pub fn append(&self, _app: &App, entry: Value, server: String) {
        self.append_shared(Arc::new(entry), server);
    }

    /// Also used when a pending send needs the original draft back if it fails.
    pub(super) fn append_shared(&self, entry: Arc<Value>, server: String) {
        let Ok(mut memory) = self.memory.lock() else { return };
        let Some((state, writer)) = &self.file else {
            memory.append_shared(entry);
            return;
        };
        let Some(ticket) = memory.append_tracked(entry.clone()) else { return };
        drop(memory);
        let state = state.clone();
        let memory = self.memory.clone();
        writer.run(move || {
            let persisted = match super::media::persistable_view(&entry, &state, &server) {
                Cow::Borrowed(_) => entry,
                Cow::Owned(persisted) => {
                    drop(entry);
                    let persisted = Arc::new(persisted);
                    if let Ok(mut memory) = memory.lock() {
                        memory.replace_tracked(ticket, persisted.clone());
                    }
                    persisted
                }
            };
            if let Err(error) = jsonl::save_history(&state, &persisted) {
                log::warn!("prompt-history.jsonl: {error}");
            }
        });
    }
}

#[derive(Default)]
pub struct Cursor {
    index: Cell<i64>,
    draft: RefCell<Option<Value>>,
}

impl Cursor {
    pub fn reset(&self) {
        self.index.set(0);
        self.draft.take();
    }

    fn step(
        &self,
        entries: &[Arc<Value>],
        direction: i64,
        input: impl FnOnce() -> String,
        park: impl FnOnce(String) -> Value,
    ) -> Option<Value> {
        let index = self.index.get();
        let next = index + direction;
        if next < -(entries.len() as i64) || next > 0 {
            return None;
        }
        let input = input();
        if index < 0
            && !input.is_empty()
            && at(entries, index).and_then(|entry| entry["text"].as_str()) != Some(input.as_str())
        {
            return None;
        }
        if index == 0 {
            *self.draft.borrow_mut() = Some(park(input));
        }
        self.index.set(next);
        if next == 0 {
            return self.draft.take();
        }
        let mut prompt = empty_prompt();
        if let (Some(prompt), Some(Value::Object(entry))) = (prompt.as_object_mut(), at(entries, next)) {
            prompt.extend(entry.clone());
        }
        Some(prompt)
    }
}

/// `entries.at(index)` for a negative `index`.
fn at(entries: &[Arc<Value>], index: i64) -> Option<&Value> {
    entries.get(entries.len().checked_sub(index.unsigned_abs() as usize)?).map(Arc::as_ref)
}

pub fn previous(prompt: &Inner, history: &History) -> bool {
    let textarea = &prompt.textarea;
    if textarea.cursor_offset() != 0 {
        if visual_row(textarea) == 0 {
            textarea.set_cursor_offset(0);
            return true;
        }
        textarea.perform(EditorAction::MoveUp);
        return true;
    }
    let Some(item) = history.step_editor(prompt, -1) else { return false };
    prompt.restore(item);
    textarea.set_cursor_offset(0);
    true
}

pub fn next(prompt: &Inner, history: &History) -> bool {
    let textarea = &prompt.textarea;
    let end = prompt.text_end();
    if textarea.cursor_offset() != end {
        if !above_last_row(textarea) {
            textarea.set_cursor_offset(end);
            return true;
        }
        textarea.perform(EditorAction::MoveDown);
        return true;
    }
    let Some(item) = history.step_editor(prompt, 1) else { return false };
    prompt.restore(item);
    textarea.set_cursor_offset(prompt.text_end());
    true
}

/// Whether the cursor sits above the prompt's last visual line, so Down moves it.
pub fn above_last_row(textarea: &Textarea) -> bool {
    let last = textarea.view().info(false).map_or(0, |info| info.total_virtual_line_count.saturating_sub(1));
    visual_row(textarea) < last
}

fn visual_row(textarea: &Textarea) -> u32 {
    let view = textarea.view();
    let scroll = view.viewport().map_or(0, |viewport| viewport.y);
    scroll + view.position(EditorQuery::Cursor).map_or(0, |position| position.visual_row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_steps_do_not_read_or_park_the_editor() {
        let cursor = Cursor::default();
        for direction in [-1, 1] {
            assert!(cursor.step(&[], direction, || panic!("read"), |_| panic!("park")).is_none());
        }
        let entries = [Arc::new(serde_json::json!({"text": "history"}))];
        assert!(cursor.step(&entries, 1, || panic!("read"), |_| panic!("park")).is_none());
        let parked = |text| serde_json::json!({"text": text, "pasted": [], "mode": "shell", "extra": 6});
        cursor.step(&entries, -1, || "draft".to_owned(), parked).unwrap();
        assert!(cursor.step(&entries, 1, || "edited".to_owned(), |_| panic!("park twice")).is_none());
        let original = cursor.step(&entries, 1, || "history".to_owned(), |_| panic!("park twice")).unwrap();
        assert_eq!(original, parked("draft".to_owned()));
    }
}
