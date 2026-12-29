//! Subagent tree and session selection.

use opencode_api::generated::{SessionInfo, SessionInterruptInput};
use opencode_store::{SessionStatus, State as Store};
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

use super::{Inner, Page, Row, RowState, Tab, clamp_offset};

use crate::prelude::*;

static AGENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@([A-Za-z0-9_]+) subagent").expect("valid regex"));

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    session: SessionID,
    agent: String,
    title: String,
    running: bool,
    /// Running jobs in its tree. A subagent stays active while any of them runs.
    jobs: Vec<String>,
    current: bool,
    prefix: String,
}

impl Entry {
    fn active(&self) -> bool {
        active(self.running, !self.jobs.is_empty())
    }
}

fn active(running: bool, has_jobs: bool) -> bool {
    running || has_jobs
}

#[derive(Default)]
pub(super) struct State {
    entries: Vec<Entry>,
    selected: usize,
    /// Session at the center of the selection.
    centered: Option<SessionID>,
    was_active: bool,
    offset: usize,
}

impl State {
    fn visible_rows(&self) -> std::ops::Range<usize> {
        super::window(self.entries.len(), self.offset)
    }

    pub(super) fn point(&mut self, slot: usize) -> super::Hit {
        super::point(self.visible_rows(), slot, &mut self.selected)
    }

    fn move_to(&mut self, next: usize, center: bool) {
        self.selected = next;
        self.scroll_to_index(next, center);
    }

    fn scroll_to_index(&mut self, index: usize, center: bool) {
        let len = self.entries.len();
        let height = len.min(super::ROWS);
        if center {
            self.offset = clamp_offset(index as isize - (height / 2) as isize, len);
            return;
        }
        if index >= self.offset + height {
            self.offset = clamp_offset((index + 1) as isize - height as isize, len);
        }
        if index < self.offset {
            self.offset = clamp_offset(index as isize, len);
        }
    }
}

/// The entries the filter keeps, then the tab's effect: center on the current session once per activation, keep the
/// selection in range, and forget it when the tab hides.
pub(super) fn update(inner: &Rc<Inner>, tui: &Tui) {
    if !inner.is_active(Tab::Subagents) {
        let mut state = inner.subagents.borrow_mut();
        state.entries.clear();
        if state.was_active {
            state.centered = None;
            state.selected = 0;
        }
        state.was_active = false;
        return;
    }
    let filter = tui.composer.active.get();
    let entries = tui.data.read(|state| {
        let owned = state.owned_jobs_for(&SessionID::from(state.root(&inner.session)));
        let family = family(state, &inner.session);
        // Keep the old single reservation when most rows match the filter.
        let mut entries = Vec::with_capacity(family.len());
        entries.extend(family.into_iter().filter_map(|(session, prefix)| {
            let jobs = owned.get(session.id.as_str()).map(Vec::as_slice).unwrap_or_default();
            let running = state.status(&session.id) == SessionStatus::Running;
            (active(running, !jobs.is_empty()) == filter).then(|| Entry {
                jobs: jobs.iter().map(|job| job.id().to_owned()).collect(),
                ..entry(session, prefix, &inner.session, running)
            })
        }));
        entries
    });
    let mut state = inner.subagents.borrow_mut();
    state.entries = entries;
    if state.centered.as_ref() != Some(&inner.session) && !state.entries.is_empty() {
        let next = state.entries.iter().position(|entry| entry.current).unwrap_or(0);
        state.centered = Some(inner.session.clone());
        state.selected = next;
        state.scroll_to_index(next, true);
    }
    state.was_active = true;
    if state.selected >= state.entries.len() {
        let last = state.entries.len().saturating_sub(1);
        state.move_to(last, false);
    }
}

