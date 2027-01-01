//! What the store changed since its one consumer last took it ([`crate::Data::take_changes`]): keys of the sessions
//! and messages touched, recorded without allocating once the buffers are warm. The consumer swaps its own [`Dirty`]
//! in, so the buffers go back and forth.

use std::{collections::HashSet, ops::BitOr};

use opencode_api::generated::{AgentID, ModelRef, SessionID};

use crate::driver::Data;
use crate::forms::GLOBAL;
use crate::location::{Catalog, Location};
use crate::messages::MessageKey;
use crate::reads::LocationKey;
use crate::sessions::{Session, SessionKey};
use crate::state::State;

/// A session's agent and model.
pub type Selected = (Option<AgentID>, Option<ModelRef>);

/// Content changes kept before the consumer gets [`Changes::all`] instead.
const MESSAGE_LIMIT: usize = 4096;
const MESSAGE_INDEX_AT: usize = 192;

/// What changed of one session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Touched(u16);

impl Touched {
    /// Either usage or another session-info change. Existing consumers of
    /// INFO continue to see both, including root family totals and retries.
    pub const INFO: Self = Self(Self::USAGE.0 | Self::OTHER_INFO.0);
    /// A session-info change not certified to update only cost and tokens.
    const OTHER_INFO: Self = Self(1 << 9);
    pub(crate) const USAGE: Self = Self(1);
    pub const STATUS: Self = Self(1 << 1);
    /// The message list changed shape: insert, remove, reorder, reload, page.
    pub const SHAPE: Self = Self(1 << 2);
    /// A message changed in place (a delta, a tool update).
    pub const CONTENT: Self = Self(1 << 3);
    pub const PENDING: Self = Self(1 << 4);
    pub const PERMISSIONS: Self = Self(1 << 5);
    pub const FORMS: Self = Self(1 << 6);
    /// Running jobs: of their owner, and of the child a subagent job runs.
    pub const JOBS: Self = Self(1 << 7);
    /// An agent or model was selected.
    pub const SELECTED: Self = Self(1 << 8);

