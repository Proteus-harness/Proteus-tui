//! What waits for an answer: permission requests and forms. The server keeps both in memory by location, and one call
//! lists a location's, so the store keeps them the same way: one read covers every session that ever ran there, and
//! events keep it current until the connection drops.

use std::collections::HashMap;
use std::sync::Arc;

use indexmap::IndexSet;
use opencode_api::generated::*;

use crate::core::{Asks, Effect, Ticket};
use crate::forms::GLOBAL;
use crate::location::Location;
use crate::reads::{LocationKey, ReadKey};
use crate::state::{Overlay, State};

/// A request that waits for an answer, and the location that holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Waiting<T> {
    pub info: T,
    pub location: Location,
}

pub(crate) trait Ask: Clone {
    fn id(&self) -> &str;
    /// The session that asks, or [`GLOBAL`].
    fn owner(&self) -> &str;
}

impl Ask for PermissionRequest {
    fn id(&self) -> &str {
        &self.id.0
    }

    fn owner(&self) -> &str {
        self.session_id.as_str()
    }
}

impl Ask for FormInfo {
    fn id(&self) -> &str {
        &self.id.0
    }

    fn owner(&self) -> &str {
        &self.session_id
    }
}

/// One read owns its snapshot directly; concurrent reads share one payload.
#[derive(Debug, Clone)]
pub(crate) enum WaitingSnapshot<T> {
    Owned(Waiting<T>),
    Shared(Arc<Waiting<T>>),
}

impl<T: Clone> WaitingSnapshot<T> {
    fn waiting(&self) -> &Waiting<T> {
        match self {
            Self::Owned(item) => item,
            Self::Shared(item) => item,
        }
    }

    fn into_waiting(self) -> Waiting<T> {
        match self {
            Self::Owned(item) => item,
            Self::Shared(item) => Arc::unwrap_or_clone(item),
        }
    }
}

/// Every waiting request of one kind: a handful, however many sessions there are. A request is known by its location
/// and ID: callers choose IDs, so two worktrees may each hold one under the same ID.
pub(crate) struct Pending<T> {
    list: Vec<Waiting<T>>,
    /// The read in flight per location, with what was asked and answered anywhere since it began, by [`key`]: a read
    /// names its location as the caller spells it, and only its answer says which events are about it.
    reads: HashMap<LocationKey, Overlay<WaitingSnapshot<T>>>,
}

/// How an overlay names a request: its location and ID.
fn key(location: &Location, id: &str) -> String {
    format!("{}{id}", location.key())
}

fn is<T: Ask>(item: &Waiting<T>, location: &Location, id: &str) -> bool {
    item.location == *location && item.info.id() == id
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self { list: Vec::new(), reads: HashMap::new() }
    }
}

