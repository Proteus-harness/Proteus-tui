//! Clipboard and terminal pastes, including collapsed text and file attachments.

use std::borrow::Cow;
use std::collections::VecDeque;

use opencode_local::cli_config::PromptPaste;
use opencode_ui::prompt_input;
use opencode_ui::prompt_input::paste::{RawContent, raw_content};
use opentui::input::decode_paste_bytes;
use opentui::native::ClipboardOutcome;
use serde_json::Map;

use super::attach::{self, Resolved};
use super::autocomplete::parse::measure;
use super::autocomplete::parts::{self, Kind};
use super::editor::{Inner, Mode};

use crate::features::terminal_text;
use crate::prelude::*;

/// Pastes waiting while one reads files or the clipboard.
const MAX_QUEUED: usize = 16;

/// The prompt's pastes, in order.
#[derive(Default)]
pub struct Queue {
    jobs: RefCell<VecDeque<Job>>,
    busy: Cell<bool>,
}

impl Queue {
    pub(super) fn discard_queued(&self) {
        self.jobs.borrow_mut().clear();
    }
}

enum Job {
    Text(String),
    Clipboard,
}

/// What the prompt looked like when a paste started (`enqueuePaste`'s `before`).
struct Before {
    draft: u64,
    mode: Mode,
    text: String,
    text_epoch: Option<u64>,
    cursor: u32,
    selection: Option<(u32, u32)>,
}

impl Before {
    fn of(prompt: &Inner) -> Self {
        let textarea = &prompt.textarea;
        let text = textarea.text();
        let text_epoch = text_epoch(textarea, &text);
        Self {
            draft: prompt.draft_revision(),
            mode: prompt.mode.get(),
            text,
            text_epoch,
            cursor: textarea.cursor_offset(),
            selection: textarea.view().selection().ok().flatten(),
        }
    }

    fn draft_changed(&self, prompt: &Inner) -> bool {
        prompt.draft_revision() != self.draft
    }

    fn input_changed(&self, prompt: &Inner) -> bool {
        let textarea = &prompt.textarea;
        // Never apply a late paste at a different cursor or replace a newly selected span.
        prompt.mode.get() != self.mode
            || textarea.cursor_offset() != self.cursor
            || textarea.view().selection().ok().flatten() != self.selection
            || text_changed(textarea, &self.text, self.text_epoch)
    }
}

// The editor reports a content epoch independently of cursor or selection. Keep the exact snapshot for edits
// (including edit-away-and-back); only a certified unchanged large buffer can skip the second text read.
fn text_epoch(textarea: &Textarea, text: &str) -> Option<u64> {
    if text.len() < 64 * 1024 {
        return None;
    }
    textarea
        .buffer()
        .info()
        .ok()
        .filter(|info| info.byte_count as usize == text.len())
        .map(|info| info.content_epoch)
}

fn text_changed(textarea: &Textarea, text: &str, epoch: Option<u64>) -> bool {
    if epoch.is_some_and(|epoch| {
        textarea.buffer().info().is_ok_and(|info| {
            info.content_epoch == epoch && info.byte_count as usize == text.len()
        })
    }) {
        return false;
    }
    textarea.text() != text
}

pub fn connect(inner: &Rc<Inner>) {
    let weak = Rc::downgrade(inner);
    inner.textarea.on_paste(bind!(weak, |prompt, cx, text| {
        // Inserted here, after the file check, not by the textarea.
        cx.prevent_default();
        cx.stop_propagation();
        if let Some(tui) = prompt.tui.upgrade()
            && tui.router.paste(&*tui, text, opencode_plugin::interact::Pasted::Composer)
        {
            return;
        }
        if text.is_empty() {
            from_clipboard(&prompt);
            return;
        }
        enqueue(&prompt, Job::Text(terminal_text::unix_lines(text)));
    }));
    // Losing composer focus ends its plugin mode and any pointer capture started there.
    let (tui, id) = (inner.tui.clone(), inner.textarea.id());
    inner.textarea.on_focus(move |_, focused| {
        if let (false, Some(tui)) = (focused, tui.upgrade()) {
            tui.router.blurred(id);
        }
    });
    let weak = Rc::downgrade(inner);
    inner.textarea.on_mouse(move |cx, event| {
        if event.kind != MouseEventKind::Down(MouseButton::Left) {
            return;
        }
        // After the textarea moved its cursor to the click.
        cx.app().defer(bind!(weak, |prompt, cx| {
            let cursor = prompt.textarea.cursor_offset();
            let mark = prompt
                .textarea
                .extmarks_at(cursor)
                .into_iter()
                .find(|mark| matches!(prompt.parts.get(mark.id), Some((Kind::Pasted, _))));
            // End the press selection so release does not trigger copy-on-select.
            if mark.is_some_and(|mark| expand(&prompt, mark.id)) {
                cx.app().clear_selection();
            }
        }));
    });
}

