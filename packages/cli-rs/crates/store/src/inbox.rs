//! Pending inbox items and optimistic prompt and compaction admission.

use std::collections::HashSet;

use indexmap::IndexMap;
use opencode_api::generated::*;

use crate::changes::Touched;
use crate::core::{Effect, List, Ticket};
use crate::messages::{MessageExt, from_event};
use crate::reads::{Read, SessionRead};
use crate::sessions::Life;
use crate::state::{Compacting, Error, SessionStatus, State};

/// `DataPendingStatus`: where a pending user prompt stands relative to the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingStatus {
    /// Promoted at the next idle boundary.
    Starting,
    /// Waits for the next step boundary of an execution that already delivered input.
    Steering,
    /// Outlived an execution that ended without delivering it.
    Stranded,
    /// Waits for every steer to drain.
    Queued,
}

/// An inbox event received while an inbox read is in flight.
#[derive(Debug, Clone)]
pub(crate) enum PendingUpdate {
    Removed,
    Delivery(SessionInboxDelivery),
    Item(Box<SessionInboxInfo>),
}

/// Fields every inbox member has.
pub trait InboxExt {
    fn set_delivery(&mut self, delivery: SessionInboxDelivery);
    fn created(&self) -> f64;
}

impl InboxExt for SessionInboxInfo {
    fn set_delivery(&mut self, delivery: SessionInboxDelivery) {
        match self {
            Self::User(item) => item.delivery = delivery,
            Self::Synthetic(item) => item.delivery = delivery,
            Self::Compaction(item) => item.delivery = delivery,
            Self::Move(item) => item.delivery = delivery,
            Self::Unknown(value) => {
                if let Some(object) = value.as_object_mut() {
                    object.insert("delivery".into(), delivery.as_str().into());
                }
            }
        }
    }

    fn created(&self) -> f64 {
        self.time_created()
    }
}

impl State {
    /// Pending inbox items in admission order (`pending.list`).
    pub fn pending(&self, session: &(impl AsRef<str> + ?Sized)) -> &[SessionInboxInfo] {
        self.sessions.get(session.as_ref()).map(|session| session.pending.as_slice()).unwrap_or_default()
    }

    /// Pending user and synthetic inputs (`input.list`); compactions are control items.
    pub fn inputs(&self, session: &SessionID) -> Vec<&str> {
        self.pending(session)
            .iter()
            .filter(|item| !matches!(item, SessionInboxInfo::Compaction(_)))
            .map(SessionInboxInfo::id)
            .collect()
    }

    pub fn has_input(&self, session: &SessionID, inbox: &str) -> bool {
        self.pending(session).iter().any(|item| item.id() == inbox && !matches!(item, SessionInboxInfo::Compaction(_)))
    }

    /// `pending.status`: an execution's idle boundary promotes every pending steer at once, so a
    /// steer only waits behind work once the current execution has delivered input.
    pub fn pending_status(&self, session: &SessionID, inbox: &str) -> Option<PendingStatus> {
        let pending = self.pending(session);
        let item = pending.iter().find(|item| item.id() == inbox && matches!(item, SessionInboxInfo::User(_)))?;
        if item.delivery() == Some(&SessionInboxDelivery::Queue) {
            return Some(PendingStatus::Queued);
        }
        // Short of the tail, the loaded messages say nothing of the current execution.
        let messages = if self.has_newer_messages(session) { &[] } else { self.messages(session) };
        if self.status(session) == SessionStatus::Idle {
            let stranded = messages
                .iter()
                .rfind(|message| matches!(message, SessionMessageInfo::Idle(_)))
                .is_some_and(|boundary| item.created() <= boundary.created());
            return Some(if stranded { PendingStatus::Stranded } else { PendingStatus::Starting });
        }
        // For a running session, a delivered input settles the answer before an older idle marker matters.
        let delivered =
            messages.iter().rev().take_while(|message| !matches!(message, SessionMessageInfo::Idle(_))).any(|entry| {
                matches!(entry, SessionMessageInfo::User(_)) && !pending.iter().any(|other| other.id() == entry.id())
            });
        Some(if delivered { PendingStatus::Steering } else { PendingStatus::Starting })
    }

