//! Atomic prompt extmarks for file, agent, and skill mentions.

use opencode_api::generated::{PromptAgentAttachment, PromptInputSkillAttachment};
use opentui::widget::{Extmark, ExtmarkId, ExtmarkOptions};

use opencode_ui::prompt_input;

use crate::prelude::*;
use crate::prompt::editor::Inner;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Agent,
    Skill,
    Pasted,
}

impl Kind {
    const ALL: [Kind; 4] = [Kind::File, Kind::Agent, Kind::Skill, Kind::Pasted];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Kind::File => "files",
            Kind::Agent => "agents",
            Kind::Skill => "skills",
            Kind::Pasted => "pasted",
        }
    }

    fn scope(self) -> &'static str {
        match self {
            Kind::File => "extmark.file",
            Kind::Agent => "extmark.agent",
            Kind::Skill => "extmark.skill",
            Kind::Pasted => "extmark.paste",
        }
    }

    fn range(self) -> &'static str {
        match self {
            Kind::Pasted => "source",
            _ => "mention",
        }
    }
}

type Binding = (ExtmarkId, Kind, usize);

#[derive(Default)]
pub struct Parts {
    marks: RefCell<Vec<Binding>>,
    /// The parts of removed chips by mark ID, so undo and redo can restore them (TS keeps a chip's part as its
    /// extmark data, `ChipData`).
    dropped: RefCell<Vec<Dropped>>,
}

struct Dropped {
    id: ExtmarkId,
    kind: Kind,
    /// The chip's text, which the restored mark must cover.
    label: String,
    part: Value,
}

impl Parts {
    pub fn clear(&self) {
        self.marks.borrow_mut().clear();
        self.dropped.borrow_mut().clear();
    }

    pub fn track(&self, mark: ExtmarkId, kind: Kind, index: usize) {
        self.marks.borrow_mut().push((mark, kind, index));
    }

    pub fn get(&self, mark: ExtmarkId) -> Option<(Kind, usize)> {
        self.marks.borrow().iter().find(|(id, _, _)| *id == mark).map(|&(_, kind, index)| (kind, index))
    }
}

/// Replaces the text from offset `start` to the cursor with `@text`, plus a space unless one follows,
/// marks `@text`, and records `part` under its mention (`insertPart`). A file already attached by
/// URI keeps its entry; a skill already attached is not inserted again.
pub fn insert(prompt: &Inner, start: u32, text: &str, kind: Kind, part: Value) {
    if kind == Kind::Skill && has(prompt, Kind::Skill, "id", &part["id"]) {
        return;
    }
    let textarea = &prompt.textarea;
    let cursor = textarea.cursor_offset();
    let next = textarea.buffer().range(cursor, cursor + 1).unwrap_or_default();
    let mention = format!("@{text}");
    let inserted = if next == " " { mention.clone() } else { format!("{mention} ") };
    replace(textarea, start, cursor, &inserted);
    let end = prompt_input::after(textarea, start, &mention);
    let id = textarea.add_extmark(start..end, options(prompt, kind));
    let mut parts = prompt.prompt.borrow_mut();
    let list = parts.as_object_mut().map(|prompt| prompt.entry(kind.key()).or_insert_with(|| json!([])));
    let Some(Value::Array(list)) = list else { return };
    let range = json!({ "start": start, "end": end, "text": mention });
    if kind == Kind::File
        && let Some(existing) = list.iter_mut().find(|file| file["uri"] == part["uri"])
    {
        if existing.get("mention").is_some_and(Value::is_object) {
            existing["mention"] = range;
        }
        return;
    }
    let mut part = part;
    part["mention"] = range;
    list.push(part);
    prompt.parts.marks.borrow_mut().push((id, kind, list.len() - 1));
}