pub fn from_clipboard(prompt: &Rc<Inner>) {
    enqueue(prompt, Job::Clipboard);
}

fn enqueue(prompt: &Rc<Inner>, job: Job) {
    {
        let mut jobs = prompt.paste.jobs.borrow_mut();
        if jobs.len() >= MAX_QUEUED {
            log::warn!("paste dropped: {MAX_QUEUED} pastes are waiting");
            return;
        }
        jobs.push_back(job);
    }
    next(prompt);
}

fn next(prompt: &Rc<Inner>) {
    if prompt.paste.busy.get() {
        return;
    }
    let Some(job) = prompt.paste.jobs.borrow_mut().pop_front() else { return };
    prompt.paste.busy.set(true);
    match job {
        Job::Text(text) => paste_input_text(prompt, text, None),
        Job::Clipboard => {
            let before = Before::of(prompt);
            read_clipboard(
                &prompt.app,
                bind!(prompt, |prompt, outcome| {
                    if before.draft_changed(&prompt) {
                        finish(&prompt);
                        return;
                    }
                    // Keep read errors visible, but a successful read may already belong to an old cursor,
                    // selection, or text. Do not encode or decode its payload until that check passes.
                    match raw_content(outcome) {
                        Err(message) => {
                            error(&prompt, &message);
                            finish(&prompt);
                        }
                        Ok(_) if before.input_changed(&prompt) => finish(&prompt),
                        Ok(Some(RawContent::Image { mime, data })) => {
                            let uri = attach::inline_data_uri(&mime, &data);
                            drop(data);
                            if let Err(message) = attachment(&prompt, uri, Some("clipboard"), None) {
                                error(&prompt, &message);
                            }
                            finish(&prompt);
                        }
                        Ok(Some(RawContent::Text(data))) => {
                            paste_input_text(&prompt, decode_clipboard_text(data), Some(before));
                        }
                        Ok(None) => finish(&prompt),
                    }
                }),
            );
        }
    }
}

fn decode_clipboard_text(data: Vec<u8>) -> String {
    // OpenTUI returns a right-sized clipboard buffer. Keep that storage for
    // ordinary UTF-8, but leave BOM stripping and spare capacity on the old path.
    if data.len() == data.capacity() && !data.starts_with("\u{feff}".as_bytes()) {
        String::from_utf8_lossy_owned(data)
    } else {
        decode_paste_bytes(&data)
    }
}

#[cfg(test)]
mod clipboard_decode_tests {
    use super::*;

    #[test]
    fn unchanged_large_editor_epoch_and_edited_fallback_preserve_exact_text() {
        let app = opentui::testing::TestApp::new(60, 10);
        let area = Textarea::new(app.app());
        app.root().add(&area);
        for text in [
            "a".repeat(65536),
            "Café русский 中文😀\n".repeat(8192),
            "a\r\n".repeat(32768),
        ] {
            area.set_text(&text);
            let snapshot = area.text();
            let epoch = text_epoch(&area, &snapshot);
            assert!(epoch.is_some());
            assert!(!text_changed(&area, &snapshot, epoch));
            area.set_cursor_offset(0);
            assert_eq!(text_epoch(&area, &snapshot), epoch);
            assert!(!text_changed(&area, &snapshot, epoch));
            area.insert("x");
            assert_ne!(area.buffer().info().unwrap().content_epoch, epoch.unwrap());
            assert!(text_changed(&area, &snapshot, epoch));
            assert!(area.buffer().undo().unwrap());
            assert_eq!(area.text(), snapshot);
            assert!(!text_changed(&area, &snapshot, epoch));
            assert!(area.buffer().redo().unwrap());
            assert!(text_changed(&area, &snapshot, epoch));
            area.set_text(&text);
            assert!(!text_changed(&area, &snapshot, epoch));
            area.set_text("z".repeat(snapshot.len()));
            assert_eq!(area.text().len(), snapshot.len());
            assert!(text_changed(&area, &snapshot, epoch));
            area.set_text("different");
            assert!(text_changed(&area, &snapshot, epoch));
            assert_eq!(text_changed(&area, &snapshot, None), area.text() != snapshot);
        }
        area.set_text("ordinary");
        assert_eq!(text_epoch(&area, "ordinary"), None);
    }