    pub fn any(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

/// What changed of one location: its info, its web search providers, and its catalogs, a bit per [`Catalog`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Parts(u16);

impl Parts {
    pub const INFO: Self = Self(1 << 13);
    pub const WEBSEARCH: Self = Self(1 << 14);

    pub const fn catalogs(catalogs: &[Catalog]) -> Self {
        let (mut bits, mut index) = (0, 0);
        while index < catalogs.len() {
            bits |= 1 << catalogs[index] as u16;
            index += 1;
        }
        Self(bits)
    }

    pub fn any(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for Touched {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// The changes of one or more flushes.
#[derive(Debug, Default)]
pub struct Dirty {
    /// Everything may have changed: a reconnect, or more changes than are kept.
    all: bool,
    /// Session list membership or order (any session info change).
    sessions: bool,
    /// Projects or saved permissions changed.
    projects: bool,
    /// The forms of [`GLOBAL`] changed.
    global_forms: bool,
    /// Each touched session once. Its record holds its place here while the store owns this.
    touched: Vec<(SessionKey, Touched)>,
    /// Messages changed in place, by their transcript's message key.
    messages: Vec<(SessionKey, MessageKey)>,
    /// The log ceased to be one session's increasing sequence of message keys.
    unordered_messages: bool,
    /// A batch containing only appends to the same already visible live text part.
    text_append: Option<(SessionKey, MessageKey, usize, usize)>,
    /// Each agent or model selection, in order: a batch can hold this client's acknowledgment and then another
    /// client's switch.
    selected: Vec<(SessionKey, Selected)>,
    /// Locations whose info, catalogs, or shells changed, and which.
    locations: Vec<(LocationKey, Parts)>,
}

static EVERYTHING: Dirty = Dirty::new(true);
static NOTHING: Dirty = Dirty::new(false);

impl Dirty {
    const fn new(all: bool) -> Self {
        Self {
            all,
            sessions: false,
            projects: false,
            global_forms: false,
            touched: Vec::new(),
            messages: Vec::new(),
            unordered_messages: false,
            text_append: None,
            selected: Vec::new(),
            locations: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.all
            && !self.sessions
            && !self.projects
            && !self.global_forms
            && self.touched.is_empty()
            && self.selected.is_empty()
            && self.locations.is_empty()
    }

    /// Empties it, keeping the buffers.
    fn clear(&mut self) {
        (self.all, self.sessions, self.projects, self.global_forms) = (false, false, false, false);
        self.touched.clear();
        self.messages.clear();
        self.unordered_messages = false;
        self.text_append = None;
        self.selected.clear();
        self.locations.clear();
    }

    /// A complete handoff containing only cost/token updates, including
    /// family roots touched by a child's usage. All other writes defeat it.
    fn usage_only(&self, key: impl FnOnce() -> Option<SessionKey>) -> bool {
        !self.all
            && !self.projects
            && !self.global_forms
            && self.locations.is_empty()
            && self.selected.is_empty()
            && self.messages.is_empty()
            && !self.touched.is_empty()
            && self.touched.iter().all(|(_, bits)| *bits == Touched::USAGE)
            && key().is_some_and(|key| self.touched.iter().any(|(touched, _)| *touched == key))
    }

    fn touched(&self, key: Option<SessionKey>) -> Touched {
        let Some(key) = key else { return Touched::default() };
        self.touched.iter().find(|(touched, _)| *touched == key).map_or(Touched::default(), |(_, bits)| *bits)
    }
}

/// The changes the store records until the consumer takes them, and the revision of the last flush.
#[derive(Debug, Default)]
pub(crate) struct Log {
    revision: u64,
    /// Something changed since the last flush.
    unflushed: bool,
    dirty: Dirty,
    // Producer-only membership for large unordered batches. Dirty keeps arrival order.
    message_members: Option<HashSet<(SessionKey, MessageKey)>>,
    message_index_at: usize,
}

impl Log {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Numbers the changes since the last flush; the new revision, or none when nothing changed.
    pub(crate) fn flush(&mut self) -> Option<u64> {
        if !std::mem::take(&mut self.unflushed) {
            return None;
        }
        self.revision += 1;
        Some(self.revision)
    }

    /// Swaps the changes into `into` and unmarks their records.
    pub(crate) fn take(&mut self, sessions: &mut crate::sessions::Sessions, into: &mut Dirty) {
        self.message_members = None;
        into.clear();
        std::mem::swap(&mut self.dirty, into);
        for (key, _) in &into.touched {
            if let Some(session) = sessions.live_mut(*key) {
                session.dirty = 0;
            }
        }
    }

    pub(crate) fn touch(&mut self, session: &mut Session, key: SessionKey, bits: Touched) {
        self.unflushed = true;
        if bits.any(Touched::INFO) {
            self.dirty.sessions = true;
        }
        if session.dirty == 0 {
            self.dirty.touched.push((key, bits));
            session.dirty = self.dirty.touched.len() as u32;
            return;
        }
        let touched = &mut self.dirty.touched[session.dirty as usize - 1].1;
        *touched = *touched | bits;
    }

    /// Records message `message` of the session `key` as changed in place; the session must be touched.
    pub(crate) fn message(&mut self, key: SessionKey, message: MessageKey) {
        let dirty = &mut self.dirty;
        dirty.text_append = None;
        if dirty.all {
            return;
        }
        let unordered = if dirty.unordered_messages {
            if dirty.messages.len() >= self.message_index_at {
                self.index_message(key, message);
                return;
            }
            if dirty.messages.contains(&(key, message)) {
                return;
            }
            true
        } else if let Some(&(session, last)) = dirty.messages.last() {
            if session != key {
                self.message_index_at = dirty.messages.len() + MESSAGE_INDEX_AT;
                true
            } else if message > last {
                false
            } else {
                if message == last || dirty.messages.binary_search_by_key(&message, |&(_, key)| key).is_ok() {
                    return;
                }
                self.message_index_at = dirty.messages.len() + MESSAGE_INDEX_AT;
                true
            }
        } else {
            false
        };
        if dirty.messages.len() == MESSAGE_LIMIT {
            dirty.all = true;
            return;
        }
        dirty.unordered_messages = unordered;
        dirty.messages.push((key, message));
    }


    fn appended(&mut self, key: SessionKey, message: MessageKey, index: usize, ordinal: usize) {
        let address = (key, message, index, ordinal);
        let only_append = self.dirty.messages.is_empty() || self.dirty.text_append == Some(address);
        self.message(key, message);
        if only_append && !self.dirty.all {
            self.dirty.text_append = Some(address);
        }
    }

    #[cold]
    #[inline(never)]
    fn index_message(&mut self, key: SessionKey, message: MessageKey) {
        let dirty = &mut self.dirty;
        let entry = (key, message);
        if dirty.messages.last() == Some(&entry) {
            return;
        }
        if dirty.messages.len() == MESSAGE_LIMIT {
            let known = self.message_members.as_ref().map_or_else(
                || dirty.messages.contains(&entry),
                |members| members.contains(&entry),
            );
            if !known {
                dirty.all = true;
                self.message_members = None;
            }
            return;
        }
        let members = self.message_members.get_or_insert_with(|| dirty.messages.iter().copied().collect());
        if members.insert(entry) {
            dirty.messages.push(entry);
        }
    }

    pub(crate) fn projects(&mut self) {
        self.unflushed = true;
        self.dirty.projects = true;
    }

    /// Everything may have changed (a reconnect): every view looks again.
    pub(crate) fn everything(&mut self) {
        self.unflushed = true;
        self.dirty.all = true;
        self.message_members = None;
    }
}

#[cfg(test)]
mod message_order_tests {
    use super::*;
    use crate::sessions::Sessions;

    #[test]
    fn usage_only_handoff_preserves_coarse_info_for_root_and_child_and_rejects_other_changes() {
        use opencode_api::generated::{SessionID, SessionInfo, SessionUsageUpdatedData};
        let mut state = State::default();
        let root = SessionID("ses_usage_root".into());
        let child = SessionID("ses_usage_child".into());
        state.remember(SessionInfo { id: root.clone(), ..Default::default() });
        state.remember(SessionInfo { id: child.clone(), parent_id: Some(root.clone()), ..Default::default() });
        let root_key = state.sessions.key(&root);
        let child_key = state.sessions.key(&child);
        let mut taken = Dirty::default();
        state.log.take(&mut state.sessions, &mut taken);
        assert!(!taken.usage_only(|| root_key));

        let update: SessionUsageUpdatedData = serde_json::from_value(serde_json::json!({
            "sessionID": child, "cost": 0.25,
            "tokens": { "input": 2, "output": 3, "reasoning": 4, "cache": { "read": 0, "write": 0 } }
        })).unwrap();
        state.on_usage_updated(&update);
        state.log.take(&mut state.sessions, &mut taken);
        assert!(taken.sessions);
        assert!(taken.touched(root_key).any(Touched::INFO) && taken.touched(child_key).any(Touched::INFO));
        assert!(taken.usage_only(|| root_key) && taken.usage_only(|| child_key));
        assert_eq!(state.session(&child).unwrap().cost, 0.25);
        assert_eq!(state.session(&child).unwrap().tokens.output, 3.0);
        assert!(!taken.usage_only(|| None));

        // OR coalescing, including a change on the other family member,
        // must never promote a projection on a mixed handoff.
        for bits in [Touched::INFO, Touched::STATUS, Touched::SHAPE, Touched::CONTENT,
            Touched::PENDING, Touched::PERMISSIONS, Touched::FORMS, Touched::JOBS, Touched::SELECTED] {
            for first in [false, true] {
                if first { state.touch(&root, bits); }
                state.on_usage_updated(&update);
                if !first { state.touch(&root, bits); }
                state.log.take(&mut state.sessions, &mut taken);
                assert!(!taken.usage_only(|| root_key) && !taken.usage_only(|| child_key));
            }
        }
        state.on_usage_updated(&update);
        state.log.everything();
        state.log.take(&mut state.sessions, &mut taken);
        assert!(!taken.usage_only(|| root_key));
        state.on_usage_updated(&update);
        state.log.take(&mut state.sessions, &mut taken);
        assert!(taken.usage_only(|| root_key));
        state.log.take(&mut state.sessions, &mut taken);
        assert!(!taken.usage_only(|| root_key));
    }

    #[test]
    fn text_append_is_only_evidence_for_one_unchanged_address_per_batch() {
        let mut sessions = Sessions::default();
        let a = sessions.entry("ses_append_a");
        let b = sessions.entry("ses_append_b");
        let message = MessageKey(7);
        let address = Some((a, message, 301, 2));
        let mut log = Log::default();
        let mut taken = Dirty::default();

        log.appended(a, message, 301, 2);
        log.appended(a, message, 301, 2);
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.text_append, address);
        assert_eq!(taken.messages, [(a, message)]);

        // A full edit must poison evidence even when it names the same message.
        log.appended(a, message, 301, 2);
        log.message(a, message);
        log.appended(a, message, 301, 2);
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.text_append, None);
        assert_eq!(taken.messages, [(a, message)]);

        log.message(a, message);
        log.appended(a, message, 301, 2);
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.text_append, None);

        // Same message, different part, or different session/address, takes the broad path.
        log.appended(a, message, 301, 2);
        log.appended(a, message, 302, 3);
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.text_append, None);
        log.appended(a, message, 301, 2);
        log.appended(b, message, 301, 2);
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.text_append, None);

        // Reusing the handoff buffer starts a new batch without old evidence.
        log.appended(a, message, 301, 2);
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.text_append, address);
        log.everything();
        log.appended(a, message, 301, 2);
        log.take(&mut sessions, &mut taken);
        assert!(taken.all);
        assert_eq!(taken.text_append, None);
    }

