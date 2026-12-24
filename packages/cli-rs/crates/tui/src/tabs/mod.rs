//! Session tab state, persistence, and navigation.

mod marquee;
mod motion;
pub mod model;
mod paint;
pub mod pulse;
pub mod rail;
pub mod strip;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use opencode_api::generated::{SessionInboxInfo, SessionInboxItem, SessionInfoOutcome, SessionViewInput};
use opencode_local::cli_config::TabsScope;
use opencode_local::storage::Storage;
use opencode_store::{Catalog, SessionStatus, State};
use opentui::input::{KeyCode, Modifiers};
use serde::{Deserialize, Serialize};

use crate::features::events::Handled;
use crate::prelude::*;
use crate::routes::session::form::quiet;
use crate::routes::session::messages::list::ScrollAnchor;
use model::{Closed, History, NEW_SESSION_TAB_TITLE, Tab, Unread};

const NEW_TAB: &str = "new";
const VIEW_RETRY_DELAY: Duration = Duration::from_millis(250);
const VIEW_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);
/// `TAB_PREFETCH_DELAY`: background tabs read their inboxes after this.
const PREFETCH_DELAY: Duration = Duration::from_millis(300);
/// How many sessions viewed before the routed one keep their transcripts, while they hold at most
/// `RETAINED_MESSAGES`: switching back to one is then instant, and any other reads its newest page again.
const RETAINED: usize = 2;
const RETAINED_MESSAGES: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Scope {
    #[serde(default)]
    pub tabs: Vec<Tab>,
    #[serde(default)]
    pub unread: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Persisted {
    #[serde(default)]
    pub global: Scope,
    #[serde(default)]
    pub cwd: BTreeMap<String, Scope>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub unread: Option<Unread>,
    pub prompt_pulse: u32,
    pub attention: Option<Attention>,
    pub busy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attention {
    Permission,
    Question,
}

impl Status {
    pub fn complete(&self) -> bool {
        model::complete(self.unread, self.busy)
    }

    /// The running sweep shows while busy and nothing waits on the user.
    pub fn runs(&self) -> bool {
        self.busy && self.attention.is_none()
    }
}

type Mutation = Arc<dyn Fn(&mut Scope) + Send + Sync>;
type Write = Arc<dyn Fn(&mut Persisted) + Send + Sync>;

struct CachedStatus {
    value: Status,
    seen: bool,
}

#[derive(Default)]
pub struct Tabs {
    file: RefCell<Persisted>,
    /// The tabs of the scope [`Tabs::tabs`] last read, kept until `file` changes or another scope is read.
    open: RefCell<Option<(TabsScope, Rc<[Tab]>)>>,
    /// The revision of the latest write.
    writes: Cell<u64>,
    /// Outstanding `tabs.json` writes in revision order.
    pending: Arc<Mutex<Vec<(u64, Write)>>>,
    writer: std::cell::OnceCell<opencode_local::serial::Serial>,
    history: RefCell<History>,
    closed: RefCell<Vec<Closed>>,
    pulses: RefCell<HashMap<String, u32>>,
    /// Each tab's [`status`] without its prompt pulses, as of the store's last sync: the tab bar reads it on every
    /// frame, and only a sync that changes one asks for a frame.
    statuses: RefCell<HashMap<String, CachedStatus>>,
    groups: RefCell<HashMap<String, HashMap<String, bool>>>,
    anchors: RefCell<HashMap<String, ScrollAnchor>>,
    new_tab: Cell<bool>,
    /// The routed session the last [`route_changed`] admitted, so a remount does not record it twice.
    routed: RefCell<Option<String>>,
    /// Where the viewed session's tab last sat (`currentTab`), kept by [`track`].
    viewed: RefCell<Option<(String, usize)>>,
    focused: Cell<Option<bool>>,
    acknowledged: RefCell<HashMap<String, f64>>,
    retry: Cell<Option<opentui::prelude::TimerId>>,
    attempt: Cell<u32>,
    cwd: RefCell<String>,
    /// The open tabs [`prefetch`] last read, sorted (`openTabSessions`), and its delayed reads.
    fetched: RefCell<String>,
    /// The tab list [`prefetch`] last read: the same list has the same signature.
    fetched_tabs: RefCell<Option<Rc<[Tab]>>>,
    prefetch: Cell<Option<opentui::prelude::TimerId>>,
    /// The viewed sessions, the latest first.
    recent: RefCell<Vec<SessionID>>,
    _watch: RefCell<Option<opencode_local::watch::Watch>>,
}

impl Tabs {
    /// Whether the terminal said that it lost the focus.
    pub fn blurred(&self) -> bool {
        self.focused.get() == Some(false)
    }

    pub fn enabled(tui: &Tui) -> bool {
        tui.config().tabs.enabled
    }

    /// The open tabs, shared: they are copied only when the tab file or the configured scope changes.
    pub fn tabs(&self, tui: &Tui) -> Rc<[Tab]> {
        let scope = tui.config().tabs.scope;
        if let Some((read, tabs)) = &*self.open.borrow()
            && *read == scope
        {
            return tabs.clone();
        }
        let tabs: Rc<[Tab]> = {
            let file = self.file.borrow();
            let open = match scope {
                TabsScope::Cwd => file.cwd.get(self.cwd.borrow().as_str()),
                _ => Some(&file.global),
            };
            open.map_or(&[][..], |open| &open.tabs[..]).into()
        };
        *self.open.borrow_mut() = Some((scope, tabs.clone()));
        tabs
    }

    /// Replaces the tab file, or changes it in place.
    fn write(&self, write: impl FnOnce(&mut Persisted)) {
        write(&mut self.file.borrow_mut());
        self.open.take();
    }

    pub fn new_tab(&self) -> bool {
        self.new_tab.get()
    }

    pub fn current(&self, tui: &Tui) -> Option<String> {
        match &*tui.route() {
            Route::Session { id } => Some(tui.data.read(|state| state.root(&id).to_owned())),
            _ => None,
        }
    }

    /// The tabs dialogs show as open: the open tab IDs while tabs are on.
    pub fn open_ids(&self, tui: &Tui) -> Vec<String> {
        if !Self::enabled(tui) {
            return Vec::new();
        }
        self.tabs(tui).iter().map(|tab| tab.session_id.clone()).collect()
    }

    pub fn status(&self, tui: &Tui, session: &str) -> Status {
        self.status_with(session, || tui.data.read(|state| status(state, session, 0)))
    }

    fn status_with(&self, session: &str, read: impl FnOnce() -> Status) -> Status {
        let pulse = self.pulses.borrow().get(session).copied().unwrap_or(0);
        let cached = self.statuses.borrow().get(session).map(|entry| entry.value);
        let status = cached.unwrap_or_else(|| {
            let status = read();
            self.statuses.borrow_mut().insert(session.to_owned(), CachedStatus { value: status, seen: false });
            status
        });
        Status { prompt_pulse: pulse, ..status }
    }

    pub fn expanded_groups(&self, session: &str) -> HashMap<String, bool> {
        self.groups.borrow().get(session).cloned().unwrap_or_default()
    }

    pub fn set_expanded_groups(&self, session: &str, groups: HashMap<String, bool>) {
        self.groups.borrow_mut().insert(session.to_owned(), groups);
    }

    /// Where the reader left `session`'s transcript, while its tab is open (`sessionTabs.scrollAnchor`).
    pub fn scroll_anchor(&self, tui: &Tui, session: &str) -> Option<ScrollAnchor> {
        self.is_open(tui, session).then(|| self.anchors.borrow().get(session).cloned()).flatten()
    }

    /// `sessionTabs.setScrollAnchor`: kept only while the session's tab is open.
    pub fn set_scroll_anchor(&self, tui: &Tui, session: &str, anchor: Option<ScrollAnchor>) {
        match anchor.filter(|_| self.is_open(tui, session)) {
            Some(anchor) => self.anchors.borrow_mut().insert(session.to_owned(), anchor),
            None => self.anchors.borrow_mut().remove(session),
        };
    }

    pub(crate) fn is_open(&self, tui: &Tui, session: &str) -> bool {
        let root = tui.data.read(|state| state.root(session).to_owned());
        self.tabs(tui).iter().any(|tab| tab.session_id == root)
    }

    fn clear_view_state<'a>(&self, sessions: impl Iterator<Item = &'a str>) {
        let mut groups = self.groups.borrow_mut();
        let mut anchors = self.anchors.borrow_mut();
        for id in sessions {
            groups.remove(id);
            anchors.remove(id);
        }
    }

    pub fn persisted(&self) -> Persisted {
        self.file.borrow().clone()
    }

    /// Waits until every write queued so far is in `tabs.json`, and its reload is queued.
    pub fn flush(&self) {
        if let Some(writer) = self.writer.get() {
            writer.flush();
        }
    }
}

pub fn install(tui: &Rc<Tui>) {
    *tui.tabs.cwd.borrow_mut() =
        std::env::current_dir().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(storage) = tui.storage() {
        let file = load(&storage);
        tui.tabs.write(|persisted| *persisted = file);
        let proxy = tui.app.proxy();
        *tui.tabs._watch.borrow_mut() = storage.watch(move || {
            let _ = proxy.send(Reload);
        });
        tui.app.on_message(bind!(tui, |tui, _, _: &Reload| {
            if let Some(storage) = tui.storage() {
                reload(&tui, &storage);
                crate::frame::reload(&tui, &storage);
                crate::plugins::host::reload_storage(&tui);
            }
        }));
        tui.app.on_message(bind!(tui, |tui, _, _: &Written| {
            if let Some(storage) = tui.storage() {
                reload(&tui, &storage);
            }
        }));
    }
    // Shortcuts go through the keymap before keyboard focus tracking; typed text marks the session viewed.
    let weak = tui.weak();
    tui.app.on_key_capture(move |_, key| {
        let typed = matches!(key.code, KeyCode::Char(_))
            && key.modifiers.without_locks().bits() & !Modifiers::SHIFT.bits() == 0;
        if let Some(tui) = weak.upgrade().filter(|tui| typed && tui.tabs.focused.get() != Some(true)) {
            tui.tabs.focused.set(Some(true));
            acknowledge(&tui);
        }
    });
    tui.app.on_terminal_focus(bind!(tui, |tui, _, focused| {
        tui.tabs.focused.set(Some(focused));
        acknowledge(&tui);
    }));
    install_commands(tui);
}

struct Reload;
struct Written;

fn load(storage: &Storage) -> Persisted {
    storage
        .load("tabs", &serde_json::json!({}))
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// Reload from disk: another client's newer write can arrive before this client's own completion.
fn reload(tui: &Tui, storage: &Storage) {
    let mut file = load(storage);
    // Writes still waiting on the lock land over this file, so the memory copy keeps them.
    if let Ok(pending) = tui.tabs.pending.lock() {
        pending.iter().for_each(|(_, write)| write(&mut file));
    }
    if *tui.tabs.file.borrow() != file {
        let tabs = &tui.tabs;
        let previous = tabs.tabs(tui);
        tabs.write(|persisted| *persisted = file);
        let current = tabs.tabs(tui);
        // Another window can close a tab without going through this window's `remove`.
        if !tabs.groups.borrow().is_empty() || !tabs.anchors.borrow().is_empty() {
            tui.data.read(|state| {
                let open: HashSet<_> = current.iter().map(|tab| state.root(&tab.session_id)).collect();
                for tab in &*previous {
                    let root = state.root(&tab.session_id);
                    if !open.contains(root) {
                        tabs.clear_view_state(
                            std::iter::once(root).chain(state.family(root).iter().map(SessionID::as_str)),
                        );
                    }
                }
            });
        }
        changed(tui);
    }
}

fn install_commands(tui: &Rc<Tui>) {
    let weak = tui.weak();
    let command = |id: &str, title: &str, palette: bool, run: Rc<dyn Fn(&Tui)>| {
        let command = TuiCommand::new(id, bind!(weak, |tui, _, _| run(&tui)))
            .bind(Bind::Off)
            .title(title)
            .group("Session")
            .enabled(enabled(&weak));
        if palette { command.palette() } else { command }
    };
    let mut commands = vec![
        command("session.tab.next", "Next tab", false, Rc::new(|tui| cycle(tui, true, false))),
        command("session.tab.previous", "Previous tab", false, Rc::new(|tui| cycle(tui, false, false))),
        command("session.tab.next_unread", "Next unread tab", false, Rc::new(|tui| cycle(tui, true, true))),
        command("session.tab.previous_unread", "Previous unread tab", false, Rc::new(|tui| cycle(tui, false, true))),
        command("session.tab.close", "Close tab", true, Rc::new(|tui| close(tui, None))),
        command("session.tab.reopen", "Reopen closed tab", true, Rc::new(|tui| reopen(tui, None))),
    ];
    commands.extend((0..10).map(|index| {
        command(
            &format!("session.tab.select.{}", index + 1),
            &format!("Switch to tab {}", index + 1),
            false,
            Rc::new(move |tui| {
                if let Some(tab) = tui.tabs.tabs(tui).get(index) {
                    tui.show_session(SessionID(tab.session_id.clone()));
                }
            }),
        )
    }));
    let names: Vec<String> = commands.iter().filter_map(|command| command.id.clone()).collect();
    tui.keymap.install(
        "tab",
        [
            KeymapLayer::global(commands),
            // `sessionTabBindingCommands`, bound only while tabs are on.
            KeymapLayer::global(Vec::new()).enabled(enabled(&weak)).bindings(names),
        ],
    );
}

/// While tabs are on and the media viewer is closed: it shows one session's media, over that session.
fn enabled(weak: &std::rc::Weak<Tui>) -> Condition {
    Condition::when(bind!(weak, |tui| Tabs::enabled(&tui) && !tui.media.viewer_open()))
}

/// After a route change: admit the routed session as a tab and record it in the history.
pub fn route_changed(tui: &Tui) {
    track(tui);
    retain(tui);
    let tabs = &tui.tabs;
    let route = tui.route();
    let routed = match &*route {
        Route::Session { id } => Some(id),
        _ => None,
    };
    let open = tabs.tabs(tui);
    let previous = tabs.new_tab.get();
    let root = routed.as_ref().map(|id| tui.data.read(|state| state.root(id).to_owned()));
    tabs.new_tab.set(match &root {
        None => matches!(*route, Route::Home),
        Some(root) => previous && !open.iter().any(|tab| &tab.session_id == root),
    });
    let Some(root) = root.filter(|_| Tabs::enabled(tui)) else {
        tabs.routed.replace(None);
        acknowledge(tui);
        return;
    };
    if tabs.routed.replace(Some(root.clone())).as_ref() == Some(&root) {
        return;
    }
    tabs.history.borrow_mut().record(&root);
    if !open.iter().any(|tab| tab.session_id == root) {
        let fallback = tabs.new_tab.get().then(|| NEW_SESSION_TAB_TITLE.to_owned());
        // Prefer the new-tab title to the timestamp fallback.
        let (known, timestamped) = tui.data.read(|state| {
            let info = state.session(&root);
            (info.and_then(|info| info.title.clone()), info.map(crate::dialogs::session_list::title))
        });
        let session = root.clone();
        update(tui, move |scope| {
            let persisted = scope.tabs.iter().find(|tab| tab.session_id == session).and_then(|tab| tab.title.clone());
            let title = known.clone().or(persisted).or(fallback.clone()).or(timestamped.clone());
            if let Some(tabs) = model::open(&scope.tabs, Tab::new(session.clone(), title)) {
                scope.tabs = tabs;
            }
        });
        tabs.new_tab.set(false);
    }
    acknowledge(tui);
}

/// After the store changed: refresh titles and roots of open tabs (`normalize`), count prompt pulses, and
/// acknowledge what the user sees. `statuses`: [`sync_statuses`] found a tab's status changed.
pub fn sync(tui: &Tui, changes: &Changes, statuses: bool) {
    track(tui);
    prefetch(tui, changes);
    // Resolving the last permission can release a transcript without changing its session info.
    if changes.sessions() || changes.any(Touched::PERMISSIONS) {
        retain(tui);
    }
    if Tabs::enabled(tui) && changes.sessions() {
        let open = tui.tabs.tabs(tui);
        // `normalize`: each tab under its root session, once, with the store's title.
        let mapping = tui.data.read(|state| {
            model::normalization_plan(&open, |tab| {
                let root = state.root(&tab.session_id);
                (root, title_of(state, root, tab.title.as_deref()))
            })
        });
        if let Some(mapping) = mapping {
            // Applied again to the file, which may hold another client's tabs.
            update(tui, move |scope| scope.tabs = model::normalize(&scope.tabs, &mapping));
        }
    }
    // The tab bar draws the tabs' statuses, titles, projects and branches.
    if Tabs::enabled(tui) && (statuses || changes.sessions() || changes.projects() || changes.any_location()) {
        tui.app.request_redraw();
    }
    acknowledge(tui);
}

/// Brings the open tabs' cached statuses up to the store after a flush that may change them, before anything that
/// reads them (the plugin slots, through `Host::tabs`) syncs; whether one changed.
pub(crate) fn sync_statuses(tui: &Tui, changes: &Changes) -> bool {
    if !changes.any(Touched::INFO | Touched::STATUS | Touched::PENDING | Touched::PERMISSIONS | Touched::FORMS) {
        return false;
    }
    let open = tui.tabs.tabs(tui);
    tui.data.read(|state| refresh_statuses(&mut tui.tabs.statuses.borrow_mut(), &open, |id| status(state, id, 0)))
}

/// Mark entries in the same pass that updates them. This also prunes non-tab
/// lookups without scanning the open tabs once per cached session.
fn refresh_statuses(
    statuses: &mut HashMap<String, CachedStatus>,
    open: &[Tab],
    mut read: impl FnMut(&str) -> Status,
) -> bool {
    let mut changed = false;
    for tab in open {
        let value = read(&tab.session_id);
        if let Some(entry) = statuses.get_mut(&tab.session_id) {
            changed |= entry.value != value;
            entry.value = value;
            entry.seen = true;
        } else {
            statuses.insert(tab.session_id.clone(), CachedStatus { value, seen: true });
            changed = true;
        }
    }
    statuses.retain(|_, entry| std::mem::take(&mut entry.seen));
    changed
}

/// Prefetch tab families and location metadata when tabs change or the connection returns.
fn prefetch(tui: &Tui, changes: &Changes) {
    if !Tabs::enabled(tui) {
        return;
    }
    let open = tui.tabs.tabs(tui);
    if !changes.all() && tui.tabs.fetched_tabs.borrow().as_ref().is_some_and(|read| Rc::ptr_eq(read, &open)) {
        return;
    }
    let mut ids: Vec<String> = open.iter().map(|tab| tab.session_id.clone()).collect();
    *tui.tabs.fetched_tabs.borrow_mut() = Some(open);
    if ids.is_empty() {
        // Reopening the last tab must schedule a fresh read even if its ID is unchanged.
        tui.tabs.fetched.borrow_mut().clear();
        if let Some(timer) = tui.tabs.prefetch.take() {
            tui.app.cancel_timer(timer);
        }
        return;
    }
    ids.sort();
    let signature = ids.join("\n");
    if *tui.tabs.fetched.borrow() == signature && !changes.all() {
        return;
    }
    *tui.tabs.fetched.borrow_mut() = signature;
    let sessions: Vec<SessionID> = ids.into_iter().map(SessionID).collect();
    let reads: Vec<_> = sessions.iter().map(|id| tui.data.session_sync(id, true)).collect();
    tui.app.spawn(
        futures_util::future::join_all(reads),
        bind!(tui, |tui, _, _| {
            // With what waits for an answer there, in the tabs' sessions and their subagents.
            for location in &tui.data.read(|state| state.session_locations(&sessions)) {
                quiet(&tui, tui.data.location_sync(Some(location)));
                quiet(&tui, tui.data.catalog_sync(Catalog::Vcs, Some(location)));
            }
        }),
    );
    if let Some(timer) = tui.tabs.prefetch.take() {
        tui.app.cancel_timer(timer);
    }
    let timer = tui.app.set_timeout(
        PREFETCH_DELAY,
        bind!(tui, |tui, _| {
            tui.tabs.prefetch.set(None);
            let current = tui.tabs.current(&tui);
            // Titles and badges come from session info, status, inboxes and requests, not transcripts.
            for tab in tui.tabs.tabs(&tui).iter().filter(|tab| current.as_ref() != Some(&tab.session_id)) {
                quiet(&tui, tui.data.pending_sync(&SessionID(tab.session_id.clone())));
            }
        }),
    );
    tui.tabs.prefetch.set(Some(timer));
}

/// Keeps the transcripts of the routed session, of the sessions viewed just before it while they are short, and of
/// the sessions asking for permission, whose prompts show the asking tool call. Drops every other one, of open tabs
/// and subagents too; their titles and badges do not read them, and a view reads its newest page again.
fn retain(tui: &Tui) {
    let viewed = match &*tui.route() {
        Route::Session { id } => Some(id.clone()),
        _ => None,
    };
    let mut recent = tui.tabs.recent.borrow_mut();
    if let Some(id) = &viewed {
        recent.retain(|recent| recent != id);
        recent.insert(0, id.clone());
        recent.truncate(RETAINED + 1);
    }
    let evict: Vec<SessionID> = tui.data.read(|state| {
        let short = |id: &&SessionID| state.messages(id).len() <= RETAINED_MESSAGES;
        let others = recent.iter().filter(|id| Some(*id) != viewed.as_ref()).take(RETAINED).filter(short);
        let keep: HashSet<&SessionID> = viewed.iter().chain(others).collect();
        state.transcripts().filter(|id| !keep.contains(id) && state.permissions(*id).is_empty()).cloned().collect()
    });
    drop(recent);
    if evict.is_empty() {
        return;
    }
    for id in &evict {
        tui.data.evict_session(id);
    }
    crate::features::release::freed(&tui.app);
}

/// Borrow the chosen title while reading the store; only a synthesized fallback needs ownership.
fn title_of<'a>(state: &'a State, session: &str, persisted: Option<&'a str>) -> Option<Cow<'a, str>> {
    let info = state.session(session);
    info.and_then(|info| info.title.as_deref())
        .or(persisted)
        .map(Cow::Borrowed)
        .or_else(|| info.map(|info| Cow::Owned(crate::dialogs::session_list::title(info))))
}

pub(crate) fn event(tui: &Tui, event: &Handled) -> bool {
    match event {
        Handled::SessionDeleted(event) => {
            let target = tui.data.read(|state| state.root(&event.data.session_id).to_owned());
            tui.tabs.closed.borrow_mut().retain(|entry| entry.tab.session_id != target);
            let before = tui.route();
            remove(tui, &event.data.session_id.0, Tabs::enabled(tui));
            before != tui.route()
        }
        Handled::SessionInboxEnqueued(event) => {
            if !Tabs::enabled(tui) || !matches!(event.data.item, SessionInboxItem::User(_)) {
                return false;
            }
            let session = tui.data.read(|state| state.root(&event.data.session_id).to_owned());
            if tui.tabs.current(tui).as_ref() == Some(&session)
                || !tui.tabs.tabs(tui).iter().any(|tab| tab.session_id == session)
            {
                return false;
            }
            *tui.tabs.pulses.borrow_mut().entry(session).or_default() += 1;
            changed(tui);
            false
        }
        _ => false,
    }
}

/// `remove`: drops the tab, and with `navigate`, leaves it when it is open.
fn remove(tui: &Tui, session: &str, navigate: bool) {
    let tabs = &tui.tabs;
    let target = tui.data.read(|state| state.root(session).to_owned());
    let family: Vec<String> = tui.data.read(|state| {
        std::iter::once(target.clone()).chain(state.family(&target).iter().map(|id| id.0.clone())).collect()
    });
    tabs.clear_view_state(family.iter().map(String::as_str));
    let open = tabs.tabs(tui);
    let known = tabs.viewed.borrow().clone().filter(|(session, _)| *session == target).map(|(_, index)| index);
    let (closed, neighbour) = model::close(&open, &target, known);
    let selected = navigate && tabs.current(tui).as_ref() == Some(&target);
    if closed.is_none() && !selected {
        return;
    }
    let rest = closed.unwrap_or_else(|| open.to_vec());
    let next = if selected {
        let mut history = tabs.history.borrow_mut();
        history.record(&target);
        history.step(&rest, Some(&target), false).or(neighbour)
    } else {
        neighbour
    };
    let removed = target.clone();
    update(tui, move |scope| {
        if let Some(tabs) = model::close(&scope.tabs, &removed, None).0 {
            scope.tabs = tabs;
        }
    });
    tabs.pulses.borrow_mut().remove(&target);
    tabs.recent.borrow_mut().retain(|id| !family.contains(&id.0));
    if selected {
        tui.navigate(match next {
            Some(id) => Route::Session { id: SessionID(id) },
            None => Route::Home,
        });
    }
    // Reopening the tab reads it again.
    tui.data.evict(&SessionID(target.clone()));
    crate::features::release::freed(&tui.app);
    // A closed tab keeps its drafts while it can be reopened. After the navigation, whose closing prompt saves one.
    if !tabs.closed.borrow().iter().any(|entry| entry.tab.session_id == target) {
        family.iter().for_each(|id| tui.prompt.drafts.remove(&SessionID::from(id.as_str())));
    }
    changed(tui);
}

pub fn select(tui: &Tui, session: &str) {
    if !Tabs::enabled(tui) {
        return;
    }
    tui.show_session(tui.data.read(|state| SessionID::from(state.root(session))));
}

/// `open`: a tab for the session's root, without showing it.
pub fn open(tui: &Tui, session: &str) {
    if !Tabs::enabled(tui) {
        return;
    }
    let root = tui.data.read(|state| state.root(session).to_owned());
    if tui.tabs.tabs(tui).iter().any(|tab| tab.session_id == root) {
        return;
    }
    let title = tui.data.read(|state| title_of(state, &root, None).map(Cow::into_owned));
    update(tui, move |scope| {
        if let Some(tabs) = model::open(&scope.tabs, Tab::new(root.clone(), title.clone())) {
            scope.tabs = tabs;
        }
    });
}

pub fn add(tui: &Tui) {
    if !Tabs::enabled(tui) {
        return;
    }
    crate::features::clear::navigate_new(tui);
}

/// `close`: the given tab, else the open one; on the new-session page, back to the last tab.
pub fn close(tui: &Tui, session: Option<&str>) {
    if !Tabs::enabled(tui) {
        return;
    }
    let tabs = &tui.tabs;
    let target = match session {
        Some(session) => Some(tui.data.read(|state| state.root(session).to_owned())),
        None => tabs.current(tui),
    };
    let open = tabs.tabs(tui);
    let Some(target) = target else {
        let previous = tabs.history.borrow_mut().step(&open, None, false);
        let session = previous.or_else(|| open.last().map(|tab| tab.session_id.clone()));
        if let (Route::Home, Some(session)) = (&*tui.route(), session) {
            tui.navigate(Route::Session { id: SessionID(session) });
        }
        return;
    };
    if let Some(index) = open.iter().position(|tab| tab.session_id == target) {
        // A tab that can no longer be reopened takes its sessions' drafts with it, unless it was opened again.
        let forgotten = model::record_closed(&mut tabs.closed.borrow_mut(), open[index].clone(), index);
        for entry in forgotten.iter().filter(|entry| !open.iter().any(|tab| tab.session_id == entry.tab.session_id)) {
            let root = SessionID::from(entry.tab.session_id.as_str());
            let family = tui.data.read(|state| state.family(&root).to_vec());
            family.iter().chain([&root]).for_each(|id| tui.prompt.drafts.remove(id));
        }
    }
    remove(tui, &target, true);
}

pub fn reopen(tui: &Tui, session: Option<&str>) {
    if !Tabs::enabled(tui) {
        return;
    }
    let open = tui.tabs.tabs(tui);
    let Some(entry) = model::take_closed(&mut tui.tabs.closed.borrow_mut(), &open, session) else { return };
    let id = SessionID(entry.tab.session_id.clone());
    update(tui, move |scope| model::restore_closed(&mut scope.tabs, &entry));
    tui.navigate(Route::Session { id });
}

pub fn reorder(tui: &Tui, session: &str, index: usize) {
    if !Tabs::enabled(tui) {
        return;
    }
    let root = tui.data.read(|state| state.root(session).to_owned());
    if model::movement(&tui.tabs.tabs(tui), &root, index).is_none() {
        return;
    }
    update(tui, move |scope| {
        if let Some(tabs) = model::reorder(&scope.tabs, &root, index) {
            scope.tabs = tabs;
        }
    });
}

fn cycle(tui: &Tui, forward: bool, unread: bool) {
    let open = tui.tabs.tabs(tui);
    let current = tui.tabs.current(tui);
    let target = model::cycle(&open, current.as_deref(), forward, |tab| {
        !unread || {
            let status = tui.tabs.status(tui, &tab.session_id);
            status.unread.is_some() || status.attention.is_some()
        }
    })
    .map(|tab| tab.session_id.clone());
    if let Some(session) = target {
        tui.show_session(SessionID(session));
    }
}

/// Update memory immediately and serialize writes under the storage lock. Replay pending writes over a reload.
fn update(tui: &Tui, mutation: impl Fn(&mut Scope) + Send + Sync + 'static) {
    let mutation: Mutation = Arc::new(mutation);
    let cwd = tui.tabs.cwd.borrow().clone();
    let scoped = matches!(tui.config().tabs.scope, opencode_local::cli_config::TabsScope::Cwd);
    let apply = {
        let mutation = mutation.clone();
        move |file: &mut Persisted| {
            if scoped {
                mutation(file.cwd.entry(cwd.clone()).or_default());
            } else {
                mutation(&mut file.global);
            }
        }
    };
    tui.tabs.write(&apply);
    let revision = tui.tabs.writes.get() + 1;
    tui.tabs.writes.set(revision);
    changed(tui);
    let Some(storage) = tui.storage() else { return };
    if let Ok(mut pending) = tui.tabs.pending.lock() {
        pending.push((revision, Arc::new(apply)));
    }
    let pending = tui.tabs.pending.clone();
    let proxy = tui.app.proxy();
    tui.tabs.writer.get_or_init(|| opencode_local::serial::Serial::new("tabs")).run(move || {
        let Ok(batch) = pending.lock().map(|pending| pending.clone()) else { return };
        let Some(&(revision, _)) = batch.last() else { return };
        let result = storage.update("tabs", &serde_json::json!({}), |value| {
            let mut file: Persisted = serde_json::from_value(value.clone()).unwrap_or_default();
            for (_, write) in &batch {
                write(&mut file);
            }
            *value = serde_json::to_value(&file).unwrap_or_default();
        });
        if let Ok(mut pending) = pending.lock() {
            pending.retain(|(written, _)| *written > revision);
        }
        match result {
            Ok(_) => drop(proxy.send(Written)),
            // A failed write loses only the tab layout, but silence would hide tabs resetting every launch.
            Err(error) => log::error!("Failed to persist session tabs: {error}"),
        }
    });
}

/// `currentTab`: where the viewed session's tab last sat. Another TUI sharing the tab list can close it while this
/// one keeps showing the session; closing it here then still moves to a neighbour. Runs whenever the route, the
/// roots or the tabs change, as the memo does.
fn track(tui: &Tui) {
    let route = tui.route();
    let Route::Session { id } = &*route else { return drop(tui.tabs.viewed.take()) };
    let tabs = tui.tabs.tabs(tui);
    tui.data.read(|state| {
        let session = state.root(id);
        let index = tabs.iter().position(|tab| tab.session_id == session);
        let mut viewed = tui.tabs.viewed.borrow_mut();
        let kept = viewed.as_ref().is_some_and(|(previous, at)| previous == session && index.is_none_or(|i| i == *at));
        if !kept {
            *viewed = index.map(|index| (session.to_owned(), index));
        }
    });
}

fn changed(tui: &Tui) {
    track(tui);
    crate::frame::refresh(tui);
    crate::features::attention::program_status::sync(tui);
    // Notify plugins of tab changes and fetch the titles and statuses of background tabs.
    crate::plugins::host::local_changed(tui);
    prefetch(tui, &Changes::nothing(&tui.data));
}

pub fn status(state: &State, session: &(impl AsRef<str> + ?Sized), prompt_pulse: u32) -> Status {
    let root = state.root(session);
    let family = state.family(root);
    // The root and its family, each once.
    let members = || std::iter::once(root).chain(family.iter().map(SessionID::as_str).filter(|id| *id != root));
    let info = state.session(root);
    let unread = info.and_then(|info| {
        let idle = info.time.idle?;
        let viewed = info.time.viewed.is_none_or(|viewed| idle > viewed);
        viewed.then_some(if info.outcome == Some(SessionInfoOutcome::Failed) {
            Unread::Error
        } else {
            Unread::Activity
        })
    });
    let attention = family_attention(state, root, family);
    let busy = members().any(|id| {
        state.status(id) == SessionStatus::Running
            || state.pending(id).iter().any(|item| !matches!(item, SessionInboxInfo::Synthetic(_)))
    });
    Status { unread, prompt_pulse, attention, busy }
}

// Pickers only need attention, not unread state or pending inbox work.
pub(crate) fn session_attention(state: &State, session: &SessionID) -> Option<Attention> {
    let root = state.root(session);
    family_attention(state, root, state.family(root))
}

fn family_attention(state: &State, root: &str, family: &[SessionID]) -> Option<Attention> {
    let members = || std::iter::once(root).chain(family.iter().map(SessionID::as_str).filter(|id| *id != root));
    if members().any(|id| !state.permissions(id).is_empty()) {
        Some(Attention::Permission)
    } else if members().any(|id| !state.forms(id, None).is_empty()) {
        Some(Attention::Question)
    } else {
        None
    }
}

/// Posts `session.view` for the open root session once per idle watermark, while the terminal has focus.
/// Viewed state is server-global, so this runs with tabs off too.
fn acknowledge(tui: &Tui) {
    let tabs = &tui.tabs;
    if tabs.focused.get() != Some(true) {
        return;
    }
    let route = tui.route();
    let Route::Session { id } = &*route else { return };
    let Some((session, idle)) = tui.data.read(|state| {
        let session = state.root(id);
        let info = state.session(session)?;
        let idle = info.time.idle?;
        let unseen = info.time.viewed.is_none_or(|viewed| idle > viewed);
        let acknowledged = tabs.acknowledged.borrow().get(session) == Some(&idle);
        (unseen && !acknowledged).then(|| (session.to_owned(), idle))
    }) else {
        return;
    };
    // Recorded before the request, so event-driven syncs do not post the same watermark again.
    tabs.acknowledged.borrow_mut().insert(session.clone(), idle);
    let client = tui.data.client().clone();
    let id = SessionID(session.clone());
    tui.app.spawn(
        async move { client.session_view(&SessionViewInput { session_id: id, idle }).await },
        bind!(tui, |tui, cx, result| {
            let tabs = &tui.tabs;
            if result.is_ok() {
                if let Some(timer) = tabs.retry.take() {
                    cx.cancel_timer(timer);
                }
                tabs.attempt.set(0);
                return;
            }
            if tabs.acknowledged.borrow().get(&session) != Some(&idle) {
                return;
            }
            tabs.acknowledged.borrow_mut().remove(&session);
            if tabs.retry.get().is_some() {
                return;
            }
            let delay = (VIEW_RETRY_DELAY * 2u32.saturating_pow(tabs.attempt.get())).min(VIEW_RETRY_MAX_DELAY);
            tabs.attempt.set(tabs.attempt.get() + 1);
            tabs.retry.set(Some(cx.set_timeout(
                delay,
                bind!(tui, |tui, _| {
                    tui.tabs.retry.set(None);
                    acknowledge(&tui);
                }),
            )));
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_offscreen_permission_reply_releases_its_transcript() {
        use opencode_api::client::Client;
        use opencode_api::generated::V2Event;
        use opencode_api::memory::{Memory, Route as Reply};
        use opencode_local::cli_config::{Info, Resolved};
        use opentui::testing::TestApp;

        let id = SessionID::from("ses_away");
        let info = json!({
            "id": id, "projectID": "project", "cost": 0,
            "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
            "time": { "created": 1, "updated": 1 }, "location": { "directory": "/work" },
        });
        let messages = json!({ "cursor": {}, "data": [
            { "id": "msg_away", "type": "user", "text": "older output ".repeat(8192), "time": { "created": 1 } },
        ] });
        let memory = Memory::new(vec![
            Reply::json("GET", "/api/session/ses_away", 200, &json!({ "data": info })),
            Reply::json("GET", "/api/session/ses_away/message", 200, &messages),
        ]);
        let app = TestApp::new(80, 25);
        let tui = crate::app::mount(&app, crate::app::Deps {
            client: Client::with_transport("http://localhost:4096", Arc::new(memory.clone())).unwrap(),
            directory: "/work".into(),
            config: Resolved::new(Info::default(), |_| None),
            roots: None,
            route: Route::Home,
            continue_: false,
            events: false,
            builtins: Vec::new(),
        });
        tui.data.remember(serde_json::from_value(info).unwrap());
        let event = |seq, kind, data| -> V2Event {
            serde_json::from_value(json!({ "id": format!("evt_{seq}"), "created": seq, "type": kind, "data": data }))
                .unwrap()
        };
        tui.data.apply([(1, "per_first"), (2, "per_last")].map(|(seq, request)| {
            event(seq, "permission.asked", json!({
                "id": request, "sessionID": id, "action": "read", "resources": ["note.txt"], "save": [],
            }))
        }));
        let wait = Duration::from_secs(5);
        let settled = || tui.synced() && memory.in_flight() == 0;
        let held = || tui.data.read(|state| state.transcript(&id).is_some());
        let pending = || tui.data.read(|state| state.permissions(&id).len());
        let loaded = Rc::new(Cell::new(false));
        let ready = loaded.clone();
        app.spawn(tui.data.message_sync(&id), move |_, result| ready.set(result.is_ok()));
        assert!(app.wait_until(wait, || loaded.get() && settled() && pending() == 2), "permissions and page not loaded");
        assert!(held());

        let replied = |seq, request| {
            tui.data.apply([event(seq, "permission.replied", json!({
                "sessionID": id, "requestID": request, "reply": "reject",
            }))]);
        };
        replied(3, "per_first");
        assert!(app.wait_until(wait, || settled() && pending() == 1), "first reply not consumed");
        assert!(held(), "the remaining permission still needs this transcript");

        replied(4, "per_last");
        assert!(app.wait_until(wait, || settled() && pending() == 0), "last reply not consumed");
        assert!(!held(), "offscreen transcript survived the last reply without a navigation");
        assert_eq!(*tui.route(), Route::Home);
        assert!(tui.data.read(|state| state.session(&id).is_some()), "session info remains available");
    }

    #[test]
    fn refresh_updates_every_tab_and_prunes_other_statuses_without_a_spurious_redraw() {
        let mut statuses = HashMap::new();
        let open = [Tab::new("one", None), Tab::new("two", None)];
        assert!(refresh_statuses(&mut statuses, &open, |_| Status::default()));
        assert!(!refresh_statuses(&mut statuses, &open, |_| Status::default()));
        let busy = Status { busy: true, ..Status::default() };
        assert!(refresh_statuses(&mut statuses, &open, |_| busy));
        assert_eq!(statuses["two"].value, busy);
        assert!(!refresh_statuses(&mut statuses, &open[1..], |_| busy));
        assert!(!statuses.contains_key("one"));
        assert!(!refresh_statuses(&mut statuses, &[], |_| unreachable!()));
        assert!(statuses.is_empty());
    }
}