    #[test]
    fn a_right_sized_clipboard_vector_becomes_the_paste_string() {
        let text = "ordinary clipboard text with UTF-8: α, 🧭 and 文字".repeat(73);
        let data = text.as_bytes().to_vec();
        let original = data.as_ptr();
        let decoded = decode_clipboard_text(data);
        assert_eq!(decoded, text);
        assert_eq!(decoded.as_ptr(), original);
    }

    #[test]
    fn spare_capacity_bom_and_malformed_sequences_match_the_existing_decoder() {
        for raw in [
            b"".as_slice(),
            b"small clipboard",
            b"\xef\xbb\xbfleading BOM",
            b"\xef\xbb\xbf\xef\xbb\xbftwo BOMs",
            b"\xef\xbb\xbfa\xffb\xe6\x97\xef\xbb\xbf",
            b"\x1b[31mone\r\ntwo\x1b[0m\n",
        ] {
            let expected = decode_paste_bytes(raw);
            assert_eq!(decode_clipboard_text(raw.to_vec()), expected);
            let mut spare = Vec::with_capacity(raw.len() + 1024);
            spare.extend_from_slice(raw);
            let decoded = decode_clipboard_text(spare);
            assert_eq!(decoded, expected);
            assert_eq!(decoded.capacity(), expected.capacity());
        }
    }
}

fn finish(prompt: &Rc<Inner>) {
    prompt.paste.busy.set(false);
    next(prompt);
}

fn error(prompt: &Inner, message: &str) {
    if let Some(tui) = prompt.tui.upgrade() {
        tui.toasts.error(message.to_owned());
    }
}

/// Reads the clipboard, or a test sink's queued outcome while one is capturing.
fn read_clipboard(app: &App, done: impl FnOnce(ClipboardOutcome) + 'static) {
    if let Some(sink) = crate::features::links::testing::sink() {
        let outcome = sink.clipboard.borrow_mut().pop_front().unwrap_or(ClipboardOutcome::Empty);
        app.defer(move |_| done(outcome));
        return;
    }
    app.read_clipboard_as(&["image/png", "text/plain"], move |_, outcome| done(outcome));
}

fn paste_input_text(prompt: &Rc<Inner>, text: String, before: Option<Before>) {
    let normalized = terminal_text::plain(text);
    let pasted = normalized.trim();
    let windows = cfg!(windows);
    let video = prompt.tui.upgrade().is_some_and(|tui| tui.rich_media());
    if !attach::may_attach(pasted, windows, video) {
        insert(prompt, normalized);
        finish(prompt);
        return;
    }
    // Plain terminal paste inserts synchronously and never uses a snapshot of the existing draft.
    let before = before.unwrap_or_else(|| Before::of(prompt));
    let input = pasted.to_owned();
    prompt.app.spawn(
        async move {
            tokio::task::spawn_blocking(move || {
                let resolved = attach::resolve(&input, windows, video);
                let oversized =
                    resolved.is_none().then(|| video.then(|| attach::oversized_video(&input, windows))).flatten();
                (resolved, oversized.flatten())
            })
            .await
            .unwrap_or_default()
        },
        bind!(prompt, |prompt, _, (resolved, oversized)| {
            if before.draft_changed(&prompt) || before.input_changed(&prompt) {
                finish(&prompt);
                return;
            }
            if let (Some(file), Some(tui)) = (oversized, prompt.tui.upgrade()) {
                let name = std::path::Path::new(&file).file_name().map(|name| name.to_string_lossy().into_owned());
                let message = format!(
                    "{} is over the attachment size limit, so its path was pasted as text",
                    name.unwrap_or(file)
                );
                tui.toasts.show(ToastOptions::new(Variant::Warning, message));
            }
            match resolved {
                Some(resolved) => {
                    for file in resolved {
                        let result = match file {
                            Resolved::Text { content, filename } => {
                                let name = if filename.is_empty() { "image" } else { &filename };
                                paste_text(&prompt, content, &format!("[SVG: {name}]"));
                                Ok(())
                            }
                            Resolved::File { uri, filename, path } => {
                                attachment(&prompt, uri, Some(&filename), Some(&path))
                            }
                        };
                        if let Err(message) = result {
                            error(&prompt, &message);
                        }
                    }
                }
                None => insert(&prompt, normalized),
            }
            finish(&prompt);
        }),
    );
}