    #[test]
    fn unordered_index_keeps_order_and_releases_members_at_handoff() {
        let mut sessions = Sessions::default();
        let a = sessions.entry("ses_index_a");
        let b = sessions.entry("ses_index_b");
        let mut log = Log::default();
        let mut taken = Dirty::default();
        for i in 0..MESSAGE_LIMIT as u32 {
            let key = if i % 2 == 0 { a } else { b };
            log.message(key, MessageKey(i));
            log.message(key, MessageKey(i));
        }
        log.message(a, MessageKey(0));
        assert!(!log.dirty.all);
        assert_eq!(log.message_members.as_ref().unwrap().len(), MESSAGE_LIMIT);
        log.take(&mut sessions, &mut taken);
        assert!(log.message_members.is_none());
        assert!(taken.messages.iter().copied().eq(
            (0..MESSAGE_LIMIT as u32).map(|i| (if i % 2 == 0 { a } else { b }, MessageKey(i)))
        ));
        log.message(a, MessageKey(0));
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.messages, [(a, MessageKey(0))]);
    }

    #[test]
    fn dirty_rows_keep_first_occurrence_at_the_limit_and_after_reuse() {
        let mut sessions = Sessions::default();
        let a = sessions.entry("ses_a");
        let b = sessions.entry("ses_b");
        let mut log = Log::default();
        let mut taken = Dirty::default();

        for message in 0..MESSAGE_LIMIT as u32 {
            log.message(a, MessageKey(message));
        }
        log.message(a, MessageKey(0));
        assert!(!log.dirty.all);
        log.message(b, MessageKey(0));
        assert!(log.dirty.all);
        log.take(&mut sessions, &mut taken);
        assert!(taken.all);
        assert!(taken.messages.iter().copied().eq((0..MESSAGE_LIMIT as u32).map(|id| (a, MessageKey(id)))));

        let order = [(a, 4), (a, 8), (a, 4), (a, 6), (a, 8), (b, 4), (b, 4)];
        for (session, message) in order {
            log.message(session, MessageKey(message));
        }
        log.take(&mut sessions, &mut taken);
        let expected = [(a, MessageKey(4)), (a, MessageKey(8)), (a, MessageKey(6)), (b, MessageKey(4))];
        assert_eq!(taken.messages, expected);
        assert!(!taken.all);

        for key in [9, 19, 13, 19, 9] {
            log.message(b, MessageKey(key));
        }
        log.take(&mut sessions, &mut taken);
        assert_eq!(taken.messages, [(b, MessageKey(9)), (b, MessageKey(19)), (b, MessageKey(13))]);
    }
}

