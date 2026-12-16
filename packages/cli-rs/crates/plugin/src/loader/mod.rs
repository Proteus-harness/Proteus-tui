//! Discover legacy plugin entries for the manager. Only built-in plugins run in this TUI.

// Legacy plugin entries are listed without activating an external runtime.
#![allow(dead_code, unused_imports, unused_variables)]

pub mod approval;
pub(crate) mod requests;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use crate::{Host, Registry, SKIPPED, SKIPPED_OFF, Status};
use approval::{Approvals, Artifact, Decision};

/// The file name of a native plugin library, which no carrier loads: `plugin.so`, `plugin.dylib`, or `plugin.dll`.
pub fn entry_file() -> String {
    format!("plugin.{}", std::env::consts::DLL_EXTENSION)
}

/// A `plugins` entry of `cli.json` that names no built-in: a TypeScript package or path, or a script plugin directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Configured {
    pub target: String,
    /// The entry's `options` as JSON text.
    pub options: Option<String>,
}

/// One plugin to reconcile: a discovered directory or a configured entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The configured target, or the discovered directory's path.
    pub target: String,
    /// The local path the target names, if it is one.
    pub local: Option<PathBuf>,
    pub options: Option<String>,
    /// Found in a project's `plugins` directory, and not named by a `cli.json` entry: it needs approval.
    pub project: bool,
}

impl Target {
    /// The native plugin library the target is or holds ([`entry_file`]), which is skipped ([`crate::SKIPPED_NATIVE`]).
    pub fn library(&self) -> Option<PathBuf> {
        let local = self.local.as_ref()?;
        let extension = std::env::consts::DLL_EXTENSION;
        if local.extension().is_some_and(|known| known == extension) && local.is_file() {
            return Some(local.clone());
        }
        Some(local.join(entry_file())).filter(|entry| entry.is_file())
    }
}

/// The build a target holds on the disk now ([`Loader::found`]).
pub enum Found {
    /// Nothing to approve, and why: a target that names no plugin the loader runs.
    Refused(String),
}

impl Found {
    /// The artifact: a tree is hashed now ([`Artifact::tree`]).
    pub fn identify(self) -> Result<Artifact, String> {
        match self {
            Self::Refused(error) => Err(error),
        }
    }

    /// Whether [`Found::identify`] walks a tree, which the caller runs off the UI thread.
    pub fn walks(&self) -> bool {
        match self {
            Self::Refused(_) => false,
        }
    }
}

pub struct Loader {
    /// The global config directory, whose `plugins` directory is always searched and which relative
    /// `plugins` paths start from (TS `path.dirname(config.path)`).
    config_dir: PathBuf,
    cwd: PathBuf,
    configured: RefCell<Vec<Configured>>,
    // Reconcile on the host thread, even without a running plugin handle.
    _ui_thread: std::marker::PhantomData<Rc<()>>,
    /// The targets of the last reconcile, so a removed one leaves the registry whatever its status.
    listed: RefCell<Vec<String>>,
    /// The targets logged as skipped.
    skipped: RefCell<HashSet<String>>,
    /// The user's decisions on project plugins.
    approvals: Approvals,
    /// The project targets held back for approval, with the artifact the user is asked about, or why it cannot be
    /// read.
    held: RefCell<HashMap<String, Result<Artifact, String>>>,
    /// The last answer the user gave on each target, counted ([`Loader::deciding`]).
    answers: RefCell<HashMap<String, u64>>,
    /// Lists every target as skipped and loads none ([`Loader::without_plugins`]).
    off: bool,
}

/// `path` without a verbatim prefix ([`opencode_util::path::strip_verbatim`]).
fn plain(path: PathBuf) -> PathBuf {
    match path.to_str() {
        Some(text) => PathBuf::from(opencode_util::path::strip_verbatim(text).into_owned()),
        None => path,
    }
}

// Keep the display name of legacy local entries without resolving or running a package.
fn package_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let package: serde_json::Value = serde_json::from_str(&text).ok()?;
    package.get("name")?.as_str().filter(|name| !name.is_empty()).map(str::to_owned)
}

impl Loader {
    pub fn new(config_dir: PathBuf, cwd: PathBuf, configured: Vec<Configured>) -> Self {
        Self {
            config_dir,
            cwd,
            configured: RefCell::new(configured),
            _ui_thread: std::marker::PhantomData,
            listed: RefCell::default(),
            skipped: RefCell::default(),
            approvals: Approvals::default(),
            held: RefCell::default(),
            answers: RefCell::default(),
            off: false,
        }
    }