/// Insert the selected skill at the cursor unless the prompt already includes it.
pub fn insert_skill(prompt: &Inner, id: &str) {
    if has(prompt, Kind::Skill, "id", &json!(id)) {
        return;
    }
    let mention = format!("@{id}");
    let start = prompt.textarea.cursor_offset();
    prompt.textarea.insert(format!("{mention} "));
    let end = prompt_input::after(&prompt.textarea, start, &mention);
    let mark = prompt.textarea.add_extmark(start..end, options(prompt, Kind::Skill));
    let mut info = prompt.prompt.borrow_mut();
    if !info["skills"].is_array() {
        info["skills"] = json!([]);
    }
    let Some(skills) = info["skills"].as_array_mut() else { return };
    skills.push(json!({ "id": id, "mention": { "start": start, "end": end, "text": mention } }));
    prompt.parts.marks.borrow_mut().push((mark, Kind::Skill, skills.len() - 1));
}

/// Restore mention extmarks for the displayed prompt.
pub fn restore(prompt: &Inner) {
    prompt.textarea.clear_extmarks();
    prompt.parts.clear();
    // Collect positions only: pasted bodies and attachment data stay in the draft. Release
    // the borrow before entering the widget, which can call back into the editor.
    let info = prompt.prompt.borrow();
    let mut marks = Vec::new();
    for kind in Kind::ALL {
        let Some(list) = info.get(kind.key()).and_then(Value::as_array) else { continue };
        for (index, part) in list.iter().enumerate() {
            let mention = &part[kind.range()];
            if mention["text"].as_str().is_none_or(str::is_empty) {
                continue;
            }
            let offset = |key: &str| mention[key].as_f64().unwrap_or_default() as u32;
            marks.push((kind, index, offset("start")..offset("end")));
        }
    }
    drop(info);
    for (kind, index, range) in marks {
        let id = prompt.textarea.add_extmark(range, options(prompt, kind));
        prompt.parts.marks.borrow_mut().push((id, kind, index));
    }
}

/// Reapply mention styles without changing text, selection, or edit history.
pub fn restyle(prompt: &Inner, old: &Theme, new: &Theme) {
    const SCOPES: [&str; 4] = ["extmark.file", "extmark.agent", "extmark.skill", "extmark.paste"];
    let (old, new) = (opencode_ui::code::syntax_theme(old), opencode_ui::code::syntax_theme(new));
    let mut marks = prompt.textarea.extmarks();
    marks.sort_by_key(|mark| mark.id);
    let mut tracked = prompt.parts.marks.borrow_mut();
    for mark in marks {
        let Some(scope) =
            SCOPES.iter().find(|scope| mark.options.style.is_some() && old.get(scope) == mark.options.style)
        else {
            continue;
        };
        let mut options = mark.options;
        options.style = new.get(scope);
        prompt.textarea.remove_extmark(mark.id);
        let id = prompt.textarea.add_extmark(mark.range(), options);
        if let Some(entry) = tracked.iter_mut().find(|(tracked, _, _)| *tracked == mark.id) {
            entry.0 = id;
        }
    }
}