/// [`Dirty`] as the views ask about it, by ID. Each answer borrows the store briefly, so views may write between them.
#[derive(Clone, Copy)]
pub struct Changes<'a> {
    dirty: &'a Dirty,
    data: &'a Data,
}

impl<'a> Changes<'a> {
    pub fn new(dirty: &'a Dirty, data: &'a Data) -> Self {
        Self { dirty, data }
    }

    /// Everything may have changed.
    pub fn everything(data: &'a Data) -> Self {
        Self { dirty: &EVERYTHING, data }
    }

    pub fn nothing(data: &'a Data) -> Self {
        Self { dirty: &NOTHING, data }
    }

    pub fn is_empty(&self) -> bool {
        self.dirty.is_empty()
    }

    /// Everything may have changed: the views look again.
    pub fn all(&self) -> bool {
        self.dirty.all
    }

    pub fn sessions(&self) -> bool {
        self.dirty.all || self.dirty.sessions
    }

    /// Session `id` has any of `bits`; all of them when everything changed.
    pub fn has(&self, id: &(impl AsRef<str> + ?Sized), bits: Touched) -> bool {
        self.dirty.all || self.data.read(|state| self.dirty.touched(state.sessions.key(id)).any(bits))
    }

    /// Only cost/token totals changed in this complete handoff, and this
    /// session (or one of its children) was among those updates.
    pub fn usage_only(&self, id: &(impl AsRef<str> + ?Sized)) -> bool {
        self.dirty.usage_only(|| self.data.read(|state| state.sessions.key(id)))
    }