    /// Loads no target, of any carrier: each is listed as skipped ([`crate::SKIPPED_NO_PLUGINS`]), and a project's is
    /// not asked about. The client's `--no-plugins`, the way out of a plugin that keeps it from starting.
    pub fn without_plugins(self) -> Self {
        Self { off: true, ..self }
    }

    /// Keeps the decisions on project plugins in `approvals` rather than in memory.
    pub fn with_approvals(self, approvals: Approvals) -> Self {
        Self { approvals, ..self }
    }

    /// Merges discovered and configured targets by local path. Later entries replace earlier ones in place.
    pub fn targets(&self) -> Vec<Target> {
        let directories = plugin_directories(&self.config_dir, &self.cwd);
        let discovered = directories.iter().enumerate().flat_map(|(index, directory)| {
            discover(std::slice::from_ref(directory)).into_iter().map(move |path| Target {
                target: path.to_string_lossy().into_owned(),
                local: Some(path),
                options: None,
                project: index > 0,
            })
        });
        let configured = self.configured.borrow();
        let configured = configured.iter().map(|entry| Target {
            target: entry.target.clone(),
            local: local_source(&entry.target, &self.config_dir),
            options: entry.options.clone(),
            project: false,
        });
        let mut targets: Vec<Target> = Vec::new();
        for target in discovered.chain(configured) {
            let key = |target: &Target| {
                target
                    .local
                    .as_ref()
                    .map_or_else(|| target.target.clone(), |local| local.to_string_lossy().into_owned())
            };
            // A library file or its containing directory.
            let same_file = |known: &Target| {
                let file = |target: &Target| {
                    target.library().or_else(|| target.local.clone()).and_then(|file| identity(&file))
                };
                file(known).is_some_and(|known| file(&target) == Some(known))
            };
            let alias = |known: &Target| known.project && !target.project && same_file(known);
            match targets.iter().position(|known| key(known) == key(&target) || alias(known)) {
                Some(index) => targets[index] = target,
                None => targets.push(target),
            }
        }
        targets
    }

    /// The artifact the user is asked about for the project plugin of `target`, or why it cannot be read; `None` when
    /// the plugin is not held back.
    pub fn held(&self, target: &str) -> Option<Result<Artifact, String>> {
        self.held.borrow().get(target).cloned()
    }

    /// Why decisions are not saved, when the state directory was refused ([`Approvals::open`]).
    pub fn unsaved(&self) -> Option<String> {
        self.approvals.unsaved().map(str::to_owned)
    }

    /// Replaces the configured entries, after `cli.json` changed; the next [`Loader::reconcile`] applies them.
    pub fn set_configured(&self, configured: Vec<Configured>) {
        self.configured.replace(configured);
    }

