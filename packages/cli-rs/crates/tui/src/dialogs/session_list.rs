//! Search and manage sessions in the current location or across projects.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;

use opencode_api::client::Client;
use opencode_api::generated::{
    LocationPublicInfo, Project, SessionGetInput, SessionInfo, SessionListInput, SessionListInputOrder,
    SessionRemoveInput,
};
use opencode_local::cli_config::TabsScope;
use opencode_store::state::State as Store;
use opencode_store::{Location, SessionStatus};
use opencode_ui::dialog::DIALOG_LIST_INSET;
use opencode_ui::motion::Spinner;
use opencode_ui::path::{Flavor, relative};
use opencode_ui::select::{FooterHint, Gutter, Select, SelectAction};
use opencode_util::time::{self, Zone};
use opentui::app::TaskHandle;

use crate::prelude::*;

/// `limit` of every list read.
const LIMIT: i64 = 50;
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);

pub fn show(tui: &Tui) {
    let all_projects = load_all_projects(tui);
    let list = Rc::new(List {
        tui: tui.weak(),
        title: View::new(&tui.app).row(),
        select: RefCell::new(None),
        state: RefCell::new(State {
            filter: String::new(),
            search: String::new(),
            to_delete: None,
            deleting: HashSet::new(),
            all_projects,
            loading: true,
            results: None,
        }),
        timer: Cell::new(None),
        search_task: Cell::new(None),
    });
    let current = match &*tui.route() {
        Route::Session { id } => Some(id.clone()),
        _ => None,
    };
    let built = list.clone();
    tui.dialogs.replace(
        move |cx| {
            let list = built.clone();
            let weak = Rc::downgrade(&list);
            let mut props = SelectProps::dynamic(
                "Sessions",
                Rc::new(bind!(weak, |list, filter: &str| {
                    list.state.borrow_mut().filter = filter.to_owned();
                    list.options()
                })),
            );
            props.title_view = Some(list.title.as_any());
            props.search_in_title = true;
            props.title_placeholder = Some(list.placeholder());
            props.skip_filter = true;
            props.current = current.clone();
            props.focus_current = false;
            props.preserve_selection = true;
            props.on_filter = Some(Rc::new(bind!(weak, |list, _: &str| list.debounce_search())));
            props.on_move = Some(Rc::new(bind!(weak, |list, _: &SelectOption<SessionID>| {
                if list.state.borrow_mut().to_delete.take().is_some() {
                    list.refresh_later();
                }
            })));
            props.on_select = Some(Rc::new(bind!(weak, |list, option: &SelectOption<SessionID>| {
                let Some(tui) = list.tui.upgrade() else { return };
                let id = option.value.clone();
                let location = list.session_location(&tui, &id);
                let app = tui.app.clone();
                app.defer(bind!(tui, |tui, _| {
                    // Closed first, so the new view takes the focus.
                    tui.dialogs.clear();
                    if let Some(location) = location {
                        crate::features::location::set(&tui, location);
                    }
                    tui.show_session(id);
                }));
            })));
            let tabs = list.tui.upgrade().is_some_and(|tui| tui.config().tabs.enabled);
            props.actions = vec![
                SelectAction {
                    hidden: tabs,
                    ..SelectAction::new(
                        "session.pin.toggle",
                        "pin/unpin",
                        bind!(weak, |list, option: &SelectOption<SessionID>| list.toggle_pin(&option.value)),
                    )
                },
                SelectAction::new(
                    "session.delete",
                    "delete",
                    bind!(weak, |list, option: &SelectOption<SessionID>| list.delete(&option.value)),
                ),
                SelectAction::new(
                    "session.rename",
                    "rename",
                    bind!(weak, |list, option: &SelectOption<SessionID>| {
                        let Some(tui) = list.tui.upgrade() else { return };
                        let id = option.value.clone();
                        // The row title may be the delete confirmation prompt, so prefill from the session itself.
                        let initial = list.session_title(&tui, &id);
                        let app = tui.app.clone();
                        app.defer(bind!(tui, |tui, _| crate::dialogs::rename::show(&tui, id, initial)));
                    }),
                ),
            ];
            props.bindings = vec![
                TuiCommand::inline("ctrl+a", bind!(weak, |list, _, _| list.toggle_all_projects()))
                    .title(if all_projects { "Show current directory sessions" } else { "Show all project sessions" })
                    .group("Dialog"),
            ];
            props.dynamic_hints = Some(Rc::new(bind!(weak, |list| list.hints())));
            let empty: Rc<dyn Fn() -> AnyWidget> = Rc::new({
                let weak = weak.clone();
                let app = cx.app.clone();
                let theme = cx.theme.clone();
                move || {
                    let (message, error) = weak.upgrade().map(|list| list.search_state()).unwrap_or_default();
                    View::new(&app)
                        .padding_x(DIALOG_LIST_INSET)
                        .child(&Text::new(&app, message).fg(if error {
                            theme.text.feedback.error.base
                        } else {
                            theme.text.muted
                        }))
                        .as_any()
                }
            });
            props.empty_view = Some(empty.clone());
            props.no_match_view = Some(empty);
            let (view, select) = select::select(cx, props);
            *list.select.borrow_mut() = Some(select);
            list.render_title(&cx.theme);
            if let Some(tui) = list.tui.upgrade() {
                cx.on_close(tui.follow(&list, |list, tui, changes| list.sync(tui, changes)));
            }
            // The dialog owns the list; handlers hold weak references.
            cx.on_dismiss(move || {
                list.cancel_search();
                if let Some(timer) = list.timer.take() {
                    list.app().map(|app| app.cancel_timer(timer));
                }
                list.select.borrow_mut().take();
            });

            view
        },
        None,
        DialogOptions::new(DialogSize::Large),
    );
    list.load();
}

