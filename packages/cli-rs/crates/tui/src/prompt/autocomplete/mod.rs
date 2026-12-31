//! Slash-command, mention, file, and directory completion for the prompt.

pub mod cd;
pub use opencode_ui::prompt_input::parse;
pub mod parts;

use opencode_api::generated::{
    AgentInfoMode, FileFindInput, FileListInput, FileSystemEntryType, LocationQueryInput, ReferenceInfo, ReferenceSource,
};
use opencode_api::js::locale_compare;
use opencode_local::jsonl::{self, Frecency};
use opencode_local::serial::Serial;
use opencode_local::storage::Storage;
use opencode_store::location::{Catalog, Location};
use opencode_ui::dialog::FocusId;
use opencode_ui::fuzzy;
use opencode_ui::path::Flavor;
use opencode_ui::prompt_input;
use opencode_ui::select::{move_wrap, truncate, truncate_middle};
use opentui::app::{AppProxy, ProxyError, TaskHandle};
use opentui::input::{MouseButton, MouseEventKind};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{self, AtomicU64};
use std::sync::{Arc, Mutex};
use unicode_width::UnicodeWidthStr;

use self::parse::DirectorySearch;
use self::parts::Kind;
use crate::prelude::*;
use crate::prompt::editor::Inner;

const ROWS: usize = 10;
/// The keymap mode the popup pushes while it shows.
const MODE: &str = "autocomplete";
const RECENTS_KEY: &str = "directory-recents";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Reference,
    Command,
    Directory,
}

/// State every prompt shares: `frecency.jsonl` and directory recents.
///
/// Memory answers on the UI thread. The files are read and written on one worker thread, in order: the
/// loads first, then each visit and recents change.
#[derive(Clone, Default)]
pub struct Shared {
    frecency: Arc<Mutex<Option<Frecency>>>,
    recents: Arc<Mutex<Option<Value>>>,
    /// Apply a disk result only if it does not predate an in-memory edit.
    recents_writes: Arc<AtomicU64>,
    writer: Rc<OnceCell<Serial>>,
    loaded: Rc<Cell<bool>>,
}

impl Shared {
    /// Loads both files on the worker, once.
    fn load(&self, tui: &Tui) {
        if self.loaded.replace(true) {
            return;
        }
        let Some(state) = tui.state_dir() else { return };
        tui.app.on_message(bind!(tui, |tui, _, _: &RecentsChanged| {
            let prompt = tui.prompt.current.borrow().upgrade();
            if let Some(complete) = prompt.as_ref().and_then(|prompt| prompt.autocomplete.get()) {
                complete.sync();
            }
        }));
        let (frecency, recents, storage) = (self.frecency.clone(), self.recents.clone(), tui.storage());
        let (writes, proxy) = (self.recents_writes.clone(), tui.app.proxy());
        let cwd = PathBuf::from(&tui.directory);
        self.writer().run(move || {
            load_frecency(&frecency, &state, &cwd);
            let stored = storage.and_then(|storage| storage.load(RECENTS_KEY, &recents_initial()).ok());
            // A change made while this loaded is in memory already, and its queued write puts the file and the
            // change back together; the file alone would drop it until then.
            if let Ok(mut slot) = recents.lock()
                && writes.load(atomic::Ordering::SeqCst) == 0
                && *slot != stored
            {
                *slot = stored;
                drop(slot);
                recents_changed(&proxy);
            }
        });
    }

    fn writer(&self) -> &Serial {
        self.writer.get_or_init(|| Serial::new("prompt-autocomplete"))
    }

    fn score(&self, path: &str) -> f64 {
        self.frecency
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|frecency| frecency.score(path, opencode_util::time::now_ms())))
            .unwrap_or(0.0)
    }

    /// `updateFrecency(path)`, written on the worker under the file's lock. A pick can run before the
    /// load does, so whichever runs first loads the file.
    fn visit(&self, tui: &Tui, path: String) {
        let Some(state) = tui.state_dir() else { return };
        let frecency = self.frecency.clone();
        let cwd = PathBuf::from(&tui.directory);
        self.writer().run(move || {
            load_frecency(&frecency, &state, &cwd);
            match jsonl::save_frecency(&state, &cwd, &path, opencode_util::time::now_ms()) {
                Ok((path, visit)) => {
                    if let Some(frecency) = frecency.lock().ok().as_mut().and_then(|slot| slot.as_mut()) {
                        frecency.record(path, visit);
                    }
                }
                Err(error) => log::warn!("frecency.jsonl: {error}"),
            }
        });
    }

    /// The recent directories of a project, newest first (`useDirectoryRecents().list`).
    pub fn recents(&self, project: &str) -> Vec<String> {
        // Only copy the selected project's paths, then sort without holding the worker's lock.
        let mut items: Vec<(String, f64)> = {
            let Ok(recents) = self.recents.lock() else { return Vec::new() };
            let Some(rows) = recents.as_ref().and_then(|recents| recents["projects"][project].as_array()) else {
                return Vec::new();
            };
            rows.iter()
                .filter_map(|item| {
                    Some((item["directory"].as_str()?.to_owned(), item["usedAt"].as_f64().unwrap_or_default()))
                })
                .collect()
        };
        items.sort_by(|a, b| b.1.total_cmp(&a.1));
        items.into_iter().map(|(directory, _)| directory).collect()
    }

    /// `touch`: puts `directory` first, keeping ten.
    pub fn touch(&self, tui: &Tui, project: &str, directory: &str) {
        let directory = directory.to_owned();
        self.update_recents(tui, project, move |list| {
            list.retain(|item| item["directory"].as_str() != Some(&directory));
            list.insert(0, json!({ "directory": directory, "usedAt": opencode_util::time::now_ms() }));
            list.truncate(10);
        });
    }

    fn remove(&self, tui: &Tui, project: &str, directory: &str) {
        let directory = directory.to_owned();
        self.update_recents(tui, project, move |list| {
            list.retain(|item| item["directory"].as_str() != Some(&directory));
        });
    }

    /// Update project recents in memory and serialize persistence on a worker.
    fn update_recents(&self, tui: &Tui, project: &str, change: impl Fn(&mut Vec<Value>) + Send + Clone + 'static) {
        let project = project.to_owned();
        let apply = move |value: &mut Value, change: &dyn Fn(&mut Vec<Value>)| {
            if !value["projects"].is_object() {
                value["projects"] = json!({});
            }
            let mut list = value["projects"][&project].as_array().cloned().unwrap_or_default();
            change(&mut list);
            value["projects"][&project] = Value::Array(list);
        };
        // Counted before memory changes, so a load that checks meanwhile leaves memory alone.
        let revision = self.recents_writes.fetch_add(1, atomic::Ordering::SeqCst) + 1;
        if let Ok(mut slot) = self.recents.lock() {
            let value = slot.get_or_insert_with(recents_initial);
            apply(value, &change);
        }
        let Some(storage): Option<Storage> = tui.storage() else { return };
        let (recents, writes, proxy) = (self.recents.clone(), self.recents_writes.clone(), tui.app.proxy());
        self.writer().run(move || {
            let written = storage.update(RECENTS_KEY, &recents_initial(), |value| {
                apply(value, &change);
            });
            match written {
                Ok(value) => {
                    if let Ok(mut slot) = recents.lock()
                        && writes.load(atomic::Ordering::SeqCst) == revision
                        && slot.as_ref() != Some(&value)
                    {
                        *slot = Some(value);
                        drop(slot);
                        recents_changed(&proxy);
                    }
                }
                Err(error) => log::error!("Failed to persist directory recents: {error}"),
            }
        });
    }
}