    /// Some session has any of `bits`.
    pub fn any(&self, bits: Touched) -> bool {
        self.dirty.all || self.dirty.touched.iter().any(|(_, touched)| touched.any(bits))
    }

    /// The forms of `owner`: a session ID or [`GLOBAL`].
    pub fn forms(&self, owner: &str) -> bool {
        match owner {
            GLOBAL => self.dirty.all || self.dirty.global_forms,
            _ => self.has(owner, Touched::FORMS),
        }
    }

    pub fn projects(&self) -> bool {
        self.dirty.all || self.dirty.projects
    }

    /// Some location changed: [`Changes::location`] says which.
    pub fn any_location(&self) -> bool {
        self.dirty.all || !self.dirty.locations.is_empty()
    }

    pub fn location(&self, location: &Location) -> bool {
        self.location_parts(location, Parts(u16::MAX))
    }

    /// Any of `parts` of `location` changed.
    pub fn location_parts(&self, location: &Location, parts: Parts) -> bool {
        self.dirty.all
            || self.data.read(|state| {
                let Some(key) = state.location_key(location) else { return false };
                self.dirty.locations.iter().any(|(changed, of)| *changed == key && of.any(parts))
            })
    }

    /// The sessions with any of `bits`, in the order first touched. Not everything: [`Changes::all`] says that.
    pub fn sessions_with<'s>(
        &self,
        state: &'s State,
        bits: Touched,
    ) -> impl Iterator<Item = &'s SessionID> + use<'s, 'a> {
        let dirty = self.dirty;
        dirty
            .touched
            .iter()
            .filter(move |(_, touched)| touched.any(bits))
            .filter_map(|(key, _)| state.sessions.live(*key).map(|session| &session.id))
    }

    /// The messages changed in place, by session and message ID.
    pub fn changed_messages<'s>(
        &self,
        state: &'s State,
    ) -> impl Iterator<Item = (&'s SessionID, &'s str)> + use<'s, 'a> {
        self.dirty.messages.iter().filter_map(|(key, message)| {
            let session = state.sessions.live(*key)?;
            Some((&session.id, session.transcript.as_ref()?.by_key(*message)?.id()))
        })
    }

    /// The keys of the messages of `session` changed in place.
    pub fn message_keys(&self, state: &State, session: &SessionID) -> impl Iterator<Item = MessageKey> + use<'a> {
        let key = state.sessions.key(session);
        self.dirty.messages.iter().filter(move |(touched, _)| Some(*touched) == key).map(|(_, message)| *message)
    }

    /// Exact physical and logical address when every in-place change was an append to this visible text.
    /// Consumers must still honor structural, session, settings and other invalidations.
    pub fn text_append(&self, state: &State, session: &SessionID) -> Option<(MessageKey, usize, usize)> {
        let (key, message, index, ordinal) = self.dirty.text_append?;
        (!self.dirty.all && state.sessions.key(session) == Some(key)).then_some((message, index, ordinal))
    }

    /// The agent and model selections of `id`, in order.
    pub fn selected<'s>(&self, state: &'s State, id: &SessionID) -> impl Iterator<Item = &'a Selected> + use<'s, 'a> {
        let key = state.sessions.key(id);
        self.dirty.selected.iter().filter(move |(selected, _)| Some(*selected) == key).map(|(_, selected)| selected)
    }

    pub fn locations<'s>(&self, state: &'s State) -> impl Iterator<Item = &'s Location> + use<'s, 'a> {
        self.dirty.locations.iter().filter_map(|(location, _)| state.location_at(*location))
    }
}