struct List {
    tui: Weak<Tui>,
    /// `titleView`: "Sessions", then " for <project>" while scoped to one project.
    title: View,
    select: RefCell<Option<Select<SessionID>>>,
    state: RefCell<State>,
    timer: Cell<Option<TimerId>>,
    search_task: Cell<Option<TaskHandle>>,
}

struct State {
    filter: String,
    search: String,
    /// The session the first delete press marked.
    to_delete: Option<SessionID>,
    /// Submitted removals stay separate from the current row confirmation.
    deleting: HashSet<SessionID>,
    all_projects: bool,
    loading: bool,
    /// The newest finished read (`searchResults.latest`).
    results: Option<Results>,
}

struct Results {
    query: String,
    all_projects: bool,
    sessions: Vec<SessionInfo>,
    error: bool,
}

impl List {
    fn app(&self) -> Option<App> {
        self.tui.upgrade().map(|tui| tui.app.clone())
    }

    /// The picker location's info and the projects into the store, then the first read. The list follows the
    /// store's projects and location info while it is open.
    fn load(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let reads = futures_util::future::join(
            tui.data.location_sync_info(Some(&picker_location(&tui))),
            tui.data.project_sync(),
        );
        tui.app.spawn(reads, bind!(self, |list, _, _| list.fetch()));
    }

    /// Repaints after each store flush that touched the projects or the picker location.
    fn sync(&self, tui: &Tui, changes: &Changes) {
        if changes.projects() || changes.location(&picker_location(tui)) {
            self.refresh();
        }
    }

    fn fetch(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        self.cancel_search();
        let (query, all_projects) = {
            let mut state = self.state.borrow_mut();
            state.loading = true;
            (state.search.trim().to_owned(), state.all_projects)
        };
        self.refresh();
        let client = tui.data.client().clone();
        let picker = picker_location(&tui);
        let input = tui.data.read(|store| {
            let location = store.location(Some(&picker))?.info.as_ref()?;
            Some(list_input(location, &query, all_projects))
        });
        let read_query = query.clone();
        let task = tui.app.spawn(
            async move { read(&client, &input?, &read_query).await },
            bind!(self, |list, _, sessions| {
                list.search_task.take();
                {
                    let mut state = list.state.borrow_mut();
                    state.loading = false;
                    state.results = Some(Results {
                        query,
                        all_projects,
                        error: sessions.is_none(),
                        sessions: sessions.unwrap_or_default(),
                    });
                }
                list.refresh();
            }),
        );
        self.search_task.set(Some(task));
    }

    /// Only this dialog's result read is ours to cancel, not its shared store refreshes.
    fn cancel_search(&self) {
        if let Some(task) = self.search_task.take() {
            // OpenTUI also drops its completion registration, even if it reached the UI queue.
            task.abort();
        }
    }

    fn debounce_search(self: &Rc<Self>) {
        let Some(app) = self.app() else { return };
        if let Some(timer) = self.timer.take() {
            app.cancel_timer(timer);
        }
        self.timer.set(Some(app.set_timeout(
            SEARCH_DEBOUNCE,
            bind!(self, |list, _| {
                list.timer.set(None);
                let changed = {
                    let mut state = list.state.borrow_mut();
                    let next = state.filter.clone();
                    let changed = next.trim() != state.search.trim();
                    state.search = next;
                    changed
                };
                // A resource refetches only when its source changes; the trimmed query is the source.
                if changed {
                    list.fetch();
                    return;
                }
                list.refresh();
            }),
        )));
    }