/// Loads `frecency.jsonl` into `slot` unless it is loaded, without holding `slot` meanwhile: the load
/// waits on the file's lock, and the UI thread reads `slot` for scores.
fn load_frecency(slot: &Mutex<Option<Frecency>>, state: &Path, cwd: &Path) {
    if slot.lock().is_ok_and(|slot| slot.is_some()) {
        return;
    }
    let loaded = Frecency::load(state, cwd);
    if let Ok(mut slot) = slot.lock() {
        slot.get_or_insert(loaded);
    }
}

/// Posted when the worker changed the recents in memory.
#[derive(Clone, Copy)]
struct RecentsChanged;

/// Notify an open directory picker when recents change; retry a full UI queue.
fn recents_changed(proxy: &AppProxy) {
    while let Err(ProxyError::Full) = proxy.send(RecentsChanged) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn recents_initial() -> Value {
    json!({ "projects": {} })
}

#[derive(Clone, Debug)]
enum Action {
    /// `insertPart`: a mention of `text`, and the path frecency counts, if any.
    Part {
        text: String,
        kind: Kind,
        part: Value,
        visit: Option<String>,
    },
    /// A keymap command without arguments runs.
    Run(String),
    /// `insertSlash`: `/name ` replaces the prompt up to the cursor.
    Slash(String),
    Directory(String),
}

/// A recent directory that Ctrl+D removes after a confirmation.
#[derive(Clone, Debug)]
struct Destructive {
    id: String,
    project: String,
}

#[derive(Clone, Debug)]
struct Item {
    display: String,
    /// A slash command's other names: they match a search, and the row shows the one it names.
    aliases: Vec<String>,
    value: Option<String>,
    description: Option<String>,
    is_directory: bool,
    path: Option<String>,
    absolute: Option<String>,
    label: Option<&'static str>,
    queueable: bool,
    destructive: Option<Destructive>,
    action: Action,
}

impl Item {
    fn new(display: impl Into<String>, action: Action) -> Self {
        Self {
            display: display.into(),
            aliases: Vec::new(),
            value: None,
            description: None,
            is_directory: false,
            path: None,
            absolute: None,
            label: None,
            queueable: false,
            destructive: None,
            action,
        }
    }
}

/// The last file or directory search that finished, for the mode it ran in.
#[derive(Clone, Debug, Default)]
struct Results {
    items: Vec<Item>,
    failed: bool,
    mode: Option<Mode>,
    query: String,
    resolved: bool,
}

pub struct Autocomplete(Rc<State>);

type Requested = Option<(Mode, String, String)>;

pub struct Open {
    mode: Mode,
    index: u32,
    selected: usize,
    offset: usize,
    placed: f64,
    /// Transfer the popup's mode entry on remount so a dialog above it still receives keys first.
    entry: Option<Disposer>,
    /// Cached file or directory results and the search that produced them.
    results: Option<(Results, Requested)>,
}

struct State {
    tui: Weak<Tui>,
    prompt: Weak<Inner>,
    visible: Cell<Option<Mode>>,
    index: Cell<u32>,
    selected: Cell<usize>,
    /// The first row shown.
    offset: Cell<usize>,
    search: RefCell<String>,
    dismissed: RefCell<Option<String>>,
    confirming: RefCell<Option<String>>,
    results: RefCell<Results>,
    /// Last search requested for this open popup.
    requested: RefCell<Requested>,
    /// Only this popup's file or directory read, not its shared catalog refreshes.
    search_task: RefCell<Option<TaskHandle>>,
    /// Set while a pick edits the prompt; its input is handled once the pick is done.
    editing: Cell<bool>,
    options: RefCell<Vec<Item>>,
    anchor: View,
    placed: Cell<Option<f64>>,
    popup: View,
    list: View,
    mode: RefCell<Option<Disposer>>,
    layer: OnceCell<Disposer>,
    this: Weak<State>,
    /// While the popup shows, the timer that follows the prompt's place ([`State::follow`]), and the place it last
    /// drew at.
    follow: Cell<Option<TimerId>>,
    drawn: Cell<(f64, f64, f32)>,
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel_search();
        self.popup.detach();
        let mode = self.mode.take();
        let layer = self.layer.take();
        if let Some(tui) = self.tui.upgrade() {
            if let Some(timer) = self.follow.take() {
                tui.app.cancel_timer(timer);
            }
            tui.app.defer(move |_| drop((mode, layer)));
        }
    }
}

pub fn mount(tui: &Tui, prompt: &Rc<Inner>, anchor: &View) -> Autocomplete {
    tui.prompt.complete.load(tui);
    let app = &tui.app;
    let list = View::new(app).column();
    let popup = View::new(app)
        .absolute()
        .position(Edge::Left, 0)
        .width(Length::percent(100.0))
        .z_index(100)
        .visible(false)
        .child(&list);
    anchor.child(&popup);
    let state = Rc::new_cyclic(|this| State {
        tui: tui.weak(),
        prompt: Rc::downgrade(prompt),
        visible: Cell::new(None),
        index: Cell::new(0),
        selected: Cell::new(0),
        offset: Cell::new(0),
        search: RefCell::default(),
        dismissed: RefCell::default(),
        confirming: RefCell::default(),
        results: RefCell::default(),
        requested: RefCell::default(),
        search_task: RefCell::default(),
        editing: Cell::new(false),
        options: RefCell::default(),
        anchor: anchor.clone(),
        placed: Cell::new(None),
        popup,
        list,
        mode: RefCell::default(),
        layer: OnceCell::new(),
        this: this.clone(),
        follow: Cell::new(None),
        drawn: Cell::new((0.0, 0.0, 0.0)),
    });
    install(tui, &state, prompt.textarea.id());
    Autocomplete(state)
}

impl Autocomplete {
    pub fn visible(&self) -> Option<Mode> {
        self.0.visible.get()
    }

    pub fn commands_changed(&self) {
        if self.0.visible.get() == Some(Mode::Command) {
            self.0.refresh();
        }
    }

    pub fn on_input(&self, value: &str) {
        self.0.on_input(value);
    }

    pub fn mention_start(&self, cursor: u32) -> u32 {
        let state = &self.0;
        let start = match state.visible.get() {
            Some(Mode::Reference) => state.index.get(),
            _ => cursor,
        };
        state.hide(false);
        start
    }

    pub fn restyle(&self, tui: &Tui) {
        self.0.render(tui);
    }