pub(super) fn commands(inner: &Rc<Inner>) -> Vec<TuiCommand> {
    vec![
        inner.command("composer.subagent.up", "Previous subagent", |inner, tui| {
            let selected = inner.subagents.borrow().selected;
            if selected == 0 {
                inner.close(tui);
                return;
            }
            inner.subagents.borrow_mut().move_to(selected - 1, true);
            inner.redraw(tui);
        }),
        inner.command("composer.subagent.down", "Next subagent", |inner, tui| {
            {
                let mut state = inner.subagents.borrow_mut();
                if state.entries.is_empty() {
                    return;
                }
                let next = (state.selected + 1) % state.entries.len();
                state.move_to(next, true);
            }
            inner.redraw(tui);
        }),
        inner.command("composer.subagent.select", "Navigate to subagent", |inner, tui| {
            let session = {
                let state = inner.subagents.borrow();
                state.entries.get(state.selected).map(|entry| entry.session.clone())
            };
            if let Some(id) = session {
                tui.navigate(Route::Session { id });
            }
        }),
        inner
            .command("composer.subagent.toggle-activity", "Toggle active subagents", |inner, tui| {
                tui.composer.active.set(!tui.composer.active.get());
                {
                    let mut state = inner.subagents.borrow_mut();
                    state.selected = 0;
                    state.offset = 0;
                }
                inner.refresh(tui);
            })
            .bind(Bind::Key("ctrl+a".to_owned())),
        inner.command("composer.subagent.interrupt", "Interrupt subagent", |inner, tui| {
            let entry = {
                let state = inner.subagents.borrow();
                state.entries.get(state.selected).cloned()
            };
            let Some(entry) = entry else { return };
            let client = tui.data.client().clone();
            let cancels: Vec<_> = entry.jobs.iter().map(|job| tui.data.job_cancel(job)).collect();
            tui.app.runtime().spawn(async move {
                if entry.running {
                    let input = SessionInterruptInput { session_id: entry.session, resume: None };
                    if let Err(error) = client.session_interrupt(&input).await {
                        log::warn!("failed to interrupt the subagent: {error}");
                    }
                }
                for cancel in cancels {
                    if let Err(error) = cancel.await {
                        log::warn!("failed to cancel the subagent's job: {error}");
                    }
                }
            });
        }),
    ]
}

pub(super) fn click(inner: &Rc<Inner>, tui: &Tui, slot: usize) {
    let id = {
        let mut state = inner.subagents.borrow_mut();
        if state.point(slot) == super::Hit::Outside {
            return;
        }
        state.entries[state.selected].session.clone()
    };
    tui.app.defer(bind!(tui, |tui, _| tui.navigate(Route::Session { id })));
}

pub(super) fn page(inner: &Rc<Inner>, tui: &Tui) -> Page {
    let filter = tui.composer.active.get();
    let state = inner.subagents.borrow();
    let empty =
        state.entries.is_empty().then(|| format!(" No {} subagents", if filter { "active" } else { "inactive" }));
    let rows = state
        .visible_rows()
        .map(|index| {
            let entry = &state.entries[index];
            let state = if index == state.selected {
                RowState::Focused
            } else if entry.current {
                RowState::Selected
            } else {
                RowState::Base
            };
            Row {
                state,
                text: format!("{}{}: {}", entry.prefix, entry.agent, entry.title),
                status: entry.running.then(|| "Running".to_owned()),
                clickable: true,
            }
        })
        .collect();
    let active = state.entries.get(state.selected).is_some_and(Entry::active);
    drop(state);
    let mut hints = Vec::new();
    if active {
        hints.push(("interrupt".to_owned(), tui.keymap.shortcut("composer.subagent.interrupt").unwrap_or_default()));
    }
    hints.push((
        format!("show {}", if filter { "inactive" } else { "active" }),
        tui.keymap.shortcut("composer.subagent.toggle-activity").unwrap_or_default(),
    ));
    Page { empty, rows, hints }
}

