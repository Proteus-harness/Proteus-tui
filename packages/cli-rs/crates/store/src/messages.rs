//! Paged transcripts and streaming message updates.

use indexmap::IndexMap;
use opencode_api::generated::*;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use crate::changes::Touched;
use crate::core::{Delta, Effect, Head, Ticket};
use crate::driver::Window;
use crate::sessions::{Anchor, ArchiveHint, ArchiveRefresh, Life, SessionKey};
use crate::state::{Error, OVERLAY_LIMIT, SessionStatus, State};

/// Sizes of the older pages that a new read of the newest page may read to reach the loaded history
/// (`bridgePageLimits`). They grow: a short gap costs one small page, and the longest gap closed costs three requests.
pub(crate) const BRIDGE_PAGE_LIMITS: [i64; 3] = [20, 40, 140];

/// Messages per page a reader scrolls by, and of the first page `Home` reads.
pub const PAGE_SIZE: i64 = 60;

/// The most messages a reader's window holds before a page it loads drops whole pages at the other end, outside the
/// messages it shows (see [`crate::LoadMore::keep`]).
pub const MAX_MESSAGES: usize = 400;

/// What a head read fetched: the newest page with any bridging older pages (oldest last, as the server returns them),
/// the cursor after the oldest fetched page, and refreshed copies of unsettled kept messages.
pub(crate) struct HeadPages {
    pub(crate) data: Vec<SessionMessageInfo>,
    pub(crate) next: Option<String>,
    /// The cursor to the messages newer than the newest one fetched.
    pub(crate) previous: Option<String>,
    pub(crate) refreshed: HashMap<String, SessionMessageInfo>,
}

/// A row in a head plan. Resident rows keep their source position until the plan is published.
#[derive(Clone, Copy)]
enum HeadRow {
    Fetched(usize),
    Resident(usize),
}

impl HeadRow {
    fn fetched(rows: &mut Vec<SessionMessageInfo>, item: SessionMessageInfo) -> Self {
        let at = rows.len();
        rows.push(item);
        Self::Fetched(at)
    }

    fn id<'a>(self, fetched: &'a [SessionMessageInfo], resident: &'a [SessionMessageInfo]) -> &'a str {
        match self {
            Self::Fetched(at) => fetched[at].id(),
            Self::Resident(at) => resident[at].id(),
        }
    }

    fn take(self, fetched: &mut [SessionMessageInfo], resident: &mut [SessionMessageInfo]) -> SessionMessageInfo {
        match self {
            Self::Fetched(at) => take_head_row(fetched, at),
            Self::Resident(at) => take_head_row(resident, at),
        }
    }
}

fn take_head_row(rows: &mut [SessionMessageInfo], at: usize) -> SessionMessageInfo {
    std::mem::replace(&mut rows[at], SessionMessageInfo::Unknown(Value::Null))
}

/// Prepare server rows in newest-first admission order, then store them oldest first.
fn stage_fetched_head(
    mut data: Vec<SessionMessageInfo>,
    no_resident: bool,
    omit_files: bool,
    resident_position: impl Fn(&str) -> Option<usize>,
) -> (Vec<SessionMessageInfo>, Vec<HeadRow>, HashSet<String>) {
    let mut ids = HashSet::with_capacity(data.len());
    if no_resident {
        // No fetched ID can name a resident row. On the first page, keep the decoded
        // row buffer instead of moving every message into a second growable arena.
        data.retain_mut(|item| {
            if !ids.insert(item.id().to_owned()) {
                return false;
            }
            prepare_stored(item, omit_files);
            true
        });
        data.reverse();
        let capacity = if data.is_empty() { 0 } else { data.len().max(4).next_power_of_two() };
        if data.capacity() > capacity {
            data.shrink_to(capacity);
        }
        let fetched = (0..data.len()).map(HeadRow::Fetched).collect();
        return (data, fetched, ids);
    }

    let mut incoming = Vec::new();
    // The stream saw the whole life of a row it created during the read, deltas included.
    let mut fetched: Vec<_> = data
        .into_iter()
        .filter(|item| ids.insert(item.id().to_owned()))
        .map(|mut item| match resident_position(item.id()) {
            Some(at) => HeadRow::Resident(at),
            None => {
                prepare_stored(&mut item, omit_files);
                HeadRow::fetched(&mut incoming, item)
            }
        })
        .collect();
    fetched.reverse();
    // Keep the incoming arena in transcript order, including when nothing comes from the old window.
    incoming.reverse();
    for row in &mut fetched {
        if let HeadRow::Fetched(at) = row {
            *at = incoming.len() - 1 - *at;
        }
    }
    (incoming, fetched, ids)
}

/// An anchored view of the history while a head read reconciles its pages.
struct HeadHistory<'a> {
    items: &'a [SessionMessageInfo],
    outbox: &'a HashSet<String>,
    pending: HashSet<&'a str>,
    created: Cow<'a, HashMap<&'a str, i64>>,
}

impl HeadHistory<'_> {
    fn eligible(&self, id: &str) -> bool {
        !self.outbox.contains(id) && !self.pending.contains(id) && !self.created.contains_key(id)
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.eligible(id).then_some(())?;
        self.items.iter().position(|item| item.id() == id)
    }
}

/// A message that later events still change (`unsettled`). A client that missed those events holds it as it was.
fn unsettled(message: &SessionMessageInfo) -> bool {
    match message {
        SessionMessageInfo::Assistant(assistant) => {
            assistant.time.completed.is_none()
                || assistant.content.iter().any(|part| {
                    matches!(
                        part,
                        SessionMessageAssistantContentItem::Tool(SessionMessageAssistantTool {
                            state: SessionMessageAssistantToolState::Streaming(_)
                                | SessionMessageAssistantToolState::Running(_),
                            ..
                        })
                    )
                })
        }
        SessionMessageInfo::Shell(shell) => shell.status == SessionMessageShellStatus::Running,
        SessionMessageInfo::Compaction(SessionMessageCompaction::Running(_)) => true,
        _ => false,
    }
}

/// A message's key in its transcript, never given to another message of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageKey(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum StreamPart {
    Text(i64),
    Reasoning(i64),
}

/// Most lookups are for recently loaded pages and use a direct offset. Only messages
/// that survive several windows need a sparse entry. Dropped keys are never reused.
#[derive(Debug, Clone, Default)]
struct Positions {
    base: u32,
    recent: Vec<u32>,
    older: HashMap<MessageKey, u32>,
}

impl Positions {
    fn get(&self, key: MessageKey) -> Option<usize> {
        let position = match key.0.checked_sub(self.base) {
            Some(at) => self.recent.get(at as usize)?,
            None => self.older.get(&key)?,
        };
        (*position != u32::MAX).then_some(*position as usize)
    }

    fn set(&mut self, key: MessageKey, position: u32) {
        if let Some(at) = key.0.checked_sub(self.base) {
            self.recent[at as usize] = position;
        } else if position == u32::MAX {
            self.older.remove(&key);
        } else {
            self.older.insert(key, position);
        }
    }

    fn mint(&mut self) -> MessageKey {
        let key = MessageKey(self.base + self.recent.len() as u32);
        self.recent.push(u32::MAX);
        key
    }

    fn compact(&mut self, live: usize) {
        let keep = live.max(MAX_MESSAGES);
        if self.recent.len() <= 4 * keep {
            return;
        }
        let discard = self.recent.len() - keep;
        for (offset, position) in self.recent.drain(..discard).enumerate() {
            if position != u32::MAX {
                self.older.insert(MessageKey(self.base + offset as u32), position);
            }
        }
        self.base += discard as u32;
        if self.recent.capacity() > 16 * keep {
            self.recent.shrink_to(4 * keep);
        }
        if self.older.capacity() > 4 * keep {
            self.older.shrink_to_fit();
        }
    }
}

/// One session's loaded messages, oldest first, found by ID or by key.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    items: Vec<SessionMessageInfo>,
    /// The key of each item.
    keys: Vec<MessageKey>,
    positions: Positions,
    /// Raw IDs name stable keys; `positions` owns their moving offsets.
    index: HashMap<String, MessageKey>,
    /// Parts whose start we saw while their assistant was loaded.
    streaming: HashSet<(MessageKey, StreamPart)>,
    /// An index for one wide live assistant, never for historical rows.
    parts: Option<Box<PartIndex>>,
}

const INDEX_PARTS: usize = 256;

#[derive(Debug, Clone)]
struct PartIndex {
    message: MessageKey,
    covered: usize,
    text: usize,
    reasoning: usize,
    tools: HashMap<String, usize>,
}

impl PartIndex {
    fn new(message: MessageKey) -> Self {
        Self { message, covered: 0, text: 0, reasoning: 0, tools: HashMap::new() }
    }

    /// Live edits change a part in place or append a part; message replacement clears the index.
    #[inline]
    fn current<'a>(
        cached: &'a mut Option<Box<Self>>,
        message: MessageKey,
        assistant: &SessionMessageAssistant,
    ) -> Option<&'a Self> {
        if assistant.content.len() < INDEX_PARTS || assistant.time.completed.is_some() {
            return None;
        }
        Some(Self::wide(cached, message, &assistant.content))
    }

    #[inline(never)]
    fn wide<'a>(
        cached: &'a mut Option<Box<Self>>,
        message: MessageKey,
        parts: &[SessionMessageAssistantContentItem],
    ) -> &'a Self {
        if cached.as_ref().is_none_or(|index| index.message != message || index.covered > parts.len()) {
            *cached = Some(Box::new(Self::new(message)));
        }
        let index = cached.as_mut().expect("wide live parts are indexed");
        for (offset, part) in parts[index.covered..].iter().enumerate() {
            let at = index.covered + offset;
            match part {
                SessionMessageAssistantContentItem::Text(_) => index.text += 1,
                SessionMessageAssistantContentItem::Reasoning(_) => index.reasoning += 1,
                SessionMessageAssistantContentItem::Tool(tool) => {
                    index.tools.insert(tool.id.clone(), at);
                }
                _ => {}
            }
        }
        index.covered = parts.len();
        index
    }

    #[inline(never)]
    fn find_wide_tool<'a>(
        cached: &mut Option<Box<Self>>,
        message: MessageKey,
        parts: &'a mut [SessionMessageAssistantContentItem],
        tool: &str,
    ) -> Option<&'a mut SessionMessageAssistantTool> {
        let at = *Self::wide(cached, message, parts).tools.get(tool)?;
        match &mut parts[at] {
            SessionMessageAssistantContentItem::Tool(part) => Some(part),
            _ => unreachable!("only tool positions are indexed"),
        }
    }
}

impl Transcript {
    pub fn items(&self) -> &[SessionMessageInfo] {
        &self.items
    }

    /// The key of each item.
    pub fn keys(&self) -> &[MessageKey] {
        &self.keys
    }

    pub fn get(&self, id: &str) -> Option<&SessionMessageInfo> {
        self.id_position(id).map(|position| &self.items[position])
    }

    pub fn contains(&self, id: &str) -> bool {
        self.index.contains_key(id)
    }

    /// The key of message `id`.
    pub fn key(&self, id: &str) -> Option<MessageKey> {
        self.index.get(id).copied()
    }

    fn id_position(&self, id: &str) -> Option<usize> {
        self.position(self.key(id)?)
    }

    /// The first row with this ID. Overlapping pages can temporarily leave duplicate IDs;
    /// in that case the ID index alone cannot determine the first occurrence.
    pub fn first_id_position(&self, id: &str) -> Option<usize> {
        if self.index.len() == self.items.len() {
            self.id_position(id)
        } else {
            self.items.iter().position(|item| item.id() == id)
        }
    }

    /// Where the message of `key` is.
    pub fn position(&self, key: MessageKey) -> Option<usize> {
        self.positions.get(key)
    }

    pub fn by_key(&self, key: MessageKey) -> Option<&SessionMessageInfo> {
        self.position(key).map(|position| &self.items[position])
    }

    pub(crate) fn get_mut(&mut self, id: &str) -> Option<&mut SessionMessageInfo> {
        let position = self.id_position(id)?;
        if self.parts.as_ref().is_some_and(|index| index.message == self.keys[position]) {
            self.parts = None;
        }
        self.items.get_mut(position)
    }

    /// The items to change in place: their number and order stay.
    pub(crate) fn items_mut(&mut self) -> &mut [SessionMessageInfo] {
        self.parts = None;
        &mut self.items
    }

    /// Replaces every item. One that was here by ID keeps its key, so its rows stay.
    pub(crate) fn replace(&mut self, items: Vec<SessionMessageInfo>) {
        self.parts = None;
        // A uniquely indexed prefix that stays in order already has the right
        // keys and positions. Keep those positions occupied: a duplicate in
        // the incoming suffix must still get a new key.
        let shared = if self.index.len() == self.items.len() {
            self.items.iter().zip(&items).take_while(|(before, after)| before.id() == after.id()).count()
        } else {
            0
        };
        if shared == 0 {
            self.replace_after_prefix::<false>(items, 0);
        } else {
            self.replace_after_prefix::<true>(items, shared);
        }
    }

    // In the unrelated-window case, keep the original zero-prefix indexing loop.
    #[inline(never)]
    fn replace_after_prefix<const KEEP: bool>(&mut self, items: Vec<SessionMessageInfo>, shared: usize) {
        let shared = if KEEP { shared } else { 0 };
        for &key in &self.keys[shared..] {
            self.positions.set(key, u32::MAX);
        }
        let mut keys = Vec::with_capacity(items.len());
        keys.extend_from_slice(&self.keys[..shared]);
        let mut first_fresh = None;
        let mut reused = shared;
        for (position, item) in items.iter().enumerate().skip(shared) {
            let kept = self.key(item.id());
            let key = match kept.filter(|key| self.positions.get(*key).is_none()) {
                Some(key) => {
                    reused += 1;
                    key
                }
                None => {
                    let key = self.positions.mint();
                    first_fresh.get_or_insert(key);
                    key
                }
            };
            self.positions.set(key, position as u32);
            keys.push(key);
        }
        (self.items, self.keys) = (items, keys);
        self.positions.compact(self.keys.len());
        // Readmitted keys already have their new positions. Preserve their bindings
        // when all indexed keys survived and the table has room for the additions.
        if reused != 0 && reused == self.index.len() && self.keys.len() <= self.index.capacity() {
            if let Some(first_fresh) = first_fresh {
                for (item, &key) in self.items.iter().zip(&self.keys) {
                    if key >= first_fresh {
                        // Later duplicates take precedence, just as when rebuilding the index.
                        bind_id(&mut self.index, item.id(), key);
                    }
                }
            }
        } else {
            self.index.clear();
            self.reindex(0);
        }
    }

    /// Puts older messages not already indexed before the items, each under a new key.
    fn prepend_missing(
        &mut self,
        mut older: Vec<SessionMessageInfo>,
        mut prepare: impl FnMut(&mut SessionMessageInfo),
    ) -> usize {
        older.retain_mut(|item| {
            if self.contains(item.id()) {
                return false;
            }
            prepare(item);
            true
        });
        let added = older.len();
        let complete = self.index.len() == self.items.len();
        if added == 0 && complete {
            return 0;
        }
        // Reuse both window buffers, including the spare room left by the last trim.
        self.keys.splice(..0, (0..added).map(|_| self.positions.mint()));
        self.items.splice(..0, older);
        // A duplicate ID can leave an older occurrence unindexed after a trim.
        // Rebuild those ambiguous cases; otherwise only the new keys need ID bindings.
        self.reindex_with_ids(0, if complete { added } else { self.items.len() });
        added
    }

    /// Keeps the requested IDs with their keys, and gives back the room of the rest.
    pub(crate) fn retain_ids(&mut self, retained: &HashSet<String>) {
        self.parts = None;
        let mut keys = self.keys.iter();
        self.items.retain(|item| {
            let key = keys.next();
            let keep = retained.contains(item.id());
            if !keep && let Some(&key) = key {
                self.positions.set(key, u32::MAX);
            }
            keep
        });
        self.keys.retain(|key| self.positions.get(*key).is_some());
        self.streaming.retain(|(key, _)| self.positions.get(*key).is_some());
        self.positions.compact(self.keys.len());
        self.index = HashMap::new();
        self.reindex(0);
        self.items.shrink_to_fit();
        self.keys.shrink_to_fit();
    }

    /// Appends unless the ID is present; reports whether it did.
    pub(crate) fn append(&mut self, item: SessionMessageInfo) -> bool {
        if self.index.contains_key(item.id()) {
            return false;
        }
        let key = self.positions.mint();
        self.positions.set(key, self.items.len() as u32);
        self.index.insert(item.id().to_owned(), key);
        self.items.push(item);
        self.keys.push(key);
        true
    }

    /// Replaces the item with the same ID, or appends it.
    pub(crate) fn upsert(&mut self, item: SessionMessageInfo) {
        match self.id_position(item.id()) {
            Some(position) => {
                if self.parts.as_ref().is_some_and(|index| index.message == self.keys[position]) {
                    self.parts = None;
                }
                self.streaming.retain(|(key, _)| *key != self.keys[position]);
                self.items[position] = item;
            }
            None => {
                self.append(item);
            }
        }
    }