    /// Takes where the open popup is: what it lists from which trigger, its selection and first row, its results, and
    /// its entry on the mode stack. The popup goes with its prompt.
    pub fn take_open(&self) -> Option<Open> {
        let state = &self.0;
        let mode = state.visible.get()?;
        let (index, selected, offset) = (state.index.get(), state.selected.get(), state.offset.get());
        let results =
            (!state.cancel_search()).then(|| (state.results.borrow().clone(), state.requested.borrow().clone()));
        let (placed, entry) = (state.anchor_row(), state.mode.take());
        Some(Open { mode, index, selected, offset, placed, entry, results })
    }

    /// Restore the open popup at its previous position against the current prompt text.
    pub fn reopen(&self, open: Open) {
        let state = &self.0;
        state.placed.set(Some(open.placed));
        *state.mode.borrow_mut() = open.entry;
        if let Some((results, requested)) = open.results {
            state.results.replace(results);
            state.requested.replace(requested);
        }
        state.show(open.mode, open.index);
        let count = state.options.borrow().len();
        state.offset.set(open.offset);
        state.move_to(open.selected.min(count.saturating_sub(1)));
    }

    pub fn sync(&self) {
        if self.0.visible.get().is_some() {
            self.0.refresh();
        }
    }

    /// `prompt.queue` while the popup shows: a server command is completed first, so it can be
    /// queued (`completeQueueableCommand`).
    pub fn complete_queueable(&self) -> bool {
        let state = &self.0;
        let queueable = state.visible.get() == Some(Mode::Command)
            && state.options.borrow().get(state.selected.get()).is_some_and(|item| item.queueable);
        if queueable {
            state.select();
        }
        queueable
    }
}

impl State {
    fn on_input(&self, value: &str) {
        if self.editing.get() {
            return;
        }
        if self.dismissed.borrow().as_deref() == Some(value) {
            return;
        }
        self.dismissed.replace(None);
        let (Some(tui), Some(prompt)) = (self.tui.upgrade(), self.prompt.upgrade()) else { return };
        let textarea = &prompt.textarea;
        let offset = textarea.cursor_offset();
        let before = &value[..prompt_input::index_at(textarea, offset)];
        if self.visible.get() == Some(Mode::Command) && value.starts_with("//") {
            self.hide(false);
            return;
        }
        if let Some(index) = directory_argument(&tui, before) {
            self.show(Mode::Directory, prompt_input::offset_at(textarea, index));
            return;
        }
        if self.visible.get().is_some() {
            let index = self.index.get();
            let typed = prompt.textarea.buffer().range(index, offset).unwrap_or_default();
            if offset <= index || typed.contains(char::is_whitespace) {
                self.hide(false);
                return;
            }
            self.refresh();
            return;
        }
        if offset == 0 {
            return;
        }
        // A command only opens at byte zero. Don't scan all path separators in prose.
        if before.starts_with('/') && parse::slash_trigger(before) == Some(0) {
            self.show(Mode::Command, 0);
            return;
        }
        if let Some(index) = parse::mention_trigger(before) {
            self.show(Mode::Reference, prompt_input::offset_at(textarea, index));
        }
    }

    fn show(&self, mode: Mode, index: u32) {
        let Some(tui) = self.tui.upgrade() else { return };
        self.visible.set(Some(mode));
        self.index.set(index);
        if self.mode.borrow().is_none() {
            *self.mode.borrow_mut() = Some(tui.keymap.push_mode(MODE, Condition::Always));
        }
        self.follow(&tui);
        if mode == Mode::Reference
            && let Some(prompt) = self.prompt.upgrade()
        {
            let location = prompt.location(&tui);
            for catalog in [Catalog::Agent, Catalog::Skill, Catalog::Reference] {
                let task = tui.data.catalog_sync(catalog, Some(&location));
                tui.app.spawn(
                    task,
                    bind!(self.prompt, |prompt, _, _| if let Some(complete) = prompt.autocomplete.get() {
                        complete.sync();
                    }),
                );
            }
        }
        self.refresh();
    }

    fn hide(&self, remove_token: bool) {
        if remove_token
            && self.visible.get() == Some(Mode::Command)
            && let Some(prompt) = self.prompt.upgrade()
        {
            let cursor = prompt.textarea.cursor_offset();
            parts::replace(&prompt.textarea, self.index.get(), cursor, "");
        }
        self.confirming.replace(None);
        self.cancel_search();
        self.requested.replace(None);
        self.visible.set(None);
        self.mode.take();
        if let Some(tui) = self.tui.upgrade() {
            if let Some(timer) = self.follow.take() {
                tui.app.cancel_timer(timer);
            }
            tui.keymap.sync_mode();
        }
        for child in self.list.children() {
            child.detach();
        }
        self.options.borrow_mut().clear();
        self.popup.visible(false);
        self.request_redraw();
    }

    /// Track the prompt's anchor while the popup is open, including the first layout after remount.
    fn follow(&self, tui: &Tui) {
        if self.follow.get().is_some() {
            return;
        }
        let this = self.this.clone();
        let timer = tui.app.set_interval(Duration::from_millis(50), move |_| {
            let Some(state) = this.upgrade() else { return };
            let rect = state.anchor.rect();
            if state.visible.get().is_some() && (rect.screen_x, rect.screen_y, rect.width) != state.drawn.get() {
                let Some(tui) = state.tui.upgrade() else { return };
                state.render(&tui);
            }
        });
        self.follow.set(Some(timer));
    }

    fn request_redraw(&self) {
        if let Some(tui) = self.tui.upgrade() {
            tui.app.request_redraw();
        }
    }

    fn refresh(&self) {
        let (Some(tui), Some(prompt), Some(mode)) = (self.tui.upgrade(), self.prompt.upgrade(), self.visible.get())
        else {
            return;
        };
        let start = match mode {
            Mode::Directory => self.index.get(),
            _ => self.index.get() + 1,
        };
        let cursor = prompt.textarea.cursor_offset();
        let search = if cursor >= start {
            prompt.textarea.buffer().range(start, cursor).unwrap_or_default()
        } else {
            String::new()
        };
        if *self.search.borrow() != search {
            self.search.replace(search.clone());
            self.selected.set(0);
            self.offset.set(0);
            self.confirming.replace(None);
        }
        let location = prompt.location(&tui);
        // Only mention completion consumes the reference catalog. Keep its
        // immutable snapshot for both alias matching and option projection.
        let references = if mode == Mode::Reference {
            tui.data.read(|state| state.location(Some(&location)).and_then(|data| data.reference.clone()))
        } else {
            None
        };
        let references = references.as_deref().unwrap_or_default();
        let alias = if mode == Mode::Reference { reference_alias(&search, references) } else { None };
        if mode != Mode::Command && alias.is_none() {
            self.fetch(&tui, mode, &search, &location);
        } else {
            self.cancel_search();
        }
        let options = self.compute(&tui, &prompt, &location, mode, &search, references, alias);
        self.selected.set(self.selected.get().min(options.len().saturating_sub(1)));
        *self.options.borrow_mut() = options;
        self.render(&tui);
    }

    fn cancel_search(&self) -> bool {
        let Some(task) = self.search_task.take() else { return false };
        self.requested.take();
        // This also unregisters a completion that is already queued on the UI thread.
        task.abort();
        true
    }