    /// Upserts an admitted item into pending and, for user and synthetic items, the transcript
    /// (`admitLocal`). This reconciles a durable echo with its optimistic placeholder.
    pub(crate) fn admit_local(&mut self, item: SessionInboxInfo) {
        // A session the store found missing shows nothing, whatever arrives late (model O9).
        if self.is_missing(item.session_id()) {
            return;
        }
        let key = self.sessions.entry(item.session_id());
        // Pending takes the original; only the transcript projection needs a copy.
        // An existing transcript is already followed. Reuse only a
        // precisely sized plain-text row; any other payload still projects.
        let reused = match &item {
            SessionInboxInfo::User(user) if user.payload.text.len() >= 64 * 1024 => self.sessions[key].transcript.as_mut()
                .and_then(|transcript| transcript.refresh_plain_inbox(user)),
            _ => None,
        };
        let projected = if reused.is_some() { None } else { projected_row(self, &item) };
        let pending = &mut self.sessions[key].pending;
        match pending.iter().position(|entry| entry.id() == item.id()) {
            Some(at) => pending[at] = item,
            None => pending.push(item),
        }
        self.touch_key(key, Touched::PENDING);
        if let Some(message) = reused {
            self.touch_message(key, message);
        } else if let Some((session, row)) = projected {
            self.upsert_message_allowed(&session, row);
        }
    }

    /// The transcript row of a user or synthetic inbox item (`materializeInboxMessage`).
    pub(crate) fn materialize(&mut self, item: &SessionInboxInfo) {
        if let Some((session, row)) = projected_row(self, item) {
            self.upsert_message_allowed(&session, row);
        }
    }
}

fn projected_row(state: &State, item: &SessionInboxInfo) -> Option<(SessionID, SessionMessageInfo)> {
    if !matches!(item, SessionInboxInfo::User(_) | SessionInboxInfo::Synthetic(_)) {
        return None;
    }
    let session = SessionID::from(item.session_id());
    // An unfollowed transcript discards this row unless the client owns the submission.
    if !state.can_upsert_message(&session, item.id()) {
        return None;
    }
    row(item).map(|row| (session, row))
}

/// The transcript row a user or synthetic inbox item shows as once delivered, and shows as before then while the loaded
/// messages reach the tail.
pub fn row(item: &SessionInboxInfo) -> Option<SessionMessageInfo> {
    Some(match item {
        SessionInboxInfo::User(item) => SessionMessageInfo::User(SessionMessageUser {
            id: item.id.clone(),
            r#type: tag::User,
            text: item.payload.text.clone(),
            files: item.payload.files.clone(),
            agents: item.payload.agents.clone(),
            skills: item.payload.skills.clone(),
            metadata: item.payload.metadata.clone(),
            time: item.time.clone(),
        }),
        SessionInboxInfo::Synthetic(item) => SessionMessageInfo::Synthetic(SessionMessageSynthetic {
            id: item.id.clone(),
            r#type: tag::Synthetic,
            text: item.payload.text.clone(),
            description: item.payload.description.clone(),
            metadata: item.payload.metadata.clone(),
            time: item.time.clone(),
        }),
        _ => return None,
    })
}

impl State {
    /// Removes an item from pending and the transcript (`retractLocal`).
    pub(crate) fn retract_local(&mut self, session: &SessionID, inbox: &str) {
        self.remove_pending(session, inbox);
        if let Some(record) = self.sessions.get_mut(session)
            && let Some(position) = record.transcript.as_mut().and_then(|transcript| transcript.remove(inbox))
        {
            record.shrink_anchor(position);
            self.touch(session, Touched::SHAPE);
        }
    }

    pub(crate) fn remove_pending(&mut self, session: &SessionID, inbox: &str) {
        let Some(key) = self.sessions.key(session) else { return };
        let record = &mut self.sessions[key];
        if let Some((_, updates)) = &mut record.pending_read {
            updates.insert(inbox.to_owned(), PendingUpdate::Removed);
        }
        let before = record.pending.len();
        record.pending.retain(|item| item.id() != inbox);
        if record.pending.len() != before {
            self.touch_key(key, Touched::PENDING);
        }
    }