    fn toggle_all_projects(self: &Rc<Self>) {
        let all_projects = {
            let mut state = self.state.borrow_mut();
            state.all_projects = !state.all_projects;
            state.all_projects
        };
        if let Some(tui) = self.tui.upgrade()
            && let Some(storage) = tui.storage()
        {
            let initial = json!({ "allProjects": tui.config().tabs.scope != TabsScope::Cwd });
            tui.app.runtime().spawn_blocking(move || {
                let result = storage.update("session-list", &initial, |draft| {
                    if let Value::Object(map) = draft {
                        map.insert("allProjects".into(), Value::Bool(all_projects));
                    }
                });
                if let Err(error) = result {
                    log::warn!("failed to save session-list: {error}");
                }
            });
        }
        self.fetch();
    }

    fn toggle_pin(self: &Rc<Self>, id: &SessionID) {
        let Some(tui) = self.tui.upgrade() else { return };
        pins::toggle(&tui, id);
        self.refresh();
    }

    fn delete(self: &Rc<Self>, id: &SessionID) {
        let Some(tui) = self.tui.upgrade() else { return };
        {
            let mut state = self.state.borrow_mut();
            if state.deleting.contains(id) {
                return;
            }
            if state.to_delete.as_ref() != Some(id) {
                state.to_delete = Some(id.clone());
                drop(state);
                self.refresh_later();
                return;
            }
            state.to_delete = None;
            state.deleting.insert(id.clone());
        }
        self.refresh_later();
        let client = tui.data.client().clone();
        let input = SessionRemoveInput { session_id: id.clone() };
        let toasts = tui.weak();
        let id = id.clone();
        tui.app.spawn(
            async move { client.session_remove(&input).await },
            bind!(self, |list, _, result| {
                list.state.borrow_mut().deleting.remove(&id);
                match result {
                    Ok(()) => {
                        if let Some(results) = &mut list.state.borrow_mut().results {
                            results.sessions.retain(|session| session.id != id);
                        }
                    }
                    Err(error) => {
                        if let Some(tui) = toasts.upgrade() {
                            tui.toasts.show(
                                ToastOptions::new(Variant::Error, format!("Failed to delete session: {error}"))
                                    .duration(Duration::from_millis(5000)),
                            );
                        }
                    }
                }
                list.refresh();
            }),
        );
    }

    /// Refreshes after the current select handler returns.
    fn refresh_later(self: &Rc<Self>) {
        let Some(app) = self.app() else { return };
        app.defer(bind!(self, |list, _| list.refresh()));
    }

