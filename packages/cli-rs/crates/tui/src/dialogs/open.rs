//! Open a recent session or worktree.

use opencode_api::generated::{
    ProjectID, SessionGetInput, SessionInfo, SessionListInput, SessionListInputOrder, WorktreeCreateInput,
    WorktreeListInput, WorktreeRefreshInput,
};
use opencode_ui::dialog::DIALOG_LIST_INSET;
use opencode_ui::motion::Spinner;
use opencode_ui::path::abbreviate_home;
use opencode_ui::prompt::{Prompt, PromptProps, prompt};
use opencode_ui::select::{FooterHint, Gutter, Select};
use std::borrow::Cow;
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

use super::session_list::{
    attention, basename, dialog_theme, now_ms, project_name, running, session_label, status_gutter, title,
};
use crate::features::events::Handled;
use crate::prelude::*;
use crate::routes::session::form::quiet;

pub const KEY: &str = "open";
const RECENT_LIMIT: usize = 8;

/// Without a query, keep every attention row and only the best ordinary recents.
fn ranked_sessions<'a>(
    sessions: impl Iterator<Item = (&'a SessionInfo, Option<char>)>,
    recent_only: bool,
    tabs: &HashSet<String>,
    current: Option<&str>,
) -> Vec<(&'a SessionInfo, Option<char>)> {
    if !recent_only {
        let mut sessions: Vec<_> = sessions.collect();
        sessions.sort_by(|(a, am), (b, bm)| {
            bm.is_some().cmp(&am.is_some()).then(b.time.updated.total_cmp(&a.time.updated))
        });
        return sessions;
    }

    let mut attention = Vec::new();
    let mut recent: Vec<&SessionInfo> = Vec::new();
    for (session, mark) in sessions {
        // Open tabs already have a strip entry; only background tabs needing attention also show here.
        if tabs.contains(session.id.as_str()) && (mark.is_none() || current == Some(session.id.as_str())) {
            continue;
        }
        if mark.is_some() {
            attention.push((session, mark));
            continue;
        }
        if attention.len() >= RECENT_LIMIT {
            continue;
        }
        // Equal timestamps keep arrival order, as the stable full sort did.
        let at = recent.partition_point(|row| row.time.updated.total_cmp(&session.time.updated).is_ge());
        if at < RECENT_LIMIT {
            if recent.len() == RECENT_LIMIT {
                recent.pop();
            }
            recent.insert(at, session);
        }
    }
    attention.sort_by(|(a, _), (b, _)| b.time.updated.total_cmp(&a.time.updated));
    let room = RECENT_LIMIT.saturating_sub(attention.len());
    attention.extend(recent.into_iter().take(room).map(|session| (session, None)));
    attention
}

thread_local! {
    /// Show the last recent-session result immediately on reopen.
    static RECENT: RefCell<Rc<Vec<SessionInfo>>> = RefCell::default();
    static OPEN: RefCell<Weak<Open>> = const { RefCell::new(Weak::new()) };
}

