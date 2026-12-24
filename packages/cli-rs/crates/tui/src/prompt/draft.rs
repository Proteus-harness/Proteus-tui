//! Preserve the in-progress prompt for each session and for home across navigation.

use opencode_ui::prompt_input::parse::measure;
use unicode_segmentation::UnicodeSegmentation;

use crate::prelude::*;

#[derive(Clone, Debug)]
pub struct Draft {
    pub prompt: Value,
    pub cursor: u32,
}

#[derive(Default)]
pub struct Drafts {
    by_tab: RefCell<HashMap<Option<SessionID>, Draft>>,
    restored: RefCell<HashMap<SessionID, Vec<Restored>>>,
}

struct Restored {
    at_utf16: usize,
    text: String,
}

impl Drafts {
    pub fn take(&self, session: Option<&SessionID>) -> Option<Draft> {
        self.by_tab.borrow_mut().remove(&session.cloned())
    }

    pub fn save(&self, session: Option<&SessionID>, draft: Draft) {
        self.by_tab.borrow_mut().insert(session.cloned(), draft);
    }

    pub(crate) fn record(&self, session: &SessionID, before: &str, text: &str) {
        if !text.is_empty() {
            let at_utf16 = if before.is_empty() { 0 } else { before.encode_utf16().count() + 2 };
            self.restored
                .borrow_mut()
                .entry(session.clone())
                .or_default()
                .push(Restored { at_utf16, text: text.into() });
        }
    }

    pub(crate) fn forget(&self, session: &SessionID) {
        self.restored.borrow_mut().remove(session);
    }

    /// Drops everything kept for a session no tab can show again, pasted images included.
    pub(crate) fn remove(&self, session: &SessionID) {
        self.by_tab.borrow_mut().remove(&Some(session.clone()));
        self.forget(session);
    }

    pub(crate) fn clear_restored(&self, tui: &Tui, session: &SessionID) {
        let Some(entries) = self.restored.borrow_mut().remove(session) else { return };
        let mounted = tui.prompt.current.borrow().upgrade().filter(|inner| inner.session.as_ref() == Some(session));
        if let Some(inner) = mounted {
            let mut prompt = inner.snapshot();
            let mut changed = false;
            for entry in entries.iter().rev() {
                changed |= entry.remove(&tui.app, &mut prompt);
            }
            if changed {
                inner.history.reset();
                inner.restore(prompt);
                inner.textarea.set_cursor_offset(inner.text_end());
            }
        } else if let Some(draft) = self.by_tab.borrow_mut().get_mut(&Some(session.clone())) {
            for entry in entries.iter().rev() {
                entry.remove(&tui.app, &mut draft.prompt);
            }
        }
    }
}

impl Restored {
    fn remove(&self, app: &App, prompt: &mut Value) -> bool {
        let Some(Value::String(text)) = prompt.get_mut("text") else { return false };
        let mut units = 0;
        let at = text.char_indices().find_map(|(byte, ch)| {
            let matched = units == self.at_utf16;
            units += ch.len_utf16();
            matched.then_some(byte)
        });
        let Some(at) = at.filter(|&at| text[at..].starts_with(&self.text)) else { return false };
        let text = std::mem::take(text);
        let prefix = text[..at].strip_suffix("\n\n").unwrap_or(&text[..at]);
        let end = at + self.text.len();
        let suffix = &text[end..];
        let join = !prefix.is_empty() && !suffix.is_empty() && !prefix.ends_with('\n') && !suffix.starts_with('\n');
        let next = format!("{prefix}{}{suffix}", if join { "\n\n" } else { "" });

        // Parts use editor cells. Recover each later byte index before measuring it in the new text:
        // a tab or grapheme at the join can have a different width after the edit.
        let cells = std::cell::OnceCell::new();
        let measure_cells = || (measure(app, prefix), measure(app, &text[..end]));
        let suffix_at = next.len() - suffix.len();
        let boundaries = std::cell::OnceCell::new();
        // The binary searches for every endpoint revisit many of the same long prefixes.
        let mut widths = HashMap::<usize, (u32, Option<u32>)>::new();
        let mut shift = |offset| {
            let boundaries = boundaries
                .get_or_init(|| text.grapheme_indices(true).map(|(i, _)| i).chain([text.len()]).collect::<Vec<_>>());
            let count = boundaries.partition_point(|&i| {
                widths.entry(i).or_insert_with(|| (measure(app, &text[..i]), None)).0 <= offset
            });
            let index = boundaries[count - 1];
            *widths
                .entry(index)
                .or_insert_with(|| (measure(app, &text[..index]), None))
                .1
                .get_or_insert_with(|| measure(app, &next[..suffix_at + index.saturating_sub(end)]))
        };
        for (key, range) in [("files", "mention"), ("agents", "mention"), ("skills", "mention"), ("pasted", "source")] {
            if let Some(parts) = prompt.get_mut(key).and_then(Value::as_array_mut) {
                parts.retain_mut(|part| {
                    let (Some(start), Some(end)) = (part[range]["start"].as_f64(), part[range]["end"].as_f64()) else {
                        return true;
                    };
                    let (from, to) = *cells.get_or_init(measure_cells);
                    let (start, end) = (start as u32, end as u32);
                    if start < to && end > from {
                        return false;
                    }
                    if start >= from {
                        part[range]["start"] = shift(start).into();
                        part[range]["end"] = shift(end).into();
                    }
                    true
                });
            }
        }
        prompt["text"] = next.into();
        true
    }
}

#[cfg(test)]
mod tests {
    use opentui::testing::TestApp;

    use super::*;

    #[test]
    fn redo_keeps_unmarked_files_and_realigns_later_cells() {
        let app = TestApp::new(10, 2);
        let entry = Restored { at_utf16: 4, text: "undo".into() };
        let mut prompt = json!({
            "text": "🙂\n\nundo\r\n界x",
            "files": [{"uri":"file:///keep"}, {"mention":{"start":4,"end":8}}],
            "pasted": [{"source":{"start":11,"end":12,"text":"x"}}]
        });
        assert!(entry.remove(&app, &mut prompt));
        assert_eq!(
            prompt,
            json!({
                "text": "🙂\n\n\r\n界x", "files":[{"uri":"file:///keep"}],
                "pasted": [{"source":{"start":7,"end":8,"text":"x"}}]
            })
        );
        assert!(!entry.remove(&app, &mut prompt));
    }
}