    fn refresh(&self) {
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            select.set_options(self.options());
        }
        if let Some(tui) = self.tui.upgrade() {
            self.render_title(&dialog_theme(&tui));
        }
    }

    fn render_title(&self, theme: &Theme) {
        let Some(app) = self.app() else { return };
        self.title.clear();
        self.title.add(&Text::new(&app, "Sessions").fg(theme.text.base).bold());
        let name = self.project_name();
        if !self.state.borrow().all_projects && !name.is_empty() {
            self.title.add(&Text::new(&app, format!(" for {name}")).fg(theme.text.muted));
        }
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            select.set_placeholder(&self.placeholder());
        }
    }

    fn placeholder(&self) -> String {
        let name = self.project_name();
        if !self.state.borrow().all_projects && !name.is_empty() {
            return format!("Search sessions in {name}");
        }
        "Search sessions".to_owned()
    }

    fn project_name(&self) -> String {
        let Some(tui) = self.tui.upgrade() else { return String::new() };
        let picker = picker_location(&tui);
        let name = tui.data.read(|store| {
            let current = store.location(Some(&picker))?.info.as_ref()?;
            project_name(store.project(&current.project.id))
        });
        name.unwrap_or_default()
    }

    fn session_title(&self, tui: &Tui, id: &SessionID) -> Option<String> {
        let picker = picker_location(tui);
        tui.data.read(|store| {
            let location = store.location(Some(&picker)).and_then(|data| data.info.as_ref());
            session_row(&self.state.borrow(), store, location, id).map(title)
        })
    }

    fn session_location(&self, tui: &Tui, id: &SessionID) -> Option<Location> {
        let picker = picker_location(tui);
        tui.data.read(|store| {
            let location = store.location(Some(&picker)).and_then(|data| data.info.as_ref());
            session_row(&self.state.borrow(), store, location, id).map(|session| Location::from(&session.location))
        })
    }

    fn search_state(&self) -> (String, bool) {
        let state = self.state.borrow();
        let query = state.filter.trim();
        if query != state.search.trim() || state.loading {
            let message = if query.is_empty() { "Loading sessions…" } else { "Searching sessions…" };
            return (message.into(), false);
        }
        if let Some(results) = &state.results
            && results.query == query
            && results.error
        {
            let message = if query.is_empty() {
                "Could not load sessions."
            } else {
                "Could not search sessions. Change the search to try again."
            };
            return (message.into(), true);
        }
        let message = if query.is_empty() { "No sessions available" } else { "No sessions found" };
        (message.into(), false)
    }

    fn hints(&self) -> Vec<FooterHint> {
        let all = self.state.borrow().all_projects;
        vec![FooterHint {
            title: if all { "current directory" } else { "all projects" }.into(),
            label: "ctrl+a".into(),
            group: None,
        }]
    }

    fn options(&self) -> Vec<SelectOption<SessionID>> {
        let Some(tui) = self.tui.upgrade() else { return Vec::new() };
        let theme = dialog_theme(&tui);
        let tabs = tui.config().tabs.enabled;
        let pinned_ids = if tabs { Vec::new() } else { pins::list(&tui) };
        let delete_key = tui.keymap.shortcut("session.delete").unwrap_or_default();
        let picker = picker_location(&tui);
        tui.data.read(|store| {
            let location = store.location(Some(&picker)).and_then(|data| data.info.as_ref());
            let state = self.state.borrow();
            let slots: HashMap<&SessionID, usize> =
                pins::visible_slots(&pinned_ids, store).enumerate().map(|(index, id)| (id, index + 1)).collect();
            let exact_id = crate::features::session_links::parse_id(&state.filter);
            let sessions = session_rows(&state, store, location)
                .filter(|session| session.parent_id.is_none() || exact_id == Some(session.id.as_str()));
            let today = date_string(now_ms());
            let option = |session: &SessionInfo, category: String| {
                let project = store.project(&session.project_id);
                let confirming = state.to_delete.as_ref() == Some(&session.id);
                let mut option = SelectOption::new(
                    if state.deleting.contains(&session.id) {
                        "Deleting…".into()
                    } else if confirming {
                        format!("Press {delete_key} again to confirm")
                    } else {
                        title(session)
                    },
                    session.id.clone(),
                )
                .category(category);
                option.footer = footer(session, project);
                if confirming {
                    option.bg = Some(theme.background.action.destructive.focused);
                    option.fg = Some(theme.text.action.destructive.focused);
                }
                let attention = attention(store, &session.id);
                let slot = slots.get(&session.id).copied();
                option.gutter = status_gutter(
                    &theme,
                    attention,
                    attention.is_none() && running(store, &session.id),
                    slot.map(|slot| {
                        let color = theme.accent().step(200);
                        Rc::new(move |app: &App, _: Color| Text::new(app, slot.to_string()).fg(color).as_any())
                            as Gutter
                    }),
                );
                option
            };
            picker_options(sessions, &pinned_ids, |session, pinned| {
                if pinned {
                    option(session, "Pinned".into())
                } else {
                    let date = date_string(session.time.updated);
                    option(session, if date == today { "Today".into() } else { date })
                }
            })
        })
    }
}

pub fn dialog_theme(tui: &Tui) -> Theme {
    tui.page().surface(opencode_ui::theme::Surface::Dialog)
}

/// Some(empty) is a chosen reply, not a signal to use loaded rows.
fn remote_session_rows(state: &State) -> Option<&[SessionInfo]> {
    let query = state.filter.trim();
    // The previous query may be useful while typing, but not after switching project scope.
    let read = state.results.as_ref().filter(|results| results.all_projects == state.all_projects);
    if query != state.search.trim() {
        read.map(|results| results.sessions.as_slice())
    } else if state.loading {
        Some(read.map(|results| results.sessions.as_slice()).unwrap_or_default())
    } else {
        read.filter(|results| results.query == query && !results.error).map(|results| results.sessions.as_slice())
    }
}

/// Borrow the most recent reply, or use the loaded sessions as the local fallback.
fn session_rows<'a>(
    state: &'a State,
    store: &'a Store,
    location: Option<&LocationPublicInfo>,
) -> impl Iterator<Item = &'a SessionInfo> + use<'a> {
    let remote = remote_session_rows(state);
    let local = if remote.is_none() { local_sessions(store, state, location) } else { Vec::new() };
    remote.into_iter().flatten().chain(local)
}

