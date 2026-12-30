//! Running background jobs of the session trees a view synced (TS `data.job`). Settled jobs leave the store.

use std::collections::HashMap;
use std::sync::Arc;

use indexmap::IndexMap;
use opencode_api::generated::*;

use crate::changes::Touched;
use crate::core::{Effect, Jobs, Ticket};
use crate::reads::{Read, SessionRead};
use crate::sessions::SessionKey;
use crate::state::{Error, Overlay, State};

/// Counts for views that need job activity but not job references.
pub struct RunningJobCounts<'a> {
    scripts: usize,
    owners: HashMap<&'a str, (usize, &'a JobInfo)>,
}

impl RunningJobCounts<'_> {
    pub fn scripts(&self) -> usize {
        self.scripts
    }

    pub fn owned(&self, id: &str) -> usize {
        self.owners.get(id).map_or(0, |(count, _)| *count)
    }
}

impl State {
    /// Running jobs owned by `session` or any session below it: a synced tree's listed members, plus jobs whose
    /// owner loaded session info places below it. In arrival order.
    pub fn jobs(&self, session: &SessionID) -> Vec<&JobInfo> {
        self.jobs_iter(session).collect()
    }

    fn jobs_iter<'a, 's>(
        &'a self, session: &'s SessionID,
    ) -> impl Iterator<Item = &'a JobInfo> + use<'a, 's> {
        let members = self.sessions.get(session).and_then(|session| session.job_tree.as_ref());
        self.jobs
            .values()
            .filter(move |job| members.is_some_and(|members| members.contains(job.id())) || self.job_within(job, session))
    }

    /// The running jobs in each session's tree (TS `ownedJobs`), by session, each in the order of `jobs`. A subagent
    /// job belongs to the child it runs, which runs in a direct child of the session that started it, so a child whose
    /// parent is not loaded still reaches it. One walk up from each job serves a whole family, where asking per member
    /// walked every job once per member.
    pub fn owned_jobs<'a>(&'a self, jobs: &[&'a JobInfo]) -> HashMap<&'a str, Vec<&'a JobInfo>> {
        self.group_owned_jobs(jobs.iter().copied())
    }

    /// Ownership groups for a session without materializing the ordered job list.
    pub fn owned_jobs_for(&self, session: &SessionID) -> HashMap<&str, Vec<&JobInfo>> {
        self.group_owned_jobs(self.jobs_iter(session))
    }

    fn group_owned_jobs<'a>(&'a self, jobs: impl Iterator<Item = &'a JobInfo>) -> HashMap<&'a str, Vec<&'a JobInfo>> {
        let mut owned: HashMap<&str, Vec<&JobInfo>> = HashMap::new();
        for job in jobs {
            self.visit_job_owners(job, |id| {
                let list = owned.entry(id).or_default();
                // Seen on this walk: the parents loop.
                if list.last().is_some_and(|last| std::ptr::eq(*last, job)) {
                    return false;
                }
                list.push(job);
                true
            });
        }
        owned
    }

    /// A single ordered walk for the prompt footer and the family summary.
    /// Keep only a count and the last visited job, not one reference per ancestor.
    pub fn running_job_counts(&self, session: &SessionID) -> RunningJobCounts<'_> {
        let mut counts = RunningJobCounts { scripts: 0, owners: HashMap::new() };
        for job in self.jobs_iter(session) {
            if matches!(job, JobInfo::Codemode(_)) && job.session_id() == session.0 {
                counts.scripts += 1;
            }
            self.visit_job_owners(job, |id| {
                let (count, last) = counts.owners.entry(id).or_insert((0, job));
                if *count != 0 && std::ptr::eq(*last, job) {
                    return false;
                }
                *count += 1;
                *last = job;
                true
            });
        }
        counts
    }

    fn visit_job_owners<'a>(&'a self, job: &'a JobInfo, mut visit: impl FnMut(&'a str) -> bool) {
        let owner = job.session_id();
        let child = match job {
            JobInfo::Subagent(job) => Some(job.child_session_id.as_str()),
            _ => None,
        };
        let mut current = Some(child.unwrap_or(owner));
        while let Some(id) = current {
            if !visit(id) {
                break;
            }
            let parent = self.session(id).and_then(|info| info.parent_id.as_ref()).map(SessionID::as_str);
            current = parent.or_else(|| (Some(id) == child).then_some(owner));
        }
    }

    pub(crate) fn on_job_updated(&mut self, info: &JobInfo) {
        if info.status() != Some(&JobStatus::Running) {
            return self.end_job(info.id());
        }
        // Only in-flight reads share this immutable event. Keep the live map inline
        // for the frequent job scans, and allocate no shared value without a read.
        let mut shared = None;
        // The overlay loop already visits the sessions. Retain only a few
        // synced root keys on the stack; a wide store uses the known ancestry.
        const SMALL_ROOTS: usize = 16;
        let mut small_roots = [None; SMALL_ROOTS];
        let mut root_count = 0;
        for (key, session) in self.sessions.entries_mut() {
            if session.job_tree.is_some() && root_count <= SMALL_ROOTS {
                if root_count < SMALL_ROOTS {
                    small_roots[root_count] = Some(key);
                }
                root_count += 1;
            }
            if let Some(read) = session.job_read.as_mut() {
                let info = shared.get_or_insert_with(|| Arc::new(info.clone()));
                read.record(info.id(), Some(Arc::clone(info)));
            }
        }
        self.jobs.insert(info.id().to_owned(), info.clone());
        if root_count > SMALL_ROOTS {
            for root in self.job_roots(info) {
                self.sessions[root].job_tree.get_or_insert_default().insert(info.id().to_owned());
            }
        } else {
            for root in small_roots[..root_count].iter().flatten().copied() {
                if self.job_within(info, &self.sessions[root].id) {
                    self.sessions[root].job_tree.get_or_insert_default().insert(info.id().to_owned());
                }
            }
        }
        self.log_job(info);
    }

    /// A subagent job runs one busy period of its child, so the child's execution ending ends the job too. A server
    /// without `experimental.job.updated` lists the job but never says it ended.
    pub(crate) fn end_subagent_jobs(&mut self, child: &SessionID) {
        let ended: Vec<String> = self
            .jobs
            .values()
            .filter(|job| matches!(job, JobInfo::Subagent(job) if job.child_session_id == *child))
            .map(|job| job.id().to_owned())
            .collect();
        for id in ended {
            self.end_job(&id);
        }
    }

    /// Drops a settled job, also from the list reads in flight.
    fn end_job(&mut self, id: &str) {
        for read in self.sessions.iter_mut().filter_map(|session| session.job_read.as_mut()) {
            read.record(id, None);
        }
        let Some(job) = self.jobs.shift_remove(id) else { return };
        for members in self.sessions.iter_mut().filter_map(|session| session.job_tree.as_mut()) {
            members.remove(id);
        }
        self.log_job(&job);
    }

    /// Forgets a tree's jobs (its session was removed).
    pub(crate) fn remove_job_tree(&mut self, root: SessionKey) {
        let session = &mut self.sessions[root];
        session.job_read = None;
        session.reads[SessionRead::Jobs].invalidate();
        let Some(members) = session.job_tree.take() else { return };
        for id in &members {
            if let Some(job) = self.jobs.shift_remove(id) {
                self.log_job(&job);
            }
        }
    }

    /// Logs a job's owner, and the child a subagent job runs.
    fn log_job(&mut self, job: &JobInfo) {
        self.touch(job.session_id(), Touched::JOBS);
        if let JobInfo::Subagent(job) = job {
            self.touch(&job.child_session_id, Touched::JOBS);
        }
    }

    /// Whether a session is `ancestor` or below it, by the parents in loaded session info.
    fn within_tree(&self, session: &str, ancestor: &str) -> bool {
        let (mut current, mut checkpoint) = (session, session);
        let (mut span, mut remaining) = (1usize, 1);
        loop {
            if current == ancestor {
                return true;
            }
            let Some(next) = self.session(current).and_then(|info| info.parent_id.as_ref()).map(SessionID::as_str)
            else {
                return false;
            };
            // Checkpoints at geometrically growing intervals detect parent cycles without a visited set.
            // A repeated checkpoint was already tested against the requested ancestor.
            if next == checkpoint {
                return false;
            }
            remaining -= 1;
            if remaining == 0 {
                checkpoint = next;
                span = span.saturating_mul(2);
                remaining = span;
            }
            current = next;
        }
    }

    /// Only synced roots on either known ancestry can contain this live event.
    /// Walk each known parent record at most once, without a parent walk
    /// per unrelated session.
    fn job_roots(&self, job: &JobInfo) -> Vec<SessionKey> {
        let child = match job {
            JobInfo::Subagent(job) => Some(job.child_session_id.as_str()),
            _ => None,
        };
        let mut visited = std::collections::HashSet::new();
        let mut roots = Vec::new();
        for origin in [Some(job.session_id()), child].into_iter().flatten() {
            let mut current = Some(origin);
            while let Some(id) = current {
                let Some(key) = self.sessions.key(id) else { break };
                if !visited.insert(key) {
                    break;
                }
                let Some(session) = self.sessions.live(key) else { break };
                if session.job_tree.is_some() {
                    roots.push(key);
                }
                current = session.info.as_ref().and_then(|info| info.parent_id.as_ref()).map(SessionID::as_str);
            }
        }
        roots
    }

    /// A subagent job's session is the parent of the child it runs, so either places it in a tree.
    fn job_within(&self, job: &JobInfo, ancestor: &SessionID) -> bool {
        let ancestor = ancestor.as_str();
        self.within_tree(job.session_id(), ancestor)
            || matches!(job, JobInfo::Subagent(job) if self.within_tree(job.child_session_id.as_str(), ancestor))
    }

    /// Begins a read of the running jobs of the tree under the session of `ticket`. Job events received during the read
    /// apply over its answer.
    pub(crate) fn begin_jobs(&mut self, ticket: Ticket) -> Jobs {
        let read = self.token();
        let record = &mut self.sessions[ticket.session()];
        record.job_read = Some(Overlay::new(read));
        Jobs { ticket, root: record.id.clone(), read }
    }

    /// Publishes the job read `read` of `root`, with the events that overtook it. An overflowed overlay publishes
    /// nothing and reads again.
    pub(crate) fn complete_jobs(&mut self, jobs: Jobs, result: Result<Vec<JobInfo>, Error>, effects: &mut Vec<Effect>) {
        let root = jobs.root;
        let read = self
            .sessions
            .get_mut(&root)
            .and_then(|session| session.job_read.take_if(|read| read.ticket() == jobs.read));
        let list = match result {
            Ok(list) => list,
            Err(error) => return self.evict_missing(&error),
        };
        let Some(read) = read else { return };
        let Some(changes) = read.into_changes() else {
            self.invalidate(Read::Session(root.as_str(), SessionRead::Jobs));
            effects.push(Effect::Jobs(root));
            return;
        };
        let mut next: IndexMap<String, JobInfo> = list.into_iter().map(|job| (job.id().to_owned(), job)).collect();
        for (id, change) in changes {
            match change {
                None => {
                    next.shift_remove(&id);
                }
                // The overlay visits each ID once, so this key still has its snapshot membership.
                Some(info) if next.contains_key(&id) || self.job_within(&info, &root) => {
                    next.insert(id, Arc::unwrap_or_clone(info));
                }
                Some(_) => {}
            }
        }
        // Replaced below, and nothing in between reads it.
        let previous = self.sessions.get_mut(&root).and_then(|session| session.job_tree.take()).unwrap_or_default();
        let stale: Vec<String> = self
            .jobs
            .iter()
            .filter(|(id, job)| !next.contains_key(*id) && (previous.contains(*id) || self.job_within(job, &root)))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(job) = self.jobs.shift_remove(&id) {
                self.log_job(&job);
            }
        }
        self.sessions.get_or_insert(&root).job_tree = Some(next.keys().cloned().collect());
        for job in next.values() {
            self.log_job(job);
        }
        self.jobs.extend(next);
        self.touch(&root, Touched::JOBS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_for_a_job_match_every_synced_tree_even_with_incomplete_or_cyclic_parents() {
        let mut state = State::default();
        for (id, parent) in [
            ("root", None),
            ("a", Some("root")),
            ("b", Some("a")),
            ("unread_child", Some("unread")),
            ("x", Some("y")),
            ("y", Some("z")),
            ("z", Some("x")),
        ] {
            let info: SessionInfo = serde_json::from_value(serde_json::json!({
                "id": id, "parentID": parent, "projectID": "project", "cost": 0,
                "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                "time": { "created": 0, "updated": 0 }, "location": { "directory": "/project" },
            }))
            .unwrap();
            let key = state.sessions.entry(id);
            state.sessions[key].info = Some(info);
        }
        let unread = state.sessions.entry("unread");
        state.sessions[unread].job_tree = Some(Default::default());
        for index in 0..16 {
            state.sessions.entry(&format!("unrelated_{index}"));
        }
        for id in ["root", "a", "b", "x", "z"] {
            let key = state.sessions.key(id).unwrap();
            state.sessions[key].job_tree = Some(Default::default());
        }
        for wide in [false, true] {
            if wide {
                for index in 0..16 {
                    let key = state.sessions.key(&format!("unrelated_{index}")).unwrap();
                    state.sessions[key].job_tree = Some(Default::default());
                }
            }
            for owner in ["root", "a", "b", "unread_child", "unread", "missing", "x", "y", "z"] {
                for child in [None, Some("b"), Some("y"), Some("unread_child"), Some("missing"), Some(owner)] {
                    let job: JobInfo = serde_json::from_value(if let Some(child) = child {
                    serde_json::json!({
                        "kind": "subagent", "id": "job", "sessionID": owner, "childSessionID": child,
                        "agent": "general", "description": "task", "status": "running", "time": { "started": 1 }
                    })
                } else {
                    serde_json::json!({
                        "kind": "codemode", "id": "job", "sessionID": owner, "status": "running", "time": { "started": 1 }
                    })
                }).unwrap();
                    let expected: std::collections::HashSet<_> = state
                        .sessions
                        .iter()
                        .filter(|session| session.job_tree.is_some() && state.job_within(&job, &session.id))
                        .filter_map(|session| state.sessions.key(&session.id))
                        .collect();
                    let roots = state.job_roots(&job);
                    assert_eq!(roots.len(), expected.len(), "{owner} {child:?}");
                    assert_eq!(roots.into_iter().collect::<std::collections::HashSet<_>>(), expected);
                    for session in state.sessions.iter_mut() {
                        if let Some(members) = session.job_tree.as_mut() {
                            members.clear();
                        }
                    }
                    state.on_job_updated(&job);
                    let actual: std::collections::HashSet<_> = state
                        .sessions
                        .iter()
                        .filter(|session| session.job_tree.as_ref().is_some_and(|members| members.contains("job")))
                        .filter_map(|session| state.sessions.key(&session.id))
                        .collect();
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn pending_job_reads_share_each_immutable_running_update() {
        let mut state = State::default();
        let roots = (0..8).map(|index| state.sessions.entry(&format!("ses_{index}"))).collect::<Vec<_>>();
        for (index, root) in roots.iter().enumerate() {
            state.sessions[*root].job_read = Some(Overlay::new(index as u64));
        }
        let event = |description: &str| -> JobInfo {
            serde_json::from_value(serde_json::json!({
                "kind": "subagent", "id": "job", "sessionID": "ses_0", "childSessionID": "ses_child",
                "agent": "general", "description": description, "status": "running", "time": { "started": 1 }
            })).unwrap()
        };
        let old = event("old");
        state.on_job_updated(&old);
        let previous = state.sessions[roots[0]].job_read.clone().unwrap().into_changes().unwrap();
        let previous = previous.get("job").unwrap().as_ref().unwrap();
        let new = event(&"x".repeat(256 * 1024));
        state.on_job_updated(&new);
        assert_eq!(state.jobs.get("job"), Some(&new));
        assert_eq!(previous.as_ref(), &old);
        let current = state.sessions[roots[0]].job_read.clone().unwrap().into_changes().unwrap();
        let current = current.get("job").unwrap().as_ref().unwrap();
        assert_eq!(current.as_ref(), &new);
        for root in &roots {
            let changes = state.sessions[*root].job_read.clone().unwrap().into_changes().unwrap();
            assert!(Arc::ptr_eq(changes.get("job").unwrap().as_ref().unwrap(), current));
        }
        state.end_job("job");
        assert!(state.jobs.get("job").is_none());
        for root in roots {
            let changes = state.sessions[root].job_read.clone().unwrap().into_changes().unwrap();
            assert_eq!(changes.get("job"), Some(&None));
        }
    }
}
