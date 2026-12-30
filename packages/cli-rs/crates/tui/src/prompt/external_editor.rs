//! Edit the prompt in `$VISUAL` or `$EDITOR`, then restore its mentions.

use std::{borrow::Cow, path::PathBuf};

use opencode_ui::prompt_input;
use opencode_ui::prompt_input::editor::{Mention, edit, normalize_owned, realign_mentions};

use super::editor::Inner;

use crate::prelude::*;

pub fn open(tui: &Tui, prompt: &Rc<Inner>) {
    tui.dialogs.clear();
    let Some(command) = crate::features::commands::editor_command() else {
        failed(tui, "Set $VISUAL or $EDITOR to open an external editor");
        return;
    };
    let text = prompt.textarea.text();
    let snapshot = super::paste::expand_prompt(&tui.app, &prompt.prompt.borrow(), text, |offset| {
        prompt_input::index_at(&prompt.textarea, offset)
    });
    let cwd = working_directory(tui, prompt);
    let weak = Rc::downgrade(prompt);
    let released = crate::features::foreground::release(tui, move || {
        let result = edit(&command, snapshot["text"].as_str().unwrap_or_default(), &cwd);
        let Some(prompt) = weak.upgrade() else { return };
        let Some(tui) = prompt.tui.upgrade() else { return };
        match result {
            Err(message) => failed(&tui, &message),
            Ok(None) => {}
            Ok(Some(content)) => {
                let text = normalize_owned(content);
                // Only mentions need the interim native buffer for offset
                // queries. With a large mentionless edit, restore will install
                // the text once, with its usual metadata and lifecycle work.
                if text.len() < 256 * 1024 || needs_mention_offsets(&snapshot) {
                    prompt.textarea.set_text(&text);
                }
                let mut next = realign_owned(text, snapshot, |index| prompt_input::offset_at(&prompt.textarea, index));
                next["pasted"] = json!([]);
                next["mode"] = Value::String(prompt.mode.get().as_str().to_owned());
                prompt.restore(next);
                prompt.textarea.set_cursor_offset(prompt.text_end());
            }
        }
        tui.app.request_redraw();
    });
    if !released {
        failed(tui, "Another program is in the foreground");
    }
}

fn failed(tui: &Tui, message: &str) {
    tui.toasts.show(ToastOptions::new(Variant::Error, message.to_owned()).title("Failed to open editor"));
}

/// The project's directory unless it is `/`, else the location's, else the TUI's.
fn working_directory(tui: &Tui, prompt: &Inner) -> PathBuf {
    let location = prompt.location(tui);
    let project = tui.data.read(|state| {
        state
            .location(Some(&location))
            .or_else(|| state.location(None))
            .and_then(|data| data.info.as_ref())
            .map(|info| info.project.directory.0.clone())
    });
    let directory = project.filter(|directory| directory != "/").unwrap_or(location.directory);
    PathBuf::from(if directory.is_empty() { tui.directory.clone() } else { directory })
}

/// The `PromptInfo` for `content`: each mention with text moves to an occurrence of that text, the one
/// nearest its old offset, and a part whose text is gone is dropped (`realignPromptInputMentions`). `offset` gives the
/// cursor offset of a byte index of `content`.
pub fn realign(content: &str, prompt: &Value, offset: impl Fn(usize) -> u32) -> Value {
    let lists =
        PART_KEYS.map(|key| prompt.get(key).and_then(Value::as_array).map(|list| Cow::Borrowed(list.as_slice())));
    realign_lists(Cow::Borrowed(content), lists, offset)
}

const PART_KEYS: [&str; 3] = ["files", "agents", "skills"];

fn realign_owned(content: String, mut prompt: Value, offset: impl Fn(usize) -> u32) -> Value {
    let lists = PART_KEYS.map(|key| match prompt.get_mut(key).map(Value::take) {
        Some(Value::Array(list)) => Some(Cow::Owned(list)),
        _ => None,
    });
    drop(prompt);
    realign_lists(Cow::Owned(content), lists, offset)
}

fn realign_lists(content: Cow<'_, str>, lists: [Option<Cow<'_, [Value]>>; 3], offset: impl Fn(usize) -> u32) -> Value {
    let mentions: Vec<Option<Mention>> = lists.iter().flatten().flat_map(|list| list.iter().map(mention)).collect();
    let aligned = realign_mentions(&content, &mentions, offset);
    let mut select = mentions
        .iter()
        .zip(&aligned)
        .map(|(original, aligned)| if original.is_none() { Some(None) } else { aligned.as_ref().map(Some) });
    let update = |part: &mut Value, mention: Option<&Mention>| {
        if let Some(mention) = mention {
            part["mention"] = json!({ "text": mention.text, "start": mention.start, "end": mention.end });
        }
    };

    let mut next = Value::Object(serde_json::Map::new());
    next["text"] = Value::String(content.into_owned());
    for (key, list) in PART_KEYS.into_iter().zip(lists) {
        let Some(list) = list else { continue };
        let kept = match list {
            Cow::Borrowed(parts) => parts
                .iter()
                .filter_map(|part| {
                    let mention = select.next().flatten()?;
                    let mut part = part.clone();
                    update(&mut part, mention);
                    Some(part)
                })
                .collect(),
            Cow::Owned(mut parts) => {
                parts.retain_mut(|part| {
                    let Some(mention) = select.next().flatten() else { return false };
                    update(part, mention);
                    true
                });
                if parts.capacity() > parts.len().saturating_mul(2).max(32) {
                    parts.shrink_to_fit();
                }
                parts
            }
        };
        next[key] = Value::Array(kept);
    }
    next
}