fn session_row<'a>(
    state: &'a State,
    store: &'a Store,
    location: Option<&LocationPublicInfo>,
    id: &SessionID,
) -> Option<&'a SessionInfo> {
    if let Some(remote) = remote_session_rows(state) {
        return remote.iter().find(|session| &session.id == id);
    }
    let raw = state.filter.trim();
    if let Some(exact) = local_session_link(store, raw) {
        return (&exact.id == id).then_some(exact);
    }
    let row = store.session(id)?;
    local_session_matches(row, state, location, &raw.to_lowercase(), &mut String::new()).then_some(row)
}

fn picker_options<'a, T>(
    sessions: impl Iterator<Item = &'a SessionInfo>,
    pins: &[SessionID],
    mut option: impl FnMut(&SessionInfo, bool) -> T,
) -> Vec<T> {
    if pins.is_empty() {
        return sessions.map(|session| option(session, false)).collect();
    }
    // Only pins need a random lookup. A duplicate reply updates that slot
    // with the last visible row, while the original pin list sets its order.
    let mut pinned: HashMap<_, Option<&SessionInfo>> = pins.iter().map(|id| (id, None)).collect();
    let ordinary: Vec<_> = sessions
        .filter(|session| match pinned.get_mut(&session.id) {
            Some(slot) => {
                *slot = Some(*session);
                false
            }
            None => true,
        })
        .collect();
    let mut rows: Vec<_> = pins.iter().filter_map(|id| pinned[id]).map(|session| option(session, true)).collect();
    rows.extend(ordinary.into_iter().map(|session| option(session, false)));
    rows
}

fn local_sessions<'a>(store: &'a Store, state: &State, location: Option<&LocationPublicInfo>) -> Vec<&'a SessionInfo> {
    let raw = state.filter.trim();
    if let Some(exact) = local_session_link(store, raw) {
        return vec![exact];
    }
    let query = raw.to_lowercase();
    let mut scratch = String::new();
    let mut matches: Vec<_> = store
        .loaded_sessions()
        .filter(|session| local_session_matches(session, state, location, &query, &mut scratch))
        .collect();
    matches.sort_by(|a, b| b.time.updated.total_cmp(&a.time.updated));
    matches
}

fn local_session_link<'a>(store: &'a Store, raw: &str) -> Option<&'a SessionInfo> {
    crate::features::session_links::parse_id(raw).and_then(|id| store.session(&SessionID(id.to_owned())))
}

fn local_session_matches(
    session: &SessionInfo,
    state: &State,
    location: Option<&LocationPublicInfo>,
    query: &str,
    scratch: &mut String,
) -> bool {
    session.time.archived.is_none()
        && (state.all_projects
            || location.is_some_and(|current| {
                session.project_id == current.project.id && session.location.directory == current.directory
            }))
        && (query.is_empty()
            || (session.parent_id.is_none()
                && (contains_lowercase(&title_text(session), query, scratch)
                    || contains_lowercase(&session.id.0, query, scratch))))
}

// Reuse one buffer across ASCII titles and IDs; preserve full Unicode lowercasing for other titles.
fn contains_lowercase(text: &str, query: &str, scratch: &mut String) -> bool {
    if let [byte] = query.as_bytes()
        && text.is_ascii()
    {
        // A one-byte query need not copy and lowercase each title or id.
        return !byte.is_ascii_uppercase()
            && memchr::memchr2(*byte, byte.to_ascii_uppercase(), text.as_bytes()).is_some();
    }
    contains_lowercase_full(text, query, scratch)
}

#[inline(never)]
fn contains_lowercase_full(text: &str, query: &str, scratch: &mut String) -> bool {
    if text.is_ascii() {
        scratch.clear();
        scratch.push_str(text);
        scratch.make_ascii_lowercase();
        scratch.contains(query)
    } else {
        text.to_lowercase().contains(query)
    }
}

#[cfg(test)]
mod ascii_session_lookup_tests {
    use super::*;

    #[test]
    fn single_byte_search_matches_the_multibyte_and_unicode_fallbacks() {
        let mut scratch = String::new();
        for text in [
            "OpenCode settings for the active Rust workspace".to_owned(),
            format!("{}xABCDE", "aABC ".repeat(40)),
            "Σ ΔΕ OpenCode İSTANBUL кириллица 🧪 temporary heading".to_owned(),
            "rare title suffix without a match".repeat(5),
        ] {
            for query in [
                "",
                "x",
                "A",
                "0",
                " ",
                "cOde",
                "open",
                "workspace",
                "abcde",
                "é",
                "ı",
                "ος",
                "i\u{307}st",
                "aabcaaaxxx",
            ] {
                assert_eq!(
                    contains_lowercase(&text, query, &mut scratch),
                    text.to_lowercase().contains(query),
                    "{text:?} {query:?}",
                );
            }
        }
    }
}