pub(crate) fn event(event: &Handled) {
    let Handled::WorktreeUpdated(event) = event else { return };
    let Some(open) = OPEN.with(|open| open.borrow().upgrade()) else { return };
    if open.select.borrow().is_some() && open.worktree_project().as_ref() == Some(&event.data.project_id) {
        open.load_worktrees(event.data.project_id.clone());
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Session(SessionID),
    Project { directory: String, project_id: Option<ProjectID> },
}

#[derive(Clone, Debug, PartialEq)]
enum OpenView {
    Projects,
    Worktrees(ProjectID),
}

#[derive(Clone)]
struct Selection {
    view: OpenView,
    filter: String,
    selected: Option<Target>,
}

/// Opens the dialog (`open.menu`), unless it is open already.
pub fn show(tui: &Tui) {
    if tui.dialogs.key().as_deref() == Some(KEY) {
        return;
    }
    let open = Rc::new(Open {
        tui: tui.weak(),
        state: RefCell::new(State {
            view: OpenView::Projects,
            filter: String::new(),
            moved: false,
            sessions: RECENT.with(|recent| recent.borrow().clone()),
            recent: None,
            projects: None,
            matched: None,
            worktrees: None,
            worktree_read: None,
            refreshed: HashSet::new(),
            back: None,
        }),
        select: RefCell::new(None),
        exact_read: Cell::new(0),
        view_generation: Cell::new(0),
        prompt: RefCell::new(None),
        footer: View::new(&tui.app),
    });
    OPEN.with(|slot| *slot.borrow_mut() = Rc::downgrade(&open));
    open.build(Selection { view: OpenView::Projects, filter: String::new(), selected: None });
    open.sync_attention();
    open.load();
}

struct Open {
    tui: Weak<Tui>,
    state: RefCell<State>,
    select: RefCell<Option<Select<Target>>>,
    /// Distinguishes successive lookups even after the user returns to the same ID.
    exact_read: Cell<u64>,
    /// An intentional view switch retires deferred selections; a theme build does not.
    view_generation: Cell<u64>,
    prompt: RefCell<Option<Prompt>>,
    footer: View,
}

struct State {
    view: OpenView,
    filter: String,
    moved: bool,
    /// `props.sessions`: this dialog’s immutable recent snapshot.
    sessions: Rc<Vec<SessionInfo>>,
    /// The recent read: `None` while loading, then whether it succeeded.
    recent: Option<bool>,
    /// The store's project read: `None` while loading, then whether it succeeded.
    projects: Option<bool>,
    matched: Option<SessionInfo>,
    /// The worktree directories of the open project; `None` while loading.
    worktrees: Option<Vec<String>>,
    /// The current view's read; its flag asks for one more read after an update raced this one.
    worktree_read: Option<Rc<Cell<bool>>>,
    refreshed: HashSet<ProjectID>,
    back: Option<Selection>,
}

impl State {
    fn enter_view(&mut self, view: OpenView) {
        if self.view != view {
            self.worktrees = None;
        }
        // A theme rebuild does not enter the view again. Back/reopen must retire its old response.
        self.worktree_read = None;
        self.view = view;
    }
}

impl Open {
    fn tui(&self) -> Option<Rc<Tui>> {
        self.tui.upgrade()
    }

    /// Builds the select for `selection.view` and restores the filter and the selection.
    fn build(self: &Rc<Self>, selection: Selection) {
        let Some(tui) = self.tui() else { return };
        self.view_generation.set(self.view_generation.get().wrapping_add(1));
        {
            let mut state = self.state.borrow_mut();
            state.enter_view(selection.view.clone());
            state.moved = false;
            state.filter = selection.filter.clone();
        }
        let worktrees = match &selection.view {
            OpenView::Worktrees(id) => Some(id.clone()),
            OpenView::Projects => None,
        };
        let open = self.clone();
        let current = tui.data.read(|state| match &*tui.route() {
            Route::Session { id } => Some(Target::Session(state.root(&id).into())),
            _ => None,
        });
        tui.dialogs.replace(
            move |cx| {
                let weak = Rc::downgrade(&open);
                let mut props = SelectProps::dynamic(
                    match &worktrees {
                        Some(id) => format!("{} / Worktrees", open.project_title(id)),
                        None => "Open".into(),
                    },
                    Rc::new(bind!(weak, |open, filter: &str| {
                        open.state.borrow_mut().filter = filter.to_owned();
                        open.options()
                    })),
                );
                props.placeholder = Some(
                    if worktrees.is_some() { "Search worktrees…" } else { "Search sessions and projects…" }.into(),
                );
                props.current = current.clone();
                props.focus_current = selection.selected.is_some();
                props.section_navigation = true;
                props.on_move =
                    Some(Rc::new(bind!(weak, |open, _: &SelectOption<Target>| open.state.borrow_mut().moved = true)));
                props.on_filter = Some(Rc::new(bind!(weak, |open, filter: &str| open.find_exact(filter.trim()))));
                props.on_select =
                    Some(Rc::new(bind!(weak, |open, option: &SelectOption<Target>| open.choose(option.value.clone()))));
                let back = bind!(weak, |open| open.back());
                if worktrees.is_some() {
                    props.on_cancel = Some(Rc::new(back.clone()));
                    props.bindings = vec![
                        TuiCommand::inline("left", move |_, _| back()).title("Return to projects").group("Dialog"),
                        TuiCommand::inline("ctrl+n", bind!(weak, |open, _, _| open.new_worktree()))
                            .title("New worktree")
                            .group("Dialog"),
                    ];
                    props.footer_hints =
                        vec![FooterHint { title: "new worktree".into(), label: "ctrl+n".into(), group: None }];
                } else {
                    props.bindings = vec![
                        TuiCommand::inline("right", bind!(weak, |open, _, _| open.show_worktrees()))
                            .title("Show project worktrees")
                            .group("Dialog"),
                    ];
                }
                let app = cx.app.clone();
                let theme = cx.theme.clone();
                props.empty_view = Some(Rc::new({
                    let weak = weak.clone();
                    let app = app.clone();
                    let theme = theme.clone();
                    move || {
                        let loading = weak.upgrade().is_none_or(|open| {
                            let state = open.state.borrow();
                            state.recent.is_none() || state.projects.is_none()
                        });
                        let row = View::new(&app).padding_x(DIALOG_LIST_INSET);
                        if !loading {
                            row.add(&Text::new(&app, "No recent sessions or projects").fg(theme.text.muted));
                        }
                        row.as_any()
                    }
                }));
                props.no_match_view = Some(Rc::new({
                    let weak = weak.clone();
                    move || {
                        let message = weak.upgrade().map(|open| open.no_match()).unwrap_or_default();
                        View::new(&app)
                            .padding_x(DIALOG_LIST_INSET)
                            .child(&Text::new(&app, message).fg(theme.text.muted))
                            .as_any()
                    }
                }));
                props.footer = Some(open.footer.as_any());
                let (view, select) = select::select(cx, props);
                if !selection.filter.is_empty() && !cx.rebuilt() {
                    select.set_filter(&selection.filter);
                }
                if let Some(target) = selection.selected.as_ref().filter(|_| !cx.rebuilt()) {
                    select.move_to(target);
                }

                *open.select.borrow_mut() = Some(select);
                open.render_footer();
                if let Some(tui) = open.tui() {
                    // Repaints after each store flush that touched the projects or the active location.
                    cx.on_close(tui.follow(&open, |open, tui, changes| {
                        if changes.projects() || changes.location(&crate::features::location::active(tui)) {
                            open.refresh();
                        }
                    }));
                }
                let owner = open.clone();
                cx.on_close(opentui::keymap::Disposer::new(move || {
                    owner.select.borrow_mut().take();
                }));
                view
            },
            None,
            DialogOptions::new(DialogSize::Large).key(KEY),
        );
        if let Some(id) = &self.worktree_project() {
            self.load_worktrees(id.clone());
        }
    }

    fn worktree_project(&self) -> Option<ProjectID> {
        match &self.state.borrow().view {
            OpenView::Worktrees(id) => Some(id.clone()),
            OpenView::Projects => None,
        }
    }

    fn project_title(&self, id: &ProjectID) -> String {
        let Some(tui) = self.tui() else { return "Project".into() };
        tui.data.read(|store| project_name(store.project(id))).unwrap_or_else(|| "Project".into())
    }

    /// The recent read, and the projects and the active location's info into the store. The dialog follows the
    /// store's projects and location info while it is open.
    fn load(self: &Rc<Self>) {
        let Some(tui) = self.tui() else { return };
        let client = tui.data.client().clone();
        crate::routes::session::form::quiet(
            &tui,
            tui.data.location_sync_info(Some(&crate::features::location::active(&tui))),
        );
        let projects = tui.data.project_sync();
        tui.app.spawn(
            async move {
                let recent = SessionListInput {
                    limit: Some(50),
                    order: Some(SessionListInputOrder::Desc),
                    parent_id: Some(None),
                    archived: Some(false),
                    ..SessionListInput::default()
                };
                futures_util::future::join(client.session_list(&recent), projects).await
            },
            bind!(self, |open, _, (recent, projects)| {
                let Some(tui) = open.tui() else { return };
                {
                    let mut state = open.state.borrow_mut();
                    state.recent = Some(recent.is_ok());
                    if let Ok(response) = recent {
                        // Do not resurrect sessions deleted during the read.
                        let sessions: Vec<SessionInfo> = tui.data.read(|store| {
                            response.data.into_iter().filter(|session| !store.is_missing(&session.id)).collect()
                        });
                        let sessions = Rc::new(sessions);
                        RECENT.with(|recent| *recent.borrow_mut() = sessions.clone());
                        state.sessions = sessions;
                    }
                    state.projects = Some(projects.is_ok());
                }
                open.sync_attention();
                open.refresh();
            }),
        );
    }

    /// Read pending requests so sessions needing attention appear in priority order.
    fn sync_attention(&self) {
        let Some(tui) = self.tui() else { return };
        let state = self.state.borrow();
        let known: HashSet<&SessionID> = state.sessions.iter().map(|session| &session.id).collect();
        let (active, roots) = tui.data.read(|store| {
            let active: Vec<SessionID> = store.active_sessions().into_iter().cloned().collect();
            let recent = if state.recent == Some(true) { active.as_slice() } else { &[] };
            let roots: HashSet<SessionID> = store
                .permission_sessions()
                .chain(store.form_sessions())
                .chain(recent.iter().map(SessionID::as_str))
                .map(|id| SessionID::from(store.root(id)))
                .filter(|root| !known.contains(root) && store.session(root).is_none())
                .collect();
            (active, roots)
        });
        // A running session's info says where its requests wait.
        let infos: Vec<_> = active.iter().map(|id| tui.data.session_sync(id, false)).collect();
        tui.app.spawn(
            futures_util::future::join_all(infos),
            bind!(tui, |tui, _, _| {
                for location in tui.data.read(|store| store.session_locations(&active)) {
                    quiet(&tui, tui.data.permission_sync(&location));
                    quiet(&tui, tui.data.form_sync(&location));
                }
            }),
        );
        for root in roots {
            quiet(&tui, tui.data.session_sync(&root, false));
        }
    }

    fn find_exact(self: &Rc<Self>, value: &str) {
        let Some(tui) = self.tui() else { return };
        let request = self.exact_read.get().wrapping_add(1);
        self.exact_read.set(request);
        let Some(id) = crate::features::session_links::parse_id(value) else {
            self.state.borrow_mut().matched = None;
            return;
        };
        let client = tui.data.client().clone();
        let id = SessionID(id.to_owned());
        let query = id.clone();
        tui.app.spawn(
            async move {
                client
                    .session_get(&SessionGetInput { session_id: query.clone() })
                    .await
                    .ok()
                    .filter(|session| session.id == query)
            },
            bind!(self, |open, _, session| {
                if open.exact_read.get() != request
                    || crate::features::session_links::parse_id(&open.state.borrow().filter) != Some(id.as_str())
                {
                    return;
                }
                open.state.borrow_mut().matched = session;
                open.refresh();
            }),
        );
    }

    fn load_worktrees(self: &Rc<Self>, id: ProjectID) {
        let Some(tui) = self.tui() else { return };
        if self.select.borrow().is_none() || self.worktree_project().as_ref() != Some(&id) {
            return;
        }
        let ticket = {
            let mut state = self.state.borrow_mut();
            if let Some(active) = &state.worktree_read {
                active.set(true);
                return;
            }
            let ticket = Rc::new(Cell::new(false));
            state.worktree_read = Some(ticket.clone());
            ticket
        };
        let client = tui.data.client().clone();
        let input = WorktreeListInput { project_id: id.clone() };
        tui.app.spawn(
            async move { client.worktree_list(&input).await },
            bind!(self, |open, _, result| {
                let Some(tui) = open.tui() else { return };
                let owned =
                    open.state.borrow_mut().worktree_read.take_if(|active| Rc::ptr_eq(active, &ticket)).is_some();
                if !owned || open.select.borrow().is_none() {
                    return;
                }
                let directories = match result {
                    Ok(list) => Some(list.into_iter().map(|worktree| worktree.directory.0).collect()),
                    Err(error) => {
                        tui.toasts.show(
                            ToastOptions::new(Variant::Error, error.to_string()).title("Loading worktrees failed"),
                        );
                        None
                    }
                };
                let refresh = {
                    let mut state = open.state.borrow_mut();
                    if let Some(directories) = directories {
                        state.worktrees = Some(directories);
                    } else {
                        state.worktrees.get_or_insert_with(Vec::new);
                    }
                    state.refreshed.insert(id.clone())
                };
                // Once per project, ask the server to look for new worktrees.
                if refresh {
                    let client = tui.data.client().clone();
                    let input = WorktreeRefreshInput { project_id: id.clone() };
                    tui.app.runtime().spawn(async move {
                        let _ = client.worktree_refresh(&input).await;
                    });
                }
                open.refresh();
                if ticket.get() {
                    open.load_worktrees(id);
                }
            }),
        );
    }

    fn refresh(&self) {
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            let previous = self.state.borrow().moved.then(|| select.selected());
            select.set_options(self.options());
            // `preserveSelection` once the user moved.
            if let Some(Some(previous)) = previous
                && select.selected().map(|option| option.value) != Some(previous.value.clone())
            {
                select.move_to(&previous.value);
            }
        }
        self.render_footer();
    }

    fn render_footer(&self) {
        let Some(tui) = self.tui() else { return };
        let theme = dialog_theme(&tui);
        let app = &tui.app;
        self.footer.clear();
        let state = self.state.borrow();
        let line: Option<AnyWidget> = match state.view {
            OpenView::Worktrees(_) => state
                .worktrees
                .is_none()
                .then(|| Spinner::new(app).color(theme.text.muted).label("Loading worktrees…").as_any()),
            OpenView::Projects => {
                if state.recent.is_none() || state.projects.is_none() {
                    Some(Spinner::new(app).color(theme.text.muted).label("Refreshing sessions and projects…").as_any())
                } else {
                    let what = match (state.recent == Some(false), state.projects == Some(false)) {
                        (true, true) => Some("sessions and projects"),
                        (true, false) => Some("sessions"),
                        (false, true) => Some("projects"),
                        (false, false) => None,
                    };
                    what.map(|what| {
                        Text::new(app, format!("Could not refresh {what}.")).fg(theme.text.feedback.error.base).as_any()
                    })
                }
            }
        };
        drop(state);
        self.footer.visible(line.is_some());
        if let Some(line) = line {
            self.footer.add(&line);
        }
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            select.refresh_footer();
        }
    }

    fn no_match(&self) -> String {
        let Some(tui) = self.tui() else { return String::new() };
        let state = self.state.borrow();
        if let OpenView::Worktrees(_) = state.view {
            return if state.worktrees.is_none() { "Loading worktrees…" } else { "No matching worktrees" }.into();
        }
        if state.recent.is_none() || state.projects.is_none() {
            return "Searching sessions and projects…".into();
        }
        match tui.keymap.shortcut("session.list") {
            Some(key) => format!("No matches · search all sessions with {key}"),
            None => "No matches".into(),
        }
    }

    fn options(&self) -> Vec<SelectOption<Target>> {
        match self.worktree_project() {
            Some(id) => self.worktree_options(&id),
            None => self.project_view_options(),
        }
    }

    fn project_view_options(&self) -> Vec<SelectOption<Target>> {
        let Some(tui) = self.tui() else { return Vec::new() };
        let theme = dialog_theme(&tui);
        let state = self.state.borrow();
        let home = home();
        let width = u32::from(tui.app.size().0).saturating_sub(2).min(DialogSize::Large.width());
        let content = select::content_width(width) as i64;
        let now = now_ms();
        let tabs: HashSet<String> = tui.tabs.open_ids(&tui).into_iter().collect();
        let current = tui.tabs.current(&tui);
        let mut options: Vec<SelectOption<Target>> = tui.data.read(|store| {
            let mut seen = HashSet::new();
            let matched = state
                .matched
                .as_ref()
                .filter(|matched| crate::features::session_links::parse_id(&state.filter) == Some(matched.id.as_str()));
            // Ranking already orders these rows by timestamp. Start in store order so
            // equal timestamps keep their old stable order without an earlier sort.
            // Carry attention on the ranked row: resolving it walks the whole session family.
            let sessions = store
                .loaded_sessions()
                .chain(state.sessions.iter())
                .chain(matched)
                .filter(|&session| {
                    let exact = Some(&session.id) == matched.map(|matched| &matched.id);
                    (exact || (session.parent_id.is_none() && session.time.archived.is_none()))
                        && seen.insert(&session.id)
                })
                .map(|session| (session, attention(store, &session.id)));
            ranked_sessions(sessions, state.filter.trim().is_empty(), &tabs, current.as_deref())
                .into_iter()
                .map(|(session, mark)| {
                    let label = session_label(session, store.project(&session.project_id));
                    let mut option = SelectOption::new(title(session), Target::Session(session.id.clone()))
                        .search_text(format!("{} {}", session.id.0, session.location.directory.0))
                        .category("Sessions")
                        .footer(format!(
                            "{}{}",
                            if label.is_empty() {
                                String::new()
                            } else {
                                format!("{} · ", select::truncate(&label, 30))
                            },
                            time_ago(now, session.time.updated)
                        ));
                    let accent = theme.accent().step(200);
                    let tab: Option<Gutter> = tabs
                        .contains(&session.id.0)
                        .then(|| Rc::new(move |app: &App, _: Color| Text::new(app, "▪").fg(accent).as_any()) as Gutter);
                    option.gutter = status_gutter(&theme, mark, mark.is_none() && running(store, &session.id), tab);
                    option
                })
                .collect()
        });

        let active = crate::features::location::active(&tui);
        let current = active.directory.as_str();
        tui.data.read(|store| {
            let current_project = store
                .location(Some(&active))
                .and_then(|data| data.info.as_ref())
                .map(|info| info.project.canonical.as_str());
            let mut canonicals = HashSet::new();
            for project in store.projects() {
                let directory = project.canonical.as_str();
                if directory == "/" || !canonicals.insert(directory) {
                    continue;
                }
                let name = project_name(Some(project));
                let footer = abbreviate_home(directory, &home);
                let search = format!("{footer} {}", name.as_deref().unwrap_or_default());
                let title = name.unwrap_or_else(|| basename(directory).into());
                let git = project.vcs.as_ref().is_some_and(|vcs| vcs.as_str() == "git");
                let width = content - title.width() as i64 - if git { 2 } else { 0 };
                let mut option = SelectOption::new(
                    title,
                    Target::Project { directory: directory.to_owned(), project_id: git.then(|| project.id.clone()) },
                )
                .footer(format!("{}{}", truncate_file_path(&footer, width), if git { " →" } else { "" }))
                .search_text(search)
                .category("Projects");
                if directory == current || Some(directory) == current_project {
                    option.gutter = Some(selected_mark(theme.text.formfield.selected));
                }
                options.push(option);
            }
        });
        options
    }

    fn worktree_options(&self, id: &ProjectID) -> Vec<SelectOption<Target>> {
        let Some(tui) = self.tui() else { return Vec::new() };
        let theme = dialog_theme(&tui);
        let state = self.state.borrow();
        let Some(project) = tui.data.read(|store| store.project(id).cloned()) else { return Vec::new() };
        let canonical = project.canonical.as_str();
        let current = crate::features::location::active(&tui).directory;
        let current = current.as_str();
        let home = home();
        let mut directories: Vec<&str> = vec![canonical];
        directories.extend(state.worktrees.iter().flatten().map(String::as_str));
        let title = |directory: &str| {
            if directory == canonical {
                project_name(Some(&project)).unwrap_or_else(|| basename(directory).into())
            } else {
                basename(directory).to_owned()
            }
        };
        let dialog = u32::from(tui.app.size().0).saturating_sub(2).min(DialogSize::Large.width());
        let widest = directories.iter().map(|directory| title(directory).width()).max().unwrap_or(0);
        let width = (select::content_width(dialog) as i64 - widest as i64).max(0);
        let mut seen = HashSet::new();
        directories.retain(|directory| seen.insert(*directory));
        // Stable: the project root first, then the current directory.
        directories.sort_by_key(|directory| {
            if *directory == canonical {
                0
            } else if *directory == current {
                1
            } else {
                2
            }
        });
        directories
            .into_iter()
            .map(|directory| {
                let footer = truncate_file_path(&abbreviate_home(directory, &home), width);
                let pad = (width as usize).saturating_sub(footer.width());
                let mut option = SelectOption::new(
                    title(directory),
                    Target::Project { directory: directory.to_owned(), project_id: None },
                )
                .footer(format!("{footer}{}", " ".repeat(pad)));
                if directory == current {
                    option.gutter = Some(selected_mark(theme.text.formfield.selected));
                }
                option
            })
            .collect()
    }

    fn snapshot(&self) -> Selection {
        let select = self.select.borrow().clone();
        Selection {
            view: self.state.borrow().view.clone(),
            filter: select.as_ref().map(Select::filter).unwrap_or_default(),
            selected: select.and_then(|select| select.selected()).map(|option| option.value),
        }
    }

    fn show_worktrees(self: &Rc<Self>) {
        let selected = self.select.borrow().as_ref().and_then(Select::selected).map(|option| option.value);
        let Some(Target::Project { directory, project_id: Some(id) }) = selected else { return };
        let back = self.snapshot();
        self.state.borrow_mut().back = Some(back);
        let open = self.clone();
        self.defer(move || {
            open.build(Selection {
                view: OpenView::Worktrees(id),
                filter: String::new(),
                selected: Some(Target::Project { directory, project_id: None }),
            })
        });
    }

    fn back(self: &Rc<Self>) {
        let Some(selection) = self.state.borrow_mut().back.clone() else { return };
        let open = self.clone();
        self.defer(move || open.build(selection));
    }

    fn new_worktree(self: &Rc<Self>) {
        let Some(id) = self.worktree_project() else { return };
        let previous = self.snapshot();
        let title = format!("{} / New worktree", self.project_title(&id));
        let open = self.clone();
        self.defer(move || {
            let Some(tui) = open.tui() else { return };
            let weak = Rc::downgrade(&open);
            let cancel = {
                let previous = previous.clone();
                bind!(weak, |open| {
                    let previous = previous.clone();
                    let reopen = open.clone();
                    open.defer(move || reopen.build(previous));
                })
            };
            let built = open.clone();
            tui.dialogs.replace(
                move |cx| {
                    let (weak, id) = (weak.clone(), id.clone());
                    let (view, handle) = prompt(
                        cx,
                        PromptProps {
                            title: title.clone(),
                            size: DialogSize::Large,
                            placeholder: Some("Worktree name (optional)".into()),
                            description: Some(Rc::new(move |cx| {
                                Text::new(&cx.app, "Leave blank for a random name.").fg(cx.theme.text.muted).as_any()
                            })),
                            busy_text: Some("Creating worktree…".into()),
                            on_cancel: Some(Rc::new(cancel.clone())),

                            on_confirm: Some(Rc::new(bind!(weak, |open, value: &str| open
                                .create_worktree(id.clone(), value.trim().to_owned())))),
                            ..PromptProps::default()
                        },
                    );
                    *built.prompt.borrow_mut() = Some(handle);
                    let owner = built.clone();
                    cx.on_close(opentui::keymap::Disposer::new(move || {
                        owner.prompt.borrow_mut().take();
                    }));
                    view
                },
                None,
                DialogOptions::new(DialogSize::Large).key(KEY),
            );
        });
    }

    fn create_worktree(self: &Rc<Self>, id: ProjectID, name: String) {
        let Some(tui) = self.tui() else { return };
        let Some(prompt) = self.prompt.borrow().clone() else { return };
        prompt.set_busy(true);
        let client = tui.data.client().clone();
        let input = WorktreeCreateInput {
            project_id: id,
            name: (!name.is_empty()).then_some(name),
            ..WorktreeCreateInput::default()
        };
        tui.app.spawn(
            async move { client.worktree_create(&input).await },
            bind!(self, |open, _, result| {
                let Some(tui) = open.tui() else { return };
                // Ignore a completion for a prompt that no longer exists.
                let Some(current) = open.prompt.borrow().clone() else { return };
                match result {
                    Ok(created) => {
                        tui.dialogs.clear();
                        crate::features::location::navigate_home(
                            &tui,
                            Some(opencode_store::Location::new(created.directory.0)),
                        );
                    }
                    Err(error) => {
                        current.set_busy(false);
                        tui.toasts.show(
                            ToastOptions::new(Variant::Error, error.to_string()).title("Creating worktree failed"),
                        );
                    }
                }
            }),
        );
    }

    fn choose(self: &Rc<Self>, target: Target) {
        let Some(tui) = self.tui() else { return };
        let generation = self.view_generation.get();
        tui.app.defer(bind!(self, |open, _| {
            if open.view_generation.get() != generation || open.select.borrow().is_none() {
                return;
            }
            let Some(tui) = open.tui() else { return };
            tui.dialogs.clear();
            match target {
                Target::Session(id) => tui.show_session(id),
                Target::Project { directory, .. } => {
                    crate::features::location::navigate_home(&tui, Some(opencode_store::Location::new(directory)))
                }
            }
        }));
    }

    /// Runs `run` after the current key or select handler returns.
    fn defer(&self, run: impl FnOnce() + 'static) {
        if let Some(tui) = self.tui() {
            tui.app.defer(move |_| run());
        }
    }
}