impl<T: Ask> Pending<T> {
    pub(crate) fn of<'a>(&'a self, owner: &str) -> impl Iterator<Item = &'a Waiting<T>> {
        self.list.iter().filter(move |item| item.info.owner() == owner)
    }

    /// Whether an actual pending owner belongs to this exact family. The
    /// question side uses None for the global location, so its global forms
    /// never qualify. No result rows or persistent owner index are needed.
    pub(crate) fn any_member(&self, root: &str, family: &[SessionID], exclude_global: bool) -> bool {
        let mut owners = self
            .list
            .iter()
            .map(|item| item.info.owner())
            .filter(|owner| !exclude_global || *owner != GLOBAL);
        let contains = |owner: &str| owner == root || family.iter().any(|id| id.as_str() == owner);
        if self.list.len() < 64 || family.len() < 64 {
            return owners.any(contains);
        }
        // Keep immediate matches cheap. For two large unrelated sets, do not
        // compare every waiting owner against every family member.
        if owners.by_ref().take(4).any(contains) {
            return true;
        }
        let Some(next) = owners.next() else { return false };
        if contains(next) {
            return true;
        }
        if family.len() <= self.list.len() {
            let members: std::collections::HashSet<&str> = family.iter().map(SessionID::as_str).collect();
            owners.any(|owner| owner == root || members.contains(owner))
        } else {
            let waiting: std::collections::HashSet<&str> = owners.collect();
            waiting.contains(root) || family.iter().any(|member| waiting.contains(member.as_str()))
        }
    }

    /// The sessions that wait.
    pub(crate) fn sessions(&self) -> IndexSet<&str> {
        self.list.iter().map(|item| item.info.owner()).filter(|owner| *owner != GLOBAL).collect()
    }

    /// Adds what an event asked; false when it waits already.
    pub(crate) fn add(&mut self, item: Waiting<T>) -> bool {
        let mut reads = self.reads.values_mut().filter(|read| read.retains_changes());
        if let Some(first) = reads.next() {
            let id = key(&item.location, item.info.id());
            if let Some(second) = reads.next() {
                // A single event can overtake many caller-spelled locations.
                let shared = Arc::new(item.clone());
                first.record(&id, Some(WaitingSnapshot::Shared(shared.clone())));
                for read in reads {
                    read.record(&id, Some(WaitingSnapshot::Shared(shared.clone())));
                }
                second.record(&id, Some(WaitingSnapshot::Shared(shared)));
            } else {
                first.record(&id, Some(WaitingSnapshot::Owned(item.clone())));
            }
        }
        let known = self.list.iter().any(|old| is(old, &item.location, item.info.id()));
        if !known {
            self.list.push(item);
        }
        !known
    }

    /// Drops an answered request; false when it did not wait.
    pub(crate) fn remove(&mut self, location: &Location, id: &str) -> bool {
        let mut reads = self.reads.values_mut().filter(|read| read.retains_changes());
        if let Some(first) = reads.next() {
            let id = key(location, id);
            for read in std::iter::once(first).chain(reads) {
                read.record(&id, None);
            }
        }
        let before = self.list.len();
        self.list.retain(|item| !is(item, location, id));
        self.list.len() != before
    }

    /// Where the request `id` of `owner` waits, when the event that settles it names no location.
    pub(crate) fn location(&self, owner: &str, id: &str) -> Option<&Location> {
        let found = self.list.iter().find(|item| item.info.owner() == owner && item.info.id() == id);
        found.map(|item| &item.location)
    }

    /// Drops everything of a deleted session.
    pub(crate) fn forget(&mut self, owner: &str) {
        self.list.retain(|item| item.info.owner() != owner);
    }

    /// Drops what `owner` asked anywhere but `directory`, where it moved: also from the answers of reads in flight.
    pub(crate) fn relocate(&mut self, owner: &str, directory: &str) {
        let moved: Vec<String> = self
            .list
            .iter()
            .filter(|item| item.info.owner() == owner && item.location.directory != directory)
            .map(|item| key(&item.location, item.info.id()))
            .collect();
        for read in self.reads.values_mut() {
            moved.iter().for_each(|moved| read.record(moved, None));
        }
        self.list.retain(|item| item.info.owner() != owner || item.location.directory == directory);
    }

    fn begin(&mut self, at: LocationKey, ticket: u64) {
        self.reads.insert(at, Overlay::new(ticket));
    }

    /// Ends the read `ticket` of `at`: what overtook it, while that read is still the current one.
    pub(crate) fn end(&mut self, at: LocationKey, ticket: u64) -> Option<Overlay<WaitingSnapshot<T>>> {
        Overlay::take(&mut self.reads, &at, ticket)
    }

    /// Replaces what waits at `location` with the answer to its read and what overtook it, without the owners that are
    /// `gone`. The owners of what waited and waits there; `None` when the overlay overflowed.
    pub(crate) fn publish(
        &mut self,
        overtook: Overlay<WaitingSnapshot<T>>,
        location: &Location,
        answer: Vec<T>,
        gone: impl Fn(&str) -> bool,
    ) -> Option<IndexSet<String>> {
        let changes = overtook.into_changes()?;
        let mut answer: Vec<_> = answer.into_iter().map(|info| Waiting { info, location: location.clone() }).collect();
        let at = std::cell::OnceCell::new();
        for (key, change) in changes {
            match change {
                Some(item) => {
                    let waiting = item.waiting();
                    if waiting.location == *location && answer.iter().all(|old| old.info.id() != waiting.info.id()) {
                        answer.push(item.into_waiting());
                    }
                }
                None => {
                    // The canonical JSON array of a location is self-delimiting.
                    // No other location's key can have it as a prefix; the rest is the ID.
                    if let Some(id) = key.strip_prefix(at.get_or_init(|| location.key()).as_str()) {
                        answer.retain(|old| old.info.id() != id);
                    }
                }
            }
        }
        answer.retain(|item| item.location == *location && !gone(item.info.owner()));
        let here = self.list.iter().filter(|item| item.location == *location);
        let owners = here.chain(&answer).map(|item| item.info.owner().to_owned()).collect();
        self.list.retain(|item| item.location != *location);
        self.list.append(&mut answer);
        Some(owners)
    }
}