    /// Start a search unless this popup already requested the same input.
    fn fetch(&self, tui: &Tui, mode: Mode, search: &str, location: &Location) {
        let key = (mode, search.to_owned(), location.directory.clone());
        if self.requested.borrow().as_ref() == Some(&key) {
            return;
        }
        self.cancel_search();
        self.requested.replace(Some(key));
        let client = tui.data.client().clone();
        let base = parse::file_line_range(search).0.to_owned();
        let range = parse::file_line_range(search).1;
        let query = search.to_owned();
        let directory = location.directory.clone();
        let home = home();
        let width = self.content_width(tui);
        let finish = bind!(self.this, |state, results: Option<Results>| {
            state.search_task.take();
            let next = match results {
                Some(results) => results,
                None => {
                    let previous = state.results.borrow().clone();
                    if previous.mode == Some(mode) {
                        Results { failed: true, ..previous }
                    } else {
                        Results { failed: true, mode: Some(mode), query: query.clone(), ..Results::default() }
                    }
                }
            };
            state.results.replace(next);
            state.refresh();
        });
        let request_location = Some(LocationQueryInput { directory: Some(directory.clone()) });
        let query_for_results = search.to_owned();
        let task = if mode == Mode::Directory {
            let search = parse::directory_search(Flavor::NATIVE, &base, &directory, &home);
            let input = FileListInput { location: request_location, path: Some(search.directory.clone()) };
            tui.app.spawn(async move { client.file_list(&input).await }, move |_, result| {
                finish(result.ok().map(|output| Results {
                    items: directory_items(&base, &search, output, width),
                    failed: false,
                    mode: Some(Mode::Directory),
                    query: query_for_results,
                    resolved: true,
                }))
            })
        } else {
            let input =
                FileFindInput { location: request_location, query: base, limit: Some(20), ..FileFindInput::default() };
            tui.app.spawn(async move { client.file_find(&input).await }, move |_, result| {
                finish(result.ok().map(|output| {
                    let root = output.location.directory.0.clone();
                    Results {
                        items: output
                            .data
                            .iter()
                            .map(|entry| file_item(&root, &entry.path.0, &entry.r#type, range, width))
                            .collect(),
                        failed: false,
                        mode: Some(Mode::Reference),
                        query: query_for_results,
                        resolved: true,
                    }
                }))
            })
        };
        self.search_task.replace(Some(task));
    }

    fn compute(
        &self,
        tui: &Tui,
        prompt: &Inner,
        location: &Location,
        mode: Mode,
        search: &str,
        references: &[ReferenceInfo],
        alias: Option<&str>,
    ) -> Vec<Item> {
        if mode == Mode::Directory {
            let results = self.results.borrow();
            let matching = results.mode == Some(mode);
            let supplemental: Vec<Item> = if matching && results.resolved && results.query.is_empty() {
                recent_items(tui, prompt, self.content_width(tui))
            } else {
                Vec::new()
            };
            let seen: Vec<Option<String>> = supplemental.iter().map(|item| item.absolute.clone()).collect();
            let files = if matching { results.items.as_slice() } else { &[] };
            return supplemental
                .into_iter()
                .chain(files.iter().filter(|item| !seen.contains(&item.absolute)).cloned())
                .collect();
        }
        if let Some(alias) = alias {
            return reference_items(references.iter().filter(|reference| reference.name == alias));
        }
        // Search results remain borrowed until the output actually needs a row (after filtering and the row cap).
        let results = self.results.borrow();
        let files = if mode == Mode::Reference && results.mode == Some(mode) { results.items.as_slice() } else { &[] };
        let others: Vec<Item> = match mode {
            Mode::Reference => {
                skill_items(tui, location).into_iter().chain(reference_items(references.iter()))
                    .chain(agent_items(tui, location)).collect()
            }
            _ if self.index.get() == 0 => command_items(tui, location),
            _ => Vec::new(),
        };
        if search.is_empty() {
            return others.into_iter().chain(files.iter().cloned()).collect();
        }
        let complete = &tui.prompt.complete;
        let targets: Vec<Target> = others
            .iter()
            .map(|item| {
                let shown = item.value.as_deref().unwrap_or(&item.display);
                (shown, item.description.as_deref(), item.aliases.as_slice())
            })
            .collect();
        let mut ranked = rank(mode, search, &targets, |index| {
            others[index].path.as_deref().map_or(0.0, |path| complete.score(path))
        });
        if mode == Mode::Command {
            exact_command_first(search, &targets, &mut ranked);
        }
        ranked
            .into_iter()
            .map(|index| {
                let mut item = others[index].clone();
                if let Some(alias) = matched_alias(&item.display, &item.aliases, search) {
                    item.display = pad_end(format!("/{alias}"), item.display.encode_utf16().count());
                }
                item
            })
            .chain(files.iter().cloned())
            .take(ROWS)
            .collect()
    }

    fn content_width(&self, tui: &Tui) -> usize {
        let width = match self.anchor.rect().width as u32 {
            0 => u32::from(tui.app.size().0),
            width => width,
        };
        (width as usize).saturating_sub(4)
    }

    fn height(&self) -> usize {
        let count = self.options.borrow().len().max(1);
        let anchor = self.anchor_row().max(0.0) as usize;
        ROWS.min(count).min(anchor.max(1))
    }

    /// Use the previous anchor until the remounted prompt has a layout.
    fn anchor_row(&self) -> f64 {
        let rect = self.anchor.rect();
        match self.placed.get() {
            Some(placed) if rect.width <= 0.0 => placed,
            _ => rect.screen_y,
        }
    }

    fn move_by(&self, delta: i64) {
        let count = self.options.borrow().len();
        if self.visible.get().is_none() || count == 0 {
            return;
        }
        self.move_to(move_wrap(self.selected.get(), count, delta));
    }

    fn move_to(&self, next: usize) {
        if next != self.selected.get() {
            self.confirming.replace(None);
        }
        self.selected.set(next);
        let count = self.options.borrow().len();
        let limit = self.height().min(count);
        let max = count.saturating_sub(limit);
        let offset = self.offset.get();
        let offset = if next < offset {
            next.min(max)
        } else if next >= offset + limit {
            (next + 1 - limit).min(max)
        } else {
            offset.min(max)
        };
        self.offset.set(offset);
        if let Some(tui) = self.tui.upgrade() {
            self.render(&tui);
        }
    }

    fn scroll(&self, delta: i64) {
        let count = self.options.borrow().len();
        let limit = self.height().min(count);
        let max = count.saturating_sub(limit) as i64;
        let offset = (self.offset.get() as i64 + delta).clamp(0, max) as usize;
        self.offset.set(offset);
        let last = (count.saturating_sub(1)).min(offset + limit.max(1) - 1);
        let selected = self.selected.get().clamp(offset.min(count.saturating_sub(1)), last);
        if selected != self.selected.get() {
            self.confirming.replace(None);
            self.selected.set(selected);
        }
        if let Some(tui) = self.tui.upgrade() {
            self.render(&tui);
        }
    }

    fn select(&self) {
        let Some(item) = self.options.borrow().get(self.selected.get()).cloned() else { return };
        let Some(prompt) = self.prompt.upgrade() else { return };
        let mode = self.visible.get();
        self.editing.set(true);
        if mode != Some(Mode::Directory) {
            self.hide(true);
            self.run(&prompt, &item.action);
        } else {
            self.run(&prompt, &item.action);
            self.dismissed.replace(Some(prompt.textarea.text()));
            self.hide(true);
        }
        self.editing.set(false);
        // Recheck completion after applying the edit: the new text can open another list.
        self.on_input(&prompt.textarea.text());
    }

    fn run(&self, prompt: &Inner, action: &Action) {
        let Some(tui) = self.tui.upgrade() else { return };
        let textarea = &prompt.textarea;
        match action {
            Action::Part { text, kind, part, visit } => {
                parts::insert(prompt, self.index.get(), text, *kind, part.clone());
                if let Some(path) = visit {
                    tui.prompt.complete.visit(&tui, path.clone());
                }
            }
            Action::Run(id) => {
                let id = id.clone();
                tui.prompt.after_interrupts(&tui, prompt.session.as_ref(), move |tui| {
                    tui.keymap.dispatch(&id, None);
                });
            }
            Action::Slash(name) => {
                let text = format!("/{name} ");
                parts::replace(textarea, 0, textarea.cursor_offset(), &text);
                textarea.set_cursor_offset(prompt_input::offset_at(textarea, text.len()));
            }
            Action::Directory(value) => {
                parts::replace(textarea, self.index.get(), textarea.cursor_offset(), value);
            }
        }
    }

    fn complete(&self) {
        let Some(item) = self.options.borrow().get(self.selected.get()).cloned() else { return };
        if !item.is_directory {
            self.select();
            return;
        }
        let Some(prompt) = self.prompt.upgrade() else { return };
        let textarea = &prompt.textarea;
        let shown = item.value.as_deref().unwrap_or(&item.display).trim_end();
        let path = shown.strip_prefix('@').unwrap_or(shown);
        let cursor = textarea.cursor_offset();
        let text = if self.visible.get() == Some(Mode::Directory) {
            if path.ends_with('/') { path.to_owned() } else { format!("{path}/") }
        } else {
            format!("@{path}/")
        };
        parts::replace(textarea, self.index.get(), cursor, &text);
        self.selected.set(0);
        self.offset.set(0);
        if let Some(tui) = self.tui.upgrade() {
            self.render(&tui);
        }
    }

    /// `prompt.autocomplete.destructive` (Ctrl+D): the first press asks, the second removes.
    fn destructive(&self) {
        let Some(action) = self.options.borrow().get(self.selected.get()).and_then(|item| item.destructive.clone())
        else {
            return;
        };
        let Some(tui) = self.tui.upgrade() else { return };
        if self.confirming.borrow().as_deref() != Some(action.id.as_str()) {
            self.confirming.replace(Some(action.id));
            self.render(&tui);
            return;
        }
        tui.prompt.complete.remove(&tui, &action.project, &action.id);
        let count = self.options.borrow().len();
        self.selected.set(self.selected.get().min(count.saturating_sub(2)));
        self.confirming.replace(None);
        self.refresh();
    }

    fn render(&self, tui: &Tui) {
        let Some(mode) = self.visible.get() else {
            self.popup.visible(false);
            return;
        };
        let rect = self.anchor.rect();
        self.drawn.set((rect.screen_x, rect.screen_y, rect.width));
        let app = &tui.app;
        let theme = tui.page();
        let height = self.height();
        let width = self.content_width(tui) + 4;
        self.popup
            .visible(true)
            .position(Edge::Top, Length::Cells(-(height as f32)))
            .border_sides(Sides::RIGHT)
            .border_chars(Some(split_border()))
            .border_color(theme.border.base);
        self.list.height(height as u32).bg(Color::TRANSPARENT);
        for child in self.list.children() {
            child.detach();
        }
        let row_bg = theme.background.raised.high;
        let options = self.options.borrow();
        if options.is_empty() {
            let results = self.results.borrow();
            let failed = results.mode == Some(mode) && results.failed;
            let loading = self.search_task.borrow().is_some();
            let message = match mode {
                Mode::Command => "Команда не найдена. Для обычного текста начните с //",
                Mode::Directory if loading => "Searching…",
                Mode::Directory if failed => "Could not search directories. Keep typing to try again.",
                Mode::Directory => "No matching directories",
                _ if loading => "Searching…",
                _ if failed => "Could not search files. Keep typing to try again.",
                _ => "No matching files, agents, or references",
            };
            let error = mode == Mode::Reference && !loading && failed;
            let label = Text::new(app, truncate(message, width.saturating_sub(4).max(1)))
                .fg(if error { theme.text.feedback.error.base } else { theme.text.muted })
                .wrap(WrapMode::None);
            let row = View::new(app)
                .row()
                .grow(1.0)
                .bg(row_bg)
                .padding_edge(Edge::Left, 1)
                .padding_edge(Edge::Right, 1)
                .child(&label);
            self.list.child(&rail(app, &theme, None, &row));
            self.request_redraw();
            return;
        }
        let selected = self.selected.get();
        let confirming = self.confirming.borrow().clone();
        let offset = self.offset.get().min(options.len().saturating_sub(height));
        for (index, item) in options.iter().enumerate().skip(offset).take(height) {
            let active = index == selected;
            let confirm = item.destructive.as_ref().is_some_and(|action| Some(&action.id) == confirming.as_ref());
            let (bg, fg, muted) = if confirm {
                (theme.background.action.destructive.focused, theme.text.action.destructive.focused, theme.text.muted)
            } else if active {
                (
                    theme.background.action.primary.focused,
                    theme.text.action.primary.focused,
                    theme.text.action.primary.focused,
                )
            } else {
                (row_bg, theme.text.base, theme.text.muted)
            };
            let label_width = item.label.filter(|_| !confirm).map_or(0, |label| label.width() + 2);
            let content = width.saturating_sub(4 + label_width).max(1);
            let shown = if confirm { "Press ctrl+d to confirm" } else { item.display.as_str() };
            let row = View::new(app)
                .row()
                .grow(1.0)
                .bg(bg)
                .padding_edge(Edge::Left, 1)
                .padding_edge(Edge::Right, 1)
                .child(&Text::new(app, truncate_middle(shown, content)).fg(fg).shrink(0.0).wrap(WrapMode::None));
            if !confirm {
                if let Some(description) = &item.description {
                    let description = opencode_ui::locale::single_line(description);
                    row.child(
                        &Text::new(app, format!(" {description}"))
                            .fg(muted)
                            .wrap(WrapMode::None)
                            .shrink(1.0)
                            .min_width(0),
                    );
                }
                if let Some(label) = item.label {
                    row.child(&View::new(app).grow(1.0).min_width(2));
                    row.child(&Text::new(app, label).fg(muted).shrink(0.0));
                }
            }
            row.mouse_pointer(MousePointer::POINTER).on_mouse(bind!(self.prompt, |prompt, _, event| {
                let Some(complete) = prompt.autocomplete.get() else { return };
                match event.kind {
                    MouseEventKind::Down(_) | MouseEventKind::Moved => {
                        if complete.0.selected.get() != index {
                            complete.0.move_to(index);
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => complete.0.select(),
                    MouseEventKind::ScrollUp => complete.0.scroll(-1),
                    MouseEventKind::ScrollDown => complete.0.scroll(1),
                    _ => {}
                }
            }));
            let color = if confirm {
                Some(theme.text.feedback.error.base)
            } else if active {
                Some(theme.text.formfield.focused)
            } else {
                None
            };
            self.list.child(&rail(app, &theme, color, &row));
        }
        self.request_redraw();
    }
}

/// An option as [`rank`] reads it: its value or display, its description, and its aliases.
type Target<'a> = (&'a str, Option<&'a str>, &'a [String]);

/// A complete command such as /mode wins over a fuzzy prefix such as
/// /models. Look at the full catalog in case scoring dropped the exact
/// match from the visible rows. Preserve the order of all other results.
fn exact_command_first(search: &str, targets: &[Target], ranked: &mut Vec<usize>) {
    let Some(exact) = targets.iter().position(|(display, _, aliases)| {
        display.trim_end().strip_prefix('/') == Some(search) || aliases.iter().any(|alias| alias == search)
    }) else {
        return;
    };
    if ranked.first() == Some(&exact) {
        return;
    }
    ranked.retain(|index| *index != exact);
    ranked.truncate(ROWS - 1);
    ranked.insert(0, exact);
}

struct RankTarget<'a> {
    key: &'a str,
    description: Option<&'a str>,
    aliases: Cow<'a, str>,
}

fn rank_fields<'a>(mode: Mode, targets: &[Target<'a>]) -> Vec<RankTarget<'a>> {
    targets
        .iter()
        .map(|(key, description, aliases)| RankTarget {
            key: parse::file_line_range(key.trim_end()).0,
            // Descriptions count for slash commands only.
            description: description.filter(|_| mode == Mode::Command),
            aliases: match *aliases {
                [] => Cow::Borrowed(""),
                [alias] => Cow::Borrowed(alias.as_str()),
                _ => Cow::Owned(aliases.join(" ")),
            },
        })
        .collect()
}