fn selected_mark(color: Color) -> Gutter {
    Rc::new(move |app: &App, _: Color| Text::new(app, "●").fg(color).as_any())
}

fn home() -> String {
    opencode_local::paths::home()
}

fn time_ago(now: f64, timestamp: f64) -> String {
    let minutes = ((now - timestamp) / 60_000.0).floor() as i64;
    if minutes < 1 {
        return "now".into();
    }
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{days}d");
    }
    let months = days / 30;
    if months < 12 {
        return format!("{months}mo");
    }
    format!("{}y", days / 365)
}

/// `truncateFilePath`: keeps the root (`/`, `C:\`, `\\server\share\`) and the basename, then as many parents as
/// fit, with `…` for the rest. Windows paths are told by their shape, on any platform.
pub(crate) fn truncate_file_path(value: &str, max: i64) -> String {
    if max <= 0 {
        return String::new();
    }
    let max = max as usize;
    // These path slices use one column per ASCII byte. Preserve width's CRLF and Unicode handling.
    let ascii = value.is_ascii() && !value.contains('\r');
    let width = |text: &str| if ascii { text.len() } else { text.width() };
    if width(value) <= max {
        return value.to_owned();
    }
    let is_sep = |c: char| c == '/' || c == '\\';
    let bytes = value.as_bytes();
    let drive =
        (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && is_sep(char::from(bytes[2])))
            .then(|| char::from(bytes[2]));
    let unc = unc_root(value);
    let windows = drive.is_some() || unc.is_some() || (!value.contains('/') && value.contains('\\'));
    let separator = match (drive, unc) {
        (Some(separator), _) => separator,
        (None, Some(("//", ..))) => '/',
        _ if windows => '\\',
        _ => '/',
    };
    let (root, source) = match (drive, unc) {
        (Some(_), _) => (Cow::Borrowed(&value[..3]), &value[3..]),
        (None, Some((lead, server, share, end))) => {
            (Cow::Owned(format!("{lead}{server}{separator}{share}{separator}")), &value[end..])
        }
        _ if value.starts_with('/') => (Cow::Borrowed("/"), &value[1..]),
        _ => (Cow::Borrowed(""), value),
    };
    let root_width = width(&root);
    let mut segments = source
        .rsplit(|c: char| if windows { is_sep(c) } else { c == separator })
        .filter(|segment| !segment.is_empty())
        .peekable();
    let base = segments.next().unwrap_or(value);
    if segments.peek().is_none() {
        if root_width >= max {
            return take_start(&root, max).to_owned();
        }
        let compact = truncate_basename(base, max - root_width, width);
        return format!("{root}{compact}");
    }
    // The root is empty or ends in an ASCII separator. The two following cells are '…' and the separator.
    let prefix_width = root_width + 2;
    let Some(available) = max.checked_sub(prefix_width).filter(|width| *width > 0) else {
        return take_start(&format!("{root}…{separator}"), max).to_owned();
    };
    let base_width = width(base);
    if base_width > available {
        let compact = shorten_basename(base, available, width);
        return format!("{root}…{separator}{compact}");
    }
    // Walk only the parents that might fit, from the basename outwards.
    // Keep slices in that order rather than copying and shifting at the front.
    let mut selected = Vec::new();
    let mut partial = None;
    let mut columns = prefix_width + base_width;
    let affix_bytes = '…'.len_utf8() + separator.len_utf8();
    let mut result_bytes = root.len() + affix_bytes + base.len();
    for segment in segments {
        let next = width(segment) + 1;
        if columns + next > max {
            let available = max as i64 - columns as i64 - 1;
            if available > 1 {
                let part = take_start(segment, available as usize - 1);
                result_bytes += part.len() + affix_bytes;
                partial = Some(part);
            }
            break;
        }
        selected.push(segment);
        columns += next;
        result_bytes += segment.len() + separator.len_utf8();
    }
    let mut result = String::with_capacity(result_bytes);
    result.push_str(&root);
    result.push('…');
    result.push(separator);
    if let Some(partial) = partial {
        result.push_str(partial);
        result.push('…');
        result.push(separator);
    }
    for segment in selected.into_iter().rev() {
        result.push_str(segment);
        result.push(separator);
    }
    result.push_str(base);
    result
}