fn insert(prompt: &Inner, mut normalized: String) {
    let compact = prompt
        .tui
        .upgrade()
        .is_none_or(|tui| {
            tui.config().info.prompt.as_ref().and_then(|prompt| prompt.paste) != Some(PromptPaste::Full)
        });
    if !compact {
        prompt.textarea.insert(normalized);
        return;
    }
    let pasted = normalized.trim();
    let lines = pasted.matches('\n').count() + 1;
    // Count only enough UTF-16 units to decide the paste threshold.
    if lines >= 3 || pasted.encode_utf16().take(151).count() > 150 {
        // The same text pasted right after its mark expands it.
        let cursor = prompt.textarea.cursor_offset();
        let repeat = prompt.textarea.extmarks().into_iter().find(|mark| {
            (mark.end == cursor || mark.end + 1 == cursor)
                && prompt.parts.get(mark.id).is_some_and(|(kind, index)| {
                    kind == Kind::Pasted && prompt.prompt.borrow()["pasted"][index]["text"].as_str() == Some(pasted)
                })
        });
        if let Some(mark) = repeat
            && expand(prompt, mark.id)
        {
            return;
        }
        let len = pasted.len();
        let start = normalized.len() - normalized.trim_start().len();
        normalized.truncate(start + len);
        drop(normalized.drain(..start));
        paste_text(prompt, normalized, &format!("[Pasted ~{lines} lines]"));
        return;
    }
    prompt.textarea.insert(normalized);
}

fn paste_text(prompt: &Inner, text: String, label: &str) {
    let textarea = &prompt.textarea;
    clear_selection(textarea);
    let start = textarea.cursor_offset();
    textarea.insert(format!("{label} "));
    let end = prompt_input::after(textarea, start, label);
    let mark = textarea.add_extmark(start..end, parts::styled(prompt, "extmark.paste"));
    let mut info = prompt.prompt.borrow_mut();
    if !info["pasted"].is_array() {
        info["pasted"] = json!([]);
    }
    let Some(pasted) = info["pasted"].as_array_mut() else { return };
    let mut part = json!({ "text": null, "source": { "start": start, "end": end, "text": label } });
    // Pass through the owned paste, without retaining spare capacity from trimming or line normalization.
    part["text"] = Value::String(text.into_boxed_str().into());
    pasted.push(part);
    prompt.parts.track(mark, Kind::Pasted, pasted.len() - 1);
}

fn attachment(prompt: &Inner, uri: String, filename: Option<&str>, path: Option<&str>) -> Result<(), String> {
    let label = {
        let draft = prompt.prompt.borrow();
        let files = draft["files"].as_array().map(Vec::as_slice).unwrap_or_default();
        attach::label(files, &uri, filename)?
    };
    let textarea = &prompt.textarea;
    clear_selection(textarea);
    let start = textarea.cursor_offset();
    textarea.insert(format!("{label} "));
    let end = prompt_input::after(textarea, start, &label);
    let mark = textarea.add_extmark(start..end, parts::styled(prompt, "extmark.paste"));
    let mut part = Map::new();
    part.insert("uri".into(), Value::String(uri));
    if let Some(name) = filename {
        part.insert("name".into(), name.into());
    }
    if let Some(path) = path {
        part.insert("path".into(), path.into());
    }
    part.insert("mention".into(), json!({ "start": start, "end": end, "text": label }));
    {
        let mut info = prompt.prompt.borrow_mut();
        if !info["files"].is_array() {
            info["files"] = json!([]);
        }
        if let Some(files) = info["files"].as_array_mut() {
            files.push(Value::Object(part));
            prompt.parts.track(mark, Kind::File, files.len() - 1);
        }
    }
    prompt.parts_changed();
    Ok(())
}

/// Deletes the selection an insert would replace, so that the cursor is where the label lands. TS takes the cursor
/// first and marks the wrong text when a selection ends after the cursor.
fn clear_selection(textarea: &Textarea) {
    if textarea.view().selection().ok().flatten().is_some() {
        textarea.perform(EditorAction::Backspace);
    }
}