impl State {
    /// Begins a read of the permission requests or forms of `ticket`'s location.
    pub(crate) fn begin_asks(&mut self, ticket: Ticket) -> Asks {
        let at = match ticket.key {
            ReadKey::Permissions(at) => {
                self.permissions.begin(at, ticket.token);
                at
            }
            ReadKey::Forms(at) => {
                self.forms.begin(at, ticket.token);
                at
            }
            _ => unreachable!("a read of what waits"),
        };
        Asks { ticket, at, location: self.read_location(at), started: self.deletion_epoch }
    }

    /// Where an event asked. The server names the location of every request.
    pub(crate) fn asked_at(&self, location: Option<&LocationRef>, owner: &str) -> Location {
        let known = || self.session(owner).map(|info| Location::from(&info.location));
        location.map(Location::from).or_else(known).unwrap_or_else(|| self.default_location().clone())
    }

    /// Where a settled request waited: the event's location, else where the store holds it, else where its owner is.
    pub(crate) fn settled_at<T: Ask>(
        &self,
        pending: &Pending<T>,
        location: Option<Location>,
        owner: &str,
        id: &str,
    ) -> Location {
        location.or_else(|| pending.location(owner, id).cloned()).unwrap_or_else(|| self.asked_at(None, owner))
    }

    /// Reads the first ancestor of the waiting session `owner` that is not loaded, itself included: a view finds the
    /// request through its family, and a family read lists direct children only.
    pub(crate) fn place(&self, owner: &str, effects: &mut Vec<Effect>) {
        let root = self.root(owner);
        if owner != GLOBAL && self.session(root).is_none() {
            effects.push(Effect::Session(SessionID::from(root)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_waiting_members_match_old_owner_queries() {
        let where_at = Location::new("/project");
        for size in [0, 1, 5, 63, 64, 65, 256] {
            for count in [0usize, 1, 5, 63, 64, 65, 256] {
                let members: Vec<_> = (0..size).map(|i| SessionID(format!("ses_{i}"))).collect();
                let root = "root";
                for location in [None, Some(0), Some(count / 2), Some(count.saturating_sub(1))] {
                    let mut pending = Pending::<FormInfo>::default();
                    pending.list = (0..count)
                        .map(|i| {
                            let owner = if Some(i) == location {
                                if size == 0 { root.to_owned() } else { members[size - 1].0.clone() }
                            } else if i % 7 == 0 {
                                GLOBAL.to_owned()
                            } else {
                                format!("foreign_{i}")
                            };
                            Waiting {
                                info: FormInfo {
                                    id: FormID(format!("form_{i}")),
                                    session_id: owner,
                                    ..Default::default()
                                },
                                location: where_at.clone(),
                            }
                        })
                        .collect();
                    // Include duplicates in the actual stored family and a root that may
                    // be an odd sentinel. Compare against the former Vec existence path.
                    let mut family = members.clone();
                    if size > 0 {
                        family.extend([members[0].clone(), SessionID(root.to_owned()), SessionID(GLOBAL.to_owned())]);
                    }
                    for exclude_global in [false, true] {
                        let expected = std::iter::once(root).chain(family.iter().map(SessionID::as_str).filter(|id| *id != root))
                            .any(|id| !pending.of(id).filter(|_| !exclude_global || id != GLOBAL).collect::<Vec<_>>().is_empty());
                        assert_eq!(pending.any_member(root, &family, exclude_global), expected);
                        let expected_global = std::iter::once(GLOBAL).chain(family.iter().map(SessionID::as_str).filter(|id| *id != GLOBAL))
                            .any(|id| !pending.of(id).filter(|_| !exclude_global || id != GLOBAL).collect::<Vec<_>>().is_empty());
                        assert_eq!(pending.any_member(GLOBAL, &family, exclude_global), expected_global);
                    }
                }
            }
        }
    }

    /// Worktrees may hold requests under one ID: answering one keeps the other, and a moved session drops its own.
    #[test]
    fn requests_are_known_by_location_and_id() {
        let ask = |at: &str, owner: &str| {
            let info =
                PermissionRequest { id: PermissionID("per".into()), session_id: owner.into(), ..Default::default() };
            Waiting { info, location: Location::new(at) }
        };
        let mut pending = Pending::default();
        assert!(pending.add(ask("/a", "ses_a")) && pending.add(ask("/b", "ses_b")));
        assert!(pending.remove(&Location::new("/a"), "per") && pending.of("ses_b").count() == 1);
        pending.relocate("ses_b", "/c");
        assert_eq!(pending.of("ses_b").count(), 0);
    }

    #[test]
    fn shared_overlays_keep_aliases_snapshot_wins_and_tombstones() {
        let mut state = State::default();
        let a = Location { directory: "/a\\\"\n雪]".into(), workspace_id: Some("x]null[".into()) };
        let b = Location::new("/other");
        let first = state.intern(&a);
        let second = state.intern(&b);
        let ask = |at: &Location, id: &str, owner: &str, title: &str| Waiting {
            location: at.clone(),
            info: FormInfo { id: FormID(id.into()), session_id: owner.into(), title: title.into(), ..Default::default() },
        };
        let mut pending = Pending::default();
        pending.begin(first, 1);
        pending.begin(second, 2);
        let wide = "雪x".repeat(64 * 1024);
        pending.add(ask(&a, "x]\\", "owner", &wide));
        pending.add(ask(&b, "x]\\", "foreign", "foreign"));
        let first_read = pending.end(first, 1).unwrap();
        let second_read = pending.end(second, 2).unwrap();
        let one = first_read.into_changes().unwrap();
        let two = second_read.into_changes().unwrap();
        let key = key(&a, "x]\\");
        let Some(WaitingSnapshot::Shared(one)) = &one[&key] else { panic!("expected shared snapshot") };
        let Some(WaitingSnapshot::Shared(two)) = &two[&key] else { panic!("expected shared snapshot") };
        assert!(Arc::ptr_eq(one, two));
        // Reopen using caller-spelled location b; the reply may resolve to a.
        pending.begin(second, 3);
        assert!(!pending.add(ask(&a, "x]\\", "event", "new event")));
        pending.add(ask(&a, "gone", "gone", "gone"));
        pending.add(ask(&a, "deleted", "deleted", "deleted"));
        pending.remove(&a, "deleted");
        let overtook = pending.end(second, 3).unwrap();
        let snapshot = vec![
            ask(&a, "x]\\", "snapshot", "snapshot").info,
            ask(&a, "x]\\", "duplicate", "duplicate").info,
            ask(&a, "deleted", "deleted", "old deleted").info,
        ];
        let owners = pending.publish(overtook, &a, snapshot, |owner| owner == "gone").unwrap();
        assert!(owners.contains("owner") && owners.contains("snapshot") && owners.contains("duplicate"));
        assert_eq!(pending.of("snapshot").next().unwrap().info.title, "snapshot");
        assert_eq!(pending.of("duplicate").count(), 1);
        assert_eq!(pending.of("event").count(), 0);
        assert_eq!(pending.of("foreign").count(), 1);
        assert_eq!(pending.of("gone").count(), 0);
        assert_eq!(pending.of("deleted").count(), 0);
    }
}