fn unc_root(value: &str) -> Option<(&str, &str, &str, usize)> {
    let lead = ["\\\\", "//"].into_iter().find(|lead| value.starts_with(lead))?;
    let is_sep = |c: char| c == '/' || c == '\\';
    let rest = &value[2..];
    let server = rest.find(is_sep).filter(|end| *end > 0)?;
    let after = &rest[server + 1..];
    let share = after.find(is_sep).unwrap_or(after.len());
    if share == 0 {
        return None;
    }
    let end = 2 + server + 1 + share + usize::from(share < after.len());
    Some((lead, &rest[..server], &after[..share], end))
}

fn truncate_basename(value: &str, max: usize, width: impl Fn(&str) -> usize) -> Cow<'_, str> {
    if width(value) <= max { Cow::Borrowed(value) } else { shorten_basename(value, max, width) }
}

fn shorten_basename(value: &str, max: usize, width: impl Fn(&str) -> usize) -> Cow<'_, str> {
    if max <= 1 {
        return Cow::Borrowed(take_start("…", max));
    }
    let dot = value.rfind('.').filter(|dot| *dot > 0);
    let extension = dot.map_or("", |dot| &value[dot..]);
    let extension_width = width(extension);
    if extension_width >= max {
        return Cow::Owned(format!("…{}", take_end(extension, max - 1)));
    }
    let stem = dot.map_or(value, |dot| &value[..dot]);
    Cow::Owned(format!("{}…{extension}", take_start(stem, max - extension_width - 1)))
}