fn needs_mention_offsets(prompt: &Value) -> bool {
    PART_KEYS.iter()
        .filter_map(|key| prompt.get(key).and_then(Value::as_array))
        .flatten()
        .any(|part| mention_text(part).is_some())
}

fn mention_text(part: &Value) -> Option<(&Value, &str)> {
    let mention = part.get("mention")?;
    let text = mention.get("text")?.as_str().filter(|text| !text.is_empty())?;
    Some((mention, text))
}

fn mention(part: &Value) -> Option<Mention> {
    let (mention, text) = mention_text(part)?;
    let offset = |key: &str| mention.get(key).and_then(Value::as_f64).unwrap_or_default() as u32;
    Some(Mention { start: offset("start"), end: offset("end"), text: text.to_owned() })
}

#[cfg(test)]
mod tests {
    use opentui::testing::TestApp;

    use super::*;

    fn measure(text: &str) -> u32 {
        opencode_ui::prompt_input::parse::measure(&TestApp::new(10, 2), text)
    }

    fn realign_default(content: &str, prompt: &Value) -> Value {
        realign(content, prompt, |index| measure(&content[..index]))
    }

    #[test]
    fn mentionless_edit_needs_no_native_offsets_and_keeps_unmarked_parts() {
        let snapshot = json!({
            "files": [{"uri":"file:///keep"}, {"uri":"file:///empty","mention":{"text":""}}],
            "agents": [{"name":"agent","mention":{"text":false}}],
            "skills": [{"id":"skill","mention":null}],
        });
        assert!(!needs_mention_offsets(&snapshot));
        let next = realign_owned("edited".into(), snapshot.clone(), |_| panic!("no mention offset"));
        for key in PART_KEYS {
            assert_eq!(next[key], snapshot[key]);
            let mut mentioned = snapshot.clone();
            mentioned[key][0]["mention"] = json!({"text":"@x"});
            assert!(needs_mention_offsets(&mentioned));
        }
        assert_eq!(next["text"], "edited");
        assert!(!needs_mention_offsets(&json!({"files":true,"agents":null,"skills":[]})));
    }

    #[test]
    fn mentions_follow_their_text_and_vanish_with_it() {
        let prompt = json!({
            "text": "fix @a.ts and @general",
            "files": [
                { "uri": "file:///w/a.ts", "name": "a.ts", "mention": { "start": 4, "end": 9, "text": "@a.ts" } },
                { "uri": "file:///w/b.ts", "name": "b.ts" },
            ],
            "agents": [{ "name": "general", "mention": { "start": 14, "end": 22, "text": "@general" } }],
            "pasted": [],
        });
        let next = realign_default("日本 @general then @a.ts", &prompt);
        assert_eq!(next["text"], "日本 @general then @a.ts");
        assert_eq!(next["files"][0]["mention"], json!({ "text": "@a.ts", "start": 19, "end": 24 }));
        assert_eq!(next["files"][1], json!({ "uri": "file:///w/b.ts", "name": "b.ts" }));
        assert_eq!(next["agents"][0]["mention"], json!({ "text": "@general", "start": 5, "end": 13 }));
        assert!(next.get("skills").is_none());

        let gone = realign_default("nothing left", &prompt);
        assert_eq!(gone["files"], json!([{ "uri": "file:///w/b.ts", "name": "b.ts" }]));
        assert_eq!(gone["agents"], json!([]));
    }

    #[test]
    fn owned_realign_moves_the_text_and_files_without_changing_selection() {
        let prompt = json!({
            "text": "old @a @gone",
            "files": [
                {"uri": "data:image/png;base64,aGVsbG8=", "mention": {"text": "@a", "start": 4, "end": 6}},
                {"uri": "file:///gone", "mention": {"text": "@gone", "start": 7, "end": 12}},
            ],
            "agents": null,
            "skills": [],
        });
        let text = "日本 @a".to_owned();
        let offset = |index| index as u32;
        let before = realign(&text, &prompt, offset);
        let text_ptr = text.as_ptr();
        let uri_ptr = prompt["files"][0]["uri"].as_str().unwrap().as_ptr();
        let result = realign_owned(text, prompt, offset);
        assert_eq!(result, before);
        assert_eq!(result["text"].as_str().unwrap().as_ptr(), text_ptr);
        assert_eq!(result["files"][0]["uri"].as_str().unwrap().as_ptr(), uri_ptr);
    }

    #[test]
    fn repeated_mentions_take_the_nearest_occurrences_and_longer_texts_go_first() {
        let part = |start: u32, text: &str| json!({ "uri": "file:///x", "name": "x", "mention": { "start": start, "end": start + measure(text), "text": text } });
        let prompt = json!({ "files": [part(0, "@x"), part(20, "@x"), part(30, "@x.ts")] });
        let next = realign_default("@x @x.ts                @x", &prompt);
        let starts: Vec<u64> =
            next["files"].as_array().unwrap().iter().map(|file| file["mention"]["start"].as_u64().unwrap()).collect();
        assert_eq!(starts, [0, 24, 3]);
    }
}