fn entry(session: &SessionInfo, prefix: String, current: &SessionID, running: bool) -> Entry {
    let title = crate::dialogs::session_list::title(session);
    let found = AGENT.captures(&title);
    let agent = match (&session.agent, &found) {
        (Some(agent), _) => opencode_ui::tool_info::titlecase(&agent.0),
        (None, Some(found)) => opencode_ui::tool_info::titlecase(&found[1]),
        (None, None) => "Subagent".to_owned(),
    };
    let marker = found.and_then(|found| found.get(0).map(|marker| marker.range()));
    let title = match marker {
        Some(marker) => title_without_marker(title, marker),
        None => title,
    };
    Entry {
        current: session.id == *current,
        session: session.id.clone(),
        agent,
        title,
        running,
        jobs: Vec::new(),
        prefix,
    }
}

fn title_without_marker(title: String, matched: std::ops::Range<usize>) -> String {
    let left = title[..matched.start].trim_start();
    let right = title[matched.end..].trim_end();
    if left.is_empty() {
        return if right.is_empty() { title } else { right.trim_start().to_owned() };
    }
    if right.is_empty() {
        return left.trim_end().to_owned();
    }
    // Preserve whitespace on both sides of the marker when it is internal.
    let mut stripped = String::with_capacity(left.len() + right.len());
    stripped.push_str(left);
    stripped.push_str(right);
    stripped
}

/// `sessionFamily`: every descendant of the root of `id`, depth first, each with its tree prefix.
fn family<'a>(store: &'a Store, id: &SessionID) -> Vec<(&'a SessionInfo, String)> {
    let Some(mut root) = store.session(id) else { return Vec::new() };
    let mut seen = HashSet::from([&root.id]);
    // Stop at the last loaded root: pending/unknown parents have no row here.
    while let Some(parent) = root.parent_id.as_ref().and_then(|parent| store.session(parent)) {
        if !seen.insert(&parent.id) {
            break;
        }
        root = parent;
    }
    family_rows(&root.id, store.loaded_sessions())
}

// Keep the first child in the map itself. A single-child group never allocates a separate list.
enum Children<'a> {
    One(&'a SessionInfo),
    Many(Vec<&'a SessionInfo>),
}

impl<'a> Children<'a> {
    fn push(&mut self, session: &'a SessionInfo) {
        match self {
            Self::One(first) => {
                let mut group = Vec::with_capacity(4);
                group.extend([*first, session]);
                *self = Self::Many(group);
            }
            Self::Many(group) => group.push(session),
        }
    }

    fn as_slice(&self) -> &[&'a SessionInfo] {
        match self {
            Self::One(session) => std::slice::from_ref(session),
            Self::Many(group) => group,
        }
    }
}

fn family_rows<'a>(
    root: &SessionID,
    sessions: impl Iterator<Item = &'a SessionInfo>,
) -> Vec<(&'a SessionInfo, String)> {
    let mut children: HashMap<&SessionID, Children<'a>> = HashMap::new();
    for session in sessions {
        if let Some(parent) = &session.parent_id {
            children.entry(parent).and_modify(|group| group.push(session)).or_insert(Children::One(session));
        }
    }
    // Take groups on first descent, so families elsewhere in the store are
    // not sorted and a repeated parent can never expand its children twice.
    // Stable ties keep their original store order.
    let mut take = |id: &SessionID| {
        let mut group = children.remove(id)?;
        if let Children::Many(sessions) = &mut group {
            sessions.sort_by(|a, b| b.time.updated.total_cmp(&a.time.updated));
        }
        Some((group, 0))
    };
    let Some(first) = take(root) else { return Vec::new() };
    let mut out: Vec<(&SessionInfo, String)> = Vec::new();
    // Store the parent's one-based row position; zero means a root-level row.
    let mut stack = vec![(first, 0usize)];
    while let Some(((siblings, index), parent)) = stack.last_mut() {
        let siblings = siblings.as_slice();
        let Some(&session) = siblings.get(*index) else {
            stack.pop();
            continue;
        };
        *index += 1;
        let last = *index == siblings.len();
        let prefix = parent.checked_sub(1).map_or_else(String::new, |index| child_guide(&out[index].1, last));
        out.push((session, prefix));
        if let Some(next) = take(&session.id) {
            stack.push((next, out.len()));
        }
    }
    out
}