fn take_start(value: &str, max: usize) -> &str {
    let mut width = 0;
    for (index, ch) in value.char_indices() {
        width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if width > max {
            return &value[..index];
        }
    }
    value
}

fn take_end(value: &str, max: usize) -> &str {
    let mut start = value.len();
    let mut budget = max;
    for (index, ch) in value.char_indices().rev() {
        let Some(remaining) = budget.checked_sub(unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0)) else {
            break;
        };
        budget = remaining;
        start = index;
    }
    &value[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_session(id: usize, updated: f64, child: bool, archived: bool) -> SessionInfo {
        let mut info = SessionInfo::default();
        info.id = format!("ses_{id:032x}").into();
        info.time.updated = updated;
        info.parent_id = child.then(|| "ses_parent".to_owned().into());
        info.time.archived = archived.then_some(5.0);
        info
    }

    // Use the same statically dispatched source iterators as the two production paths.
    fn rank_fixture<'a>(
        loaded: &'a [SessionInfo],
        recent: &'a [SessionInfo],
        matched: Option<&'a SessionInfo>,
        recent_only: bool,
        tabs: &HashSet<String>,
        current: Option<&str>,
        sorted: bool,
        mark: impl Fn(&SessionInfo) -> Option<char>,
    ) -> Vec<(&'a SessionInfo, Option<char>)> {
        if sorted {
            let mut temp: Vec<_> = loaded.iter().collect();
            temp.sort_by(|a, b| b.time.updated.total_cmp(&a.time.updated));
            rank_source(temp.into_iter(), recent, matched, recent_only, tabs, current, mark)
        } else {
            rank_source(loaded.iter(), recent, matched, recent_only, tabs, current, mark)
        }
    }

    fn rank_source<'a>(
        source: impl Iterator<Item = &'a SessionInfo>,
        recent: &'a [SessionInfo],
        matched: Option<&'a SessionInfo>,
        recent_only: bool,
        tabs: &HashSet<String>,
        current: Option<&str>,
        mark: impl Fn(&SessionInfo) -> Option<char>,
    ) -> Vec<(&'a SessionInfo, Option<char>)> {
        let mut seen = HashSet::new();
        let sessions = source
            .chain(recent.iter())
            .chain(matched)
            .filter(|&session| {
                let exact = Some(&session.id) == matched.map(|matched| &matched.id);
                (exact || (session.parent_id.is_none() && session.time.archived.is_none())) && seen.insert(&session.id)
            })
            .map(|session| (session, mark(session)));
        ranked_sessions(sessions, recent_only, tabs, current)
    }

    #[test]
    fn ranking_needs_no_initial_sort_of_loaded_sessions() {
        for n in [0, 1, 8, 9, 50, 100, 1000] {
            let loaded: Vec<_> = (0..n)
                .map(|id| {
                    fixture_session(
                        id,
                        match id % 29 {
                            0 => f64::NAN,
                            1 => -0.0,
                            _ => (id.wrapping_mul(37) % 13) as f64,
                        },
                        id % 17 == 2,
                        id % 23 == 4,
                    )
                })
                .collect();
            let recent: Vec<_> =
                (0..50).map(|i| fixture_session(i + n / 2, ((i * 13) % 5) as f64, false, false)).collect();
            let matched = fixture_session(2, f64::NAN, true, true);
            let tabs = ["ses_00000000000000000000000000000005".to_owned()].into_iter().collect();
            for recent_only in [true, false] {
                for exact in [None, Some(&matched)] {
                    for modulo in [1, 2, 7, 10000] {
                        let mark = |info: &SessionInfo| {
                            (info.id.as_str().bytes().map(usize::from).sum::<usize>() % modulo == 0).then_some('!')
                        };
                        let old = rank_fixture(
                            &loaded,
                            &recent,
                            exact,
                            recent_only,
                            &tabs,
                            tabs.iter().next().map(String::as_str),
                            true,
                            mark,
                        );
                        let new = rank_fixture(
                            &loaded,
                            &recent,
                            exact,
                            recent_only,
                            &tabs,
                            tabs.iter().next().map(String::as_str),
                            false,
                            mark,
                        );
                        assert_eq!(old.len(), new.len());
                        for ((a, am), (b, bm)) in old.into_iter().zip(new) {
                            assert!(std::ptr::eq(a, b), "source or order changed");
                            assert_eq!(am, bm);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn deep_path_keeps_nearest_parents_and_ignores_empty_segments() {
        let path = format!("/{}src//file.rs", "deep/".repeat(128));
        assert_eq!(truncate_file_path(&path, 16), "/…/src/file.rs");
    }

    // Windows paths, which no test on another system draws: `\` and drive and UNC roots.
    #[test]
    fn windows_file_paths_truncate_as_typescript_does() {
        for (path, max, expected) in [
            ("packages\\tui\\src\\ui\\dialog-select.tsx", 22, "…\\ui\\dialog-select.tsx"),
            ("dir/file\\name.ts", 14, "…/file\\name.ts"),
            ("C:\\file.ts", 9, "C:\\fi….ts"),
            ("C:\\Users\\kit\\src\\file.ts", 16, "C:\\…\\src\\file.ts"),
            ("C:/Users/kit/src/file.ts", 16, "C:/…/src/file.ts"),
            ("C:\\Users\\kit/src/file.ts", 16, "C:\\…\\src\\file.ts"),
            ("\\\\server\\share\\src\\file.ts", 25, "\\\\server\\share\\…\\file.ts"),
        ] {
            assert_eq!(truncate_file_path(path, max), expected, "{path}");
        }
    }
}