/// The fuzzy order of the options `targets` for `search`, at most ten (`fuzzysort.go` in the `options` memo).
/// Prefix matches score double, and frecency raises a path's score.
fn rank(mode: Mode, search: &str, targets: &[Target], frecency: impl Fn(usize) -> f64) -> Vec<usize> {
    let prefix = match mode {
        Mode::Reference => "@",
        Mode::Command => "/",
        Mode::Directory => "",
    };
    let starts = format!("{prefix}{search}");
    let fields = rank_fields(mode, targets);
    fuzzy::go_scored(
        parse::file_line_range(search).0,
        &fields,
        |field| [Some(field.key), field.description, Some(field.aliases.as_ref())],
        |_, score, index| {
            let (shown, _, aliases) = targets[index];
            let named = fields[index].key.starts_with(&starts) || matched_alias(shown, aliases, search).is_some();
            let bonus = if named { 2.0 } else { 1.0 };
            score * bonus * (1.0 + frecency(index))
        },
        if mode == Mode::Reference { 0.5 } else { 0.0 },
        ROWS,
    )
}

/// The alias `search` names when it does not name the command itself, so `/quit` lists `/quit`, not `/exit`.
fn matched_alias<'a>(display: &str, aliases: &'a [String], search: &str) -> Option<&'a String> {
    if display.strip_prefix('/').is_some_and(|name| name.starts_with(search)) {
        return None;
    }
    let named = aliases.iter().find(|alias| *alias == search);
    named.or_else(|| aliases.iter().find(|alias| alias.starts_with(search)))
}

