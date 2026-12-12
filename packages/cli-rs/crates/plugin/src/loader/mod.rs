//! Discovers plugin targets and reconciles them with the registry. A failed rebuild leaves the running plugin
//! active. Project plugins require approval before loading.

// Legacy plugin entries are listed without activating an external runtime.
#![cfg_attr(not(feature = "script"), allow(dead_code, unused_imports, unused_variables))]

pub mod approval;
pub(crate) mod requests;

use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
#[cfg(script)]
use std::hash::{DefaultHasher, Hasher};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use crate::{Definition, ErrorFn, Host, Registry, SKIPPED, SKIPPED_OFF, Status};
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
    /// A script plugin's directory, checked separately from the UI thread
    /// ([`crate::script::artifact`]); also identified off the UI thread.
    #[cfg(script)]
    Script(PathBuf),
}

impl Found {
    /// The artifact: a tree is hashed now ([`Artifact::tree`]).
    pub fn identify(self) -> Result<Artifact, String> {
        match self {
            Self::Refused(error) => Err(error),
            #[cfg(script)]
            Self::Script(dir) => Artifact::tree(&dir).map(crate::script::artifact),
        }
    }

    /// Whether [`Found::identify`] walks a tree, which the caller runs off the UI thread.
    pub fn walks(&self) -> bool {
        match self {
            Self::Refused(_) => false,
            #[cfg(script)]
            Self::Script(_) => true,
        }
    }
}

/// What the loader last saw of a target.
struct Seen {
    /// The digest of the build it loaded or failed on.
    digest: u64,
    /// The failure of a new build while the previous one keeps running.
    reload: Rc<RefCell<Option<String>>>,
}

pub struct Loader {
    /// The global config directory, whose `plugins` directory is always searched and which relative
    /// `plugins` paths start from (TS `path.dirname(config.path)`).
    config_dir: PathBuf,
    cwd: PathBuf,
    configured: RefCell<Vec<Configured>>,
    seen: RefCell<HashMap<String, Seen>>,
    /// The targets of the last reconcile, so a removed one leaves the registry whatever its status.
    listed: RefCell<Vec<String>>,
    /// The targets logged as skipped.
    skipped: RefCell<HashSet<String>>,
    /// The targets whose last build was refused for an ID another plugin has, with that ID; each loads again once it is
    /// free.
    waiting: RefCell<HashMap<String, String>>,
    /// The user's decisions on project plugins.
    approvals: Approvals,
    /// The project targets held back for approval, with the artifact the user is asked about, or why it cannot be
    /// read.
    held: RefCell<HashMap<String, Result<Artifact, String>>>,
    /// The last answer the user gave on each target, counted ([`Loader::deciding`]).
    answers: RefCell<HashMap<String, u64>>,
    /// A directory with a `plugin.toml` whose entry is `.js` runs as a script plugin ([`crate::script`]).
    #[cfg(script)]
    script: Option<crate::pipe::tree::Trees>,
    /// A script plugin's sources, read and compiled on threads of their own.
    #[cfg(script)]
    script_builds: Option<crate::script::Builds>,
    /// Lists every target as skipped and loads none ([`Loader::without_plugins`]).
    off: bool,
}