fn list_input(location: &LocationPublicInfo, query: &str, all_projects: bool) -> SessionListInput {
    let mut input = SessionListInput {
        search: (!query.is_empty()).then(|| query.to_owned()),
        limit: Some(LIMIT),
        order: Some(SessionListInputOrder::Desc),
        parent_id: Some(None),
        archived: Some(false),
        ..SessionListInput::default()
    };
    if all_projects {
        return input;
    }
    if location.project.id.0 == "global" {
        input.directory = Some(location.directory.clone());
        return input;
    }
    input.project = Some(location.project.id.clone());
    input.subpath =
        Some(relative(location.project.directory.as_str(), location.directory.as_str()).replace('\\', "/").into());
    input
}

async fn read(client: &Client, input: &SessionListInput, query: &str) -> Option<Vec<SessionInfo>> {
    let exact_id = crate::features::session_links::parse_id(query).map(|id| SessionID(id.to_owned()));
    let exact = async {
        let id = exact_id?;
        client.session_get(&SessionGetInput { session_id: id.clone() }).await.ok().filter(|session| session.id == id)
    };
    let (listed, exact) = futures_util::future::join(client.session_list(input), exact).await;
    Some(prepend_exact(listed.ok()?.data, exact))
}

/// The direct read wins over any copy from the scoped search.
fn prepend_exact(mut listed: Vec<SessionInfo>, exact: Option<SessionInfo>) -> Vec<SessionInfo> {
    if let Some(exact) = exact {
        listed.retain(|row| row.id != exact.id);
        listed.reserve_exact(1);
        listed.insert(0, exact);
    }
    listed
}

fn picker_location(tui: &Tui) -> Location {
    let session = match &*tui.route() {
        Route::Session { id } => {
            tui.data.read(|state| state.session(&id).map(|session| Location::from(&session.location)))
        }
        _ => None,
    };
    session.unwrap_or_else(|| crate::features::location::active(tui))
}

fn load_all_projects(tui: &Tui) -> bool {
    let initial = tui.config().tabs.scope != TabsScope::Cwd;
    tui.storage()
        .and_then(|storage| storage.load("session-list", &json!({})).ok())
        .and_then(|value| value.get("allProjects").and_then(Value::as_bool))
        .unwrap_or(initial)
}

fn footer(session: &SessionInfo, project: Option<&Project>) -> Option<String> {
    // Without a project the relative path was computed from the root to itself.
    let from = project?.canonical.as_str();
    let directory = session.location.directory.as_str();
    let root = match &session.subpath {
        Some(subpath) => {
            let ups = subpath.as_str().split('/').count();
            Cow::Owned(resolve_up(Flavor::NATIVE, directory, ups))
        }
        None => Cow::Borrowed(directory),
    };
    if root == from {
        return None;
    }
    let relative = relative(from, &root);
    (relative.starts_with("..") || Flavor::NATIVE.is_absolute(&relative))
        .then(|| select::truncate(basename(&relative), 25))
}

pub fn title(session: &SessionInfo) -> String {
    title_text(session).into_owned()
}

fn title_text(session: &SessionInfo) -> std::borrow::Cow<'_, str> {
    if let Some(title) = &session.title {
        return title.as_str().into();
    }
    let kind = if session.parent_id.is_some() { "Child" } else { "New" };
    let created = time::iso(session.time.created as i64).or_else(|| time::iso(0)).unwrap_or_default();
    format!("{kind} session - {created}").into()
}

pub fn project_name(project: Option<&Project>) -> Option<String> {
    project_name_text(project).map(str::to_owned)
}

fn project_name_text(project: Option<&Project>) -> Option<&str> {
    let canonical = project.map_or("", |project| project.canonical.as_str());
    if canonical == "/" {
        return None;
    }
    project
        .and_then(|project| project.name.as_deref())
        .filter(|name| !name.is_empty())
        .or_else(|| Some(basename(canonical)))
}