fn expand(prompt: &Inner, mark: opentui::widget::ExtmarkId) -> bool {
    let textarea = &prompt.textarea;
    let Some(extmark) = textarea.extmark(mark) else { return false };
    let Some((Kind::Pasted, index)) = prompt.parts.get(mark) else { return false };
    let Some(text) = prompt.prompt.borrow()["pasted"][index]["text"].as_str().map(str::to_owned) else { return false };
    // The edit removes the mark, so undo brings it back with the label.
    parts::replace(textarea, extmark.start, extmark.end, &text);
    true
}

pub fn expanded_text(prompt: &Inner) -> String {
    expand_input(prompt, prompt.textarea.text(), None)
}

/// Resolve the same tracked pastes for the submitted buffer and for an exact selection within it.
/// Offsets are cells in the editor; the replacement spans are byte ranges in `text`.
pub(super) fn expand_input(prompt: &Inner, text: String, selection: Option<(u32, u32)>) -> String {
    let textarea = &prompt.textarea;
    let info = prompt.prompt.borrow();
    let base = selection.map_or(0, |(start, _)| prompt_input::index_at(textarea, start));
    let index = |offset| prompt_input::index_at(textarea, offset) - base;
    let ranges = textarea
        .extmarks()
        .into_iter()
        .filter(|mark| selection.is_none_or(|(start, end)| mark.start >= start && mark.end <= end))
        .filter_map(|mark| match prompt.parts.get(mark.id)? {
            (Kind::Pasted, at) => Some((index(mark.start), index(mark.end), info["pasted"][at]["text"].as_str()?)),
            _ => None,
        })
        .collect();
    expand_tracked(text, ranges)
}

/// The text a copy of the mouse selection puts on the clipboard: with the prompt focused, its paste labels
/// become their text (the prompt textarea's `getClipboardText`). A selection inside the prompt expands the pastes
/// it holds by offset, so a repeated label maps to its own paste.
pub fn clipboard_text<'a>(tui: &crate::app::Tui, text: &'a str) -> Cow<'a, str> {
    let Some(prompt) = tui.prompt.current.borrow().upgrade() else { return Cow::Borrowed(text) };
    if !prompt.focused() {
        return Cow::Borrowed(text);
    }
    let info = prompt.prompt.borrow();
    let Some(pasted) = info["pasted"].as_array().filter(|pasted| !pasted.is_empty()) else {
        return Cow::Borrowed(text);
    };
    let textarea = &prompt.textarea;
    let range = textarea.view().selection().ok().flatten();
    if let Some(range) = range.filter(|_| text == textarea.selected_text()) {
        return Cow::Owned(expand_input(&prompt, text.to_owned(), Some(range)));
    }
    expand_placeholders(text, pasted)
}

/// `expandPastedTextPlaceholders`: each paste's label, found in order of where the paste sits, becomes its
/// text.
fn expand_placeholders<'a>(text: &'a str, pasted: &[Value]) -> Cow<'a, str> {
    if let [part] = pasted {
        let (Some(label), Some(content)) = (part["source"]["text"].as_str(), part["text"].as_str()) else {
            return Cow::Borrowed(text);
        };
        let Some(index) = text.find(label) else {
            return Cow::Borrowed(text);
        };
        let mut result = String::with_capacity(text.len() - label.len() + content.len());
        result.push_str(&text[..index]);
        result.push_str(content);
        result.push_str(&text[index + label.len()..]);
        return Cow::Owned(result);
    }
    let mut parts: Vec<&Value> = pasted.iter().collect();
    parts.sort_by(|a, b| {
        let start = |part: &Value| part["source"]["start"].as_f64().unwrap_or(0.0);
        start(a).total_cmp(&start(b))
    });
    let mut cursor = 0;
    let mut result = None;
    for part in parts {
        let (Some(label), Some(content)) = (part["source"]["text"].as_str(), part["text"].as_str()) else { continue };
        let Some(index) = text[cursor..].find(label).map(|index| index + cursor) else { continue };
        let output = result.get_or_insert_with(String::new);
        output.push_str(&text[cursor..index]);
        output.push_str(content);
        cursor = index + label.len();
    }
    let Some(mut result) = result else { return Cow::Borrowed(text) };
    result.push_str(&text[cursor..]);
    Cow::Owned(result)
}