    fn update_pending(&mut self, session: &SessionID, inbox: &str, delivery: &SessionInboxDelivery) {
        let Some(key) = self.sessions.key(session) else { return };
        let record = &mut self.sessions[key];
        let position = record.pending.iter().position(|item| item.id() == inbox);
        if let Some((_, updates)) = &mut record.pending_read {
            let update = match position {
                Some(at) => {
                    let mut item = record.pending[at].clone();
                    item.set_delivery(delivery.clone());
                    PendingUpdate::Item(Box::new(item))
                }
                None => PendingUpdate::Delivery(delivery.clone()),
            };
            updates.insert(inbox.to_owned(), update);
        }
        let Some(at) = position else { return };
        let item = &mut record.pending[at];
        if item.delivery() == Some(delivery) {
            return;
        }
        item.set_delivery(delivery.clone());
        self.touch_key(key, Touched::PENDING);
    }

    fn observe(&mut self, session: &SessionID, inbox: &str) {
        if let Some(active) = self.sessions.get_mut(session).and_then(|session| session.compacting.as_mut()) {
            active.observed.insert(inbox.to_owned());
        }
    }

    pub(crate) fn on_inbox_enqueued(&mut self, event: &SessionInboxEnqueued) {
        let data = &event.data;
        let session = &data.session_id;
        self.outbox.remove(data.inbox_id.as_str());
        let Some(item) = inbox_item(event) else { return };
        if let Some((_, updates)) = self.sessions.get_mut(session).and_then(|session| session.pending_read.as_mut()) {
            updates.insert(item.id().to_owned(), PendingUpdate::Item(Box::new(item.clone())));
        }
        let compaction = matches!(item, SessionInboxInfo::Compaction(_));
        self.admit_local(item);
        if !compaction {
            return;
        }
        self.observe(session, data.inbox_id.as_str());
        let Some(active) = self.sessions.get(session).and_then(|session| session.compacting.as_ref()) else { return };
        let proposed = active.id.clone();
        if proposed != data.inbox_id && self.outbox.remove(proposed.as_str()) {
            self.remove_pending(session, proposed.as_str());
        }
    }

    pub(crate) fn on_inbox_delivered(&mut self, event: &SessionInboxDelivered, effects: &mut Vec<Effect>) {
        let data = &event.data;
        let session = &data.session_id;
        let inbox = data.inbox_id.as_str();
        let admitted = self.has_input(session, inbox);
        let known = self.pending(session).iter().any(|item| item.id() == inbox)
            || self.transcript(session).is_some_and(|transcript| transcript.contains(inbox));
        // An admitted row a window short of the tail dropped shows again once delivered, at the tail. An evicted
        // transcript reads it with the rest.
        if admitted
            && self.follows(session)
            && !self.beyond_tail(session)
            && !self.transcript(session).is_some_and(|transcript| transcript.contains(inbox))
            && let Some(row) = self.pending(session).iter().find(|item| item.id() == inbox).and_then(row)
        {
            self.transcript_mut(session).append(row);
        }
        self.remove_pending(session, inbox);
        self.observe(session, inbox);
        if admitted
            && let Some(record) = self.sessions.get_mut(session)
            && let Some(transcript) = record.transcript.as_mut()
            && let Some(item) = transcript.get_mut(inbox)
        {
            item.set_created(event.created);
            if let Some(position) = transcript.move_last(inbox) {
                record.shrink_anchor(position);
            }
            self.created(session, inbox);
            self.touch(session, Touched::SHAPE);
        }
        // An item this client never saw admitted (its enqueue was lost in a reconnect) has no row to show: a synced
        // transcript reads its head again.
        let read = Read::Session(session.as_str(), SessionRead::Messages);
        if known || !self.has_read(read) {
            return;
        }
        if let Some(record) = self.sessions.get_mut(session) {
            record.seal_anchor();
        }
        self.invalidate(read);
        effects.push(Effect::Messages(session.clone()));
    }