/// `padEnd`: `text` with spaces up to `width` UTF-16 units.
fn pad_end(mut text: String, width: usize) -> String {
    let pad = width.saturating_sub(text.encode_utf16().count());
    text.push_str(&" ".repeat(pad));
    text
}

fn split_border() -> [char; 11] {
    [' ', ' ', ' ', ' ', ' ', '┃', ' ', ' ', ' ', ' ', ' ']
}

fn rail(app: &App, theme: &opencode_ui::theme::Theme, color: Option<Color>, row: &View) -> View {
    View::new(app)
        .row()
        .child(&Text::new(app, "┃").width(1).shrink(0.0).fg(color.unwrap_or(theme.border.base)))
        .child(row)
}

fn install(tui: &Tui, state: &Rc<State>, target: FocusId) {
    let command = |id: &str, title: &str, action: fn(&State)| {
        TuiCommand::new(
            id,
            bind!(state, |state, _: Option<&str>, _: Option<&KeyEvent>| {
            action(&state);
            true
        }, else true),
        )
        .title(title)
        .group("Autocomplete")
    };
    let visible = Condition::when(bind!(state, |state| state.visible.get().is_some()));
    let layer = KeymapLayer::new(vec![
        command("prompt.autocomplete.prev", "Previous autocomplete item", |state| state.move_by(-1)),
        command("prompt.autocomplete.next", "Next autocomplete item", |state| state.move_by(1)),
        command("prompt.autocomplete.hide", "Hide autocomplete", |state| state.hide(false)),
        command("prompt.clear", "Dismiss autocomplete", |state| state.hide(true)),
        command("prompt.autocomplete.select", "Select autocomplete item", State::select),
        command("prompt.autocomplete.complete", "Complete autocomplete item", State::complete),
        command("prompt.autocomplete.destructive", "Confirm autocomplete action", State::destructive)
            .bind(Bind::Key("ctrl+d".to_owned())),
    ])
    .mode(MODE)
    .enabled(visible)
    .target(target)
    .bindings(["prompt.queue"]);
    match tui.keymap.layer(layer) {
        Ok(disposer) => {
            let _ = state.layer.set(disposer);
        }
        Err(error) => log::error!("autocomplete keymap layer: {error}"),
    }
}

/// `slashArgumentAutocomplete`: the byte index where a `/cd` argument starts, once its space is typed.
fn directory_argument(tui: &Tui, before: &str) -> Option<usize> {
    let (name, _, end) = parse::slash_head(before)?;
    if end == before.len() {
        return None;
    }
    let command = tui.keymap.commands().into_iter().find(|command| {
        command.slash.as_ref().is_some_and(|slash| {
            slash.arguments && (slash.name == name || slash.aliases.iter().any(|alias| alias == name))
        })
    })?;
    if command.id != cd::COMMAND {
        return None;
    }
    let separator = before[end..].chars().next().map_or(1, char::len_utf8);
    Some(end + separator)
}

fn command_items(tui: &Tui, location: &Location) -> Vec<Item> {
    let menu = crate::features::commands::Menu::new(tui.keymap.commands());
    let mut items: Vec<Item> = menu
        .local
        .iter()
        .map(|command| {
            let slash = &command.slash;
            let display = format!("/{}", slash.name);
            let action =
                if slash.arguments { Action::Slash(slash.name.clone()) } else { Action::Run(command.id.clone()) };
            Item {
                aliases: slash.aliases.clone(),
                description: command.description.clone(),
                ..Item::new(display, action)
            }
        })
        .collect();
    let server =
        tui.data.read(|state| state.location(Some(location)).and_then(|data| data.command.clone()).unwrap_or_default());
    items.extend(menu.server(&server).map(|command| Item {
        description: command.description.clone(),
        queueable: true,
        ..Item::new(format!("/{}", command.name), Action::Slash(command.name.clone()))
    }));
    items.sort_by(|a, b| locale_compare(&a.display, &b.display));
    // Pad for aliases too, since a row shows the alias the search matched.
    let names = |item: &Item| {
        let aliases = item.aliases.iter().map(|alias| alias.encode_utf16().count() + 1).max().unwrap_or(0);
        aliases.max(item.display.encode_utf16().count())
    };
    let max = items.iter().map(names).max().unwrap_or(0);
    for item in &mut items {
        item.display = pad_end(std::mem::take(&mut item.display), max + 2);
    }
    items
}