    /// A text-only pending user can update an existing, exactly sized
    /// transcript buffer without materializing another owned message.
    #[inline(never)]
    pub(crate) fn refresh_plain_inbox(&mut self, user: &SessionInboxUser) -> Option<MessageKey> {
        let payload = &user.payload;
        if payload.text.len() < 64 * 1024 || payload.files.is_some() || payload.agents.is_some()
            || payload.skills.is_some() || payload.metadata.is_some()
        {
            return None;
        }
        let position = self.id_position(user.id.as_str())?;
        let SessionMessageInfo::User(current) = &mut self.items[position] else { return None };
        if current.id != user.id || current.id.0.capacity() != user.id.0.len()
            || current.text.capacity() != payload.text.len() || current.files.is_some()
            || current.agents.is_some() || current.skills.is_some() || current.metadata.is_some()
        {
            return None;
        }
        current.time.created = user.time.created;
        current.text.clone_from(&payload.text);
        let key = self.keys[position];
        // The same invalidation as upsert, even when only text/time changed.
        if self.parts.as_ref().is_some_and(|index| index.message == key) {
            self.parts = None;
        }
        self.streaming.retain(|(stream, _)| *stream != key);
        Some(key)
    }

    /// Removes `id` and returns its former position, if present.
    pub(crate) fn remove(&mut self, id: &str) -> Option<usize> {
        self.parts = None;
        let complete = self.index.len() == self.items.len();
        let key = self.index.remove(id)?;
        let position = self.position(key)?;
        self.items.remove(position);
        self.keys.remove(position);
        self.streaming.retain(|(stream, _)| *stream != key);
        self.positions.set(key, u32::MAX);
        self.positions.compact(self.keys.len());
        self.reindex_with_ids(position, if complete { position } else { self.items.len() });
        Some(position)
    }

    /// Moves the item to the end and returns its former position, if present.
    pub(crate) fn move_last(&mut self, id: &str) -> Option<usize> {
        let position = self.id_position(id)?;
        let complete = self.index.len() == self.items.len();
        if complete && position + 1 == self.items.len() {
            return Some(position);
        }
        let item = self.items.remove(position);
        self.items.push(item);
        let key = self.keys.remove(position);
        self.keys.push(key);
        // With unique indexed rows their IDs and keys still match. A surviving
        // duplicate can instead need its binding rebuilt after the move.
        self.reindex_with_ids(position, if complete { position } else { self.items.len() });
        Some(position)
    }

    /// Drops the first `count` items.
    fn drain_front(&mut self, count: usize) {
        self.parts = None;
        for (item, key) in self.items.drain(..count).zip(self.keys.drain(..count)) {
            self.positions.set(key, u32::MAX);
            self.index.remove(item.id());
        }
        self.streaming.retain(|(key, _)| self.positions.get(*key).is_some());
        self.positions.compact(self.keys.len());
        self.reindex_with_ids(0, if self.index.len() == self.items.len() { 0 } else { self.items.len() });
    }

    /// Drops every item from `position` on.
    pub(crate) fn truncate(&mut self, position: usize) {
        self.parts = None;
        for key in self.keys.drain(position..) {
            self.positions.set(key, u32::MAX);
        }
        self.streaming.retain(|(key, _)| self.positions.get(*key).is_some());
        self.positions.compact(self.keys.len());
        for item in self.items.drain(position..) {
            self.index.remove(item.id());
        }
    }

    fn reindex(&mut self, start: usize) {
        self.reindex_with_ids(start, self.items.len());
    }

    fn reindex_with_ids(&mut self, start: usize, ids_end: usize) {
        for (position, item) in self.items.iter().enumerate().skip(start) {
            let key = self.keys[position];
            if position < ids_end {
                bind_id(&mut self.index, item.id(), key);
            }
            self.positions.set(key, position as u32);
        }
    }

    /// The last assistant message that has not completed (`activeAssistant`).
    pub(crate) fn active_assistant(&mut self) -> Option<&mut SessionMessageAssistant> {
        self.parts = None;
        self.items.iter_mut().rev().find_map(|item| match item {
            SessionMessageInfo::Assistant(assistant) if assistant.time.completed.is_none() => Some(assistant),
            _ => None,
        })
    }
}

fn bind_id(index: &mut HashMap<String, MessageKey>, id: &str, key: MessageKey) {
    match index.get_mut(id) {
        Some(indexed) => *indexed = key,
        None => {
            index.insert(id.to_owned(), key);
        }
    }
}

/// Fields every message member has.
pub trait MessageExt {
    fn created(&self) -> f64;
    fn set_created(&mut self, created: f64);
}

impl MessageExt for SessionMessageInfo {
    fn created(&self) -> f64 {
        self.time_created()
    }

    fn set_created(&mut self, created: f64) {
        match self {
            Self::AgentSwitched(item) => item.time.created = created,
            Self::ModelSwitched(item) => item.time.created = created,
            Self::LocationSwitched(item) => item.time.created = created,
            Self::User(item) => item.time.created = created,
            Self::Synthetic(item) => item.time.created = created,
            Self::System(item) => item.time.created = created,
            Self::Skill(item) => item.time.created = created,
            Self::Shell(item) => item.time.created = created,
            Self::Assistant(item) => item.time.created = created,
            Self::Compaction(SessionMessageCompaction::Running(item)) => item.time.created = created,
            Self::Compaction(SessionMessageCompaction::Completed(item)) => item.time.created = created,
            Self::Compaction(SessionMessageCompaction::Failed(item)) => item.time.created = created,
            Self::Idle(item) => item.time.created = created,
            Self::Compaction(SessionMessageCompaction::Unknown(value)) | Self::Unknown(value) => {
                if let Some(time) = value.get_mut("time").and_then(Value::as_object_mut) {
                    time.insert("created".into(), created.into());
                }
            }
        }
    }
}

/// `SessionMessage.ID.fromEvent`: the projected message of an event shares its ID.
pub(crate) fn from_event(id: &EventID) -> SessionMessageID {
    SessionMessageID(match id.as_str().strip_prefix("evt_") {
        Some(rest) => format!("msg_{rest}"),
        None => id.as_str().to_owned(),
    })
}

/// Empties inline `data:` file payloads, keeping `data:<mime>;base64,` so the item still says
/// what it was (`omitFileData`).
pub(crate) fn omit_file_data(content: &mut [ToolContent]) {
    for item in content {
        let ToolContent::File(file) = item else { continue };
        if let Some(uri) = omitted_inline_uri(&file.uri, &file.mime) {
            file.uri = uri;
        }
    }
}

fn omitted_inline_uri(uri: &str, mime: &str) -> Option<String> {
    uri.starts_with("data:").then(|| format!("data:{mime};base64,"))
}