/// Copies the marks' ranges into their parts and drops parts whose marks an edit removed
/// (`syncExtmarksWithPromptParts`). Files without a mention stay.
pub fn sync(prompt: &Inner) {
    let mut marks = prompt.textarea.extmarks();
    // In an ordinary edit with only mentionless attachments, there are no ranges to move.
    // Keep the full sync for unnormalized parts and for removed or restored marks.
    if marks.is_empty()
        && prompt.parts.marks.borrow().is_empty()
        && unmarked_parts_already_normalized(&prompt.prompt.borrow())
    {
        return;
    }
    marks.sort_unstable_by_key(|mark| mark.id);
    let mut info = prompt.prompt.borrow_mut();
    let mut dropped = prompt.parts.dropped.borrow_mut();
    let mut mapped = {
        let tracked = prompt.parts.marks.borrow();
        if marks.len() == tracked.len()
            && !dropped.iter().any(|chip| marks.binary_search_by_key(&chip.id, |mark| mark.id).is_ok())
            && sync_ranges(&mut info, &marks, &tracked)
        {
            return;
        }
        tracked.clone()
    };
    let gone = mapped.iter().filter(|(id, _, _)| !marks.iter().any(|mark| mark.id == *id));
    if marks.is_empty() {
        dropped.extend(gone.filter_map(|&binding| removed_unmarked_part(&mut info, &mapped, binding)));
    } else {
        dropped.extend(gone.filter_map(|&binding| removed_part(&mut info, &mapped, binding)));
    }
    // Undo and redo bring back a removed chip's mark with its id; it is the chip again while its text is there
    // (`rebindChip`). A file attached again since keeps its own part: the restored chip moves no mention.
    for mark in &marks {
        let Some(at) = dropped.iter().position(|chip| chip.id == mark.id) else { continue };
        if prompt.textarea.buffer().range(mark.start, mark.end).unwrap_or_default() != dropped[at].label {
            continue;
        }
        let chip = dropped.remove(at);
        let attached = |list: &Value| {
            list.as_array().is_some_and(|files| files.iter().any(|file| file["uri"] == chip.part["uri"]))
        };
        if chip.kind == Kind::File && attached(&info[Kind::File.key()]) {
            continue;
        }
        if !info[chip.kind.key()].is_array() {
            info[chip.kind.key()] = json!([]);
        }
        let Some(list) = info[chip.kind.key()].as_array_mut() else { continue };
        list.push(chip.part);
        mapped.push((mark.id, chip.kind, list.len() - 1));
    }
    drop(dropped);
    // The parts move into their new places; only the marks' ranges change.
    let mut taken = Kind::ALL.map(|kind| match info.get_mut(kind.key()) {
        Some(Value::Array(list)) => std::mem::take(list).into_iter().map(Some).collect(),
        _ => Vec::new(),
    });
    let mut lists: [Vec<(Option<ExtmarkId>, Value)>; 4] = Default::default();
    for mark in &marks {
        let Some(&(_, kind, index)) = mapped.iter().find(|(id, _, _)| *id == mark.id) else { continue };
        let Some(slot) = taken[kind as usize].get_mut(index) else { continue };
        if !slot.as_ref().is_some_and(|part| part.get(kind.range()).is_some_and(Value::is_object)) {
            continue;
        }
        let Some(mut part) = slot.take() else { continue };
        part[kind.range()]["start"] = json!(mark.start);
        part[kind.range()]["end"] = json!(mark.end);
        lists[kind as usize].push((Some(mark.id), part));
    }
    // `preserveMentionlessPromptAttachments`: mentionless files keep their places, and mentioned
    // ones are filled in order from the marks.
    let [files, agents, skills, pasted] = lists;
    let [current, ..] = taken;
    let files = if info.get("files").is_some_and(Value::is_array) {
        let mut tracked = files.into_iter();
        current
            .into_iter()
            .filter_map(|file| match file {
                Some(file) if mentionless_file(&file) => Some((None, file)),
                _ => tracked.next(),
            })
            .collect()
    } else {
        files
    };
    let mut next = Vec::new();
    for (kind, list) in Kind::ALL.into_iter().zip([files, agents, skills, pasted]) {
        let had = info.get(kind.key()).is_some();
        for (index, (id, _)) in list.iter().enumerate() {
            if let Some(id) = id {
                next.push((*id, kind, index));
            }
        }
        if had || !list.is_empty() {
            info[kind.key()] = Value::Array(list.into_iter().map(|(_, part)| part).collect());
        }
    }
    *prompt.parts.marks.borrow_mut() = next;
}

/// A removed paste with a unique slot belongs to undo, not to the rebuilt live list.
fn removed_part(info: &mut Value, mapped: &[Binding], binding @ (id, kind, index): Binding) -> Option<Dropped> {
    let part = info[kind.key()].get(index)?;
    if kind == Kind::Pasted && part["text"].as_str().is_some_and(|text| text.len() >= 64 * 1024) {
        return removed_wide_paste(info, mapped, binding);
    }
    let part = part.clone();
    Some(Dropped { id, kind, label: part[kind.range()]["text"].as_str()?.to_owned(), part })
}