    /// The directories whose changes can change the targets: the `plugins` directories and `cwd`'s (or, while
    /// one is missing, the nearest of its `.opencode` directory and the one above that exists), each local
    /// target's directory,
    /// and the directory of each configured library. Missing ones are left out.
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let mut directories = plugin_directories(&self.config_dir, &self.cwd);
        directories.push(self.cwd.join(".opencode/plugins"));
        let mut dirs: Vec<PathBuf> = directories
            .iter()
            .filter_map(|dir| dir.ancestors().take(3).find(|dir| dir.is_dir()).map(Path::to_path_buf))
            .collect();
        for target in self.targets() {
            let Some(local) = target.local else { continue };
            let dir = if local.is_dir() { local } else { local.parent().map(Path::to_path_buf).unwrap_or(local) };
            dirs.push(dir);
        }
        let mut unique: Vec<PathBuf> = Vec::new();
        for dir in dirs.into_iter().filter(|dir| dir.is_dir()) {
            if !unique.contains(&dir) {
                unique.push(dir);
            }
        }
        unique
    }

    /// Brings the registry in line with the targets and their builds, then remounts the host's route when
    /// anything changed. Returns whether it did.
    pub fn reconcile(&self, host: &Rc<dyn Host>, registry: &Registry) -> bool {
        let targets = self.targets();
        let mut changed = false;
        let removed = self
            .listed
            .borrow()
            .iter()
            .filter(|target| !targets.iter().any(|known| known.target == **target))
            .cloned()
            .collect::<Vec<_>>();
        for target in removed {
            self.held.borrow_mut().remove(&target);
            registry.unload(host, &target);
            registry.set_unloaded(&target, None);
            changed = true;
        }
        self.listed.replace(targets.iter().map(|target| target.target.clone()).collect());
        for target in &targets {
            changed |= self.reconcile_target(host, registry, target);
        }
        if changed {
            crate::behave::remount(&**host);
        }
        changed
    }

    fn reconcile_target(&self, host: &Rc<dyn Host>, registry: &Registry, target: &Target) -> bool {
        let name = target.target.as_str();
        // What the manager lists before this reconcile: a failure is told only when it is not listed already.
        let listed = registry.entries().into_iter().find(|entry| entry.target.as_deref() == Some(name));
        let listed = listed.map(|entry| entry.status);
        let skip = |reason: &str| {
            let status = Some(Status::Skipped(reason.to_owned()));
            let changed = registry
                .entries()
                .iter()
                .all(|entry| entry.target.as_deref() != Some(name) || Some(&entry.status) != status.as_ref());
            // Only now is it known that the target has no native build.
            if self.skipped.borrow_mut().insert(name.to_owned()) {
                log::warn!("plugin {name} skipped: {reason}");
                if let Some(package) = target.local.as_deref().and_then(package_name) {
                    registry.set_label(name, package);
                }
            }
            registry.set_unloaded(name, status);
            changed
        };
        if self.off {
            return skip(crate::SKIPPED_NO_PLUGINS);
        }
        if target.library().is_none()
            && let Some(dir) = &target.local
            && let Some(carrier) = crate::source::carrier(dir)
        {
            match carrier {
                crate::source::Carrier::Luau => return skip(crate::SKIPPED_NO_LUAU),
                crate::source::Carrier::Script => {
                    return skip(crate::SKIPPED_NO_SCRIPT);
                }
            }
        }
        if target.library().is_none() {
            self.held.borrow_mut().remove(name);
            // What ran from a project's plugin whose build went stops now, not at the next reconcile.
            if target.project {
                registry.unload(host, name);
            }
            if target.local.is_none() && registry.selects(name) {
                registry.set_unloaded(name, None);
                return false;
            }
            return skip(match &target.local {
                None => SKIPPED_OFF,
                Some(local) if local.is_dir() => SKIPPED_OFF,
                _ => SKIPPED,
            });
        }
        skip(crate::SKIPPED_NATIVE)
    }

    /// Records the user's `decision` on `artifact`, the build of `target` they were shown, once `now`, what
    /// [`Loader::found`] identified on the disk after the answer, is that build. It is recorded only while that build
    /// is the one held back: `Ok(false)` records nothing when the build changed since, and the user is asked about the
    /// new one. An error when it cannot be saved; nothing changes then. The next [`Loader::reconcile`] applies it: an
    /// approved build loads, a declined one is not asked about again.
    pub fn decide(
        &self,
        target: &str,
        artifact: &Artifact,
        decision: Decision,
        now: Option<Result<Artifact, String>>,
    ) -> Result<bool, String> {
        if self.held.borrow().get(target) != Some(&Ok(artifact.clone())) {
            return Ok(false);
        }
        // An approval applies only if the build on disk still matches the one shown in the prompt.
        if now.as_ref().is_none_or(|now| now.as_ref() != Ok(artifact)) {
            return Ok(false);
        }
        self.approvals.decide(artifact, decision).map(|()| true)
    }

    /// Sequence answers because their disk checks can finish out of order.
    pub fn deciding(&self, target: &str) -> u64 {
        let mut answers = self.answers.borrow_mut();
        let answer = answers.entry(target.to_owned()).or_default();
        *answer += 1;
        *answer
    }

    /// Whether the user answered on `target` again since the answer [`Loader::deciding`] counted as `answer`: then that
    /// answer is not recorded, and nothing is said about it.
    pub fn superseded(&self, target: &str, answer: u64) -> bool {
        self.answers.borrow().get(target).is_some_and(|last| *last != answer)
    }

    /// Find the local target for a pending decision. External packages remain disabled.
    pub fn found(&self, target: &str) -> Option<Found> {
        let known = self.targets().into_iter().find(|known| known.target == target)?;
        Some(Found::Refused(match known.library() {
            Some(file) => format!("{}: {}", file.display(), crate::SKIPPED_NATIVE),
            None => format!("{}: no build", known.target),
        }))
    }

    /// Returns the approved artifact or holds the target pending. The error indicates whether the manager list
    /// changed.
    fn approved(
        &self,
        host: &Rc<dyn Host>,
        registry: &Registry,
        target: &str,
        artifact: Result<Artifact, String>,
    ) -> Result<Artifact, bool> {
        let artifact = match artifact {
            Ok(artifact) => artifact,
            Err(error) => return Err(self.hold(host, registry, target, Err(error), None)),
        };
        match self.approvals.decision(&artifact) {
            Some(Decision::Approved) => {
                self.held.borrow_mut().remove(target);
                Ok(artifact)
            }
            decision => Err(self.hold(host, registry, target, Ok(artifact), decision)),
        }
    }

    /// Holds back the project build of `target` that the user has not approved, or that cannot be identified:
    /// whatever runs from `target` stops, and it is listed pending, or declined. A new pending build that can be read
    /// tells the host.
    fn hold(
        &self,
        host: &Rc<dyn Host>,
        registry: &Registry,
        target: &str,
        artifact: Result<Artifact, String>,
        decision: Option<Decision>,
    ) -> bool {
        let status = match decision {
            Some(Decision::Declined) => Status::Declined,
            _ => Status::Pending,
        };
        if let Err(error) = &artifact {
            log::warn!("plugin {target} is held back: {error}");
        }
        registry.unload(host, target);
        let listed =
            registry.entries().iter().any(|entry| entry.target.as_deref() == Some(target) && entry.status == status);
        registry.set_unloaded(target, Some(status.clone()));
        let asked = self.held.borrow_mut().insert(target.to_owned(), artifact.clone()).as_ref() == Some(&artifact);
        if status == Status::Pending && !asked && artifact.is_ok() {
            host.pending(target);
        }
        // A plugin loaded from `target` was not listed with this status, so its unload counts too.
        !listed
    }
}

