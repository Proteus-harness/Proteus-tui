//! Adopts sessions into their project when `worktree.resolved` supplies the repository root.
use std::{cell::OnceCell, collections::HashSet};

use opencode_api::generated::*;

use crate::changes::Touched;
use crate::core::Effect;
use crate::reads::SessionRead;
use crate::state::State;

/// The project of sessions outside any repository (`Project.ID.global`).
const GLOBAL_PROJECT: &str = "global";

impl State {
    /// Projects that are not archived, most recently active first. Equal ones keep TS's
    /// `Object.values` order: array-index IDs ascending, then the rest in insertion order.
    pub fn projects(&self) -> Vec<&Project> {
        let mut projects: Vec<&Project> =
            self.projects.values().filter(|project| project.time.archived.is_none()).collect();
        projects.sort_by_key(|project| {
            (std::cmp::Reverse(project.time.active), array_index(&project.id.0).is_none(), array_index(&project.id.0))
        });
        projects
    }

    pub fn project(&self, id: &ProjectID) -> Option<&Project> {
        self.projects.get(id)
    }

    /// `project.updated` replaces the project: a field the event leaves out is cleared.
    pub(crate) fn on_project_updated(&mut self, data: &ProjectUpdatedData) {
        let project = Project {
            id: data.id.clone(),
            canonical: data.canonical.clone(),
            vcs: data.vcs.clone(),
            name: data.name.clone(),
            icon: data.icon.clone(),
            commands: data.commands.clone(),
            time: data.time.clone(),
            sandboxes: data.sandboxes.clone(),
        };
        self.projects.insert(data.id.clone(), project);
        self.log.projects();
    }

    /// Replaces the cached set as Solid's `reconcile` does: a kept project keeps its place, a new one
    /// goes last, so the order of projects that sort equal does not change between reads.
    pub(crate) fn replace_projects(&mut self, projects: Vec<Project>) {
        let ids: HashSet<&ProjectID> = projects.iter().map(|project| &project.id).collect();
        self.projects.retain(|id, _| ids.contains(id));
        for project in projects {
            self.projects.insert(project.id.clone(), project);
        }
        self.log.projects();
    }

    /// Moves cached sessions into the resolved repository's project. A session of an adopted
    /// project matches by the project's canonical directory; a session whose adopted project is not
    /// cached is read again instead.
    pub(crate) fn on_worktree_resolved(&mut self, data: &WorktreeResolvedData, effects: &mut Vec<Effect>) {
        let adoption = Adoption::new(data);
        for (key, session) in self.sessions.entries_mut() {
            let Some(info) = &mut session.info else { continue };
            let Some(source) = adoption.source(&info.project_id.0) else { continue };
            let directory = match source {
                Source::Alias => self.projects.get(&info.project_id).map(|project| project.canonical.as_str()),
                Source::Session => Some(info.location.directory.as_str()),
            };
            let Some(directory) = directory else {
                session.reads[SessionRead::Info].invalidate();
                effects.push(Effect::Session(session.id.clone()));
                continue;
            };
            let Some(subpath) = adoption.subpath(&info.project_id.0, directory) else { continue };
            info.project_id = data.project_id.clone();
            info.subpath = subpath.map(RelativePath);
            self.log.touch(session, key, Touched::INFO);
        }
    }
}

/// `Worktree.adopt`: the project and subpath a session at `directory` takes when `event` resolves
/// a repository, or `None` when the session stays where it is.
pub fn adopt(project: &str, directory: &str, event: &WorktreeResolvedData) -> Option<(String, Option<String>)> {
    let adoption = Adoption::new(event);
    adoption.source(project)?;
    adoption.subpath(project, directory).map(|subpath| (event.project_id.0.clone(), subpath))
}

enum Source {
    Alias,
    Session,
}

/// The accepted event's normalized root is needed only if a session can move.
struct Adoption<'a> {
    event: &'a WorktreeResolvedData,
    root: OnceCell<(String, Option<String>)>,
}

impl<'a> Adoption<'a> {
    fn new(event: &'a WorktreeResolvedData) -> Self {
        Self { event, root: OnceCell::new() }
    }

    fn source(&self, project: &str) -> Option<Source> {
        if self.event.adopted.as_ref().is_some_and(|ids| ids.iter().any(|id| id.0 == project)) {
            Some(Source::Alias)
        } else {
            (project == self.event.previous.0 || project == GLOBAL_PROJECT).then_some(Source::Session)
        }
    }

    fn subpath(&self, project: &str, directory: &str) -> Option<Option<String>> {
        if project == self.event.project_id.0 {
            return None;
        }
        let (root, folded) = self.root.get_or_init(|| {
            let root = normalize(&self.event.directory.0);
            let folded = is_windows_root(&root).then(|| root.to_lowercase());
            (root, folded)
        });
        let directory = normalize(directory);
        let folded_directory = folded.as_ref().map(|_| directory.to_lowercase());
        let key = folded_directory.as_deref().unwrap_or(&directory);
        let parent = folded.as_deref().unwrap_or(root);
        if key != parent && !key.strip_prefix(parent).is_some_and(|suffix| suffix.starts_with('/')) {
            return None;
        }
        // Case folding can change byte length, so count matching path segments rather than slicing at the root's byte
        // length.
        Some((key != parent).then(|| directory.split('/').skip(root.split('/').count()).collect::<Vec<_>>().join("/")))
    }
}

/// Forward slashes, no empty or `.` segments, `..` applied.
fn normalize(value: &str) -> String {
    value.replace('\\', "/").split('/').fold(String::new(), |mut result, segment| {
        match segment {
            "" | "." => {}
            ".." => result.truncate(result.rfind('/').unwrap_or(0)),
            _ => {
                result.push('/');
                result.push_str(segment);
            }
        }
        result
    })
}

/// The value of a JS array-index key: a canonical decimal below 2^32 - 1, so not `"02"`.
fn array_index(key: &str) -> Option<u32> {
    let value: u32 = key.parse().ok()?;
    (value != u32::MAX && value.to_string() == key).then_some(value)
}

/// `/^\/[a-z]:/i`
fn is_windows_root(root: &str) -> bool {
    let bytes = root.as_bytes();
    bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(directory: &str) -> WorktreeResolvedData {
        WorktreeResolvedData {
            project_id: ProjectID("repository".into()),
            directory: AbsolutePath(directory.into()),
            previous: ProjectID("global".into()),
            adopted: Some(Vec::new()),
        }
    }

    /// Windows: backslashes, and a drive root that matches whatever the case. Case folding can change a string's
    /// length (`İ`), so the root matches by segments, not by its byte length.
    #[test]
    fn a_windows_root_adopts_sessions_whatever_their_case_or_slashes() {
        let adopted = |subpath: &str| Some(("repository".to_owned(), Some(subpath.to_owned())));
        assert_eq!(adopt("global", "\\repo\\.\\Legacy", &event("/repo")), adopted("Legacy"));
        assert_eq!(adopt("global", "c:/repo/App", &event("C:\\Repo")), adopted("App"));
        assert_eq!(adopt("global", "C:\\\u{130}\\ä", &event("c:\\i\u{307}")), adopted("ä"));
    }
}