#[cold]
fn removed_wide_paste(info: &mut Value, mapped: &[Binding], (id, kind, index): Binding) -> Option<Dropped> {
    let part = info.get_mut(kind.key())?.get_mut(index)?;
    if mapped.iter().filter(|(_, bound, slot)| (*bound, *slot) == (kind, index)).take(2).count() == 1 {
        let label = part[kind.range()]["text"].as_str()?.to_owned();
        // Keep the slot's index until normalization. Rebinding checks attachment URIs
        // only in the file list; no live mark can read this unique, removed paste.
        return Some(Dropped { id, kind, label, part: part.take() });
    }
    let part = part.clone();
    Some(Dropped { id, kind, label: part[kind.range()]["text"].as_str()?.to_owned(), part })
}

/// No live extmark can rebind or inspect an attachment in this pass.
fn removed_unmarked_part(info: &mut Value, mapped: &[Binding], binding @ (id, kind, index): Binding) -> Option<Dropped> {
    if kind != Kind::File {
        return removed_part(info, mapped, binding);
    }
    let part = info[kind.key()].get(index)?;
    if part["uri"].as_str().is_some_and(|uri| uri.len() >= 64 * 1024) {
        return removed_wide_file(info, mapped, binding);
    }
    let part = part.clone();
    Some(Dropped { id, kind, label: part[kind.range()]["text"].as_str()?.to_owned(), part })
}

/// Keep the nonempty mention until compaction, and donate only the large URI.
#[cold]
fn removed_wide_file(info: &mut Value, mapped: &[Binding], (id, kind, index): Binding) -> Option<Dropped> {
    let part = info.get_mut(kind.key())?.get_mut(index)?;
    if mapped.iter().filter(|(_, bound, slot)| (*bound, *slot) == (kind, index)).take(2).count() == 1
        && let Some(label) = part[kind.range()]["text"].as_str().filter(|label| !label.is_empty())
    {
        let label = label.to_owned();
        let uri = part["uri"].take();
        let mut undo = part.clone();
        undo["uri"] = uri;
        return Some(Dropped { id, kind, label, part: undo });
    }
    let part = part.clone();
    Some(Dropped { id, kind, label: part[kind.range()]["text"].as_str()?.to_owned(), part })
}

/// Plain editing shifts live ranges but leaves the list and its chip order alone.
fn sync_ranges(info: &mut Value, marks: &[Extmark], tracked: &[Binding]) -> bool {
    // The full sync normalizes each list to mark-ID order, preserving holes occupied by
    // mentionless files. Verify that order and shape before mutating any part.
    let mut rest = tracked;
    let mut bindings = [&[][..]; Kind::ALL.len()];
    for kind in Kind::ALL {
        let list = match info.get(kind.key()) {
            None => continue,
            Some(Value::Array(list)) => list,
            Some(_) => return false,
        };
        let start = rest;
        let mut previous = None;
        for (index, part) in list.iter().enumerate() {
            let unmarked = kind == Kind::File && mentionless_file(part);
            match rest.split_first() {
                Some((&(id, bound, slot), remaining)) if (bound, slot) == (kind, index) => {
                    if unmarked || previous.is_some_and(|last| last >= id) || !part[kind.range()].is_object() {
                        return false;
                    }
                    previous = Some(id);
                    rest = remaining;
                }
                _ if unmarked => {}
                _ => return false,
            }
        }
        bindings[kind as usize] = &start[..start.len() - rest.len()];
    }
    if !rest.is_empty() {
        return false;
    }
    // Each group is in ID order, so at most four front entries need checking per mark.
    let mut checked = bindings;
    for mark in marks {
        if take_binding(&mut checked, mark.id).is_none() {
            return false;
        }
    }
    for mark in marks {
        let (kind, index) = take_binding(&mut bindings, mark.id).expect("checked mark binding");
        let part = info.get_mut(kind.key()).and_then(|list| list.get_mut(index)).expect("checked prompt part");
        set_range(part, kind, mark);
    }
    true
}