pub fn session_label(session: &SessionInfo, project: Option<&Project>) -> String {
    let directory = session.location.directory.as_str();
    let Some(name) = project_name_text(project).filter(|name| !name.is_empty()) else {
        return basename(directory).to_owned();
    };
    if Some(directory) == project.map(|project| project.canonical.as_str()) {
        return name.to_owned();
    }
    let base = basename(directory);
    if same_label(name, base) {
        return name.to_owned();
    }
    const SEP: &str = " · ";
    let mut label = String::with_capacity(name.len() + SEP.len() + base.len());
    label.push_str(name);
    label.push_str(SEP);
    label.push_str(base);
    label
}

fn same_label(name: &str, base: &str) -> bool {
    if name == base {
        return true;
    }
    if name.is_ascii() && base.is_ascii() {
        return name.eq_ignore_ascii_case(base);
    }
    // Keep the full Unicode lowercase comparison, including contextual and expanding mappings.
    name.to_lowercase() == base.to_lowercase()
}

/// `sessionTabs.status(id).attention` as `sessionStatusGutter` marks it: `!` while a family member waits on a
/// permission, else `?` while one waits on a form.
pub fn attention(store: &Store, id: &SessionID) -> Option<char> {
    crate::tabs::session_attention(store, id).map(|attention| match attention {
        crate::tabs::Attention::Permission => '!',
        crate::tabs::Attention::Question => '?',
    })
}

pub fn running(store: &Store, id: &SessionID) -> bool {
    store.status(id) == SessionStatus::Running
        || store.family(id).iter().any(|member| store.status(member) == SessionStatus::Running)
}

pub fn status_gutter(
    theme: &Theme,
    attention: Option<char>,
    running: bool,
    fallback: Option<Gutter>,
) -> Option<Gutter> {
    if let Some(mark) = attention {
        let (focused, warning) = (theme.text.action.primary.focused, theme.text.feedback.warning.base);
        return Some(Rc::new(move |app: &App, color: Color| {
            Text::new(app, mark.to_string()).fg(if color == focused { color } else { warning }).bold().as_any()
        }));
    }
    if running {
        return Some(Rc::new(|app: &App, color: Color| Spinner::new(app).color(color).as_any()));
    }
    fallback
}

pub fn date_string(ms: f64) -> String {
    Zone::Local.at(ms as i64).or_else(|| Zone::Local.at(0)).unwrap_or_default().date_string()
}

pub fn now_ms() -> f64 {
    time::now_ms() as f64
}

pub fn basename(path: &str) -> &str {
    Flavor::NATIVE.basename(path)
}

fn resolve_up(flavor: Flavor, directory: &str, ups: usize) -> String {
    let root = if flavor == Flavor::Windows { "\\" } else { "/" };
    let paths: Vec<&str> = [root, directory].into_iter().chain(std::iter::repeat_n("..", ups)).collect();
    flavor.resolve(&paths)
}

/// Pinned sessions in `<state>/session.json`, shared across clients. Keep writes ordered for each state directory.
pub mod pins {
    use std::sync::OnceLock;

    use opencode_local::serial::Serial;

    use super::*;

    thread_local! {
        static PINS: RefCell<HashMap<Option<PathBuf>, Vec<SessionID>>> = RefCell::default();
    }

    fn with_pins<R>(key: &Option<PathBuf>, f: impl FnOnce(&mut Vec<SessionID>) -> R) -> R {
        PINS.with(|pins| {
            let mut pins = pins.borrow_mut();
            let list = pins.entry(key.clone()).or_insert_with(|| {
                key.as_deref().map(opencode_local::pins::load).unwrap_or_default().into_iter().map(SessionID).collect()
            });
            f(list)
        })
    }

    /// The pinned session IDs, oldest pin first.
    pub fn list(tui: &Tui) -> Vec<SessionID> {
        with_pins(&tui.state_dir(), |list| list.clone())
    }