/// A child inherits its parent's guide, replacing the parent's branch with its continuation.
fn child_guide(parent: &str, last: bool) -> String {
    let branch = if last { "└─ " } else { "├─ " };
    if parent.is_empty() {
        // The first generation has no branch and contributes no continuation.
        return branch.to_owned();
    }
    let (stem, continuation) = match parent.strip_suffix("└─ ") {
        Some(stem) => (stem, "   "),
        None => (parent.strip_suffix("├─ ").expect("a nonempty tree guide ends in a branch"), "│  "),
    };
    let mut guide = String::with_capacity(stem.len() + continuation.len() + branch.len());
    guide.push_str(stem);
    guide.push_str(continuation);
    guide.push_str(branch);
    guide
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, parent: Option<&str>, updated: f64) -> SessionInfo {
        let mut session = SessionInfo {
            id: SessionID(id.into()),
            parent_id: parent.map(|parent| SessionID(parent.into())),
            ..SessionInfo::default()
        };
        session.time.updated = updated;
        session
    }

    #[test]
    fn family_rows_keep_sibling_order_and_tree_guides() {
        let sessions = [
            session("a", Some("root"), 1.0),
            session("other", Some("other-root"), 99.0),
            session("b", Some("root"), 2.0),
            session("tie", Some("root"), 2.0),
            session("leaf", Some("b"), 1.0),
        ];
        let rows = family_rows(&SessionID("root".into()), sessions.iter());
        assert_eq!(
            rows.iter().map(|(row, guide)| (row.id.as_str(), guide.as_str())).collect::<Vec<_>>(),
            [("b", ""), ("leaf", "└─ "), ("tie", ""), ("a", "")],
        );
    }

    #[test]
    fn a_single_child_promotes_without_moving_equal_siblings() {
        let sessions = [
            session("first", Some("root"), 2.0),
            session("child", Some("first"), 10.0),
            session("unrelated", Some("other-root"), 99.0),
            session("second", Some("root"), 2.0),
            session("fast", Some("root"), 3.0),
        ];
        let rows = family_rows(&SessionID("root".into()), sessions.iter());
        assert_eq!(
            rows.iter().map(|(row, guide)| (row.id.as_str(), guide.as_str())).collect::<Vec<_>>(),
            [("fast", ""), ("first", ""), ("child", "└─ "), ("second", "")],
        );
    }

    #[test]
    fn nested_guide_keeps_each_parents_continuation() {
        let sessions = [
            session("root-first", Some("root"), 5.0),
            session("branch", Some("root-first"), 4.0),
            session("vertical", Some("branch"), 3.0),
            session("last-child", Some("root-first"), 2.0),
            session("space", Some("last-child"), 1.0),
            session("root-last", Some("root"), 0.0),
        ];
        let rows = family_rows(&SessionID("root".into()), sessions.iter());
        assert_eq!(
            rows.iter().map(|(row, guide)| (row.id.as_str(), guide.as_str())).collect::<Vec<_>>(),
            [
                ("root-first", ""),
                ("branch", "├─ "),
                ("vertical", "│  └─ "),
                ("last-child", "└─ "),
                ("space", "   └─ "),
                ("root-last", ""),
            ],
        );
    }

    #[test]
    fn a_cycle_cannot_expand_the_root_group_twice() {
        let sessions = [session("root", Some("child"), 1.0), session("child", Some("root"), 1.0)];
        let rows = family_rows(&SessionID("root".into()), sessions.iter());
        assert_eq!(rows.iter().map(|(row, _)| row.id.as_str()).collect::<Vec<_>>(), ["child", "root"]);
    }
}