fn agent_items(tui: &Tui, location: &Location) -> Vec<Item> {
    let agents =
        tui.data.read(|state| state.location(Some(location)).and_then(|data| data.agent.clone()).unwrap_or_default());
    agents
        .iter()
        .filter(|agent| !agent.hidden && agent.mode != AgentInfoMode::Primary)
        .map(|agent| Item {
            label: Some("agent"),
            ..Item::new(
                format!("@{}", agent.id.0),
                Action::Part {
                    text: agent.id.0.clone(),
                    kind: Kind::Agent,
                    part: json!({ "name": agent.id.0 }),
                    visit: None,
                },
            )
        })
        .collect()
}

fn skill_items(tui: &Tui, location: &Location) -> Vec<Item> {
    let skills =
        tui.data.read(|state| state.location(Some(location)).and_then(|data| data.skill.clone()).unwrap_or_default());
    skills
        .iter()
        .map(|skill| Item {
            description: skill.description.clone(),
            label: Some("skill"),
            ..Item::new(
                format!("@{}", skill.id.0),
                Action::Part {
                    text: skill.id.0.clone(),
                    kind: Kind::Skill,
                    part: json!({ "id": skill.id.0 }),
                    visit: None,
                },
            )
        })
        .collect()
}

fn reference_alias<'s>(search: &'s str, references: &[ReferenceInfo]) -> Option<&'s str> {
    let base = parse::file_line_range(search).0;
    let alias = base.split('/').next().unwrap_or_default();
    references.iter().any(|reference| reference.hidden != Some(true) && reference.name == alias).then_some(alias)
}

fn reference_items<'a>(references: impl Iterator<Item = &'a ReferenceInfo>) -> Vec<Item> {
    references
        .filter(|reference| reference.hidden != Some(true))
        .map(|reference| {
            let source = match &reference.source {
                ReferenceSource::Git(git) => git.repository.clone(),
                ReferenceSource::Local(local) => local.path.0.clone(),
                ReferenceSource::Unknown(value) => value["path"].as_str().unwrap_or_default().to_owned(),
            };
            Item {
                description: Some(format!(" {source}")),
                label: Some("reference"),
                ..Item::new(
                    format!("@{}", reference.name),
                    Action::Part {
                        text: reference.name.clone(),
                        kind: Kind::File,
                        part: json!({
                            "uri": parse::file_url(Flavor::NATIVE, &reference.path.0),
                            "name": reference.name,
                        }),
                        visit: Some(reference.name.clone()),
                    },
                )
            }
        })
        .collect()
}

fn file_item(
    root: &str,
    path: &str,
    kind: &FileSystemEntryType,
    range: Option<parse::LineRange>,
    width: usize,
) -> Item {
    let is_directory = *kind == FileSystemEntryType::Directory;
    let range = range.filter(|_| !is_directory);
    let mut uri = parse::file_url(Flavor::NATIVE, &parse::resolve(Flavor::NATIVE, root, path));
    let filename = match range {
        Some(range) => {
            uri.push_str(&format!("?start={}", range.start));
            if let Some(end) = range.end {
                uri.push_str(&format!("&end={end}"));
            }
            format!("{path}{}", range.suffix())
        }
        None => path.to_owned(),
    };
    Item {
        value: Some(filename.clone()),
        is_directory,
        path: Some(path.to_owned()),
        ..Item::new(
            truncate_middle(&filename, width),
            Action::Part {
                text: filename.clone(),
                kind: Kind::File,
                part: json!({ "uri": uri, "name": filename }),
                visit: Some(path.to_owned()),
            },
        )
    }
}

fn directory_items(
    query: &str,
    search: &DirectorySearch,
    output: opencode_api::generated::FileListOutput,
    width: usize,
) -> Vec<Item> {
    let exact = parse::directory_exact(query, search).map(|value| (value, search.directory.clone()));
    let root = output.location.directory.0;
    let posix = Flavor::NATIVE == Flavor::Posix && root.starts_with('/');
    let normalized_root = OnceCell::new();
    let value = |name: &str| parse::directory_value(&format!("{name}/"), search);
    let listed =
        output.data.into_iter().filter(|entry| entry.r#type == FileSystemEntryType::Directory).filter_map(|entry| {
            let path = entry.path.0;
            if posix && let Some(name) = preserved_posix_leaf(&path) {
                if !parse::directory_matches(name, &search.query) {
                    return None;
                }
                let value = value(name);
                let relative = path.strip_prefix('/').unwrap_or(&path);
                if relative.split('/').any(|part| matches!(part, "" | "." | "..")) {
                    return Some((value, parse::resolve(Flavor::Posix, &root, &path)));
                }
                if path.starts_with('/') {
                    return Some((value, path.into_boxed_str().into_string()));
                }
                let parent = normalized_root.get_or_init(|| Flavor::Posix.resolve(&[&root]));
                let slash = parent != "/";
                let mut absolute = String::with_capacity(parent.len() + usize::from(slash) + path.len());
                absolute.push_str(parent);
                if slash {
                    absolute.push('/');
                }
                absolute.push_str(&path);
                return Some((value, absolute));
            }
            let absolute = parse::resolve(Flavor::NATIVE, &root, &path);
            let name = parse::basename(Flavor::NATIVE, &absolute);
            let value = parse::directory_matches(name, &search.query).then(|| value(name))?;
            Some((value, absolute))
        });
    exact
        .into_iter()
        .chain(listed)
        .map(|(value, absolute)| Item {
            value: Some(value.clone()),
            is_directory: true,
            path: Some(value.clone()),
            absolute: Some(absolute),
            ..Item::new(truncate_middle(&value, width), Action::Directory(value))
        })
        .collect()
}

/// The last real POSIX segment survives lexical resolution regardless of earlier segments.
fn preserved_posix_leaf(path: &str) -> Option<&str> {
    let leaf = path.trim_end_matches('/').rsplit('/').next()?;
    (!matches!(leaf, "" | "." | "..")).then_some(leaf)
}

fn recent_items(tui: &Tui, prompt: &Inner, width: usize) -> Vec<Item> {
    let Some(project) = cd::project(tui, prompt) else { return Vec::new() };
    let home = home();
    tui.prompt
        .complete
        .recents(&project)
        .into_iter()
        .map(|directory| {
            let value = parse::directory_recent_value(Flavor::NATIVE, &directory, &home);
            Item {
                value: Some(value.clone()),
                description: Some("recent".to_owned()),
                is_directory: true,
                path: Some(value.clone()),
                absolute: Some(directory.clone()),
                destructive: Some(Destructive { id: directory, project: project.clone() }),
                ..Item::new(truncate_middle(&value, width), Action::Directory(value))
            }
        })
        .collect()
}