/// The project root of `cwd`: the nearest ancestor with `.git` or `.hg`, else `cwd`.
pub fn project_root(cwd: &Path) -> PathBuf {
    cwd.ancestors().find(|dir| dir.join(".git").exists() || dir.join(".hg").exists()).unwrap_or(cwd).to_path_buf()
}

/// What tells a file from another however it is named: its device and inode, or its file index on Windows.
fn identity(file: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(file).ok().map(|metadata| (metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        opencode_util::win::file_index(file).ok().map(|index| (0, index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::canonicalize(file).ok().map(|_| (0, 0))
    }
}

/// The `plugins` directories to search: the global config directory's, then each `.opencode` directory from the
/// project root ([`project_root`]) down to `cwd`. Directories other than the global one and the project's that do not
/// exist are left out.
pub fn plugin_directories(config_dir: &Path, cwd: &Path) -> Vec<PathBuf> {
    let ancestors: Vec<PathBuf> = {
        let mut ancestors: Vec<PathBuf> = cwd.ancestors().map(Path::to_path_buf).collect();
        ancestors.reverse();
        ancestors
    };
    let root = project_root(cwd);
    let project = ancestors.iter().position(|dir| *dir == root).unwrap_or(ancestors.len().saturating_sub(1));
    let project_config = ancestors.get(project).map(|dir| dir.join(".opencode"));
    let mut directories = vec![config_dir.to_path_buf()];
    directories.extend(
        ancestors
            .iter()
            .skip(project)
            .map(|dir| dir.join(".opencode"))
            .filter(|dir| Some(dir) == project_config.as_ref() || dir.is_dir()),
    );
    let mut unique: Vec<PathBuf> = Vec::new();
    for dir in directories {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
    }
    unique.into_iter().map(|dir| dir.join("plugins")).collect()
}

/// The plugin directories inside `directories`: every subdirectory, or symlink to one, by name in each.
pub fn discover(directories: &[PathBuf]) -> Vec<PathBuf> {
    directories
        .iter()
        .flat_map(|directory| {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(directory)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            // `localeCompare` without the ICU tables: case-insensitive, then by code point.
            entries.sort_by_key(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                (name.to_lowercase(), name)
            });
            entries
        })
        .collect()
}

/// The local path a `plugins` target names: a `file://` URL, or a `./`, `../`, or absolute path resolved against
/// `directory`. A package name is not local. A URL decodes as TS `fileURLToPath` does; one that names no local file (a
/// remote host) is not local. Absolute is `path.isAbsolute`: on Windows a rooted path without a drive (`/abs/x`) is
/// absolute too and takes `directory`'s drive.
pub fn local_source(target: &str, directory: &Path) -> Option<PathBuf> {
    let path = if target.starts_with("file://") {
        opencode_api_types::js::parse_url(target).ok()?.to_file_path().ok()?
    } else if target.starts_with("./")
        || target.starts_with("../")
        || (cfg!(windows) && (target.starts_with(".\\") || target.starts_with("..\\")))
        || Path::new(target).has_root()
    {
        directory.join(target)
    } else {
        return None;
    };
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    // Bun resolves nothing under a verbatim directory (win11-runs D2): `\\?\C:\x` is handed on as `C:\x`.
    Some(plain(resolved))
}

#[cfg(test)]
pub(crate) mod tests;