    pub(crate) fn on_inbox_delivery_changed(&mut self, data: &SessionInboxDeliveryChangedData) {
        self.update_pending(&data.session_id, data.inbox_id.as_str(), &data.delivery);
    }

    pub(crate) fn on_inbox_cancelled(&mut self, data: &SessionInboxDeliveredData) {
        self.retract_local(&data.session_id, data.inbox_id.as_str());
        self.observe(&data.session_id, data.inbox_id.as_str());
    }

    pub(crate) fn on_compaction_started(&mut self, event: &SessionCompactionStarted) {
        let data = &event.data;
        let session = &data.session_id;
        if let Some(input) = &data.input_id {
            self.remove_pending(session, input.as_str());
        }
        let row = SessionMessageCompactionRunning {
            r#type: tag::Compaction,
            id: data.input_id.clone().unwrap_or_else(|| from_event(&event.id)),
            metadata: None,
            time: SessionInboxUserTime { created: event.created },
            status: tag::Running,
            reason: data.reason.clone(),
            summary: String::new(),
        };
        self.insert_message(session, SessionMessageInfo::Compaction(SessionMessageCompaction::Running(row)));
        if let Some(input) = &data.input_id {
            self.observe(session, input.as_str());
        }
    }

    pub(crate) fn on_compaction_failed_inbox(&mut self, event: &SessionCompactionFailed) {
        let data = &event.data;
        if let Some(input) = &data.input_id {
            self.remove_pending(&data.session_id, input.as_str());
        }
        self.on_compaction_failed(event);
        if let Some(input) = &data.input_id {
            self.observe(&data.session_id, input.as_str());
        }
    }
}

/// The inbox item of an enqueue event: its item with the event's ID, session, and time.
fn inbox_item(event: &SessionInboxEnqueued) -> Option<SessionInboxInfo> {
    if let SessionInboxItem::User(user) = &event.data.item
        && event.created.is_sign_positive()
        && event.created < (1_u64 << 49) as f64
        && event.created.fract() == 0.0
        && !matches!(user.delivery, SessionInboxDelivery::Unknown(_))
        && plain_user_payload(&user.payload)
    {
        // The incoming event and stored row share the same typed payload.
        // Keep serde's normalization for values outside the canonical shape.
        return Some(SessionInboxInfo::User(SessionInboxUser {
            id: event.data.inbox_id.clone(),
            session_id: event.data.session_id.clone(),
            time: SessionInboxUserTime { created: event.created },
            r#type: user.r#type,
            payload: user.payload.clone(),
            delivery: user.delivery.clone(),
        }));
    }
    let mut value = serde_json::to_value(&event.data.item).ok()?;
    let object = value.as_object_mut()?;
    object.insert("id".into(), event.data.inbox_id.as_str().into());
    object.insert("sessionID".into(), event.data.session_id.as_str().into());
    object.insert("time".into(), serde_json::json!({ "created": event.created }));
    serde_json::from_value(value).ok()
}

fn exact_inbox_number(value: f64) -> bool {
    value.is_sign_positive() && value <= f64::from(u32::MAX) && value.fract() == 0.0
}

fn plain_user_payload(payload: &SessionInboxUserPayload) -> bool {
    let exact_mention = |mention: &Option<PromptMention>| {
        mention.as_ref().is_none_or(|mention| {
            exact_inbox_number(mention.start) && exact_inbox_number(mention.end)
        })
    };
    payload.metadata.as_ref().is_none_or(IndexMap::is_empty)
        && payload.files.iter().flatten().all(|file| {
            !matches!(file.source, PromptFileSource::Unknown(_)) && exact_mention(&file.mention)
        })
        && payload.agents.iter().flatten().all(|agent| exact_mention(&agent.mention))
        && payload.skills.iter().flatten().all(|skill| exact_mention(&skill.mention))
}