fn home() -> String {
    opencode_local::paths::home()
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_reference_projects_only_visible_matching_names_in_catalog_order() {
        let reference = |name: &str, path: &str, source: Value, hidden: bool| -> ReferenceInfo {
            serde_json::from_value(json!({"name":name,"path":path,"source":source,"hidden":hidden})).unwrap()
        };
        let references = [
            reference("docs", "/refs/one file", json!({"type":"local","path":"/refs/one file"}), false),
            reference("docs", "/refs/hidden", json!({"type":"local","path":"/refs/hidden"}), true),
            reference("док", "/refs/док", json!({"type":"git","repository":"https://example.invalid/repo"}), false),
            reference("docs", "/refs/second#part", json!({"type":"future","path":"opaque"}), false),
        ];
        for (query, alias) in [("docs", Some("docs")), ("docs/a#7-", Some("docs")),
            ("док/файл", Some("док")), ("missing", None), ("Docs", None)]
        {
            assert_eq!(reference_alias(query, &references), alias);
            if let Some(alias) = alias {
                let expected: Vec<_> = reference_items(references.iter()).into_iter()
                    .filter(|item| item.display == format!("@{alias}")).collect();
                let actual = reference_items(references.iter().filter(|reference| reference.name == alias));
                assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
            }
        }
        assert_eq!(reference_items(references.iter().filter(|reference| reference.name == "docs")).len(), 2);
        assert_eq!(reference_alias("docs", &references[1..2]), None);
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn directory_items_keep_normalized_paths_and_hidden_entries() {
        let root = "/repo//work/../src/";
        let search = DirectorySearch { directory: root.into(), prefix: "packages/".into(), query: String::new() };
        let response = serde_json::from_value(serde_json::json!({
            "location": { "directory": root },
            "data": [
                {"type": "directory", "path": "packages/Tui" },
                {"type": "directory", "path": "packages/../cli" },
                {"type": "directory", "path": "/workspace/alpha" },
                {"type": "directory", "path": "packages/.git" },
                {"type": "file", "path": "packages/Cargo.toml" }
            ]
        }))
        .unwrap();
        let items = directory_items("", &search, response, 80);
        let names: Vec<_> = items.iter().map(|item| (item.display.as_str(), item.absolute.as_deref())).collect();
        assert_eq!(
            names,
            [
                ("packages/Tui/", Some("/repo/src/packages/Tui")),
                ("packages/cli/", Some("/repo/src/cli")),
                ("packages/alpha/", Some("/workspace/alpha")),
            ]
        );
    }

    #[test]
    fn recents_only_return_the_requested_project_in_stable_time_order() {
        let shared = Shared::default();
        *shared.recents.lock().unwrap() = Some(json!({
            "projects": {
                "other": [{ "directory": "/other", "usedAt": 900 }],
                "active": [
                    { "directory": "/first", "usedAt": 4 },
                    { "directory": "/newest", "usedAt": 9 },
                    { "directory": "/tie", "usedAt": 4 },
                    { "directory": "/unknown" },
                    { "usedAt": 30 }
                ]
            }
        }));
        assert_eq!(shared.recents("active"), ["/newest", "/first", "/tie", "/unknown"]);
        assert!(shared.recents("missing").is_empty());
    }

    #[test]
    fn exact_command_and_alias_precede_fuzzy_prefixes_without_reordering_the_rest() {
        let aliases = ["model".to_owned()];
        let targets: &[Target] = &[("/models    ", None, &aliases), ("/mode      ", None, &[]), ("/modem", None, &[])];
        let mut ranked = vec![0, 2, 1];
        exact_command_first("mod", targets, &mut ranked);
        assert_eq!(ranked, [0, 2, 1]);
        exact_command_first("mode", targets, &mut ranked);
        assert_eq!(ranked, [1, 0, 2]);
        exact_command_first("model", targets, &mut ranked);
        assert_eq!(ranked, [0, 1, 2]);
        let mut targets: Vec<Target<'_>> = vec![("/model-prefix", None, &[]); ROWS];
        targets.push(("/mode", None, &[]));
        let mut ranked: Vec<_> = (0..ROWS).collect();
        exact_command_first("mode", &targets, &mut ranked);
        assert_eq!(ranked[0], ROWS);
        assert!(ranked[1..].iter().copied().eq(0..ROWS - 1));
    }

    #[test]
    fn rank_fields_borrow_single_aliases_without_changing_joined_text() {
        let one = [String::from("another")];
        let many = [String::from("one"), String::new(), String::from("dos")];
        let words = [
            ("/first   ", Some("first action"), &[][..]),
            ("/second#2  ", Some("second action"), one.as_slice()),
            ("/third ", Some("third action"), many.as_slice()),
        ];
        let commands = rank_fields(Mode::Command, &words);
        assert_eq!(commands[0].key, "/first");
        assert_eq!(commands[1].key, "/second");
        assert!(matches!(commands[0].aliases, Cow::Borrowed("")));
        assert!(matches!(&commands[1].aliases, Cow::Borrowed("another")));
        assert!(matches!(&commands[2].aliases, Cow::Owned(text) if text == "one  dos"));
        assert_eq!(commands[0].description, Some("first action"));
        assert!(rank_fields(Mode::Reference, &words).iter().all(|field| field.description.is_none()));
    }

    /// Compare the ranked options, including ties and truncation, against the reference ordering.
    #[test]
    fn rank_matches_fuzzysort() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../parity/fixtures/E.3/fuzzy.json");
        let fixture: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let cases = fixture["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 32);
        for case in cases {
            let (mode, key) = match case["mode"].as_str().unwrap() {
                "command" => (Mode::Command, "command"),
                _ => (Mode::Reference, "reference"),
            };
            let options: Vec<(&str, Option<&str>, Vec<String>)> = fixture["corpus"][key]
                .as_array()
                .unwrap()
                .iter()
                .map(|option| {
                    let aliases = serde_json::from_value(option["aliases"].clone()).unwrap_or_default();
                    (option["display"].as_str().unwrap(), option["description"].as_str(), aliases)
                })
                .collect();
            let targets: Vec<Target> =
                options.iter().map(|(display, text, names)| (*display, *text, &names[..])).collect();
            let query = case["query"].as_str().unwrap();
            let shown = |index: usize| (index, matched_alias(targets[index].0, targets[index].2, query).cloned());
            let actual: Vec<_> = rank(mode, query, &targets, |_| 0.0).into_iter().map(shown).collect();
            let expected: Vec<(usize, Option<String>)> = serde_json::from_value(case["results"].clone()).unwrap();
            assert_eq!(actual, expected, "{key} {query:?}");
        }
    }

    #[test]
    fn commands_sort_as_locale_compare_does() {
        let mut names = vec!["/b", "/A", "/a", "/1", "/-x", "/ab"];
        names.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(names, ["/-x", "/1", "/a", "/A", "/ab", "/b"]);
    }
}