type PasteRange<'a> = (u32, u32, &'a str);

/// Index paste ends without changing the edit order. Measure each prefix only as far as mentions need it.
struct PasteShifts<'a> {
    by_end: Vec<PasteRange<'a>>,
    prefix: Vec<i64>,
}

impl<'a> PasteShifts<'a> {
    fn new(ranges: &[PasteRange<'a>]) -> Self {
        let mut by_end = ranges.to_vec();
        by_end.sort_unstable_by_key(|range| range.1);
        Self { by_end, prefix: vec![0] }
    }

    fn before(&mut self, mention: f64, width: impl Fn(&str) -> u32) -> i64 {
        let count = self.by_end.partition_point(|(_, end, _)| f64::from(*end) <= mention);
        while self.prefix.len() <= count {
            let (start, end, text) = self.by_end[self.prefix.len() - 1];
            let shift = i64::from(width(text)) - i64::from(end - start);
            self.prefix.push(self.prefix[self.prefix.len() - 1] + shift);
        }
        self.prefix[count]
    }
}

/// Build the external editor's text and mention snapshot (`expandPromptInputPastedText`).
/// Each paste is expanded and later mentions move by the length it gained.
/// `index` maps cursor offsets in the displayed prompt; [`measure`] counts paste text outside that buffer.
pub(super) fn expand_prompt(app: &App, prompt: &Value, text: String, index: impl Fn(u32) -> usize) -> Value {
    // Realignment after the editor only reads these lists and the expanded
    // text. The live draft owns the collapsed paste bodies, including when
    // the editor is cancelled, so don't clone them into its snapshot.
    let mut next = Value::Object(Map::new());
    for key in ["files", "agents", "skills"] {
        if let Some(Value::Array(list)) = prompt.get(key) {
            next[key] = Value::Array(list.clone());
        }
    }
    let ranges: Vec<(u32, u32, &str)> = prompt
        .get("pasted")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|part| {
            let offset = |key: &str| part["source"][key].as_f64().map(|value| value as u32);
            Some((offset("start")?, offset("end")?, part["text"].as_str()?))
        })
        .collect();
    let mut shifts = None;
    for key in ["files", "agents", "skills"] {
        let Some(list) = next[key].as_array_mut() else { continue };
        for part in list {
            let Some(start) = part["mention"]["start"].as_f64() else { continue };
            let shift =
                shifts.get_or_insert_with(|| PasteShifts::new(&ranges)).before(start, |text| measure(app, text));
            for edge in ["start", "end"] {
                if let Some(value) = part["mention"][edge].as_f64() {
                    part["mention"][edge] = json!(value as i64 + shift);
                }
            }
        }
    }
    let ranges = ranges.into_iter().map(|(start, end, text)| (index(start), index(end), text)).collect();
    next["text"] = Value::String(expand_tracked(text, ranges));
    next
}

fn reuse_tail_paste(text: &mut String, ranges: &[(usize, usize, &str)]) -> bool {
    let &[(start, end, part)] = ranges else { return false };
    // Only a large owned prefix with a short tail is worth keeping in place.
    if text.len() < 128 * 1024 || text.get(start..end).is_none() || text.len() - end > 16 {
        return false;
    }
    let size = text.len() - (end - start) + part.len();
    if size < text.capacity() {
        return false;
    }
    let mut suffix = [0; 16];
    let tail = &text.as_bytes()[end..];
    suffix[..tail.len()].copy_from_slice(tail);
    let suffix = std::str::from_utf8(&suffix[..tail.len()]).expect("copied UTF-8 tail");
    // The replacement is a bulk append, not a byte-by-byte String splice.
    text.truncate(start);
    text.reserve_exact(size - start);
    text.push_str(part);
    text.push_str(suffix);
    true
}