/// Inline `data:` attachments of an optimistic row (`optimisticFiles`). File URIs stay off it:
/// their durable forms are server-loaded, so they fill in when the echo upserts the row.
fn optimistic_files(files: Option<&Vec<PromptInputFileAttachment>>) -> Option<Vec<PromptFileAttachment>> {
    let items: Vec<_> = files?
        .iter()
        .filter_map(|file| {
            let rest = file.uri.strip_prefix("data:")?;
            let (header, data) = rest.split_once(',')?;
            let mut parts = header.split(';');
            let mime = parts.next().unwrap_or_default();
            if !parts.any(|part| part.eq_ignore_ascii_case("base64")) {
                return None;
            }
            Some(PromptFileAttachment {
                data: PromptBase64(data.to_owned()),
                mime: if mime.is_empty() { "application/octet-stream".into() } else { mime.to_owned() },
                source: PromptFileSource::Inline(PromptFileSourceInline { r#type: tag::Inline }),
                name: file.name.clone(),
                description: file.description.clone(),
                mention: file.mention.clone(),
            })
        })
        .collect();
    (!items.is_empty()).then_some(items)
}

/// `Date.now()`, on the sim's clock when it sets one.
pub(crate) fn now() -> f64 {
    opencode_util::time::now_ms() as f64
}

impl State {
    /// Begins a read of the pending inbox items of the session of `ticket`. Events after this must reach the read's overtake
    /// log, so it opens before the read is fetched.
    pub(crate) fn begin_pending(&mut self, ticket: Ticket) -> List {
        let read = self.token();
        let record = &mut self.sessions[ticket.session()];
        // Ordered, as the TS `Map`: overtaking enqueues keep their arrival order.
        record.pending_read = Some((read, IndexMap::new()));
        List { ticket, session: record.id.clone(), read, started: self.deletion_epoch }
    }

    /// Publishes the inbox read `read`, reconciling the events that overtook it.
    pub(crate) fn complete_pending(
        &mut self,
        list: List,
        result: Result<Vec<SessionInboxInfo>, Error>,
        effects: &mut Vec<Effect>,
    ) {
        let session = &list.session;
        let updates = release_updates(self, session, list.read);
        let response = match result {
            Ok(response) => response,
            Err(error) => return self.evict_missing(&error),
        };
        let updates = updates.unwrap_or_default();
        if self.deleted_since(session, list.started) {
            return;
        }
        let pending = reconcile_pending(response, updates);
        // A positive read acknowledges admission even when its echo is delayed.
        for item in &pending {
            self.outbox.remove(item.id());
        }
        // Compactions also coalesce by session, not just by the proposed ID.
        if pending.iter().any(|item| matches!(item, SessionInboxInfo::Compaction(_))) {
            let local: Vec<String> = self
                .pending(session)
                .iter()
                .filter(|item| matches!(item, SessionInboxInfo::Compaction(_)))
                .map(|item| item.id().to_owned())
                .collect();
            for id in local {
                self.outbox.remove(&id);
            }
        }
        // A read can race ahead of optimistic rows still awaiting their echo. Move those
        // rows out of the old list; others not in the reply were cancelled or delivered.
        let listed: HashSet<&str> = pending.iter().map(SessionInboxInfo::id).collect();
        let previous = self.sessions.get_mut(session).map(|record| std::mem::take(&mut record.pending));
        let mut inflight = Vec::new();
        let mut dropped = Vec::new();
        for item in previous.into_iter().flatten() {
            if self.outbox.contains(item.id()) {
                inflight.push(item);
            } else if !listed.contains(item.id()) {
                dropped.push(item.id().to_owned());
            }
        }
        let mut merged = pending;
        merged.extend(inflight);
        let key = self.sessions.entry(session);
        let record = &mut self.sessions[key];
        let mut retracted = false;
        for id in &dropped {
            if let Some(position) = record.transcript.as_mut().and_then(|transcript| transcript.remove(id)) {
                record.shrink_anchor(position);
                retracted = true;
            }
        }
        if retracted {
            record.seal_anchor();
        }
        record.pending = merged;
        let read = Read::Session(session.as_str(), SessionRead::Messages);
        let reread = retracted && self.has_read(read);
        if retracted {
            self.touch(session, Touched::SHAPE);
        }
        if reread {
            self.invalidate(read);
        }
        self.touch(session, Touched::PENDING);
        for index in 0..self.sessions[key].pending.len() {
            let record = &mut self.sessions[key];
            let item = &record.pending[index];
            // Keep the old cross-session fallback for a malformed reply.
            if let SessionInboxInfo::User(user) = item
                && user.payload.text.len() >= 64 * 1024
                && item.session_id() == session.as_str()
                && let Some(message) = record.transcript.as_mut()
                    .and_then(|transcript| transcript.refresh_plain_inbox(user))
            {
                self.touch_message(key, message);
                continue;
            }
            if let Some((session, row)) = projected_row(self, &self.sessions[key].pending[index]) {
                self.upsert_message_allowed(&session, row);
            }
        }
        if reread {
            effects.push(Effect::Messages(session.clone()));
        }
    }

    /// Renders a prompt at once under its client-minted ID, unless that ID is already rendered: a retry may reuse
    /// it, and it may be durable. True when it rendered it, so a failure may roll it back.
    pub(crate) fn admit_prompt(&mut self, request: &SessionPromptInput) -> bool {
        let session = &request.session_id;
        let Some(Some(id)) = &request.id else { return false };
        let fresh = !self.transcript(session).is_some_and(|transcript| transcript.contains(id.as_str()))
            && !self.pending(session).iter().any(|item| item.id() == id.as_str());
        if fresh {
            self.outbox.insert(id.0.clone());
            self.admit_local(SessionInboxInfo::User(SessionInboxUser {
                id: id.clone(),
                session_id: session.clone(),
                time: SessionInboxUserTime { created: now() },
                r#type: tag::User,
                delivery: request.delivery.clone().flatten().unwrap_or(SessionInboxDelivery::Steer),
                payload: SessionInboxUserPayload {
                    text: request.text.clone(),
                    files: optimistic_files(request.files.as_ref()),
                    agents: request.agents.clone(),
                    skills: None,
                    metadata: request.metadata.clone(),
                },
            }));
        }
        fresh
    }

    /// Renders a compaction under `id` unless one is pending. `Some` with the token of a compaction in flight, which
    /// a second gesture joins.
    pub(crate) fn admit_compaction(&mut self, session: &SessionID, id: &SessionMessageID) -> Option<u64> {
        if let Some(active) = self.sessions.get(session).and_then(|session| session.compacting.as_ref()) {
            return Some(active.token);
        }
        if !self.pending(session).iter().any(|item| matches!(item, SessionInboxInfo::Compaction(_))) {
            self.outbox.insert(id.0.clone());
            self.admit_local(SessionInboxInfo::Compaction(SessionInboxCompaction {
                id: id.clone(),
                session_id: session.clone(),
                time: SessionInboxUserTime { created: now() },
                r#type: tag::Compaction,
                delivery: SessionInboxDelivery::Steer,
                payload: SessionInboxCompactionPayload::default(),
            }));
        }
        None
    }

    /// Begins an admission to `session` (`sendAdmission`): it waits for the session's creation and for the admission
    /// before it. A compaction is recorded as in flight under the proposed ID `compaction`.
    pub(crate) fn begin_admission(&mut self, session: &SessionID, compaction: Option<SessionMessageID>) -> Admission {
        let key = self.sessions.entry(session);
        let token = self.token();
        let record = &mut self.sessions[key];
        let creating = match record.life {
            Life::Creating { token, .. } => Some(token),
            _ => None,
        };
        let previous = record.sending.replace(token);
        if let Some(id) = compaction {
            record.compacting = Some(Compacting { id, observed: HashSet::new(), token });
        }
        Admission { token, creating, previous }
    }

    /// Ends the prompt admission `token`: a failure rolls back the row it rendered (`fresh`) while the server has not
    /// acknowledged it.
    pub(crate) fn complete_prompt(
        &mut self,
        session: &SessionID,
        token: u64,
        id: &SessionMessageID,
        fresh: bool,
        failed: bool,
    ) {
        if failed && fresh && self.outbox.remove(id.as_str()) {
            self.retract_local(session, id.as_str());
        }
        self.end_admission(session, token);
    }

    /// Ends the compaction admission `token` that proposed `proposed`. The server may coalesce onto another ID; the
    /// response's ID then replaces the proposed row.
    pub(crate) fn complete_compaction(
        &mut self,
        session: &SessionID,
        token: u64,
        proposed: &SessionMessageID,
        result: Result<SessionInboxCompaction, Error>,
    ) {
        let active = self.sessions.get_mut(session).and_then(|session| session.compacting.take());
        let observed = active.map(|active| active.observed).unwrap_or_default();
        match result {
            Ok(item) => {
                self.outbox.remove(proposed.as_str());
                if item.id != *proposed {
                    self.remove_pending(session, proposed.as_str());
                }
                let shown = self.transcript(session).is_some_and(|transcript| transcript.contains(item.id.as_str()));
                if !observed.contains(item.id.as_str()) && !shown {
                    self.admit_local(SessionInboxInfo::Compaction(item));
                }
            }
            Err(_) => {
                if self.outbox.remove(proposed.as_str()) {
                    self.remove_pending(session, proposed.as_str());
                }
            }
        }
        self.end_admission(session, token);
    }

    fn end_admission(&mut self, session: &SessionID, token: u64) {
        if let Some(session) = self.sessions.get_mut(session) {
            session.sending.take_if(|current| *current == token);
        }
    }
}

/// An admission to send: its token, and the tokens of the creation and the admission it waits for.
pub(crate) struct Admission {
    pub(crate) token: u64,
    pub(crate) creating: Option<u64>,
    pub(crate) previous: Option<u64>,
}

/// Ends the inbox read `token`: the events that overtook it, while that read is still the current one.
fn reconcile_pending(response: Vec<SessionInboxInfo>, updates: IndexMap<String, PendingUpdate>) -> Vec<SessionInboxInfo> {
    // Do not retain excess decoder capacity just to avoid rebuilding the vector.
    if updates.is_empty() && response.capacity().saturating_sub(response.len()) <= 32 && unique_pending(&response) {
        return response;
    }
    let mut current: IndexMap<String, SessionInboxInfo> =
        response.into_iter().map(|item| (item.id().to_owned(), item)).collect();
    for (id, update) in updates {
        match update {
            PendingUpdate::Removed => {
                current.shift_remove(&id);
            }
            PendingUpdate::Delivery(delivery) => {
                if let Some(item) = current.get_mut(&id) {
                    item.set_delivery(delivery);
                }
            }
            PendingUpdate::Item(item) => {
                current.insert(id, *item);
            }
        }
    }
    current.into_values().collect()
}

fn unique_pending(pending: &[SessionInboxInfo]) -> bool {
    if pending.len() <= 1 {
        return true;
    }
    let mut ids = HashSet::with_capacity(pending.len());
    pending.iter().all(|item| ids.insert(item.id()))
}

fn release_updates(state: &mut State, session: &SessionID, token: u64) -> Option<IndexMap<String, PendingUpdate>> {
    let read = state.sessions.get_mut(session)?.pending_read.take_if(|(current, _)| *current == token);
    read.map(|(_, updates)| updates)
}

#[cfg(test)]
mod tests {
    use super::{IndexMap, PendingUpdate, SessionInboxInfo, reconcile_pending};
    use serde_json::json;

    fn listed_item(id: &str, body: &str) -> SessionInboxInfo {
        serde_json::from_value(json!({
            "id": id, "sessionID": "ses_remote", "type": "user", "delivery": "steer",
            "time": { "created": 1 }, "payload": { "text": body },
        })).unwrap()
    }

    #[test]
    fn pending_reuses_unique_rows_and_keeps_duplicate_and_event_order() {
        let rows = vec![listed_item("b", "first"), listed_item("a", "second")];
        let address = rows.as_ptr();
        let rows = reconcile_pending(rows, IndexMap::new());
        assert_eq!(rows.as_ptr(), address);
        assert_eq!(rows.iter().map(SessionInboxInfo::id).collect::<Vec<_>>(), ["b", "a"]);

        let repeated = rows.into_iter().chain([listed_item("b", "replacement")]).collect();
        let pending = reconcile_pending(repeated, IndexMap::new());
        let encoded = serde_json::to_value(&pending).unwrap();
        assert_eq!(encoded[0]["payload"]["text"], "replacement");
        assert_eq!(encoded[1]["id"], "a");

        let updates = IndexMap::from([
            ("a".to_owned(), PendingUpdate::Removed),
            ("b".to_owned(), PendingUpdate::Delivery(serde_json::from_value(json!("queue")).unwrap())),
            ("c".to_owned(), PendingUpdate::Item(Box::new(listed_item("c", "event")))),
        ]);
        let merged = reconcile_pending(pending, updates);
        assert_eq!(merged.iter().map(SessionInboxInfo::id).collect::<Vec<_>>(), ["b", "c"]);
        assert_eq!(serde_json::to_value(&merged).unwrap()[0]["delivery"], "queue");
    }

    #[test]
    fn large_plain_echo_and_pending_read_reuse_only_the_exact_owned_buffer() {
        use super::{State, SessionID, SessionMessageInfo, Ticket};
        use crate::{changes::Dirty, reads::{ReadKey, SessionRead}};
        let session = SessionID::from("ses_remote");
        let body = "x".repeat(128 * 1024);
        let initial = listed_item("large", &body);
        let mut reuse = State::default();
        let mut fallback = State::default();
        for state in [&mut reuse, &mut fallback] {
            state.admit_local(initial.clone());
            state.take(&mut Dirty::default());
        }
        let pointer = |state: &State| {
            let SessionMessageInfo::User(row) = state.transcript(&session).unwrap().get("large").unwrap() else {
                panic!("expected user row");
            };
            row.text.as_ptr()
        };
        let start = pointer(&reuse);
        let mut changed = body;
        changed.pop();
        changed.push('z');
        let next = listed_item("large", &changed);
        // Force the unmodified projection route on the control, without
        // changing the visible value or the stable message key.
        let reserve = |state: &mut State| {
            let Some(SessionMessageInfo::User(row)) = state.transcript_mut(&session).get_mut("large") else {
                panic!("expected user row");
            };
            row.text.reserve_exact(1);
        };
        reserve(&mut fallback);
        for state in [&mut reuse, &mut fallback] {
            state.admit_local(next.clone());
        }
        assert_eq!(pointer(&reuse), start);
        assert_eq!(reuse.messages(&session), fallback.messages(&session));
        assert_eq!(reuse.pending(&session), fallback.pending(&session));
        let mut a = Dirty::default();
        let mut b = Dirty::default();
        reuse.take(&mut a);
        fallback.take(&mut b);
        assert!(!a.is_empty());
        assert_eq!(format!("{a:?}"), format!("{b:?}"));

        reserve(&mut fallback);
        for state in [&mut reuse, &mut fallback] {
            let key = state.sessions.key(&session).unwrap();
            let ticket = Ticket { key: ReadKey::Session(key, SessionRead::Pending), token: 99 };
            let read = state.begin_pending(ticket);
            state.complete_pending(read, Ok(vec![next.clone()]), &mut Vec::new());
        }
        assert_eq!(pointer(&reuse), start);
        assert_eq!(reuse.messages(&session), fallback.messages(&session));
        assert_eq!(reuse.pending(&session), fallback.pending(&session));
        let mut a = Dirty::default();
        let mut b = Dirty::default();
        reuse.take(&mut a);
        fallback.take(&mut b);
        assert!(!a.is_empty());
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
    }

    /// Queued prompts and optimistic sessions take their time from the sim's fixed clock (`OPENCODE_DRIVE_NOW`). A
    /// process reads that once, so a child of this test binary sets it.
    #[test]
    fn local_times_read_the_sim_clock() {
        const FIXED: f64 = 1_600_000_000_000.0;
        if std::env::var_os("OPENCODE_RS_CLOCK_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "inbox::tests::local_times_read_the_sim_clock"])
                .env("OPENCODE_RS_CLOCK_CHILD", "1")
                .env("OPENCODE_DRIVE_NOW", (FIXED as i64).to_string())
                .output()
                .unwrap();
            let (stdout, stderr) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
            return;
        }
        assert!((super::now() - FIXED).abs() < 60_000.0, "{}", super::now());
    }
}