fn take_binding(bindings: &mut [&[Binding]; Kind::ALL.len()], id: ExtmarkId) -> Option<(Kind, usize)> {
    bindings.iter_mut().find_map(|front| match front.split_first() {
        Some((&(bound, kind, index), rest)) if bound == id => {
            *front = rest;
            Some((kind, index))
        }
        _ => None,
    })
}

fn set_range(part: &mut Value, kind: Kind, mark: &Extmark) {
    let range = part.get_mut(kind.range()).and_then(Value::as_object_mut).expect("checked prompt range");
    for (key, at) in [("start", mark.start), ("end", mark.end)] {
        match range.get_mut(key) {
            Some(current) => *current = at.into(),
            None => {
                range.insert(key.to_owned(), at.into());
            }
        }
    }
}

fn unmarked_parts_already_normalized(info: &Value) -> bool {
    Kind::ALL.into_iter().all(|kind| match info.get(kind.key()) {
        None => true,
        Some(Value::Array(files)) if kind == Kind::File => files.iter().all(mentionless_file),
        Some(Value::Array(parts)) => parts.is_empty(),
        Some(_) => false,
    })
}

fn mentionless_file(file: &Value) -> bool {
    file["mention"]["text"].as_str().is_none_or(str::is_empty)
}

pub fn has(prompt: &Inner, kind: Kind, field: &str, value: &Value) -> bool {
    prompt.prompt.borrow()[kind.key()].as_array().is_some_and(|list| list.iter().any(|part| &part[field] == value))
}

pub fn agents(entry: &Value) -> Option<Vec<PromptAgentAttachment>> {
    serde_json::from_value(entry.get(Kind::Agent.key())?.clone()).ok()
}

pub fn skills(entry: &Value) -> Option<Vec<PromptInputSkillAttachment>> {
    serde_json::from_value::<Vec<_>>(entry.get(Kind::Skill.key())?.clone()).ok().filter(|skills| !skills.is_empty())
}

pub use opencode_ui::prompt_input::replace;

/// An atomic mark in the kind's `extmark.*` style.
fn options(prompt: &Inner, kind: Kind) -> ExtmarkOptions {
    styled(prompt, kind.scope())
}