    pub(super) fn visible_slots<'a, 's>(
        pinned: &'a [SessionID],
        state: &'s Store,
    ) -> impl Iterator<Item = &'a SessionID> + use<'a, 's> {
        pinned.iter().filter(move |id| state.session(id).is_some_and(|session| session.parent_id.is_none())).take(9)
    }

    pub fn slots(tui: &Tui) -> Vec<SessionID> {
        with_pins(&tui.state_dir(), |pinned| tui.data.read(|state| visible_slots(pinned, state).cloned().collect()))
    }

    pub fn toggle(tui: &Tui, id: &SessionID) {
        update(tui, id, true);
    }

    /// `prune` on `session.deleted`: the file loses the pin even when only another client had it.
    pub fn prune(tui: &Tui, id: &SessionID) {
        update(tui, id, false);
    }

    fn update(tui: &Tui, id: &SessionID, toggle: bool) {
        let key = tui.state_dir();
        let pinned = with_pins(&key, |list| {
            let pinned = toggle && !list.contains(id);
            list.retain(|pin| pin != id);
            if pinned {
                list.push(id.clone());
            }
            pinned
        });
        let Some(state) = key else { return };
        let id = id.0.clone();
        static WRITER: OnceLock<Serial> = OnceLock::new();
        WRITER.get_or_init(|| Serial::new("session.json")).run(move || {
            if let Err(error) = opencode_local::pins::set(&state, &id, pinned) {
                log::warn!("failed to save session.json: {error}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search_fixture() -> State {
        State {
            filter: "first".into(),
            search: "first".into(),
            to_delete: None,
            deleting: HashSet::new(),
            all_projects: false,
            loading: false,
            results: Some(Results {
                query: "first".into(),
                all_projects: true,
                sessions: vec![SessionInfo { id: SessionID("other-project".into()), ..SessionInfo::default() }],
                error: false,
            }),
        }
    }

    #[test]
    fn project_scope_switch_does_not_show_an_old_reply_while_loading() {
        let mut state = search_fixture();
        state.loading = true;
        assert_eq!(remote_session_rows(&state).map(<[SessionInfo]>::len), Some(0));
        state.all_projects = true;
        assert_eq!(remote_session_rows(&state).map(<[SessionInfo]>::len), Some(1));
    }

    #[test]
    fn debounced_search_only_reuses_a_reply_from_the_current_scope() {
        let mut state = search_fixture();
        state.filter = "second".into();
        assert!(remote_session_rows(&state).is_none());
        state.all_projects = true;
        assert_eq!(remote_session_rows(&state).map(<[SessionInfo]>::len), Some(1));
    }

    #[test]
    fn session_labels_keep_aliases_and_full_lowercase_equivalence() {
        let mut session = SessionInfo::default();
        let mut project = Project { canonical: "/repo/source".into(), ..Project::default() };
        for (name, directory, want) in [
            (None, "/repo/source", "source"),
            (Some("Proteus"), "/repo/source", "Proteus"),
            (Some(""), "/repo/other", "source · other"),
            (Some("Proteus"), "/repo/PROTEUS/", "Proteus"),
            (Some("Proteus"), "/repo/other", "Proteus · other"),
            (Some("K"), "/repo/k", "K"),
            (Some("k"), "/repo/K", "k"),
            (Some("ΟΣ"), "/repo/ος", "ΟΣ"),
            (Some("ΟΣ"), "/repo/οσ", "ΟΣ · οσ"),
            (Some("İ"), "/repo/i\u{307}", "İ"),
            (Some("Cafe\u{301}"), "/repo/Café", "Cafe\u{301} · Café"),
        ] {
            project.name = name.map(str::to_owned);
            session.location.directory = directory.into();
            assert_eq!(session_label(&session, Some(&project)), want);
        }

        project.canonical = "/".into();
        session.location.directory = "/repo/other".into();
        assert_eq!(project_name(Some(&project)), None);
        assert_eq!(session_label(&session, Some(&project)), "other");
        assert_eq!(session_label(&session, None), "other");
    }

    #[cfg(not(windows))]
    #[test]
    fn session_footer_only_shows_the_original_noncanonical_paths() {
        let project = Project { canonical: "/home/dev/code".into(), ..Project::default() };
        let mut session = SessionInfo::default();
        session.location.directory = "/home/dev/code/src/edit".into();
        session.subpath = Some("src/edit".into());
        assert_eq!(footer(&session, Some(&project)), None);
        assert_eq!(footer(&session, None), None);
        session.location.directory = "/home/dev/worktrees/review/src/edit".into();
        assert_eq!(footer(&session, Some(&project)).as_deref(), Some("review"));
        session.location.directory = "/home/dev/code/..label/edit".into();
        session.subpath = Some("edit".into());
        assert_eq!(footer(&session, Some(&project)).as_deref(), Some("..label"));
        session.location.directory = "/home/dev/code/src/../..".into();
        session.subpath = Some("src/../..".into());
        assert_eq!(footer(&session, Some(&project)).as_deref(), Some(".."));
    }

    // Windows roots, which no test on another system reaches.
    #[test]
    fn windows_paths_resolve_up_to_the_drive() {
        assert_eq!(resolve_up(Flavor::Windows, "C:\\a\\b/c", 2), "C:\\a");
        assert_eq!(resolve_up(Flavor::Windows, "C:\\a", 3), "C:\\");
    }
}