/// Build the final prompt once, without scanning text inserted by another paste.
fn expand_tracked(mut text: String, mut ranges: Vec<(usize, usize, &str)>) -> String {
    if ranges.is_empty() {
        return text;
    }
    if reuse_tail_paste(&mut text, &ranges) {
        return text.into_boxed_str().into_string();
    }
    ranges.sort_by_key(|range| std::cmp::Reverse(range.0));
    let (mut right, mut size) = (text.len(), text.len());
    for &(start, end, part) in &ranges {
        if end > right || start > end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            // Overlapping marks in a restored draft address the result of the preceding edit.
            return ranges.into_iter().fold(text, |mut draft, (start, end, part)| {
                // A restored mark may have gone stale after a preceding replacement.
                if draft.get(start..end).is_some() {
                    draft.replace_range(start..end, part);
                }
                draft
            });
        }
        size = size - (end - start) + part.len();
        right = start;
    }
    let mut out = String::with_capacity(size);
    let mut cursor = 0;
    for (start, end, part) in ranges.into_iter().rev() {
        out.push_str(&text[cursor..start]);
        out.push_str(part);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_pastes_are_literal_at_their_own_offsets() {
        let text = "Я [x][x]!";
        assert_eq!(expand_tracked(text.into(), vec![(6, 9, "🙂"), (3, 6, "[x]")]), "Я [x]🙂!");
        assert_eq!(expand_tracked(text.into(), vec![(3, 6, ""), (6, 9, "")]), "Я !");
        assert_eq!(expand_tracked("ab".into(), vec![(1, 1, "1"), (1, 1, "2")]), "a21b");
        assert_eq!(expand_tracked("abcde".into(), vec![(0, 4, "β"), (2, 3, "Xyz")]), "βzde");
    }

    #[test]
    fn copied_labels_become_their_text_in_paste_order() {
        let pasted = [
            json!({ "text": "B", "source": { "start": 20, "text": "[Pasted ~3 lines]" } }),
            json!({ "text": "A", "source": { "start": 0, "text": "[Pasted ~3 lines]" } }),
            json!({ "text": "gone", "source": { "start": 40, "text": "[Pasted ~9 lines]" } }),
        ];
        assert_eq!(expand_placeholders("[Pasted ~3 lines] and [Pasted ~3 lines]!", &pasted), "A and B!");
        assert!(matches!(expand_placeholders("plain", &pasted), Cow::Borrowed("plain")));
    }

    #[test]
    fn one_copied_paste_expands_only_the_first_label() {
        let pasted = [json!({ "text": "α [paste]", "source": { "text": "[paste]" } })];
        assert_eq!(expand_placeholders("до [paste] → [paste]", &pasted), "до α [paste] → [paste]");
        assert!(matches!(expand_placeholders("plain", &pasted), Cow::Borrowed("plain")));
        let empty = [json!({ "text": "🌿", "source": { "text": "" } })];
        assert_eq!(expand_placeholders("β", &empty), "🌿β");
        let malformed = [json!({ "text": false, "source": { "text": "[paste]" } })];
        assert!(matches!(expand_placeholders("[paste]", &malformed), Cow::Borrowed("[paste]")));
    }

    #[test]
    fn mention_shifts_measure_only_relevant_pastes_once() {
        let mut shifts = PasteShifts::new(&[(1, 5, "αβ"), (8, 11, "😊β"), (20, 25, "not needed")]);
        let calls = Cell::new(0);
        let measure = |text: &str| {
            calls.set(calls.get() + 1);
            text.encode_utf16().count() as u32
        };
        assert_eq!(shifts.before(4.0, measure), 0);
        assert_eq!(shifts.before(5.0, measure), -2);
        assert_eq!(shifts.before(10.0, measure), -2);
        assert_eq!(shifts.before(11.0, measure), -2);
        assert_eq!(shifts.before(15.0, measure), -2);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn the_editor_sees_pastes_expanded_and_mentions_moved() {
        let prompt = json!({
            "text": "[Pasted ~3 lines] see @a.ts",
            "pasted": [{ "text": "x\ny\nz", "source": { "start": 0, "end": 17, "text": "[Pasted ~3 lines]" } }],
            "files": [{ "uri": "file:///a.ts", "mention": { "start": 22, "end": 27, "text": "@a.ts" } }],
            "agents": [],
        });
        let original = prompt.clone();
        let expanded = expand_prompt(
            &opentui::testing::TestApp::new(10, 2),
            &prompt,
            prompt["text"].as_str().unwrap().to_owned(),
            |offset| offset as usize,
        );
        assert_eq!(prompt, original);
        assert!(expanded.get("pasted").is_none());
        assert_eq!(expanded["text"], "x\ny\nz see @a.ts");
        assert_eq!(expanded["files"][0]["mention"]["start"], 10);
        assert_eq!(expanded["files"][0]["mention"]["end"], 15);
    }
}