/// The path `realpath` gives: `canonicalize`, without the verbatim prefix it gives on Windows (`\\?\C:\x` is `C:\x`),
/// so it compares equal to paths entered by the user.
fn real(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().map(plain)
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
            seen: RefCell::default(),
            listed: RefCell::default(),
            skipped: RefCell::default(),
            waiting: RefCell::default(),
            approvals: Approvals::default(),
            held: RefCell::default(),
            answers: RefCell::default(),
            #[cfg(script)]
            script: None,
            #[cfg(script)]
            script_builds: None,
            off: false,
        }
    }

    /// Loads no target, of any carrier: each is listed as skipped ([`crate::SKIPPED_NO_PLUGINS`]), and a project's is
    /// not asked about. The client's `--no-plugins`, the way out of a plugin that keeps it from starting.
    pub fn without_plugins(self) -> Self {
        Self { off: true, ..self }
    }

    /// Runs the directories with a `plugin.toml` targeting script (`.js`) and no native build as script plugins.
    #[cfg(script)]
    pub fn with_script(self, walked: impl Fn() + Send + Sync + 'static) -> Self {
        let walked: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(walked);
        let wake = walked.clone();
        Self {
            script: Some(crate::pipe::tree::Trees::new(move || wake())),
            script_builds: Some(crate::script::Builds::new(walked)),
            ..self
        }
    }

    /// Whether `target` runs as a script plugin: a directory with a `plugin.toml` targeting script and no native build.
    #[cfg(script)]
    fn script_target(&self, target: &Target) -> bool {
        self.script.is_some()
            && target.library().is_none()
            && target
                .local
                .as_deref()
                .is_some_and(|dir| dir.is_dir() && crate::source::carrier(dir) == Some(crate::source::Carrier::Script))
    }

    /// Whether a walk, a copy or a compilation of a script plugin's files runs.
    #[cfg(script)]
    pub fn script_walking(&self) -> bool {
        self.script.as_ref().is_some_and(crate::pipe::tree::Trees::walking)
            || self.script_builds.as_ref().is_some_and(crate::script::Builds::running)
    }

    /// Whether a compiled script build waits for the next reconcile.
    #[cfg(script)]
    pub fn script_ready(&self) -> bool {
        self.script_builds.as_ref().is_some_and(crate::script::Builds::ready)
    }

    #[cfg(not(script))]
    fn script_target(&self, _: &Target) -> bool {
        false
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
            if self.script_target(&target)
                && let Some(local) = &target.local
            {
                let mut found = Vec::new();
                subdirectories(local, &mut found, 0);
                dirs.extend(found);
            }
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
        let stale: Vec<String> = self
            .seen
            .borrow()
            .keys()
            .filter(|target| {
                !targets
                    .iter()
                    .any(|known| known.target == **target && (known.library().is_some() || self.script_target(known)))
            })
            .cloned()
            .collect();
        let removed = self
            .listed
            .borrow()
            .iter()
            .filter(|target| !targets.iter().any(|known| known.target == **target))
            .cloned()
            .collect::<Vec<_>>();
        for target in stale.into_iter().chain(removed) {
            self.seen.borrow_mut().remove(&target);
            self.waiting.borrow_mut().remove(&target);
            self.held.borrow_mut().remove(&target);
            registry.unload(host, &target);
            registry.set_unloaded(&target, None);
            changed = true;
        }
        self.listed.replace(targets.iter().map(|target| target.target.clone()).collect());
        #[cfg(script)]
        if let Some(builds) = &self.script_builds {
            builds.retain(|name| targets.iter().any(|known| known.target == name && self.script_target(known)));
        }
        for target in &targets {
            changed |= self.reconcile_target(host, registry, target);
        }
        // A build refused for an ID loads again once its owner was removed or took another ID; a refused one waits
        // again, so this ends.
        loop {
            let mut free = Vec::new();
            self.waiting.borrow_mut().retain(|target, id| {
                let taken = registry.id_taken(id, target);
                if !taken {
                    free.push(target.clone());
                }
                taken
            });
            if free.is_empty() {
                break;
            }
            for target in targets.iter().filter(|target| free.contains(&target.target)) {
                self.seen.borrow_mut().remove(&target.target);
                changed |= self.reconcile_target(host, registry, target);
            }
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
                    #[cfg(script)]
                    if self.script.is_some() {
                        return self.script_plugin(host, registry, target, dir, &listed);
                    }
                    #[cfg(script)]
                    return skip(crate::SKIPPED_SCRIPT_OFF);
                    #[cfg(not(script))]
                    return skip(crate::SKIPPED_NO_SCRIPT);
                }
            }
        }
        if target.library().is_none() {
            self.held.borrow_mut().remove(name);
            // What ran from a project's plugin whose build went stops now, not at the next reconcile.
            if target.project {
                registry.unload(host, name);
                self.seen.borrow_mut().remove(name);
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

    /// Registers the `definition` of `target`'s build `digest`, whose failure `error` reports.
    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        host: &Rc<dyn Host>,
        registry: &Registry,
        listed: &Option<Status>,
        name: &str,
        definition: Definition,
        error: ErrorFn,
        digest: u64,
    ) -> bool {
        let reload: Rc<RefCell<Option<String>>> = Rc::default();
        let failure = {
            let reload = reload.clone();
            Rc::new(move || error().or_else(|| reload.borrow().clone()))
        };
        // Starting the plugin again (the plugin manager) starts this build; the failed build is old news.
        let setup = definition.setup.clone();
        let definition = Definition {
            setup: Rc::new({
                let reload = reload.clone();
                move |registering: &mut crate::Setup<'_>| {
                    reload.take();
                    setup(registering)
                }
            }),
            ..definition
        };
        match registry.load(host, definition.external(name, failure).digest(digest)) {
            Some(failed) if failed.kept => return self.fail(&**host, registry, listed, name, digest, failed.error),
            // The plugin is listed as failed, and enabling it runs this build's setup again.
            Some(failed) => self.tell(&**host, registry, listed, name, failed.error),
            None => {}
        }
        self.seen.borrow_mut().insert(name.to_owned(), Seen { digest, reload });
        true
    }

    /// Brings the script plugin of `target`, the directory `dir`, in line with its files: loaded when new or changed,
    /// in process ([`crate::script`]). A running build keeps running while the next fails to compile or set up. A
    /// project's plugin runs only once the user approved its directory as a script plugin ([`crate::script::artifact`]),
    /// from the staged copy of the approved bytes.
    #[cfg(script)]
    fn script_plugin(
        &self,
        host: &Rc<dyn Host>,
        registry: &Registry,
        target: &Target,
        dir: &Path,
        listed: &Option<Status>,
    ) -> bool {
        let name = target.target.as_str();
        let (Some(trees), Some(builds)) = (&self.script, &self.script_builds) else { return false };
        let walking = || !registry.loaded(name) && script_starting(registry, name, listed);
        let (from, build) = match target.project {
            true => {
                let Some(tree) = trees.artifact(dir) else { return walking() };
                let artifact = match self.approved(host, registry, name, tree.map(crate::script::artifact)) {
                    Ok(artifact) => artifact,
                    Err(changed) => return changed,
                };
                let mut hasher = DefaultHasher::new();
                hasher.write(artifact.sha256.as_bytes());
                let tree = crate::script::tree_of(&artifact);
                match self.approvals.staging().map(|root| trees.staged(&tree, &root)) {
                    Ok(None) => return walking(),
                    Ok(Some(Ok(staged))) => (staged, hasher.finish()),
                    Ok(Some(Err(error))) | Err(error) => {
                        trees.rewalk(dir);
                        return self.hold(host, registry, name, Err(error), None);
                    }
                }
            }
            false => match trees.light(dir) {
                None => return walking(),
                Some(Ok(light)) => (dir.to_path_buf(), light),
                Some(Err(error)) => return self.fail(&**host, registry, listed, name, 0, error),
            },
        };
        let digest = {
            let mut hasher = DefaultHasher::new();
            hasher.write_u64(build);
            hasher.write(target.options.as_deref().unwrap_or_default().as_bytes());
            hasher.finish()
        };
        if self.seen.borrow().get(name).is_some_and(|seen| seen.digest == digest) {
            return false;
        }
        let built = match builds.built(name, &from, build, !target.project) {
            None => return walking(),
            Some(Ok(built)) => built,
            Some(Err(error)) => return self.fail(&**host, registry, listed, name, digest, error),
        };
        self.waiting.borrow_mut().remove(name);
        let loaded = built.define(target.options.as_deref(), crate::script::MEMORY).and_then(|loaded| {
            if !registry.id_taken(&loaded.0.id, name) {
                return Ok(loaded);
            }
            self.waiting.borrow_mut().insert(name.to_owned(), loaded.0.id.clone());
            Err(format!("plugin ID {} is already registered", loaded.0.id))
        });
        match loaded {
            Ok((definition, error)) => {
                log::info!("plugin {} loaded as script from {}", definition.id, from.display());
                self.register(host, registry, listed, name, definition, error, digest)
            }
            Err(error) => self.fail(&**host, registry, listed, name, digest, error),
        }
    }

    /// Records that the build of `target` failed: the running previous version, if any, keeps running and
    /// reports the failure; otherwise the target is listed as failed. A new failure tells the host.
    fn fail(
        &self,
        host: &dyn Host,
        registry: &Registry,
        listed: &Option<Status>,
        target: &str,
        digest: u64,
        error: String,
    ) -> bool {
        log::error!("plugin {target} failed to load: {error}");
        let reload = match self.seen.borrow_mut().entry(target.to_owned()) {
            Entry::Occupied(mut seen) => {
                seen.get_mut().digest = digest;
                seen.get().reload.clone()
            }
            Entry::Vacant(seen) => seen.insert(Seen { digest, reload: Rc::default() }).reload.clone(),
        };
        // The registry asks the running build whether it panicked, without the last reload's failure.
        reload.take();
        // The same error is a new notification if the previous build no longer runs.
        let error = match registry.failed_load(target, &error) {
            true => reload.borrow_mut().insert(format!("{error} (previous version still active)")).clone(),
            false => error,
        };
        self.tell(host, registry, listed, target, error);
        true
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
        #[cfg(script)]
        if let (true, Some(dir)) = (self.script_target(&known), &known.local) {
            return Some(Found::Script(dir.clone()));
        }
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
        // A build that waits for its ID stays in `waiting`: once the ID is free, it is held again.
        registry.unload(host, target);
        self.seen.borrow_mut().remove(target);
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

    /// Tells the host that `target` failed with `error`, unless the manager `listed` that failure before this reconcile
    /// (TS `context.tsx` compares the failures it lists). The host names the plugin by the ID its build described, and by
    /// `target` only when no build of it ever described one.
    fn tell(&self, host: &dyn Host, registry: &Registry, listed: &Option<Status>, target: &str, error: String) {
        if listed.as_ref() != Some(&Status::Failed(error)) {
            let id = registry.with_target(target, |plugin| plugin.definition.id.clone());
            host.failed(id.as_deref().unwrap_or(target));
        }
    }
}

/// The project root of `cwd`: the nearest ancestor with `.git` or `.hg`, else `cwd`.
pub fn project_root(cwd: &Path) -> PathBuf {
    cwd.ancestors().find(|dir| dir.join(".git").exists() || dir.join(".hg").exists()).unwrap_or(cwd).to_path_buf()
}

/// Lists the script plugin `name` as starting while its files are walked: whether the manager's list changed.
#[cfg(script)]
fn script_starting(registry: &Registry, name: &str, listed: &Option<Status>) -> bool {
    let status = Status::Skipped(crate::script::STARTING.to_owned());
    let changed = listed.as_ref() != Some(&status);
    registry.set_unloaded(name, Some(status));
    changed
}

/// The subdirectories of `dir`, `node_modules` and `.git` left out, to a depth of 8 and at most 64 in all.
fn subdirectories(dir: &Path, found: &mut Vec<PathBuf>, depth: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if depth >= 8 || found.len() >= 64 || name == "node_modules" || name == ".git" || !entry.path().is_dir() {
            continue;
        }
        found.push(entry.path());
        subdirectories(&entry.path(), found, depth + 1);
    }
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