/// Owns the visible content of a borrowed event without copying the inline data that is omitted.
fn project_tool_content(content: &[ToolContent], omit: bool) -> Vec<ToolContent> {
    if !omit {
        return content.to_vec();
    }
    content
        .iter()
        .map(|item| {
            if let ToolContent::File(ToolFileContent { r#type, uri, mime, name }) = item
                && let Some(uri) = omitted_inline_uri(uri, mime)
            {
                ToolContent::File(ToolFileContent { r#type: *r#type, uri, mime: mime.clone(), name: name.clone() })
            } else {
                item.clone()
            }
        })
        .collect()
}

/// Refreshes a borrowed tool progress snapshot in place. An unchanged result of an earlier nested call can be
/// large, and the same value often arrives in every progress event. On a change of object keys or their wire order,
/// rebuild that object rather than making its displayed properties appear in the old order.
fn refresh_progress_value(current: &mut Value, next: &Value) {
    match (current, next) {
        (Value::String(current), Value::String(next)) => {
            if current.capacity() > next.len().saturating_mul(2).max(4096) {
                *current = next.clone();
            } else if current != next {
                current.clone_from(next);
            }
        }
        (Value::Array(current), Value::Array(next)) => {
            let shared = current.len().min(next.len());
            current.truncate(shared);
            for (old, new) in current.iter_mut().zip(next) {
                refresh_progress_value(old, new);
            }
            current.extend_from_slice(&next[shared..]);
            if current.capacity() > current.len().saturating_mul(2).max(128) {
                current.shrink_to_fit();
            }
        }
        (Value::Object(current), Value::Object(next))
            if current.len() == next.len() && current.keys().eq(next.keys()) =>
        {
            for (old, new) in current.values_mut().zip(next.values()) {
                refresh_progress_value(old, new);
            }
        }
        (current, next) => current.clone_from(next),
    }
}

/// A terminal event borrows its metadata while the earlier progress event
/// still owns another copy. Keep the terminal tree freshly sized, but donate
/// exactly sized large buffers from the previous tree instead of cloning them.
fn settled_metadata(
    current: &mut IndexMap<String, Value>,
    next: &Option<IndexMap<String, Value>>,
) -> Option<IndexMap<String, Value>> {
    fn large(value: &Value, budget: &mut usize) -> bool {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match value {
            Value::String(text) => text.len() >= 64 * 1024,
            Value::Array(values) => values.iter().take(*budget).any(|value| large(value, budget)),
            Value::Object(values) => values.values().take(*budget).any(|value| large(value, budget)),
            _ => false,
        }
    }

    fn fits(old: &String, next: &str) -> bool {
        next.len() >= 64 * 1024 && old.capacity() == next.len()
    }

    // Admission is just a bounded probe; if it does not find a reusable
    // allocation, take the original clone path with all metadata intact.
    fn donates(old: &Value, next: &Value, budget: &mut usize) -> bool {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match (old, next) {
            (Value::String(old), Value::String(next)) => fits(old, next),
            (Value::Array(old), Value::Array(next)) => {
                for (old, next) in old.iter().zip(next) {
                    if *budget == 0 {
                        break;
                    }
                    if donates(old, next, budget) {
                        return true;
                    }
                }
                false
            }
            (Value::Object(old), Value::Object(next)) => {
                for (key, next) in next.iter().take(*budget) {
                    if *budget == 0 {
                        break;
                    }
                    if old.get(key).is_some_and(|old| donates(old, next, budget)) {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn owned(old: Option<&mut Value>, next: &Value) -> Value {
        match (old, next) {
            (Some(Value::String(old)), Value::String(next)) if fits(old, next) => {
                let mut text = std::mem::take(old);
                if text != *next {
                    text.clone_from(next);
                }
                Value::String(text)
            }
            (Some(Value::Array(old)), Value::Array(next)) => {
                Value::Array(next.iter().enumerate().map(|(index, next)| owned(old.get_mut(index), next)).collect())
            }
            (Some(Value::Object(old)), Value::Object(next)) => {
                Value::Object(next.iter().map(|(key, next)| (key.clone(), owned(old.get_mut(key), next))).collect())
            }
            (_, next) => next.clone(),
        }
    }

    let next = next.as_ref()?;
    if current.is_empty() {
        return Some(next.clone());
    }
    let mut budget = 64;
    if !next.values().take(budget).any(|value| large(value, &mut budget)) {
        return Some(next.clone());
    }
    let mut budget = 64;
    let reuse = next.iter().take(budget).any(|(key, next)| {
        budget != 0 && current.get(key).is_some_and(|old| donates(old, next, &mut budget))
    });
    if !reuse {
        return Some(next.clone());
    }
    Some(next.iter().map(|(key, next)| (key.clone(), owned(current.get_mut(key), next))).collect())
}

/// A tool file whose `data:` payload [`omit_file_data`] emptied (`isDroppedFile`).
fn is_dropped_file(item: &ToolContent) -> bool {
    let ToolContent::File(file) = item else { return false };
    file.uri.strip_prefix("data:").and_then(|rest| rest.strip_suffix(";base64,")) == Some(file.mime.as_str())
}

fn tool_content(tool: &SessionMessageAssistantTool) -> Option<&[ToolContent]> {
    match &tool.state {
        SessionMessageAssistantToolState::Completed(state) => Some(&state.content),
        SessionMessageAssistantToolState::Error(state) => state.content.as_deref(),
        _ => None,
    }
}

fn has_dropped_file(tool: &SessionMessageAssistantTool) -> bool {
    tool_content(tool).is_some_and(|content| content.iter().any(is_dropped_file))
}

fn tool_content_mut(state: &mut SessionMessageAssistantToolState) -> Option<&mut Vec<ToolContent>> {
    match state {
        SessionMessageAssistantToolState::Completed(state) => Some(&mut state.content),
        SessionMessageAssistantToolState::Error(state) => state.content.as_mut(),
        _ => None,
    }
}

fn restore_tool_files(
    resident: &mut [SessionMessageAssistantContentItem],
    fetched: &mut [SessionMessageAssistantContentItem],
) {
    let mut targets = resident.iter_mut().filter_map(|part| {
        let SessionMessageAssistantContentItem::Tool(tool) = part else { return None };
        let content = tool_content_mut(&mut tool.state)?;
        content.iter().any(is_dropped_file).then_some((tool.id.as_str(), content))
    });
    let Some((id, target)) = targets.next() else { return };
    let second = targets.next();
    let Some(third) = targets.next() else {
        // A short restore needs no index and can stop at the newest matching row.
        let mut restore = |id: &str, target: &mut Vec<ToolContent>, earlier: Option<&mut Vec<ToolContent>>| {
            let source = fetched.iter_mut().rev().find_map(|part| match part {
                SessionMessageAssistantContentItem::Tool(tool) if tool.id == id => Some(tool),
                _ => None,
            });
            if let Some(content) = source.and_then(|tool| tool_content_mut(&mut tool.state)) {
                if let Some(earlier) = earlier {
                    *earlier = content.clone();
                }
                *target = std::mem::take(content);
            }
        };
        match second {
            Some((other, last)) if other == id => restore(id, last, Some(target)),
            other => {
                restore(id, target, None);
                if let Some((id, target)) = other {
                    restore(id, target, None);
                }
            }
        }
        return;
    };

    struct Targets<'a> {
        last: &'a mut Vec<ToolContent>,
        earlier: Vec<&'a mut Vec<ToolContent>>,
    }
    let mut by_id: HashMap<&str, Targets<'_>> = HashMap::new();
    for (id, last) in std::iter::once((id, target)).chain(second).chain([third]).chain(targets) {
        use std::collections::hash_map::Entry;
        match by_id.entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(Targets { last, earlier: Vec::new() });
            }
            Entry::Occupied(mut entry) => {
                let targets = entry.get_mut();
                targets.earlier.push(std::mem::replace(&mut targets.last, last));
            }
        }
    }

    for part in fetched.iter_mut().rev() {
        let SessionMessageAssistantContentItem::Tool(tool) = part else { continue };
        // The newest row claims the ID even when it is still running or has no file content.
        let Some(targets) = by_id.remove(tool.id.as_str()) else { continue };
        if let Some(content) = tool_content_mut(&mut tool.state) {
            for target in targets.earlier {
                *target = content.clone();
            }
            *targets.last = std::mem::take(content);
        }
        if by_id.is_empty() {
            break;
        }
    }
}

/// `hasDroppedFileData`.
fn has_dropped_file_data(message: &SessionMessageInfo) -> bool {
    let SessionMessageInfo::Assistant(assistant) = message else { return false };
    assistant
        .content
        .iter()
        .any(|part| matches!(part, SessionMessageAssistantContentItem::Tool(tool) if has_dropped_file(tool)))
}

/// Drops what no reader of the store uses and what it would cost to keep: the provider's replay state (`native`,
/// reasoning signatures among it), the step's snapshots and raw finish reason, and a running tool's durable `data`. Of
/// a compaction's `native` only whether it carries the provider's window stays (`{ "messages": true }`), which its row
/// shows. Optionally empties the file payloads that can be restored on demand.
fn prepare_stored(message: &mut SessionMessageInfo, omit_files: bool) {
    match message {
        SessionMessageInfo::Assistant(assistant) => {
            (assistant.native, assistant.snapshot, assistant.raw_finish) = (None, None, None);
            for part in &mut assistant.content {
                match part {
                    SessionMessageAssistantContentItem::Text(text) => text.native = None,
                    SessionMessageAssistantContentItem::Reasoning(reasoning) => reasoning.native = None,
                    SessionMessageAssistantContentItem::Tool(tool) => {
                        tool.native = None;
                        match &mut tool.state {
                            SessionMessageAssistantToolState::Running(state) => state.data = None,
                            SessionMessageAssistantToolState::Completed(state) if omit_files => {
                                omit_file_data(&mut state.content);
                            }
                            SessionMessageAssistantToolState::Error(state) if omit_files => {
                                if let Some(content) = &mut state.content {
                                    omit_file_data(content);
                                }
                            }
                            _ => {}
                        }
                    }
                    SessionMessageAssistantContentItem::Unknown(_) => {}
                }
            }
        }
        SessionMessageInfo::Compaction(SessionMessageCompaction::Completed(done)) => {
            done.native = provider_window(done.native.as_ref());
        }
        _ => {}
    }
}

/// `{ "messages": true }` when a compaction's `native` carries the provider's window.
fn provider_window(native: Option<&SessionMessageNative>) -> Option<SessionMessageNative> {
    let messages = native?.get("messages")?;
    let empty = match messages {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64().is_none_or(|number| number == 0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(_) | Value::Object(_) => false,
    };
    (!empty).then(|| SessionMessageNative::from([("messages".to_owned(), Value::Bool(true))]))
}

impl State {
    pub fn messages(&self, session: &SessionID) -> &[SessionMessageInfo] {
        self.transcript(session).map(Transcript::items).unwrap_or_default()
    }

    pub fn transcript(&self, session: &SessionID) -> Option<&Transcript> {
        self.sessions.get(session)?.transcript.as_ref()
    }

    pub fn message(&self, session: &SessionID, message: &str) -> Option<&SessionMessageInfo> {
        self.transcript(session)?.get(message)
    }

    /// True while older pages remain (`message.more`).
    pub fn has_more_messages(&self, session: &SessionID) -> bool {
        self.sessions.get(session).is_some_and(|session| session.cursor.is_some())
    }

    /// True while the loaded messages stop short of the newest (a reader paged away from the tail): live events then
    /// change the loaded messages but add none, and [`crate::Data::message_latest`] reads the newest page again.
    pub fn has_newer_messages(&self, session: &(impl AsRef<str> + ?Sized)) -> bool {
        self.sessions.get(session.as_ref()).is_some_and(|session| session.newer.is_some() || session.reattaching)
    }

    /// The loaded messages stop short of the newest and no head read replaces them: live events add no rows.
    pub(crate) fn beyond_tail(&self, session: &(impl AsRef<str> + ?Sized)) -> bool {
        self.sessions.get(session.as_ref()).is_some_and(|session| session.newer.is_some())
    }

    /// The newest page of `session` is read, and no invalidation came after.
    pub fn messages_read(&self, session: &SessionID) -> bool {
        let read = crate::reads::Read::Session(session.as_str(), crate::reads::SessionRead::Messages);
        matches!(self.read_state(read), Some(crate::reads::ReadState::Done))
    }

    pub fn messages_loading(&self, session: &SessionID) -> bool {
        self.sessions.get(session).is_some_and(|session| session.loading)
    }

    pub(crate) fn stored(&self, mut message: SessionMessageInfo) -> SessionMessageInfo {
        prepare_stored(&mut message, self.omit_file_data);
        message
    }

    /// The transcript of `session`, created empty when missing (`draft[sessionID] ??= []`).
    pub(crate) fn transcript_mut(&mut self, session: &SessionID) -> &mut Transcript {
        self.sessions.get_or_insert(session).transcript.get_or_insert_default()
    }

    /// Whether live events add rows to `session`'s transcript. Those of a subagent nobody opened or an evicted session
    /// would only hold memory nobody reads, until a read of its newest page follows it again.
    pub(crate) fn follows(&self, session: &SessionID) -> bool {
        self.sessions.get(session).is_none_or(|record| {
            !record.unfollowed
                || record.transcript.is_some()
                || record.head_read.is_some()
                || record.reads[crate::reads::SessionRead::Messages].has()
        })
    }

    /// Appends `item` unless present (`message.insert`).
    pub(crate) fn insert_message(&mut self, session: &SessionID, item: SessionMessageInfo) {
        // A session the store found missing shows nothing, whatever arrives late (model O9). A new row is newer than
        // a window that stops short of the newest.
        if self.is_missing(session) || !self.follows(session) || self.beyond_tail(session) {
            return;
        }
        let key = self.sessions.entry(session);
        let record = &mut self.sessions[key];
        let transcript = record.transcript.get_or_insert_default();
        if !transcript.append(item) {
            return;
        }
        if let Some(read) = &mut record.head_read
            && let Some(item) = transcript.items().last()
        {
            read.record_created(self.event_seq, item.id());
        }
        self.touch_key(key, Touched::SHAPE);
    }

    /// This client's own submissions show wherever they go.
    pub(crate) fn can_upsert_message(&self, session: &SessionID, id: &str) -> bool {
        self.outbox.contains(id) || self.follows(session)
    }

    pub(crate) fn upsert_message(&mut self, session: &SessionID, item: SessionMessageInfo) {
        if !self.can_upsert_message(session, item.id()) {
            return;
        }
        self.upsert_message_allowed(session, item);
    }

    /// Apply an upsert once its eligibility has been checked, without repeating that check.
    pub(crate) fn upsert_message_allowed(&mut self, session: &SessionID, item: SessionMessageInfo) {
        let id = SessionMessageID(item.id().to_owned());
        // Not even this client's own submission: it would sit after the page the reader looks at.
        let beyond = self.beyond_tail(session);
        let transcript = self.transcript_mut(session);
        if transcript.contains(&id.0) {
            transcript.upsert(item);
            self.message_changed(session, &id);
            return;
        }
        if beyond {
            return;
        }
        transcript.append(item);
        self.touch(session, Touched::SHAPE);
    }

    /// Records a row the current event created, with its `durable.seq`, for the head read in flight.
    pub(crate) fn created(&mut self, session: &SessionID, id: &str) {
        if let Some(read) = self.sessions.get_mut(session).and_then(|session| session.head_read.as_mut()) {
            read.record_created(self.event_seq, id);
        }
    }

    /// The active head read may retain this durable edit before the driver applies it.
    pub(crate) fn edit_log(&mut self, event: &V2Event) -> Option<&mut Vec<Arc<V2Event>>> {
        let read = self.sessions.get_mut(edit_session(event)?)?.head_read.as_mut()?;
        read.room().then_some(&mut read.edits)
    }

    /// The head read `head`, while it is still the active read of its transcript window.
    fn live_head(&self, head: &Head) -> Option<&HeadRead> {
        let record = self.sessions.get(&head.session)?;
        if record.incarnation != head.incarnation {
            return None;
        }
        record.head_read.as_ref().filter(|read| read.ticket == head.read)
    }

    /// Where the loaded messages that are where the server placed them are in the transcript, oldest first: none
    /// when the transcript is not anchored or `read` overflowed, and excluding pending/outbox inputs (which sit where
    /// they were admitted until delivered) and rows events created during `read` (which `publish_head` places by
    /// `durable.seq`).
    fn history_for_head<'a>(
        &'a self,
        session: &SessionID,
        read: &'a HeadRead,
        created: Option<&'a HashMap<&'a str, i64>>,
    ) -> Option<HeadHistory<'a>> {
        let record = self.sessions.get(session)?;
        if read.overflowed || read.archive_rebase {
            return None;
        }
        let transcript = record.transcript.as_ref()?;
        let items = match record.anchored {
            Anchor::None => return None,
            Anchor::Live => transcript.items(),
            Anchor::Prefix(n) => &transcript.items()[..n.min(transcript.items().len())],
        };
        let pending = self.inputs(session).into_iter().collect();
        let created = created.map_or_else(|| Cow::Owned(read.created_sequences()), Cow::Borrowed);
        Some(HeadHistory { items, outbox: &self.outbox, pending, created })
    }

    /// The oldest loaded history ID when `first` does not fall inside it (`apart`, history half), or `None` when
    /// `head` ended, has no anchored history, or already meets it.
    pub(crate) fn head_gap(&self, head: &Head, first: &str) -> Option<String> {
        let read = self.live_head(head)?;
        let history = self.history_for_head(&head.session, read, None)?;
        let oldest = history.items.iter().find(|item| history.eligible(item.id()))?.id();
        history.position(first).is_none().then(|| oldest.to_owned())
    }

    /// Loaded messages older than `first` that are still running and must be read again while `head` is live.
    pub(crate) fn head_unsettled(&self, head: &Head, first: &str) -> Vec<SessionMessageID> {
        let Some(read) = self.live_head(head) else { return Vec::new() };
        let Some(history) = self.history_for_head(&head.session, read, None) else { return Vec::new() };
        let Some(at) = history.position(first) else { return Vec::new() };
        history.items[..at]
            .iter()
            .filter(|item| history.eligible(item.id()) && unsettled(item))
            .map(|item| SessionMessageID(item.id().to_owned()))
            .collect()
    }

    /// Publishes the head pages of a transcript (models M2); true when the order of what overtook the read is unknown,
    /// so it must read again.
    ///
    /// When the fetched pages start inside the loaded anchored history, the loaded messages before them stay (with
    /// refreshed copies for any that were still running) along with their cursor; otherwise the fetched pages replace
    /// the transcript. A row an event created during the read that the pages lack is placed by its `durable.seq`
    /// against a page row also created during the read: higher means newer than the page, so it is appended; lower
    /// means older than the page, so it is dropped, and an older page brings it back. Without such a page row (and
    /// with older rows on the server) the order is unknown: the transcript is published without it and read again.
    /// Message IDs never decide the order. A page row created during the read keeps its local copy; the durable edits
    /// that overtook the read then replay onto the rest. Each sets a whole value, so a replay the page holds changes
    /// nothing.
    ///
    /// The kept messages stay where they are, or move: a long transcript is never copied to be compared.
    fn publish_head(&mut self, session: &SessionID, read: HeadRead, pages: HeadPages) -> bool {
        let cuts = page_cuts(&pages.data, pages.next.clone(), pages.previous.clone(), false);
        let created = read.created_sequences();
        let seq = |id: &str| created.get(id).copied();
        let transcript = self.transcript(session);
        let resident = transcript.map(Transcript::items).unwrap_or_default();
        let position = |id: &str| transcript.and_then(|transcript| transcript.id_position(id));
        let (mut incoming, fetched, ids) =
            stage_fetched_head(pages.data, resident.is_empty(), self.omit_file_data, |id| {
                seq(id).and_then(|_| position(id))
            });
        let mut refreshed = pages.refreshed;
        for item in refreshed.values_mut() {
            prepare_stored(item, self.omit_file_data);
        }
        // The pages the reader loaded stay when the fetched messages start inside them: the messages before that point
        // cannot have been removed, since a revert removes from its boundary to the end. `prefix` holds their
        // positions in the transcript, ascending.
        let prefix: Option<Vec<usize>> = fetched.first().and_then(|first| {
            let history = self.history_for_head(session, &read, Some(&created))?;
            let at = history.position(first.id(&incoming, resident))?;
            let mut kept = Vec::new();
            for (position, item) in history.items[..at].iter().enumerate() {
                let id = item.id();
                if history.eligible(id) {
                    if ids.contains(id) {
                        return None;
                    }
                    kept.push(position);
                }
            }
            Some(kept)
        });
        // Kept pages keep the cursor to the page before them. When `fetched` starts at the first loaded message
        // (`prefix` is empty) and the server reports no older pages, drop the old cursor too.
        let kept_cursor = match (&prefix, &pages.next) {
            (Some(_), Some(_)) => true,
            (Some(kept), None) => !kept.is_empty(),
            _ => false,
        };
        let next = match kept_cursor {
            true => self.sessions.get(session).and_then(|record| record.cursor.clone()),
            false => pages.next,
        };
        let prefix = prefix.unwrap_or_default();
        let in_prefix = |id: &str| position(id).is_some_and(|at| prefix.binary_search(&at).is_ok());
        // A read racing an admission must not wipe its local transcript row.
        let admitted: HashSet<&str> = self
            .pending(session)
            .iter()
            .filter(|item| matches!(item, SessionInboxInfo::User(_) | SessionInboxInfo::Synthetic(_)))
            .map(|item| item.id())
            .collect();
        // The transcript only holds delivered input, so a pending row it contains missed its
        // inbox.delivered event (and maybe its enqueued echo) while the event stream was down.
        let delivered: Vec<String> =
            admitted.iter().filter(|id| ids.contains(**id)).map(|id| (*id).to_owned()).collect();
        let mut kept = ids;
        let anchor = fetched.iter().filter_map(|item| seq(item.id(&incoming, resident))).min();
        let mut streamed: Vec<&(String, i64)> =
            read.created.iter().filter(|(id, _)| !kept.contains(id) && !in_prefix(id)).collect();
        let unknown = read.overflowed || (next.is_some() && anchor.is_none() && !streamed.is_empty());
        streamed.sort_by_key(|(_, seq)| *seq);
        let streamed: Vec<_> = streamed
            .into_iter()
            .filter(|(id, seq)| {
                !unknown && (next.is_none() || Some(*seq) > anchor) && !in_prefix(id) && kept.insert(id.clone())
            })
            .filter_map(|(id, _)| position(id).map(HeadRow::Resident))
            .collect();
        let mut rest = fetched;
        rest.extend(streamed);
        if !self.outbox.is_empty() || !admitted.is_empty() {
            let local = resident
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    (self.outbox.contains(item.id()) || admitted.contains(item.id()))
                        && !in_prefix(item.id())
                        && kept.insert(item.id().to_owned())
                })
                .map(|(at, _)| HeadRow::Resident(at));
            rest.extend(local);
        }
        // A window short of the tail dropped the rows of the inbox: they show again with the tail.
        let unshown =
            self.pending(session).iter().filter(|item| !in_prefix(item.id()) && kept.insert(item.id().to_owned()));
        rest.extend(unshown.filter_map(crate::inbox::row).map(|item| HeadRow::fetched(&mut incoming, item)));
        for id in &delivered {
            self.outbox.remove(id);
            self.remove_pending(session, id);
        }
        let key = self.sessions.entry(session);
        let record = &mut self.sessions[key];
        record.anchored = if unknown { Anchor::Prefix(prefix.len() + rest.len()) } else { Anchor::Live };
        let paged = record.cursor.is_some() == next.is_some() && record.transcript.is_some();
        record.cursor = next;
        record.cursor_asc &= kept_cursor;
        record.reattaching = false;
        let transcript = record.transcript.get_or_insert_default();
        transcript.parts = None;
        // Like TS `reconcile`: the same IDs in the same order only update the changed messages.
        let same = paged
            && transcript.items.len() == prefix.len() + rest.len()
            // Positions are strictly increasing, so the last one proves contiguity from zero.
            && prefix.last().is_none_or(|&at| at == prefix.len() - 1)
            && transcript.items[prefix.len()..]
                .iter()
                .map(SessionMessageInfo::id)
                .eq(rest.iter().map(|row| row.id(&incoming, &transcript.items)));
        if same {
            // Usually every resident row already sits at its destination. If duplicate IDs refer to a different
            // occurrence, snapshot only that occurrence before any earlier replacement changes it.
            for (offset, row) in rest.iter_mut().enumerate() {
                if let HeadRow::Resident(at) = *row
                    && at != prefix.len() + offset
                {
                    *row = HeadRow::fetched(&mut incoming, transcript.items[at].clone());
                }
            }
            let mut changed = false;
            let keys = &transcript.keys;
            let mut replace = |items: &mut [SessionMessageInfo], position: usize, message| {
                if items[position] != message {
                    self.log.message(key, keys[position]);
                    items[position] = message;
                    changed = true;
                }
            };
            if !refreshed.is_empty() {
                for &position in &prefix {
                    if let Some(message) = refreshed.remove(transcript.items[position].id()) {
                        replace(&mut transcript.items, position, message);
                    }
                }
            }
            for (offset, row) in rest.into_iter().enumerate() {
                if let HeadRow::Fetched(at) = row {
                    replace(&mut transcript.items, prefix.len() + offset, take_head_row(&mut incoming, at));
                }
            }
            if changed {
                self.touch_key(key, Touched::CONTENT);
            }
        } else if prefix.is_empty() && incoming.len() == rest.len() {
            // An all-server window can take the incoming buffer directly, as on the first read of a chat.
            transcript.replace(incoming);
            self.touch_key(key, Touched::SHAPE);
        } else {
            // The kept IDs make resident slots in the plan disjoint from each other and from the prefix.
            let mut previous = std::mem::take(&mut transcript.items);
            let mut messages = Vec::with_capacity(prefix.len() + rest.len());
            messages.extend(prefix.into_iter().map(|at| {
                let item = take_head_row(&mut previous, at);
                refreshed.remove(item.id()).unwrap_or(item)
            }));
            messages.extend(rest.into_iter().map(|row| row.take(&mut incoming, &mut previous)));
            drop(previous);
            transcript.replace(messages);
            self.touch_key(key, Touched::SHAPE);
        }
        // The plan no longer needs unused refreshed rows or its sequence index.
        drop(refreshed);
        drop(created);
        // A replayed edit already asked for what it reads when it arrived.
        // Release each payload after applying it, rather than holding all
        // overtaking events alongside the newly restored transcript.
        let mut ignored = Vec::new();
        for event in read.edits {
            self.apply(&event, &mut ignored);
        }
        // Even a replayed start may precede the snapshot: the empty part it left has no known prefix.
        self.transcript_mut(session).streaming.clear();
        self.add_cuts(key, cuts);
        unknown
    }

    /// Edits one loaded assistant message; drops the edit when it is not loaded (`editAssistant`).
    /// The edit preserves part order, kind and tool IDs. Part starts use `edit_parts` to grow the content.
    pub(crate) fn edit_assistant(
        &mut self,
        session: &(impl AsRef<str> + ?Sized),
        message: &(impl AsRef<str> + ?Sized),
        f: impl FnOnce(&mut SessionMessageAssistant),
    ) {
        self.edit_parts(session, message, |assistant, _, _, _| f(assistant));
    }

    fn edit_parts(
        &mut self,
        session: &(impl AsRef<str> + ?Sized),
        message: &(impl AsRef<str> + ?Sized),
        f: impl FnOnce(
            &mut SessionMessageAssistant,
            MessageKey,
            &mut HashSet<(MessageKey, StreamPart)>,
            &mut Option<Box<PartIndex>>,
        ),
    ) {
        let Some((key, position)) = self.edited(session.as_ref(), message.as_ref()) else { return };
        let Some(transcript) = &mut self.sessions[key].transcript else { return };
        let SessionMessageInfo::Assistant(assistant) = &mut transcript.items[position] else { return };
        let message = transcript.keys[position];
        f(assistant, message, &mut transcript.streaming, &mut transcript.parts);
        self.touch_message(key, message);
    }

    /// Where `message` of `session` is. A run of deltas edits one message, so the last place found is checked first:
    /// two ID comparisons in place of two hashes.
    fn edited(&mut self, session: &str, message: &str) -> Option<(SessionKey, usize)> {
        if let Some((key, position)) = self.last_edited
            && let Some(record) = self.sessions.live(key)
            && record.id.as_str() == session
            && record.transcript.as_ref()?.items().get(position).is_some_and(|item| item.id() == message)
        {
            return Some((key, position));
        }
        let key = self.sessions.key(session)?;
        let transcript = self.sessions[key].transcript.as_ref()?;
        let position = transcript.position(transcript.key(message)?)?;
        self.last_edited = Some((key, position));
        Some((key, position))
    }

    /// Edits the latest tool part with `tool` (`editTool`), preserving its ID.
    fn edit_tool(
        &mut self,
        session: &(impl AsRef<str> + ?Sized),
        message: &(impl AsRef<str> + ?Sized),
        tool: &str,
        f: impl FnOnce(&mut SessionMessageAssistantTool),
    ) {
        self.edit_parts(session, message, |assistant, key, _, cached| {
            let wide = assistant.content.len() >= INDEX_PARTS && assistant.time.completed.is_none();
            let mut parts = assistant.content.iter_mut().rev();
            let part = match parts.next() {
                Some(SessionMessageAssistantContentItem::Tool(part)) if part.id == tool => Some(part),
                _ if wide => PartIndex::find_wide_tool(cached, key, &mut assistant.content, tool),
                _ => parts.find_map(|part| match part {
                    SessionMessageAssistantContentItem::Tool(part) if part.id == tool => Some(part),
                    _ => None,
                }),
            };
            if let Some(part) = part {
                f(part);
            }
        });
    }

    pub(crate) fn on_step_started(&mut self, event: &SessionStepStarted) {
        let data = &event.data;
        let session = &data.session_id;
        let started = data.started as f64;
        if self.is_missing(session) || !self.follows(session) {
            return;
        }
        let transcript = self.transcript_mut(session);
        if let Some(SessionMessageInfo::Assistant(existing)) = transcript.get_mut(&data.assistant_message_id.0) {
            existing.agent = data.agent.clone();
            existing.model = data.model.clone();
            existing.retry = None;
            existing.error = None;
            existing.finish = None;
            existing.time.created = started;
            existing.time.first_token = None;
            existing.time.streamed = None;
            existing.time.completed = None;
            self.message_changed(session, &data.assistant_message_id);
            return;
        }
        if let Some(current) = transcript.active_assistant() {
            current.time.completed = Some(event.created);
            let id = current.id.clone();
            self.message_changed(session, &id);
        }
        self.clear_retry(session);
        let assistant = SessionMessageAssistant {
            id: data.assistant_message_id.clone(),
            r#type: tag::Assistant,
            agent: data.agent.clone(),
            model: data.model.clone(),
            metadata: event.metadata.clone(),
            time: SessionMessageAssistantTime { created: started, ..Default::default() },
            ..Default::default()
        };
        self.insert_message(session, SessionMessageInfo::Assistant(assistant));
    }

    pub(crate) fn on_step_first_token(&mut self, event: &SessionStepFirstToken) {
        let created = event.created;
        self.edit_assistant(&event.data.session_id, &event.data.assistant_message_id, |assistant| {
            assistant.time.first_token = Some(created)
        });
    }

    pub(crate) fn on_step_streamed(&mut self, event: &SessionStepStreamed) {
        let created = event.created;
        self.edit_assistant(&event.data.session_id, &event.data.assistant_message_id, |assistant| {
            assistant.time.streamed = Some(created)
        });
    }

    pub(crate) fn on_step_ended(&mut self, event: &SessionStepEnded) {
        let data = &event.data;
        self.edit_parts(&data.session_id, &data.assistant_message_id, |assistant, key, _, cached| {
            if cached.as_ref().is_some_and(|index| index.message == key) {
                *cached = None;
            }
            assistant.time.completed = Some(event.created);
            assistant.finish = Some(data.finish.clone());
            assistant.cost = Some(data.cost);
            assistant.tokens = Some(data.tokens.clone());
        });
    }

    pub(crate) fn on_step_failed(&mut self, event: &SessionStepFailed) {
        let data = &event.data;
        self.edit_parts(&data.session_id, &data.assistant_message_id, |assistant, key, _, cached| {
            if cached.as_ref().is_some_and(|index| index.message == key) {
                *cached = None;
            }
            assistant.time.completed = Some(event.created);
            assistant.finish = Some(SessionMessageAssistantFinish::from(data.finish.as_deref().unwrap_or("error")));
            assistant.error = Some(data.error.clone());
            assistant.retry = None;
            if let (Some(cost), Some(tokens)) = (data.cost, &data.tokens) {
                assistant.cost = Some(cost);
                assistant.tokens = Some(tokens.clone());
            }
        });
    }

    /// A start the snapshot already holds (its `ordinal` counts the message's text parts) is skipped, so a replay
    /// over a fresh page does not show the part twice.
    pub(crate) fn on_text_started(&mut self, session: &SessionID, message: &SessionMessageID, ordinal: i64) {
        self.edit_parts(session, message, |assistant, key, streaming, cached| {
            streaming.insert((key, StreamPart::Text(ordinal)));
            let held = match PartIndex::current(cached, key, assistant) {
                Some(index) => index.text,
                None => assistant
                    .content
                    .iter()
                    .filter(|part| matches!(part, SessionMessageAssistantContentItem::Text(_)))
                    .count(),
            };
            if held as i64 > ordinal {
                return;
            }
            assistant.content.push(SessionMessageAssistantContentItem::Text(SessionMessageAssistantText {
                r#type: tag::Text,
                ..Default::default()
            }));
        });
    }

    pub(crate) fn on_text_ended(&mut self, data: &SessionTextEndedData) {
        self.edit_parts(&data.session_id, &data.assistant_message_id, |assistant, key, streaming, _| {
            streaming.remove(&(key, StreamPart::Text(data.ordinal)));
            if let Some(part) = last_text(assistant) {
                settle_text(&mut part.text, &data.text);
            }
        });
    }

    pub(crate) fn on_reasoning_started(&mut self, event: &SessionReasoningStarted) {
        let data = &event.data;
        self.edit_parts(&data.session_id, &data.assistant_message_id, |assistant, key, streaming, cached| {
            streaming.insert((key, StreamPart::Reasoning(data.ordinal)));
            let held = match PartIndex::current(cached, key, assistant) {
                Some(index) => index.reasoning,
                None => assistant
                    .content
                    .iter()
                    .filter(|part| matches!(part, SessionMessageAssistantContentItem::Reasoning(_)))
                    .count(),
            };
            if held as i64 > data.ordinal {
                return;
            }
            assistant.content.push(SessionMessageAssistantContentItem::Reasoning(SessionMessageAssistantReasoning {
                r#type: tag::Reasoning,
                text: String::new(),
                native: None,
                time: Some(SessionMessageShellTime { created: event.created, completed: None }),
            }));
        });
    }

    pub(crate) fn on_reasoning_ended(&mut self, event: &SessionReasoningEnded) {
        let data = &event.data;
        self.edit_parts(&data.session_id, &data.assistant_message_id, |assistant, key, streaming, _| {
            streaming.remove(&(key, StreamPart::Reasoning(data.ordinal)));
            let Some(reasoning) = last_reasoning(assistant) else { return };
            settle_text(&mut reasoning.text, &data.text);
            reasoning.time = Some(SessionMessageShellTime {
                created: reasoning.time.as_ref().map_or(event.created, |time| time.created),
                completed: Some(event.created),
            });
        });
    }

    pub(crate) fn on_tool_input_started(&mut self, event: &SessionToolInputStarted) {
        let data = &event.data;
        self.edit_parts(&data.session_id, &data.assistant_message_id, |assistant, key, _, cached| {
            let exists = match PartIndex::current(cached, key, assistant) {
                Some(index) => index.tools.contains_key(&data.id),
                None => assistant
                    .content
                    .iter()
                    .any(|part| matches!(part, SessionMessageAssistantContentItem::Tool(tool) if tool.id == data.id)),
            };
            if exists {
                return;
            }
            assistant.content.push(SessionMessageAssistantContentItem::Tool(SessionMessageAssistantTool {
                r#type: tag::Tool,
                id: data.id.clone(),
                name: data.name.clone(),
                executed: None,
                native: None,
                time: SessionMessageAssistantToolTime { created: event.created, ..Default::default() },
                state: SessionMessageAssistantToolState::Streaming(SessionMessageToolStateStreaming {
                    status: tag::Streaming,
                    input: String::new(),
                }),
            }));
        });
    }

    pub(crate) fn on_tool_input_ended(&mut self, data: &SessionToolInputEndedData) {
        self.edit_tool(&data.session_id, &data.assistant_message_id, &data.id, |tool| {
            if let SessionMessageAssistantToolState::Streaming(state) = &mut tool.state {
                state.input.clone_from(&data.text);
            }
        });
    }

    pub(crate) fn on_tool_called(&mut self, event: &SessionToolCalled) {
        let data = &event.data;
        self.edit_tool(&data.session_id, &data.assistant_message_id, &data.id, |tool| {
            tool.time.ran = Some(event.created);
            tool.executed = Some(data.executed);
            tool.state = SessionMessageAssistantToolState::Running(SessionMessageToolStateRunning {
                status: tag::Running,
                input: data.input.clone(),
                metadata: Default::default(),
                data: None,
            });
        });
    }

    pub(crate) fn on_tool_progress(&mut self, data: &SessionToolProgressData) {
        self.edit_tool(&data.session_id, &data.assistant_message_id, &data.id, |tool| {
            if let SessionMessageAssistantToolState::Running(state) = &mut tool.state {
                let (current, next) = (&mut state.metadata, &data.metadata);
                if current.len() == next.len() && current.keys().eq(next.keys()) {
                    for (old, new) in current.values_mut().zip(next.values()) {
                        refresh_progress_value(old, new);
                    }
                } else {
                    current.clone_from(next);
                }
            }
        });
    }

    pub(crate) fn on_tool_success(&mut self, event: &SessionToolSuccess) {
        let data = &event.data;
        let omit = self.omit_file_data;
        self.edit_tool(&data.session_id, &data.assistant_message_id, &data.id, |tool| {
            let SessionMessageAssistantToolState::Running(state) = &mut tool.state else { return };
            let content = project_tool_content(&data.content, omit);
            let metadata = settled_metadata(&mut state.metadata, &data.metadata);
            tool.state = SessionMessageAssistantToolState::Completed(SessionMessageToolStateCompleted {
                status: tag::Completed,
                input: std::mem::take(&mut state.input),
                metadata,
                content,
            });
            tool.executed = Some(data.executed || tool.executed == Some(true));
            tool.time.completed = Some(event.created);
        });
    }

    pub(crate) fn on_tool_failed(&mut self, event: &SessionToolFailed) {
        let data = &event.data;
        let omit = self.omit_file_data;
        self.edit_tool(&data.session_id, &data.assistant_message_id, &data.id, |tool| {
            let running = match &mut tool.state {
                SessionMessageAssistantToolState::Streaming(_) => None,
                SessionMessageAssistantToolState::Running(state) => Some(state),
                _ => return,
            };
            let content = data.content.as_deref().map(|content| project_tool_content(content, omit));
            let error = data.error.clone();
            let (input, metadata) = match running {
                Some(state) => {
                    (std::mem::take(&mut state.input), settled_metadata(&mut state.metadata, &data.metadata))
                }
                None => (Default::default(), data.metadata.clone()),
            };
            tool.state = SessionMessageAssistantToolState::Error(SessionMessageToolStateError {
                status: tag::Error,
                error,
                input,
                metadata,
                content,
            });
            tool.executed = Some(data.executed || tool.executed == Some(true));
            tool.time.completed = Some(event.created);
        });
    }

    pub(crate) fn on_retry_scheduled(&mut self, data: &SessionRetryScheduledData) {
        self.edit_assistant(&data.session_id, &data.assistant_message_id, |assistant| {
            assistant.retry = Some(SessionMessageAssistantRetry {
                attempt: data.attempt,
                at: data.at as f64,
                error: data.error.clone(),
            });
        });
    }

    /// A failed stream can retry after its assistant message has already completed.
    pub(crate) fn clear_retry(&mut self, session: &SessionID) {
        let transcript = self.sessions.get_mut(session).and_then(|session| session.transcript.as_mut());
        let Some(current) = transcript.and_then(|transcript| {
            transcript.items.iter_mut().rev().find_map(|message| match message {
                SessionMessageInfo::Assistant(assistant) => Some(assistant),
                _ => None,
            })
        }) else {
            return;
        };
        if current.retry.take().is_some() {
            let id = current.id.clone();
            self.message_changed(session, &id);
        }
    }

    /// True when a loaded assistant message still has a streaming or running tool.
    pub(crate) fn has_live_tool(&self, session: &SessionID) -> bool {
        self.messages(session).iter().any(|item| {
            let SessionMessageInfo::Assistant(assistant) = item else { return false };
            assistant.content.iter().any(|part| {
                matches!(
                    part,
                    SessionMessageAssistantContentItem::Tool(SessionMessageAssistantTool {
                        state: SessionMessageAssistantToolState::Streaming(_)
                            | SessionMessageAssistantToolState::Running(_),
                        ..
                    })
                )
            })
        })
    }

    pub(crate) fn on_shell_started(&mut self, event: &SessionShellStarted) {
        let shell = &event.data.shell;
        let mut metadata = event.metadata.clone();
        if shell.metadata.get("background") == Some(&Value::Bool(true)) {
            metadata.get_or_insert_default().insert("background".into(), Value::Bool(true));
        }
        let message = SessionMessageShell {
            id: from_event(&event.id),
            r#type: tag::Shell,
            shell_id: shell.id.clone(),
            command: shell.command.clone(),
            status: shell.status.clone(),
            exit: shell.exit.map(SessionMessageShellExit::Number),
            metadata,
            output: None,
            time: SessionMessageShellTime { created: event.created, completed: None },
        };
        self.insert_message(&event.data.session_id, SessionMessageInfo::Shell(message));
    }

    pub(crate) fn on_shell_ended(&mut self, event: &SessionShellEnded) {
        let session = &event.data.session_id;
        let Some(transcript) = self.sessions.get_mut(session).and_then(|session| session.transcript.as_mut()) else {
            return;
        };
        let Some(shell) = transcript.items_mut().iter_mut().rev().find_map(|item| match item {
            SessionMessageInfo::Shell(shell) if shell.shell_id == event.data.shell.id => Some(shell),
            _ => None,
        }) else {
            return;
        };
        shell.status = event.data.shell.status.clone();
        shell.exit = event.data.shell.exit.map(SessionMessageShellExit::Number);
        shell.output = Some(event.data.output.clone());
        shell.time.completed = Some(event.created);
        let id = shell.id.clone();
        self.message_changed(session, &id);
    }

    /// `session.revert.committed`: drops messages at or after the boundary.
    pub(crate) fn revert_messages(&mut self, session: &SessionID, to: &SessionMessageID, effects: &mut Vec<Effect>) {
        let Some(key) = self.sessions.key(session) else { return };
        let record = &mut self.sessions[key];
        let Some(transcript) = record.transcript.as_mut() else { return };
        // Message IDs do not sort in time order (queued prompts keep their admission ID, automation prompts are
        // `msg_aut_*`), so find the boundary itself.
        let Some(position) = transcript.first_id_position(to.as_str()) else {
            if transcript.items().is_empty() {
                return;
            }
            // The boundary isn't loaded, so where the revert cut is unknown: unanchored, the next head read replaces
            // what is loaded.
            (record.anchored, record.cursor, record.cursor_asc) = (Anchor::None, None, false);
            self.invalidate(crate::reads::Read::Session(session.as_str(), crate::reads::SessionRead::Messages));
            effects.push(Effect::Messages(session.clone()));
            self.touch_key(key, Touched::SHAPE);
            return;
        };
        transcript.truncate(position);
        if let Anchor::Prefix(n) = &mut record.anchored {
            *n = (*n).min(position);
        }
        // Short of the tail, the newer cursor names a message the revert removed: what is left reaches the new tail,
        // or nothing is left and the newest page replaces it. A revert past every loaded message also removed the one
        // the older cursor names, so the newest page replaces them too.
        if record.newer.is_some() || (position == 0 && record.cursor.is_some()) {
            record.anchored = Anchor::Prefix(position);
            if position == 0 {
                (record.anchored, record.cursor, record.cursor_asc) = (Anchor::None, None, false);
            }
            self.add_cuts(key, Vec::new());
            self.follow_tail(key, effects);
        }
        self.touch_key(key, Touched::SHAPE);
    }

    /// Applies a streaming delta: it appends to the part it names.
    pub(crate) fn apply_delta(&mut self, delta: Delta<'_>) {
        let text = match delta {
            Delta::Fragment { delta, .. } | Delta::ToolInput { delta, .. } => delta,
            Delta::Compaction { text, .. } => text,
        };
        self.apply_delta_with(delta, |target| target.push_str(text));
    }

    /// One edit for a delta or a consecutive run. The append runs only for an eligible part.
    pub(crate) fn apply_delta_with(&mut self, delta: Delta<'_>, append: impl FnOnce(&mut String)) {
        self.event_seq = None;
        match delta {
            Delta::Fragment { session, message, part: part @ StreamPart::Text(_), .. } => {
                self.append_text(session, message, part, append);
            }
            Delta::Fragment { session, message, part, .. } => {
                self.edit_parts(session, message, |assistant, key, streaming, _| {
                    let text = match part {
                        StreamPart::Text(_) => unreachable!("text deltas have their own branch"),
                        StreamPart::Reasoning(_) => last_reasoning(assistant).map(|p| &mut p.text),
                    };
                    if let Some(text) = text
                        && (!text.is_empty() || streaming.contains(&(key, part)))
                    {
                        append(text);
                    }
                });
            }
            Delta::ToolInput { session, message, tool, .. } => self.edit_tool(session, message, tool, |tool| {
                if let SessionMessageAssistantToolState::Streaming(state) = &mut tool.state {
                    append(&mut state.input);
                }
            }),
            Delta::Compaction { session, .. } => self.on_compaction_delta(session, append),
        }
    }

    /// The live wide assistant already keeps an exact count of text parts. A nonblank part stays
    /// visible on an append, so the renderer need not verify the shape of the entire message.
    fn append_text(&mut self, session: &str, message: &str, part: StreamPart, append: impl FnOnce(&mut String)) {
        let Some((key, position)) = self.edited(session, message) else { return };
        let Some(transcript) = &mut self.sessions[key].transcript else { return };
        let SessionMessageInfo::Assistant(assistant) = &mut transcript.items[position] else { return };
        let message = transcript.keys[position];
        let ordinal = if transcript.parts.as_ref().is_some_and(|cached| cached.message == message) {
            PartIndex::current(&mut transcript.parts, message, assistant)
                .and_then(|index| index.text.checked_sub(1))
        } else {
            None
        };
        let mut address = None;
        if let Some((index, SessionMessageAssistantContentItem::Text(text))) =
            assistant.content.iter_mut().enumerate().rev().find(|(_, item)|
                matches!(item, SessionMessageAssistantContentItem::Text(_)))
            && (!text.text.is_empty() || transcript.streaming.contains(&(message, part)))
        {
            if let Some(ordinal) = ordinal
                && assistant.retry.is_none()
                && assistant.error.is_none()
                && !text.text.trim_start().is_empty()
            {
                address = Some((index, ordinal));
            }
            append(&mut text.text);
        }
        if let Some((index, ordinal)) = address {
            self.touch_text_append(key, message, index, ordinal);
        } else {
            self.touch_message(key, message);
        }
    }

    fn on_compaction_delta(&mut self, session: &str, append: impl FnOnce(&mut String)) {
        let Some(transcript) = self.sessions.get_mut(session).and_then(|session| session.transcript.as_mut()) else {
            return;
        };
        let Some(running) = running_compaction(transcript) else { return };
        let SessionMessageInfo::Compaction(SessionMessageCompaction::Running(current)) =
            &mut transcript.items_mut()[running]
        else {
            return;
        };
        append(&mut current.summary);
        let id = current.id.clone();
        self.message_changed(session, &id);
    }

    pub(crate) fn on_compaction_ended(&mut self, event: &SessionCompactionEnded) {
        let data = &event.data;
        let session = &data.session_id;
        if !self.follows(session) {
            return;
        }
        let transcript = self.transcript_mut(session);
        let completed = |id, time| SessionMessageCompactionCompleted {
            r#type: tag::Compaction,
            id,
            metadata: None,
            time,
            status: tag::Completed,
            reason: data.reason.clone(),
            model: data.model.clone(),
            native: provider_window(data.native.as_ref()),
            summary: data.text.clone(),
            cost: data.cost,
            tokens: data.tokens.clone(),
        };
        if let Some(id) = replace_running_compaction(transcript, |current| {
            let mut next = completed(current.id.clone(), current.time.clone());
            next.metadata = current.metadata.take();
            SessionMessageCompaction::Completed(next)
        }) {
            self.message_changed(session, &id);
            return;
        }
        let item = completed(from_event(&event.id), SessionInboxUserTime { created: event.created });
        self.insert_message(session, SessionMessageInfo::Compaction(SessionMessageCompaction::Completed(item)));
    }

    pub(crate) fn on_compaction_failed(&mut self, event: &SessionCompactionFailed) {
        let data = &event.data;
        let session = &data.session_id;
        if !self.follows(session) {
            return;
        }
        let transcript = self.transcript_mut(session);
        let failed = |id, metadata, time| SessionMessageCompactionFailed {
            r#type: tag::Compaction,
            id,
            metadata,
            time,
            status: tag::Failed,
            reason: data.reason.clone(),
            error: data.error.clone(),
            cost: data.cost,
            tokens: data.tokens.clone(),
        };
        if let Some(id) = replace_running_compaction(transcript, |current| {
            let mut next = failed(current.id.clone(), None, current.time.clone());
            next.metadata = current.metadata.take();
            SessionMessageCompaction::Failed(next)
        }) {
            self.message_changed(session, &id);
            return;
        }
        let id = data.input_id.clone().unwrap_or_else(|| from_event(&event.id));
        let item = failed(id, event.metadata.clone(), SessionInboxUserTime { created: event.created });
        self.insert_message(session, SessionMessageInfo::Compaction(SessionMessageCompaction::Failed(item)));
    }
}

fn replace_running_compaction(
    transcript: &mut Transcript,
    replace: impl FnOnce(&mut SessionMessageCompactionRunning) -> SessionMessageCompaction,
) -> Option<SessionMessageID> {
    let position = running_compaction(transcript)?;
    let row = &mut transcript.items_mut()[position];
    let SessionMessageInfo::Compaction(SessionMessageCompaction::Running(current)) = row else { return None };
    let id = current.id.clone();
    *row = SessionMessageInfo::Compaction(replace(current));
    Some(id)
}

fn running_compaction(transcript: &Transcript) -> Option<usize> {
    transcript
        .items()
        .iter()
        .rposition(|item| matches!(item, SessionMessageInfo::Compaction(SessionMessageCompaction::Running(_))))
}

/// An authoritative completion can replace a much longer streamed fragment.
/// Drop committed pages from that obsolete body instead of retaining them
/// for the rest of the loaded transcript. Normal append/equal completions
/// retain the existing allocation as before.
fn settle_text(current: &mut String, next: &String) {
    if current.len() >= 1024 * 1024 && next.len() <= current.len() / 16 {
        settle_shorter(current, next);
    } else {
        current.clone_from(next);
    }
}

#[cold]
#[inline(never)]
fn settle_shorter(current: &mut String, next: &String) {
    current.clone_from(next);
    current.shrink_to_fit();
}

#[cfg(test)]
#[test]
fn authoritative_shorter_completion_releases_the_obsolete_body() {
    let mut streamed = "x".repeat(4 * 1024 * 1024);
    let final_text = "corrected 🙂".to_owned();
    settle_text(&mut streamed, &final_text);
    assert_eq!(streamed, final_text);
    assert!(streamed.capacity() < 1024);
    let mut ordinary = String::with_capacity(8192);
    ordinary.push_str("small");
    let capacity = ordinary.capacity();
    settle_text(&mut ordinary, &"same size".to_owned());
    assert_eq!(ordinary, "same size");
    assert_eq!(ordinary.capacity(), capacity);
}

fn last_text(assistant: &mut SessionMessageAssistant) -> Option<&mut SessionMessageAssistantText> {
    assistant.content.iter_mut().rev().find_map(|part| match part {
        SessionMessageAssistantContentItem::Text(part) => Some(part),
        _ => None,
    })
}

fn last_reasoning(assistant: &mut SessionMessageAssistant) -> Option<&mut SessionMessageAssistantReasoning> {
    assistant.content.iter_mut().rev().find_map(|part| match part {
        SessionMessageAssistantContentItem::Reasoning(part)
            if part.time.as_ref().is_none_or(|t| t.completed.is_none()) =>
        {
            Some(part)
        }
        _ => None,
    })
}

/// What overtook one head read of a transcript (models M2): the rows events created, each with its event's
/// `durable.seq`, and the durable edits in arrival order. Past [`OVERLAY_LIMIT`] records it overflows: the read then
/// publishes its page alone and reads again.
#[derive(Default)]
pub(crate) struct HeadRead {
    ticket: u64,
    archive_rebase: bool,
    created: Vec<(String, i64)>,
    edits: Vec<Arc<V2Event>>,
    overflowed: bool,
}

impl HeadRead {
    /// Ends the read `ticket` of `session`: its records, while that read is still the current one.
    fn take(state: &mut State, session: &SessionID, ticket: u64) -> Option<Self> {
        state.sessions.get_mut(session)?.head_read.take_if(|read| read.ticket == ticket)
    }

    /// Records a row the event being applied created, with its `durable.seq`.
    fn record_created(&mut self, seq: Option<i64>, id: &str) {
        let Some(seq) = seq else { return };
        if self.room() {
            self.created.push((id.to_owned(), seq));
        }
    }

    /// Index the first observed sequence of each ID for page and prefix lookups. The full creation log still
    /// orders the rows missing from the page, including any later occurrence of an ID.
    fn created_sequences(&self) -> HashMap<&str, i64> {
        let mut sequences = HashMap::with_capacity(self.created.len());
        for (id, seq) in &self.created {
            sequences.entry(id.as_str()).or_insert(*seq);
        }
        sequences
    }

    /// False once overflowed; it then records nothing more.
    fn room(&mut self) -> bool {
        if !self.overflowed && self.created.len() + self.edits.len() >= OVERLAY_LIMIT {
            self.overflowed = true;
            self.created = Vec::new();
            self.edits = Vec::new();
        }
        !self.overflowed
    }
}

/// The session of a durable edit that only changes rows by ID, so replaying it onto a page is safe.
fn edit_session(event: &V2Event) -> Option<&SessionID> {
    Some(match event {
        V2Event::SessionShellEnded(event) => &event.data.session_id,
        V2Event::SessionStepFirstToken(event) => &event.data.session_id,
        V2Event::SessionStepStreamed(event) => &event.data.session_id,
        V2Event::SessionStepEnded(event) => &event.data.session_id,
        V2Event::SessionStepFailed(event) => &event.data.session_id,
        V2Event::SessionTextStarted(event) => &event.data.session_id,
        V2Event::SessionTextEnded(event) => &event.data.session_id,
        V2Event::SessionReasoningStarted(event) => &event.data.session_id,
        V2Event::SessionReasoningEnded(event) => &event.data.session_id,
        V2Event::SessionToolInputStarted(event) => &event.data.session_id,
        V2Event::SessionToolInputEnded(event) => &event.data.session_id,
        V2Event::SessionToolCalled(event) => &event.data.session_id,
        V2Event::SessionToolSuccess(event) => &event.data.session_id,
        V2Event::SessionToolFailed(event) => &event.data.session_id,
        V2Event::SessionRetryScheduled(event) => &event.data.session_id,
        _ => return None,
    })
}

impl State {
    /// The managed bridge confirmed an older prefix behind a cursorless or tagged provisional head.
    /// This is a hint, not a message, and must never create or reset a chat.
    pub(crate) fn history_archive_ready(&mut self, session: &str, effects: &mut Vec<Effect>) {
        self.queue_archive_refresh(session, ArchiveRefresh::Boot, effects);
    }

    fn queue_archive_refresh(&mut self, session: &str, target: ArchiveRefresh, effects: &mut Vec<Effect>) {
        let Some(record) = self.sessions.get_mut(session).filter(|record| {
            record.info.is_some()
                && matches!(&record.life, Life::Known)
                && ((record.anchored == Anchor::Live && record.transcript.is_some()) || record.head_read.is_some())
                && target.matches(record.cursor.as_deref())
                && record.newer.is_none()
                && !record.reattaching
                && record.window_read == 0
        }) else {
            return;
        };
        match record.archive_hint {
            ArchiveHint::None => {}
            ArchiveHint::Handled(prior) if matches!(target, ArchiveRefresh::Named(_)) && target != prior => {}
            _ => return,
        }
        record.archive_hint = ArchiveHint::Waiting(target);
        self.refresh_history_archive(session, effects);
    }

    /// A client that missed the hint can learn the same fact from the rejection of
    /// its exact outstanding managed page. Other HTTP errors are not hints.
    pub(crate) fn stale_history_page(
        &mut self,
        session: &SessionID,
        page: &Page,
        token: u64,
        effects: &mut Vec<Effect>,
    ) {
        let Some(scope) = managed_history_cursor(&page.cursor) else { return };
        if self.sessions.get(session).is_some_and(|record| {
            record.incarnation == page.incarnation
                && record.message_load == Some(token)
                && record.cursor.as_deref() == Some(page.cursor.as_str())
                && record.cursor_asc == page.asc
        }) {
            let target = match scope {
                HistoryScope::Provisional(_) => ArchiveRefresh::Boot,
                HistoryScope::Named(epoch) => ArchiveRefresh::Named(epoch),
            };
            self.queue_archive_refresh(session.as_str(), target, effects);
        }
    }

    pub(crate) fn refresh_history_archive(&mut self, session: &str, effects: &mut Vec<Effect>) {
        let Some(record) = self.sessions.get_mut(session).filter(|record| {
            record.status != Some(SessionStatus::Running)
                && record.newer.is_none()
                && !record.reattaching
                && record.window_read == 0
        }) else {
            return;
        };
        let ArchiveHint::Waiting(target) = record.archive_hint else { return };
        if !target.matches(record.cursor.as_deref()) {
            record.archive_hint = ArchiveHint::Handled(target);
            return;
        }
        record.archive_hint = ArchiveHint::Reading(target);
        record.head_read = None;
        record.reads[crate::reads::SessionRead::Messages].invalidate();
        if !effects.iter().any(|effect| matches!(effect, Effect::Messages(id) if id == &record.id)) {
            effects.push(Effect::Messages(record.id.clone()));
        }
    }

    /// Begins a read of the newest transcript page of the session of `ticket`, opening a log of what overtakes it.
    pub(crate) fn begin_messages(&mut self, ticket: Ticket) -> Head {
        let read = self.token();
        let record = &mut self.sessions[ticket.session()];
        record.head_read = Some(HeadRead {
            ticket: read,
            archive_rebase: matches!(record.archive_hint, ArchiveHint::Reading(_)),
            ..HeadRead::default()
        });
        Head { ticket, session: record.id.clone(), read, incarnation: record.incarnation }
    }

    /// Publishes the newest transcript page read `read` fetched, unless deletion or eviction dropped the read. A
    /// revert ends the window under it, and an order [`State::publish_head`] cannot know, read it again.
    pub(crate) fn complete_messages(
        &mut self,
        head: Head,
        result: Result<HeadPages, Error>,
        effects: &mut Vec<Effect>,
    ) {
        let session = &head.session;
        let read = HeadRead::take(self, session, head.read);
        if let Some(record) = self.sessions.get_mut(session)
            && let ArchiveHint::Reading(target) = record.archive_hint
        {
            let Some(read) = &read else { return };
            if read.archive_rebase
                && (record.status == Some(SessionStatus::Running) || record.window_read != 0 || record.newer.is_some())
            {
                record.archive_hint = if record.newer.is_some() || record.window_read != 0 {
                    ArchiveHint::Handled(target)
                } else {
                    ArchiveHint::Waiting(target)
                };
                record.reads[crate::reads::SessionRead::Messages].invalidate();
                return;
            }
            if read.archive_rebase {
                // Neither a false (still cursorless) reply nor a failed read
                // lets the same retired coordinate space keep asking.
                record.archive_hint = ArchiveHint::Handled(target);
                if result.is_ok() {
                    record.cuts.clear();
                }
            }
        }
        let pages = match result {
            Ok(pages) => pages,
            Err(error) => {
                self.abandon_reattach(session);
                return self.evict_missing(&error);
            }
        };
        let Some(read) = read else { return };
        let reread = self.incarnation(session) != head.incarnation || self.publish_head(session, read, pages);
        if reread {
            self.invalidate_key(head.ticket.key);
            effects.push(Effect::Messages(head.session));
        }
    }

    /// After a failed read of the newest page that `End` started, the page it was to replace is not the tail: it goes,
    /// keeping this client's unsent submissions, and the next read starts over.
    fn abandon_reattach(&mut self, session: &SessionID) {
        let outbox = &self.outbox;
        let Some(record) = self.sessions.get_mut(session).filter(|record| record.reattaching) else { return };
        record.reattaching = false;
        if let Some(transcript) = &mut record.transcript {
            transcript.retain_ids(outbox);
        }
        self.touch(session, Touched::SHAPE);
    }

    /// Upserts one projected message (the `session.model.selected` read), unless a head read dropped the row as older
    /// than its page or the transcript window it was asked in ended (deviation O6-held-message-read).
    pub(crate) fn complete_message(&mut self, session: &SessionID, incarnation: u64, item: SessionMessageInfo) {
        if self.incarnation(session) != incarnation || self.message(session, item.id()).is_none() {
            return;
        }
        let item = self.stored(item);
        self.upsert_message(session, item);
    }

    /// The loaded messages whose tool file data was dropped, by session, for a client that starts showing tool files.
    pub(crate) fn dropped_files(&self) -> Vec<(SessionID, Vec<SessionMessageID>)> {
        self.sessions
            .iter()
            .filter_map(|session| {
                let ids: Vec<_> = session
                    .transcript
                    .as_ref()?
                    .items()
                    .iter()
                    .filter(|message| has_dropped_file_data(message))
                    .map(|message| SessionMessageID(message.id().to_owned()))
                    .collect();
                (!ids.is_empty()).then(|| (session.id.clone(), ids))
            })
            .collect()
    }

    /// Restores content only for tools whose file data was dropped, leaving their live state and other tools alone.
    pub(crate) fn restore_files(&mut self, session: &SessionID, message: &SessionMessageID, item: SessionMessageInfo) {
        let SessionMessageInfo::Assistant(mut fetched) = item else { return };
        if self.omit_file_data {
            return;
        }
        self.edit_assistant(session, message, |assistant| {
            restore_tool_files(&mut assistant.content, &mut fetched.content);
        });
    }

    /// Begins an older-page load of `session` from its cursor, if any, registering it for joiners.
    pub(crate) fn begin_older(&mut self, session: &SessionID) -> Option<(u64, Page)> {
        let key = self.sessions.key(session)?;
        let record = &self.sessions[key];
        let cursor = record.cursor.as_ref()?;
        if record.archive_hint.fences(cursor) && record.newer.is_none() {
            return None;
        }
        let cursor = cursor.clone();
        let token = self.token();
        let record = &mut self.sessions[key];
        // No view reads `messages_loading` (the transcript keeps its own flag), so it logs no change.
        record.loading = true;
        record.message_load = Some(token);
        Some((token, Page { cursor, asc: record.cursor_asc, incarnation: record.incarnation }))
    }

    /// Where a load that read from `page` goes on: `None` while `page` is current, so its pages publish; else from
    /// the cursor a refresh left, `Some(None)` when none is left.
    fn page_moved(&self, session: &SessionID, page: &Page) -> Option<Option<Page>> {
        let record = self.sessions.get(session);
        let current = record.and_then(|session| session.cursor.as_ref());
        let incarnation = self.incarnation(session);
        // Do not prepend a retired page or silently chase the new HEAD for
        // a user gesture made against a retired coordinate space.
        if let Some(scope) = managed_history_cursor(&page.cursor)
            && (current.and_then(|cursor| managed_history_cursor(cursor)) != Some(scope)
                || record.is_some_and(|record| record.archive_hint.fences(&page.cursor) && record.newer.is_none()))
        {
            return Some(None);
        }
        if current == Some(&page.cursor) && incarnation == page.incarnation {
            return None;
        }
        let asc = record.is_some_and(|session| session.cursor_asc);
        Some(current.map(|cursor| Page { cursor: cursor.clone(), asc, incarnation }))
    }

    /// Publishes older pages read from `page`, oldest last in `fetched`, while `page` is current; with `keep`, then
    /// drops the newest pages past it (see [`State::trim`]).
    pub(crate) fn complete_older(&mut self, session: &SessionID, page: &Page, older: Older) -> Option<Option<Page>> {
        let moved = self.page_moved(session, page);
        if moved.is_none() {
            self.prepend_older(session, older);
        }
        moved
    }

    fn prepend_older(&mut self, session: &SessionID, mut older: Older) {
        let omit_files = self.omit_file_data;
        let key = self.sessions.entry(session);
        let record = &mut self.sessions[key];
        let transcript = record.transcript.get_or_insert_default();
        older.fetched.reverse();
        let added = transcript.prepend_missing(older.fetched, |item| prepare_stored(item, omit_files));
        if let Anchor::Prefix(n) = &mut record.anchored {
            *n += added;
        }
        record.cursor = older.next;
        self.add_cuts(key, older.cuts);
        if let Some(keep) = &older.keep {
            self.trim(key, keep, false);
        }
        self.touch_key(key, Touched::SHAPE);
    }

    /// Ends the older-page load `token` of `session`.
    pub(crate) fn end_older(&mut self, session: &SessionID, token: u64) {
        let Some(session) = self.sessions.get_mut(session) else { return };
        session.loading = false;
        session.message_load.take_if(|current| *current == token);
    }
}

/// The managed bridge's cursor has an opt-in coordinate space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryScope {
    Provisional(u128),
    Named(u128),
}

pub(crate) fn managed_history_cursor(cursor: &str) -> Option<HistoryScope> {
    let (offset, scope) = cursor.split_once('.')?;
    let (direction, position) = offset.split_once('_')?;
    if !matches!(direction, "ab" | "aa" | "db" | "da")
        || position.is_empty()
        || !position.bytes().all(|byte| byte.is_ascii_digit())
        || position.parse::<usize>().is_err()
    {
        return None;
    }
    let epoch = scope.get(1..)?;
    if epoch.is_empty() || !epoch.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let epoch = epoch.parse().ok().filter(|epoch| *epoch != 0)?;
    match scope.as_bytes()[0] {
        b'p' => Some(HistoryScope::Provisional(epoch)),
        b'n' => Some(HistoryScope::Named(epoch)),
        _ => None,
    }
}

impl ArchiveRefresh {
    fn matches(self, cursor: Option<&str>) -> bool {
        match (self, cursor, cursor.and_then(managed_history_cursor)) {
            (Self::Boot, None, _) | (Self::Boot, Some(_), Some(HistoryScope::Provisional(_))) => true,
            (Self::Named(expected), Some(_), Some(HistoryScope::Named(epoch))) => expected == epoch,
            _ => false,
        }
    }
}

impl ArchiveHint {
    fn fences(self, cursor: &str) -> bool {
        match self {
            Self::Waiting(target) | Self::Reading(target) => target.matches(Some(cursor)),
            _ => false,
        }
    }
}

/// Where an older-page load reads from: a cursor of the transcript window it began in, and whether its pages list
/// oldest first.
#[derive(Debug, Clone)]
pub(crate) struct Page {
    pub(crate) cursor: String,
    pub(crate) asc: bool,
    pub(crate) incarnation: u64,
}

/// Older pages an older-page load read, oldest last, with their edges, the cursor past the oldest, and the messages the
/// reader shows.
pub(crate) struct Older {
    pub(crate) fetched: Vec<SessionMessageInfo>,
    pub(crate) cuts: Vec<Cut>,
    pub(crate) next: Option<String>,
    pub(crate) keep: Option<Keep>,
}

/// The messages a reader shows, oldest and newest, by ID: a page a load adds drops pages at the other end of the loaded
/// messages only past these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keep {
    pub oldest: String,
    pub newest: String,
}

/// The edge of a page the server listed: a message, and the server's cursor to the messages past it, older or newer.
/// The loaded messages are cut only at these, so the cursor of the cut end lists exactly what was dropped.
#[derive(Debug, Clone)]
pub(crate) struct Cut {
    id: String,
    cursor: String,
    /// The cursor's pages list oldest first.
    asc: bool,
    /// The cursor lists the older messages.
    older: bool,
}

/// The two edges of a page in server order (`asc`: oldest first), with cursors past the oldest and newest message.
pub(crate) fn page_cuts(
    data: &[SessionMessageInfo],
    older: Option<String>,
    newer: Option<String>,
    asc: bool,
) -> Vec<Cut> {
    let (first, last) = (data.first(), data.last());
    let (old, new) = if asc { (first, last) } else { (last, first) };
    let oldest = old.zip(older).map(|(item, cursor)| (item, cursor, true));
    let newest = new.zip(newer).map(|(item, cursor)| (item, cursor, false));
    oldest
        .into_iter()
        .chain(newest)
        .map(|(item, cursor, older)| Cut { id: item.id().to_owned(), cursor, asc, older })
        .collect()
}

/// A read that moves a session's loaded messages away from the tail (see [`crate::driver::Window`]).
#[derive(Debug, Clone)]
pub(crate) struct WindowRead {
    pub(crate) session: SessionID,
    pub(crate) incarnation: u64,
    /// The session's `window_read` while this read is current.
    pub(crate) token: u64,
    /// The newer cursor it reads from, and whether its pages list oldest first; `None` reads a page that replaces the
    /// loaded messages.
    pub(crate) cursor: Option<(String, bool)>,
    /// It reads newest-first pages until one holds a message.
    pub(crate) around: bool,
    pub(crate) keep: Option<Keep>,
}

/// Cuts a session keeps; a long session read many times over holds no more.
const CUT_LIMIT: usize = 64;

impl State {
    /// Remembers the edges of pages just published, keeping those of loaded messages only.
    fn add_cuts(&mut self, key: SessionKey, cuts: Vec<Cut>) {
        let record = &mut self.sessions[key];
        let Some(transcript) = &record.transcript else { return record.cuts.clear() };
        record.cuts.extend(cuts);
        record.cuts.retain(|cut| transcript.contains(&cut.id));
        let over = record.cuts.len().saturating_sub(CUT_LIMIT);
        record.cuts.drain(..over);
    }

    /// Drops whole pages from one end of the loaded messages while they hold more than [`MAX_MESSAGES`], keeping a
    /// page past what the reader shows (`keep`) so a move back does not read it again: the oldest pages (`older`), or
    /// the newest, which stops the window short of the tail.
    fn trim(&mut self, key: SessionKey, keep: &Keep, older: bool) {
        let record = &mut self.sessions[key];
        let Some(transcript) = &mut record.transcript else { return };
        let (Some(first), Some(last)) = (transcript.id_position(&keep.oldest), transcript.id_position(&keep.newest))
        else {
            return;
        };
        let (len, margin) = (transcript.items.len(), PAGE_SIZE as usize);
        if len <= MAX_MESSAGES {
            return;
        }
        let cut = record
            .cuts
            .iter()
            .filter(|cut| cut.older == older)
            .filter_map(|cut| Some((transcript.id_position(&cut.id)?, cut)))
            .filter(
                |(at, _)| if older { *at > 0 && at + margin <= first } else { *at >= last + margin && at + 1 < len },
            )
            .max_by_key(|(at, _)| if older { *at } else { len - at });
        let Some((at, cut)) = cut else { return };
        let cursor = Some(cut.cursor.clone());
        if older {
            transcript.drain_front(at);
            (record.cursor, record.cursor_asc) = (cursor, cut.asc);
            if let Anchor::Prefix(n) = &mut record.anchored {
                *n = n.saturating_sub(at);
            }
        } else {
            transcript.truncate(at + 1);
            record.newer = cursor.map(|cursor| (cursor, cut.asc));
            // A head read in flight would bring the tail back.
            record.head_read = None;
            if let Anchor::Prefix(n) = &mut record.anchored {
                *n = (*n).min(at + 1);
            }
        }
        self.last_edited = None;
        self.add_cuts(key, Vec::new());
    }

    /// Begins a read that moves the window of `session`: the first page, or the next newer one while the window stops
    /// short of the tail. `None` when there is no newer page to read.
    pub(crate) fn begin_window(
        &mut self,
        session: &SessionID,
        window: &Window,
        keep: Option<Keep>,
    ) -> Option<WindowRead> {
        let cursor = match window {
            Window::Newer => Some(self.sessions.get(session)?.newer.clone()?),
            _ => None,
        };
        let token = self.token();
        let record = self.sessions.get_mut(session)?;
        record.window_read = token;
        let around = matches!(window, Window::Around(_));
        Some(WindowRead { session: session.clone(), incarnation: record.incarnation, token, cursor, around, keep })
    }

    /// Whether the window read `token` of `session` is still current: `End`, a later window read or a cancel ends it.
    pub(crate) fn window_current(&self, session: &SessionID, token: u64) -> bool {
        self.sessions.get(session).is_some_and(|record| record.window_read == token)
    }

    /// Whether a page of the window read `read` publishes: `End`, a later window read, a cancel or a newer page that
    /// moved the window since ends it.
    pub(crate) fn window_applies(&self, read: &WindowRead) -> bool {
        self.sessions.get(&read.session).is_some_and(|record| {
            record.incarnation == read.incarnation
                && record.window_read == read.token
                && read.cursor.as_ref().is_none_or(|cursor| record.newer.as_ref() == Some(cursor))
        })
    }

    /// Ends the window read of `session` in flight, if any: it publishes nothing.
    pub(crate) fn cancel_window(&mut self, session: &SessionID) {
        if let Some(record) = self.sessions.get_mut(session) {
            record.window_read = 0;
        }
    }

    /// Publishes a page `read` fetched, unless the window moved meanwhile. The first page replaces the loaded messages,
    /// unless it holds the whole session; a newer page joins the window and drops its oldest pages past `keep`. A
    /// short page reaches the newest message: the window follows the tail again from a head read, which also brings
    /// what live events added meanwhile.
    pub(crate) fn complete_window(
        &mut self,
        read: WindowRead,
        page: SessionMessagesResponse,
        effects: &mut Vec<Effect>,
    ) {
        let session = &read.session;
        let Some(key) = self.sessions.key(session).filter(|_| self.window_applies(&read)) else { return };
        let record = &mut self.sessions[key];
        record.window_read = 0;
        let asc = !read.around && read.cursor.as_ref().is_none_or(|(_, asc)| *asc);
        let (older, newer) = (page.cursor.previous.flatten(), page.cursor.next.flatten());
        let (older, newer) = if asc { (older, newer) } else { (newer, older) };
        // The page around a message keeps the window short of the tail even when it is the newest page: a newer read
        // then finds nothing and reads the tail again, with what live events added meanwhile.
        let full = read.around || page.data.len() >= PAGE_SIZE as usize;
        let mut data = page.data;
        let cuts = page_cuts(&data, older.clone(), newer.clone(), asc);
        if read.cursor.is_none() && !full {
            // The page is the whole session: what it holds before the loaded messages is their older history.
            if asc {
                data.reverse();
            }
            return self.prepend_older(session, Older { fetched: data, cuts, next: None, keep: None });
        }
        // Prepare newest first as before, without reversing a page already in publication order.
        let prepare = |item: &mut SessionMessageInfo| prepare_stored(item, self.omit_file_data);
        if asc {
            data.iter_mut().rev().for_each(prepare);
        } else {
            data.iter_mut().for_each(prepare);
            data.reverse();
        }
        let record = &mut self.sessions[key];
        let transcript = record.transcript.get_or_insert_default();
        if read.cursor.is_none() {
            transcript.replace(data);
            transcript.streaming.clear();
            // The first page has nothing older; the page around a message keeps the cursor past its oldest.
            let cursor = older.filter(|_| read.around);
            (record.cursor, record.cursor_asc, record.anchored, record.head_read) = (cursor, false, Anchor::Live, None);
            record.cuts.clear();
        } else {
            for item in data {
                transcript.append(item);
            }
        }
        record.newer = newer.filter(|_| full).map(|cursor| (cursor, asc));
        self.last_edited = None;
        self.add_cuts(key, cuts);
        if let Some(keep) = &read.keep {
            self.trim(key, keep, true);
        }
        if self.sessions[key].newer.is_none() {
            // What the window holds is where the server placed it; rows events add from now on follow a gap the head
            // read closes.
            let record = &mut self.sessions[key];
            record.anchored =
                Anchor::Prefix(record.transcript.as_ref().map_or(0, |transcript| transcript.items().len()));
            self.follow_tail(key, effects);
        }
        self.touch_key(key, Touched::SHAPE);
    }

    /// Reads the newest page of `key`'s session again, now that its window follows the tail: the read adds what the
    /// window missed while it stopped short of it.
    fn follow_tail(&mut self, key: SessionKey, effects: &mut Vec<Effect>) {
        let record = &mut self.sessions[key];
        record.newer = None;
        record.reads[crate::reads::SessionRead::Messages].invalidate();
        effects.push(Effect::Messages(record.id.clone()));
    }

    /// Returns a window that stops short of the tail to the newest page (`End`), from one head read that replaces it.
    /// A window read still in flight (`Home`, the Timeline's page) ends too, so it cannot land after.
    pub(crate) fn reattach(&mut self, session: &SessionID, effects: &mut Vec<Effect>) {
        let Some(key) = self.sessions.key(session) else { return };
        let record = &mut self.sessions[key];
        record.window_read = 0;
        if record.newer.is_none() && !record.reattaching {
            return;
        }
        (record.anchored, record.cursor, record.cursor_asc, record.reattaching) = (Anchor::None, None, false, true);
        record.cuts.clear();
        self.follow_tail(key, effects);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plain_inbox_refresh_keeps_key_and_invalidates_earlier_part_state() {
        let mut item: SessionInboxInfo = serde_json::from_value(serde_json::json!({
            "id":"user", "sessionID":"ses", "type":"user", "delivery":"queue",
            "time":{"created":1}, "payload":{"text":"x".repeat(65536)},
        })).unwrap();
        let mut transcript = Transcript::default();
        transcript.append(crate::inbox::row(&item).unwrap());
        let key = transcript.key("user").unwrap();
        transcript.parts = Some(Box::new(PartIndex::new(key)));
        transcript.streaming.insert((key, StreamPart::Text(0)));
        let SessionInboxInfo::User(user) = &mut item else { panic!("user fixture") };
        user.time.created = -0.0;
        user.payload.text.pop();
        user.payload.text.push('z');
        assert_eq!(transcript.refresh_plain_inbox(user), Some(key));
        assert!(transcript.parts.is_none());
        assert!(!transcript.streaming.contains(&(key, StreamPart::Text(0))));
        let Some(SessionMessageInfo::User(current)) = transcript.get("user") else { panic!("user row") };
        assert_eq!(current.time.created.to_bits(), (-0.0f64).to_bits());
        assert_eq!(current.text, user.payload.text);
        // Explicit empty optional fields are not equivalent to absent fields.
        user.payload.metadata = Some(Default::default());
        assert_eq!(transcript.refresh_plain_inbox(user), None);
        assert!(matches!(transcript.get("user"), Some(SessionMessageInfo::User(row)) if row.metadata.is_none()));
    }

    use super::*;

    #[test]
    fn wide_live_part_index_preserves_duplicates_and_replacement() {
        use serde_json::{Value, json};
        let (mut state, session) = (State::default(), SessionID::from("ses_parts"));
        state.remember(SessionInfo { id: session.clone(), ..Default::default() });
        let event = |kind: &str, seq: usize, extra: Value| {
            let mut data = json!({"sessionID":"ses_parts","assistantMessageID":"msg_parts"});
            data.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<V2Event>(json!({
                "id":format!("evt_{seq}"),"created":seq,"type":kind,
                "durable":{"aggregateID":"ses_parts","seq":seq,"version":1},"data":data
            })).unwrap()
        };
        let mut seq = 1;
        let mut apply = |state: &mut State, kind: &str, data: Value| {
            state.apply(&event(kind, seq, data), &mut Vec::new());
            seq += 1;
        };
        apply(&mut state, "session.step.started", json!({
            "agent":"build","model":{"providerID":"p","id":"m"},"started":1
        }));
        for i in 0..INDEX_PARTS+16 {
            apply(&mut state, "session.tool.input.started", json!({"id":format!("call_{i}"),"name":"read_file"}));
            apply(&mut state, "session.tool.called", json!({"id":format!("call_{i}"),"input":{},"executed":true}));
        }
        apply(&mut state, "session.text.started", json!({"ordinal":0}));
        apply(&mut state, "session.text.started", json!({"ordinal":0}));
        apply(&mut state, "session.reasoning.started", json!({"ordinal":0}));
        apply(&mut state, "session.reasoning.started", json!({"ordinal":0}));
        let transcript = state.transcript(&session).unwrap();
        let index = transcript.parts.as_ref().expect("wide live assistant indexed");
        assert_eq!((index.text, index.reasoning), (1, 1));
        let SessionMessageInfo::Assistant(assistant) = transcript.get("msg_parts").unwrap() else { panic!() };
        assert_eq!(assistant.content.len(), INDEX_PARTS + 18);
        // Snapshot duplicates keep the latest matching tool, even after a same-ID row replacement.
        let mut replacement = assistant.clone();
        let SessionMessageAssistantContentItem::Tool(mut duplicate) = replacement.content[0].clone() else { panic!() };
        duplicate.executed = None;
        replacement.content.insert(3, SessionMessageAssistantContentItem::Tool(duplicate));
        state.transcript_mut(&session).upsert(SessionMessageInfo::Assistant(replacement));
        assert!(state.transcript(&session).unwrap().parts.is_none());
        apply(&mut state, "session.tool.input.started", json!({"id":"call_0","name":"ignored duplicate"}));
        apply(&mut state, "session.tool.called", json!({"id":"call_0","input":{"chosen":true},"executed":true}));
        let transcript = state.transcript(&session).unwrap();
        let SessionMessageInfo::Assistant(assistant) = transcript.get("msg_parts").unwrap() else { panic!() };
        assert_eq!(assistant.content.len(), INDEX_PARTS + 19);
        let SessionMessageAssistantContentItem::Tool(first) = &assistant.content[0] else { panic!() };
        let SessionMessageAssistantContentItem::Tool(last) = &assistant.content[3] else { panic!() };
        let SessionMessageAssistantToolState::Running(first) = &first.state else { panic!() };
        let SessionMessageAssistantToolState::Running(last) = &last.state else { panic!() };
        assert!(!first.input.contains_key("chosen"));
        assert_eq!(last.input.get("chosen"), Some(&Value::Bool(true)));
        assert!(transcript.parts.is_some());
        apply(&mut state, "session.step.ended", json!({
            "finish":"stop","cost":0,"tokens":TokenUsageInfo::default()
        }));
        assert!(state.transcript(&session).unwrap().parts.is_none());
        // Late edits to a completed assistant retain the old linear semantics, without indexing it again.
        apply(&mut state, "session.tool.called", json!({"id":"call_0","input":{},"executed":true}));
        assert!(state.transcript(&session).unwrap().parts.is_none());
    }

    /// `End` ends a `Home` still in flight, and a revert that removes the page a window stops at returns it to the
    /// tail, from a head read.
    #[test]
    fn end_and_a_revert_return_a_window_to_the_tail() {
        let (mut state, session) = (State::default(), SessionID::from("ses_a"));
        state.transcript_mut(&session).append(message("tail"));
        let page = |ids: &mut dyn Iterator<Item = usize>| -> SessionMessagesResponse {
            let data: Vec<_> = ids.map(|n| message(&format!("m{n:03}"))).collect();
            SessionMessagesResponse {
                data,
                cursor: SessionMessagesResponseCursor { next: Some(Some("c".into())), previous: None },
            }
        };
        let home = state.begin_window(&session, &Window::First, None).unwrap();
        state.reattach(&session, &mut Vec::new());
        state.complete_window(home, page(&mut (0..60)), &mut Vec::new());
        assert!(state.message(&session, "tail").is_some() && !state.has_newer_messages(&session));
        let home = state.begin_window(&session, &Window::First, None).unwrap();
        state.complete_window(home, page(&mut (0..60)), &mut Vec::new());
        assert!(state.beyond_tail(&session));
        let mut effects = Vec::new();
        state.revert_messages(&session, &SessionMessageID("m030".into()), &mut effects);
        assert!(!state.beyond_tail(&session) && matches!(effects[..], [Effect::Messages(_)]));
        assert_eq!(state.messages(&session).len(), 30);
    }

    /// A revert past every loaded message at the tail also removed the one the older cursor names: the tail is read again.
    #[test]
    fn a_revert_past_the_loaded_messages_drops_the_older_cursor() {
        let (mut state, session, mut effects) = (State::default(), SessionID::from("ses_a"), Vec::new());
        state.transcript_mut(&session).append(message("m050"));
        state.sessions.get_mut(&session).unwrap().cursor = Some("c".into());
        state.revert_messages(&session, &SessionMessageID("m040".into()), &mut effects);
        assert!(!state.has_more_messages(&session) && matches!(effects[..], [Effect::Messages(_)]));
    }

    fn archive_hint(session: &str, hint: &str) -> V2Event {
        serde_json::from_value(serde_json::json!({
            "id": hint, "type": "proteus.history.archive_ready", "data": { "sessionID": session }
        }))
        .unwrap()
    }

    fn archive_session() -> (State, SessionID, Ticket) {
        let (mut state, session) = (State::default(), SessionID::from("ses_cold"));
        state.remember(SessionInfo { id: session.clone(), ..Default::default() });
        state.transcript_mut(&session).append(message("same"));
        let key = state.sessions.key(&session).unwrap();
        state.sessions[key].anchored = Anchor::Live;
        (
            state,
            session,
            Ticket { key: crate::reads::ReadKey::Session(key, crate::reads::SessionRead::Messages), token: 1 },
        )
    }

    #[test]
    fn archive_hint_installs_fresh_cursor_even_when_head_ids_overlap() {
        let (mut state, session, ticket) = archive_session();
        let key = state.transcript(&session).unwrap().key("same").unwrap();
        let stale = state.begin_messages(ticket);
        let mut effects = Vec::new();
        let event = archive_hint(session.as_str(), "evt_archive");
        state.apply(&event, &mut effects);
        state.apply(&event, &mut effects);
        assert!(matches!(&effects[..], [Effect::Messages(id)] if id == &session));
        let pages = |next| HeadPages { data: vec![message("same")], next, previous: None, refreshed: HashMap::new() };
        state.complete_messages(stale, Ok(pages(None)), &mut effects);
        let head = state.begin_messages(ticket);
        state.complete_messages(head, Ok(pages(Some("db_12".into()))), &mut effects);
        assert_eq!(state.older_messages(&session), Some(("db_12", false)));
        assert_eq!(state.transcript(&session).unwrap().key("same"), Some(key));
        state.apply(&archive_hint(session.as_str(), "evt_different"), &mut effects);
        assert_eq!(effects.len(), 1);
    }

    #[test]
    fn archive_hint_waits_for_idle_and_ignores_other_or_detached_sessions() {
        let (mut state, session, ticket) = archive_session();
        let mut effects = Vec::new();
        state.apply(&archive_hint("ses_foreign", "evt_foreign"), &mut effects);
        assert!(state.sessions.get("ses_foreign").is_none());
        let event = archive_hint(session.as_str(), "evt_archive");
        state.sessions.get_mut(&session).unwrap().newer = Some(("da_5".into(), false));
        state.apply(&event, &mut effects);
        assert!(state.sessions.get(&session).unwrap().archive_hint == ArchiveHint::None);
        state.sessions.get_mut(&session).unwrap().newer = None;
        state.set_status(&session, SessionStatus::Running);
        state.apply(&event, &mut effects);
        assert!(effects.is_empty());
        assert!(state.sessions.get(&session).unwrap().archive_hint == ArchiveHint::Waiting(ArchiveRefresh::Boot));
        state.set_status(&session, SessionStatus::Idle);
        state.refresh_history_archive(session.as_str(), &mut effects);
        let fresh = state.begin_messages(ticket);
        state.set_status(&session, SessionStatus::Running);
        state.complete_messages(
            fresh,
            Ok(HeadPages {
                data: vec![message("new")],
                next: Some("db_3".into()),
                previous: None,
                refreshed: HashMap::new(),
            }),
            &mut effects,
        );
        assert!(state.message(&session, "same").is_some());
        assert!(state.message(&session, "new").is_none());
        assert!(!state.has_more_messages(&session));
    }

    #[test]
    fn archive_hint_fences_the_first_head_before_any_transcript_was_loaded() {
        let (mut state, session, ticket) = archive_session();
        let record = state.sessions.get_mut(&session).unwrap();
        record.transcript = None;
        record.anchored = Anchor::None;
        let stale = state.begin_messages(ticket);
        let mut effects = Vec::new();
        state.apply(&archive_hint(session.as_str(), "evt_during_first_head"), &mut effects);
        state.complete_messages(
            stale,
            Ok(HeadPages { data: vec![message("provisional")], next: None, previous: None, refreshed: HashMap::new() }),
            &mut effects,
        );
        assert!(state.transcript(&session).is_none());
        assert!(matches!(&effects[..], [Effect::Messages(id)] if id == &session));
        let fresh = state.begin_messages(ticket);
        state.complete_messages(
            fresh,
            Ok(HeadPages {
                data: vec![message("confirmed")],
                next: Some("db_5".into()),
                previous: None,
                refreshed: HashMap::new(),
            }),
            &mut effects,
        );
        assert!(state.message(&session, "confirmed").is_some());
        assert_eq!(state.older_messages(&session), Some(("db_5", false)));
    }

    #[test]
    fn a_cursorless_archive_reply_does_not_loop_on_distinct_hint_ids() {
        let (mut state, session, ticket) = archive_session();
        let mut effects = Vec::new();
        state.apply(&archive_hint(session.as_str(), "evt_once"), &mut effects);
        let head = state.begin_messages(ticket);
        state.complete_messages(
            head,
            Ok(HeadPages { data: vec![message("same")], next: None, previous: None, refreshed: HashMap::new() }),
            &mut effects,
        );
        assert!(!state.has_more_messages(&session));
        state.apply(&archive_hint(session.as_str(), "evt_distinct"), &mut effects);
        assert_eq!(effects.len(), 1);
    }

    #[test]
    fn retired_provisional_page_neither_prepends_nor_retries_a_confirmed_cursor() {
        let (mut state, session, ticket) = archive_session();
        state.sessions.get_mut(&session).unwrap().cursor = Some("db_3.p7".into());
        let (token, old) = state.begin_older(&session).unwrap();
        state.sessions.get_mut(&session).unwrap().cursor = Some("db_2.p7".into());
        assert_eq!(state.page_moved(&session, &old).flatten().unwrap().cursor, "db_2.p7");
        state.sessions.get_mut(&session).unwrap().cursor = Some("db_3.p7".into());
        let mut effects = Vec::new();
        state.stale_history_page(&session, &old, token + 1, &mut effects);
        assert!(effects.is_empty());
        state.apply(&archive_hint(session.as_str(), "evt_new_head"), &mut effects);
        assert!(state.begin_older(&session).is_none());
        let page = || Older { fetched: vec![message("old")], cuts: vec![], next: None, keep: None };
        assert!(matches!(state.complete_older(&session, &old, page()), Some(None)));
        let head = state.begin_messages(ticket);
        state.complete_messages(
            head,
            Ok(HeadPages {
                data: vec![message("same")],
                next: Some("db_18.n8".into()),
                previous: None,
                refreshed: HashMap::new(),
            }),
            &mut effects,
        );
        assert!(matches!(state.complete_older(&session, &old, page()), Some(None)));
        assert!(state.message(&session, "old").is_none());
        assert_eq!(state.older_messages(&session), Some(("db_18.n8", false)));
    }

    #[test]
    fn failed_archive_head_does_not_disable_a_still_valid_provisional_page() {
        let (mut state, session, ticket) = archive_session();
        state.sessions.get_mut(&session).unwrap().cursor = Some("db_3.p7".into());
        let mut effects = Vec::new();
        state.apply(&archive_hint(session.as_str(), "evt_failed"), &mut effects);
        assert!(state.begin_older(&session).is_none());
        let head = state.begin_messages(ticket);
        state.complete_messages(
            head,
            Err(Arc::new(opencode_api::error::Error::Transport("offline".into()))),
            &mut effects,
        );
        let (_, current) = state.begin_older(&session).unwrap();
        let page = Older { fetched: vec![message("older")], cuts: vec![], next: None, keep: None };
        assert!(state.complete_older(&session, &current, page).is_none());
        assert!(state.message(&session, "older").is_some());
        state.apply(&archive_hint(session.as_str(), "evt_duplicate"), &mut effects);
        assert_eq!(effects.len(), 1);
    }

    #[test]
    fn named_retirement_coalesces_by_epoch_and_fences_an_old_success_while_active() {
        let (mut state, session, ticket) = archive_session();
        state.sessions.get_mut(&session).unwrap().cursor = Some("db_3.n8".into());
        // Boot already succeeded. A named source can still need its own repair.
        state.sessions.get_mut(&session).unwrap().archive_hint = ArchiveHint::Handled(ArchiveRefresh::Boot);
        let (token, old) = state.begin_older(&session).unwrap();
        state.sessions.get_mut(&session).unwrap().cursor = Some("db_2.n8".into());
        assert_eq!(state.page_moved(&session, &old).flatten().unwrap().cursor, "db_2.n8");
        state.sessions.get_mut(&session).unwrap().cursor = Some("db_3.n8".into());
        state.set_status(&session, SessionStatus::Running);
        let mut effects = Vec::new();
        state.stale_history_page(&session, &old, token, &mut effects);
        assert!(effects.is_empty());
        let page = || Older { fetched: vec![message("retired")], cuts: vec![], next: None, keep: None };
        assert!(matches!(state.complete_older(&session, &old, page()), Some(None)));
        assert!(state.message(&session, "same").is_some());
        state.set_status(&session, SessionStatus::Idle);
        state.refresh_history_archive(session.as_str(), &mut effects);
        assert!(matches!(effects.as_slice(), [Effect::Messages(id)] if id == &session));
        // The real driver drains the prior turn's effect before beginning its read.
        effects.clear();
        let head = state.begin_messages(ticket);
        state.complete_messages(
            head,
            Ok(HeadPages {
                data: vec![message("same")],
                next: Some("db_8.n9".into()),
                previous: None,
                refreshed: HashMap::new(),
            }),
            &mut effects,
        );
        assert!(matches!(state.complete_older(&session, &old, page()), Some(None)));
        let (token, current) = state.begin_older(&session).unwrap();
        state.stale_history_page(&session, &current, token, &mut effects);
        assert!(matches!(effects.as_slice(), [Effect::Messages(id)] if id == &session));
        effects.clear();
        let head = state.begin_messages(ticket);
        state.complete_messages(
            head,
            Ok(HeadPages {
                data: vec![message("same")],
                next: Some("db_8.n9".into()),
                previous: None,
                refreshed: HashMap::new(),
            }),
            &mut effects,
        );
        // A false recovery does not lead to polling or forbid explicit reads of a valid token.
        let (token, current) = state.begin_older(&session).unwrap();
        state.stale_history_page(&session, &current, token, &mut effects);
        assert!(effects.is_empty());
        assert!(matches!(
            state.sessions.get(&session).unwrap().archive_hint,
            ArchiveHint::Handled(ArchiveRefresh::Named(9))
        ));
    }

    fn message(id: &str) -> SessionMessageInfo {
        serde_json::from_value(serde_json::json!({ "id": id, "type": "user", "text": "", "time": { "created": 1 } }))
            .unwrap()
    }

    #[test]
    fn publishing_a_cold_head_reuses_decoded_rows_and_keeps_the_first_duplicate() {
        let session = SessionID("s".to_owned());
        let mut state = State::default();
        let mut data = Vec::with_capacity(64);
        data.extend((0..60).rev().map(|index| message(&format!("item-{index}"))));
        let SessionMessageInfo::User(last) = &mut data[0] else { unreachable!() };
        last.text = "newest copy".to_owned();
        data.push(message("item-59"));
        let storage = data.as_ptr();
        let reread = state.publish_head(
            &session,
            HeadRead::default(),
            HeadPages { data, next: Some("older".to_owned()), previous: None, refreshed: HashMap::new() },
        );
        assert!(!reread);
        let transcript = state.transcript(&session).unwrap();
        assert_eq!(transcript.items().as_ptr(), storage);
        assert_eq!(transcript.items().len(), 60);
        assert_eq!(transcript.items()[0].id(), "item-0");
        let Some(SessionMessageInfo::User(last)) = transcript.get("item-59") else { panic!() };
        assert_eq!(last.text, "newest copy");
        assert!(state.has_more_messages(&session));
    }

    #[test]
    fn publishing_a_changed_head_moves_prepared_local_rows_with_their_keys() {
        let session = SessionID("s".to_owned());
        let mut state = State::default();
        let mut input = message("pending");
        let SessionMessageInfo::User(user) = &mut input else { unreachable!() };
        user.text = "draft ".repeat(1024);
        let bytes = user.text.as_ptr();
        let transcript = state.transcript_mut(&session);
        transcript.append(message("old"));
        transcript.append(input);
        let key = transcript.key("pending").unwrap();
        state.outbox.insert("pending".to_owned());
        let reread = state.publish_head(
            &session,
            HeadRead::default(),
            HeadPages {
                data: vec![message("new"), message("anchor")],
                next: None,
                previous: None,
                refreshed: HashMap::new(),
            },
        );
        assert!(!reread);
        let transcript = state.transcript(&session).unwrap();
        assert_eq!(
            transcript.items().iter().map(SessionMessageInfo::id).collect::<Vec<_>>(),
            ["anchor", "new", "pending"]
        );
        assert_eq!(transcript.key("pending"), Some(key));
        let Some(SessionMessageInfo::User(user)) = transcript.by_key(key) else { panic!() };
        assert_eq!(user.text.as_ptr(), bytes);
    }

    /// A message keeps its key while it stays, also through a reload of its page, so its rows stay; a key that left
    /// is never given to another message.
    #[test]
    fn keys_follow_their_messages() {
        let mut transcript = Transcript::default();
        for id in ["a", "b", "c"] {
            transcript.append(message(id));
        }
        let [a, b, c] = ["a", "b", "c"].map(|id| transcript.key(id).unwrap());
        transcript.remove("a");
        assert_eq!(transcript.prepend_missing(vec![message("z")], |_| {}), 1);
        let z = transcript.key("z").unwrap();
        transcript.replace(vec![message("b"), message("d"), message("c")]);
        assert_eq!((transcript.key("b"), transcript.key("c")), (Some(b), Some(c)));
        let d = transcript.key("d").unwrap();
        assert!(![a, b, c, z].contains(&d));
        assert_eq!((transcript.position(a), transcript.position(z)), (None, None));
        for (position, key) in transcript.keys().iter().enumerate() {
            assert_eq!(transcript.position(*key), Some(position));
        }
    }

    #[test]
    fn readmitted_ids_keep_their_bindings_across_reorder_and_append() {
        let mut transcript = Transcript::default();
        let ids = ["row-a", "row-b", "row-c", "row-d", "row-e", "row-f"];
        transcript.replace(ids.map(message).to_vec());
        transcript.index.reserve(1);
        let keys = ids.map(|id| transcript.key(id).unwrap());
        let bindings = ids.map(|id| transcript.index.get_key_value(id).unwrap().0.as_ptr());
        transcript.replace(ids.into_iter().rev().map(message).collect());
        for (at, id) in ids.iter().enumerate() {
            assert_eq!(transcript.position(keys[at]), Some(ids.len() - at - 1));
            assert_eq!(transcript.key(id), Some(keys[at]));
            assert_eq!(transcript.index.get_key_value(*id).unwrap().0.as_ptr(), bindings[at]);
        }
        transcript.replace(ids.into_iter().chain(["row-new"]).map(message).collect());
        for (at, id) in ids.iter().enumerate() {
            assert_eq!(transcript.position(keys[at]), Some(at));
            assert_eq!(transcript.key(id), Some(keys[at]));
            assert_eq!(transcript.index.get_key_value(*id).unwrap().0.as_ptr(), bindings[at]);
        }
        assert_eq!(transcript.first_id_position("row-new"), Some(ids.len()));
        transcript.index.reserve(1);
        transcript.replace(ids.into_iter().chain(["row-new", "row-a"]).map(message).collect());
        assert_eq!(transcript.first_id_position("row-a"), Some(0));
        assert_eq!(transcript.key("row-a"), transcript.keys().last().copied());
        assert_eq!(transcript.position(keys[0]), Some(0));
        let duplicate = ids.into_iter().chain(["row-a"]).map(message).collect();
        transcript.replace(duplicate);
        assert_eq!(transcript.key("row-new"), None);
        assert_eq!(transcript.first_id_position("row-a"), Some(0));
        assert_eq!(transcript.key("row-a"), transcript.keys().last().copied());
        assert_eq!(transcript.position(keys[0]), None);
    }

    #[test]
    fn readmitted_prefix_keeps_keys_when_the_tail_reorders_and_duplicates() {
        let mut transcript = Transcript::default();
        transcript.replace(["a", "b", "c", "d", "e"].map(message).to_vec());
        let [a, b, c, d, e] = ["a", "b", "c", "d", "e"].map(|id| transcript.key(id).unwrap());
        transcript.replace(["a", "b", "new", "c", "a"].map(message).to_vec());
        assert_eq!(&transcript.keys()[..2], &[a, b]);
        assert_eq!(transcript.position(c), Some(3));
        assert_eq!((transcript.position(d), transcript.position(e)), (None, None));
        assert_eq!(transcript.first_id_position("a"), Some(0));
        assert_eq!(transcript.key("a"), transcript.keys().last().copied());
        assert_ne!(transcript.key("a"), Some(a));
    }

    #[test]
    fn paging_bounds_positions_even_with_a_long_lived_message() {
        let mut transcript = Transcript::default();
        transcript.append(message("anchor"));
        let anchor = transcript.key("anchor").unwrap();
        let page: Vec<_> = (0..PAGE_SIZE).map(|i| message(&format!("page-{i}"))).collect();
        let mut previous = anchor;
        for _ in 0..100 {
            assert_eq!(transcript.prepend_missing(page.clone(), |_| {}), page.len());
            let key = transcript.keys()[0];
            assert!(key > previous);
            assert_eq!(transcript.position(anchor), Some(page.len()));
            transcript.drain_front(page.len());
            assert_eq!(transcript.position(key), None);
            assert_eq!(transcript.position(anchor), Some(0));
            previous = key;
        }
        assert!(transcript.positions.recent.len() <= 4 * MAX_MESSAGES);
        assert_eq!(transcript.positions.older.len(), 1);
        transcript.replace(vec![message("new"), message("anchor")]);
        assert_eq!(transcript.key("anchor"), Some(anchor));
        assert_eq!(transcript.position(anchor), Some(1));
        transcript.truncate(1);
        assert!(transcript.positions.older.is_empty());
        assert_eq!(transcript.position(anchor), None);
        assert_eq!(transcript.position(previous), None);
    }

    #[test]
    fn older_rows_restore_an_unindexed_duplicate_survivor() {
        let mut transcript = Transcript::default();
        transcript.replace(vec![message("duplicate"), message("duplicate"), message("tail")]);
        let [first, second, _] = <[MessageKey; 3]>::try_from(transcript.keys()).unwrap();
        assert_eq!(transcript.key("duplicate"), Some(second));
        transcript.truncate(1);
        assert_eq!(transcript.key("duplicate"), None);
        assert_eq!(transcript.prepend_missing(vec![], |_| {}), 0);
        assert_eq!(transcript.key("duplicate"), Some(first));
    }

    #[test]
    fn delivered_messages_keep_keys_and_restore_incomplete_bindings() {
        let mut transcript = Transcript::default();
        transcript.replace(["queued", "assistant", "tool"].map(message).to_vec());
        let [queued, assistant, tool] = <[MessageKey; 3]>::try_from(transcript.keys()).unwrap();
        assert_eq!(transcript.move_last("queued"), Some(0));
        assert_eq!(transcript.move_last("queued"), Some(2));
        assert_eq!(transcript.keys(), [assistant, tool, queued]);
        for (position, id) in ["assistant", "tool", "queued"].into_iter().enumerate() {
            assert_eq!(transcript.position(transcript.key(id).unwrap()), Some(position));
        }

        transcript.replace(["other", "duplicate", "duplicate", "later"].map(message).to_vec());
        let survivor = transcript.keys()[1];
        transcript.truncate(2);
        assert_eq!(transcript.key("duplicate"), None);
        assert_eq!(transcript.move_last("other"), Some(0));
        assert_eq!(transcript.key("duplicate"), Some(survivor));
        assert_eq!(transcript.position(survivor), Some(0));
        assert_eq!(transcript.move_last("missing"), None);
    }

    #[test]
    fn older_rows_preserve_newest_occurrence_and_resident_keys() {
        let mut transcript = Transcript::default();
        transcript.append(message("tail"));
        let tail = transcript.key("tail").unwrap();
        assert_eq!(transcript.prepend_missing(vec![message("new"), message("new"), message("tail")], |_| {}), 2);
        assert_eq!(transcript.key("new"), Some(transcript.keys()[1]));
        assert_eq!(transcript.key("tail"), Some(tail));
        assert_eq!(transcript.position(tail), Some(2));
    }

    #[test]
    fn progress_refresh_keeps_payload_allocation_order_and_shrinks_old_slack() {
        use serde_json::json;
        let text = "a".repeat(16_384);
        let mut resident = json!([{"log": text, "status": "running"}, 2.0]);
        let original = resident[0]["log"].as_str().unwrap().as_ptr();
        let next = json!([{"log": text, "status": "done"}, [1,2]]);
        refresh_progress_value(&mut resident, &next);
        assert_eq!(serde_json::to_vec(&resident).unwrap(), serde_json::to_vec(&next).unwrap());
        assert_eq!(resident[0]["log"].as_str().unwrap().as_ptr(), original);
        let reordered = json!([{"status": "done", "log": "new"}, [1,2]]);
        refresh_progress_value(&mut resident, &reordered);
        assert_eq!(serde_json::to_vec(&resident).unwrap(), serde_json::to_vec(&reordered).unwrap());

        let mut string = Value::String("x".repeat(80_000));
        refresh_progress_value(&mut string, &json!("short"));
        let Value::String(string) = string else { panic!("expected string") };
        assert!(string.capacity() <= 4096);
        let mut array = Value::Array(vec![Value::Null; 1000]);
        refresh_progress_value(&mut array, &json!([0]));
        let Value::Array(array) = array else { panic!("expected array") };
        assert!(array.capacity() <= 128);
    }

    #[test]
    fn settled_metadata_reuses_exact_buffers_without_retaining_slack_or_old_order() {
        use serde_json::json;
        let text = "aé中".repeat(20_000);
        let changed = "zé中".repeat(20_000);
        let mut current = IndexMap::from([
            ("toolCalls".to_owned(), json!([{"status":"running","input":{"patch":text},"ignored":true}])),
            ("other".to_owned(), json!(1)),
        ]);
        let ptr = current["toolCalls"][0]["input"]["patch"].as_str().unwrap().as_ptr();
        let next = Some(IndexMap::from([
            ("other".to_owned(), json!(2)),
            ("toolCalls".to_owned(), json!([{"input":{"patch":changed},"status":"completed","result":"ok"}])),
        ]));
        let settled = settled_metadata(&mut current, &next).unwrap();
        assert_eq!(settled["toolCalls"][0]["input"]["patch"].as_str().unwrap().as_ptr(), ptr);
        assert_eq!(serde_json::to_vec(&Some(settled)).unwrap(), serde_json::to_vec(&next).unwrap());

        let mut spare = text.clone();
        spare.reserve(text.len());
        let mut current = IndexMap::from([("log".to_owned(), Value::String(spare))]);
        let ptr = current["log"].as_str().unwrap().as_ptr();
        let next = Some(IndexMap::from([("log".to_owned(), Value::String(text))]));
        let settled = settled_metadata(&mut current, &next).unwrap();
        assert_ne!(settled["log"].as_str().unwrap().as_ptr(), ptr);
        assert_eq!(Some(settled), next);
        assert!(settled_metadata(&mut current, &None).is_none());
        assert_eq!(settled_metadata(&mut current, &Some(IndexMap::new())), Some(IndexMap::new()));
    }

    fn restore_assistant(parts: &[(&str, &str, &str)]) -> SessionMessageInfo {
        let content = parts
            .iter()
            .map(|&(id, status, uri)| {
                let content = vec![ToolContent::File(ToolFileContent {
                    uri: uri.into(),
                    mime: "image/png".into(),
                    ..Default::default()
                })];
                let state = match status {
                    "error" => SessionMessageAssistantToolState::Error(SessionMessageToolStateError {
                        content: Some(content),
                        ..Default::default()
                    }),
                    "no-file-error" => SessionMessageAssistantToolState::Error(Default::default()),
                    "running" => SessionMessageAssistantToolState::Running(Default::default()),
                    _ => SessionMessageAssistantToolState::Completed(SessionMessageToolStateCompleted {
                        content,
                        ..Default::default()
                    }),
                };
                SessionMessageAssistantContentItem::Tool(SessionMessageAssistantTool {
                    r#type: Default::default(),
                    id: id.into(),
                    name: "fixture".into(),
                    executed: None,
                    native: None,
                    state,
                    time: Default::default(),
                })
            })
            .collect();
        SessionMessageInfo::Assistant(SessionMessageAssistant {
            id: SessionMessageID("msg_fixture".into()),
            content,
            ..Default::default()
        })
    }

    fn restored_uri(message: &SessionMessageInfo, at: usize) -> Option<&str> {
        let SessionMessageInfo::Assistant(assistant) = message else { return None };
        let SessionMessageAssistantContentItem::Tool(tool) = assistant.content.get(at)? else { return None };
        let ToolContent::File(file) = tool_content(tool)?.first()? else { return None };
        Some(&file.uri)
    }

    #[test]
    fn restoring_one_tool_does_not_fall_back_to_older_content() {
        let (mut state, session, message) =
            (State::default(), SessionID::from("ses_fixture"), SessionMessageID("msg_fixture".into()));
        let omitted = "data:image/png;base64,";
        let image = "data:image/png;base64,new";
        state.transcript_mut(&session).append(restore_assistant(&[
            ("one", "error", omitted),
            ("one", "completed", "data:image/png;base64,kept"),
        ]));
        for status in ["running", "no-file-error"] {
            state.restore_files(
                &session,
                &message,
                restore_assistant(&[("one", "completed", image), ("one", status, "")]),
            );
            assert_eq!(restored_uri(state.message(&session, message.as_str()).unwrap(), 0), Some(omitted));
        }
        let fetched = restore_assistant(&[("one", "completed", image)]);
        let image_ptr = restored_uri(&fetched, 0).unwrap().as_ptr();
        state.restore_files(&session, &message, fetched);
        let restored = state.message(&session, message.as_str()).unwrap();
        assert_eq!(restored_uri(restored, 0).unwrap().as_ptr(), image_ptr);
        assert_eq!(restored_uri(restored, 1), Some("data:image/png;base64,kept"));
    }

    #[test]
    fn restoring_tool_file_data_moves_the_latest_payload_after_its_last_target() {
        let (mut state, session, message) =
            (State::default(), SessionID::from("ses_fixture"), SessionMessageID("msg_fixture".into()));
        let placeholder = "data:image/png;base64,";
        state.transcript_mut(&session).append(restore_assistant(&[
            ("duplicate", "completed", placeholder),
            ("duplicate", "error", placeholder),
            ("duplicate", "completed", "data:image/png;base64,unchanged"),
            ("older-only", "completed", placeholder),
            ("error-without-file", "error", placeholder),
            ("unique", "completed", placeholder),
        ]));
        let newest = format!("{placeholder}{}", "A".repeat(4 * 1024 * 1024));
        let fetched = restore_assistant(&[
            ("duplicate", "completed", "data:image/png;base64,earlier"),
            ("duplicate", "error", &newest),
            ("older-only", "completed", &newest),
            ("older-only", "running", ""),
            ("error-without-file", "completed", &newest),
            ("error-without-file", "no-file-error", ""),
            ("unique", "completed", &newest),
        ]);
        let last_source = restored_uri(&fetched, 1).unwrap().as_ptr();
        let unique_source = restored_uri(&fetched, 6).unwrap().as_ptr();
        state.restore_files(&session, &message, fetched);
        let restored = state.message(&session, message.as_str()).unwrap();
        assert_eq!(restored_uri(restored, 0), Some(newest.as_str()));
        assert_eq!(restored_uri(restored, 1), Some(newest.as_str()));
        assert_ne!(restored_uri(restored, 0).unwrap().as_ptr(), last_source);
        assert_eq!(
            restored_uri(restored, 1).unwrap().as_ptr(),
            last_source,
            "last recipient keeps the fetched allocation"
        );
        assert_eq!(restored_uri(restored, 2), Some("data:image/png;base64,unchanged"));
        assert_eq!(restored_uri(restored, 3), Some(placeholder));
        assert_eq!(restored_uri(restored, 4), Some(placeholder));
        assert_eq!(restored_uri(restored, 5), Some(newest.as_str()));
        assert_eq!(restored_uri(restored, 5).unwrap().as_ptr(), unique_source);
    }
}