impl State {
    pub(crate) fn touch(&mut self, id: &(impl AsRef<str> + ?Sized), bits: Touched) {
        let key = self.sessions.entry(id);
        self.touch_key(key, bits);
    }

    pub(crate) fn touch_key(&mut self, key: SessionKey, bits: Touched) {
        self.log.touch(&mut self.sessions[key], key, bits);
    }

    /// Records message `message` of `session` as changed in place.
    pub(crate) fn message_changed(
        &mut self,
        session: &(impl AsRef<str> + ?Sized),
        message: &(impl AsRef<str> + ?Sized),
    ) {
        let Some(key) = self.sessions.key(session) else { return };
        let transcript = self.sessions[key].transcript.as_ref();
        if let Some(message) = transcript.and_then(|transcript| transcript.key(message.as_ref())) {
            self.touch_message(key, message);
        }
    }

    /// Records message `message` of the session `key` as changed in place.
    pub(crate) fn touch_message(&mut self, key: SessionKey, message: MessageKey) {
        self.touch_key(key, Touched::CONTENT);
        self.log.message(key, message);
    }

    pub(crate) fn touch_text_append(&mut self, key: SessionKey, message: MessageKey, index: usize, ordinal: usize) {
        self.touch_key(key, Touched::CONTENT);
        self.log.appended(key, message, index, ordinal);
    }

    /// Records `id`'s agent and model as selected.
    pub(crate) fn touch_selected(&mut self, id: &SessionID) {
        let Some(info) = self.session(id) else { return };
        let selected = (info.agent.clone(), info.model.clone());
        let key = self.sessions.entry(id);
        self.touch_key(key, Touched::SELECTED);
        let dirty = &mut self.log.dirty;
        if dirty.selected.len() == MESSAGE_LIMIT {
            dirty.all = true;
            self.log.message_members = None;
            return;
        }
        dirty.selected.push((key, selected));
    }

    pub(crate) fn touch_location(&mut self, location: &Location, parts: Parts) {
        let key = self.intern(location);
        self.log.unflushed = true;
        match self.log.dirty.locations.iter_mut().find(|(changed, _)| *changed == key) {
            Some((_, changed)) => changed.0 |= parts.0,
            None => self.log.dirty.locations.push((key, parts)),
        }
    }

    pub(crate) fn take(&mut self, into: &mut Dirty) -> u64 {
        self.sessions.sweep();
        self.log.take(&mut self.sessions, into);
        self.log.revision()
    }

    /// The forms of `owner`: a session ID or [`GLOBAL`].
    pub(crate) fn touch_forms(&mut self, owner: &str) {
        match owner {
            GLOBAL => {
                self.log.unflushed = true;
                self.log.dirty.global_forms = true;
            }
            _ => self.touch(owner, Touched::FORMS),
        }
    }
}