/// An atomic mark in the style of `scope`: pasted attachments are files in the `extmark.paste` style.
pub(crate) fn styled(prompt: &Inner, scope: &str) -> ExtmarkOptions {
    let options = ExtmarkOptions::default().atomic();
    let Some(tui) = prompt.tui.upgrade() else { return options };
    match opencode_ui::code::syntax_theme(&tui.page()).get(scope) {
        Some(style) => options.style(style),
        None => options,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_wide_file_donates_uri_only_without_live_marks_and_with_one_binding() {
        let app = opentui::testing::TestApp::new(30, 6);
        let textarea = Textarea::new(app.app());
        app.root().add(&textarea);
        textarea.set_text("one two");
        let first = textarea.add_extmark(0..3, ExtmarkOptions::default());
        let second = textarea.add_extmark(4..7, ExtmarkOptions::default());
        let binding = (first, Kind::File, 0);
        let make = || json!({"files": [
            {"uri": format!("data:image/png;base64,{}", "a".repeat(64 * 1024)),
             "name":"image.png", "mention":{"text":"one","start":0,"end":3}},
            {"uri":"file:///kept"}
        ]});
        let mut info = make();
        let original = info["files"][0]["uri"].as_str().unwrap().as_ptr();
        let chip = removed_unmarked_part(&mut info, &[binding], binding).unwrap();
        assert_eq!(chip.part, make()["files"][0]);
        assert_eq!(chip.part["uri"].as_str().unwrap().as_ptr(), original);
        assert!(info["files"][0]["uri"].is_null());
        assert!(!mentionless_file(&info["files"][0]));
        assert!(mentionless_file(&info["files"][1]));

        for (no_live_marks, bindings) in [
            (true, vec![binding, (second, Kind::File, 0)]),
            (false, vec![binding]),
        ] {
            let mut info = make();
            let before = info.clone();
            let chip = if no_live_marks {
                removed_unmarked_part(&mut info, &bindings, binding)
            } else {
                removed_part(&mut info, &bindings, binding)
            }.unwrap();
            assert_eq!(chip.part, before["files"][0]);
            assert_eq!(info, before);
        }
        let mut info = make();
        info["files"][0]["mention"]["text"] = Value::Null;
        let before = info.clone();
        assert!(removed_unmarked_part(&mut info, &[binding], binding).is_none());
        assert_eq!(info, before);
        info["files"][0]["mention"]["text"] = json!("");
        let before = info.clone();
        let chip = removed_unmarked_part(&mut info, &[binding], binding).unwrap();
        assert_eq!(chip.part, before["files"][0]);
        assert_eq!(info, before);
    }

    #[test]
    fn removed_wide_paste_donates_only_a_unique_slot_to_undo() {
        let app = opentui::testing::TestApp::new(30, 6);
        let textarea = Textarea::new(app.app());
        app.root().add(&textarea);
        textarea.set_text("one two");
        let first = textarea.add_extmark(0..3, ExtmarkOptions::default());
        let second = textarea.add_extmark(4..7, ExtmarkOptions::default());
        let make = || json!({"pasted":[
            {"text":"α".repeat(128 * 1024),"source":{"start":0,"end":3,"text":"one"}},
            {"text":"ordinary","source":{"start":4,"end":7,"text":"two"}}
        ]});
        let mut info = make();
        let pointer = info["pasted"][0]["text"].as_str().unwrap().as_ptr();
        let binding = (first, Kind::Pasted, 0);
        let next = (second, Kind::Pasted, 1);
        let undo = removed_part(&mut info, &[binding, next], binding).unwrap();
        assert_eq!(undo.part["text"].as_str().unwrap().as_ptr(), pointer);
        assert_eq!(undo.label, "one");
        assert!(info["pasted"][0].is_null());
        assert_eq!(info["pasted"][1]["text"], "ordinary");
        assert_eq!(undo.part, make()["pasted"][0]);

        let mut info = make();
        let before = info.clone();
        let undo = removed_part(&mut info, &[binding, (second, Kind::Pasted, 0)], binding).unwrap();
        assert_eq!(undo.part, before["pasted"][0]);
        assert_eq!(info, before, "a second binding must keep the original slot");

        info["pasted"][0]["source"]["text"] = Value::Null;
        let before = info.clone();
        assert!(removed_part(&mut info, &[binding], binding).is_none());
        assert_eq!(info, before, "a malformed label stays on the old normalization path");
    }

    #[test]
    fn stable_ranges_leave_part_vectors_and_untagged_files_in_place() {
        let app = opentui::testing::TestApp::new(30, 6);
        let textarea = Textarea::new(app.app());
        app.root().add(&textarea);
        textarea.set_text("界 @a");
        let id = textarea.add_extmark(3..5, ExtmarkOptions::default());
        let mut info = json!({
            "files": [
                {"uri": "file:///without-mention"},
                {"uri": "file:///a", "mention": {"start": 0, "end": 2, "text": "@a"}}
            ],
            "skills": []
        });
        let files = info["files"].as_array_mut().unwrap();
        files.reserve_exact(16);
        let pointer = files.as_ptr();
        let marks = textarea.extmarks();
        let tracked = [(id, Kind::File, 1)];
        assert!(sync_ranges(&mut info, &marks, &tracked));
        assert_eq!(info["files"].as_array().unwrap().as_ptr(), pointer);
        assert_eq!(info["files"][0], json!({"uri": "file:///without-mention"}));
        assert_eq!(info["files"][1]["mention"], json!({"start": 3, "end": 5, "text": "@a"}));

        let before = info.clone();
        let unknown = textarea.add_extmark(0..2, ExtmarkOptions::default());
        assert!(!sync_ranges(&mut info, &marks, &[(unknown, Kind::File, 1)]));
        assert_eq!(info, before);
    }
}
