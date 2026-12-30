//! `/automations`: the current directory's project's automations in one list, each row with its schedule, its last run
//! and its next run in columns, and one automation opened in the same frame with what it does and its last output. Pause, resume, run now and delete act on the row in both.

pub mod format;

use std::collections::{HashMap, HashSet};

use opencode_api::generated::{
    AutomationAction, AutomationID, AutomationInfo, AutomationOutcome, AutomationStatus, AutomationTarget,
    CommandListInput, ExperimentalAutomationDeleteInput, ExperimentalAutomationListInput,
    ExperimentalAutomationPauseInput, ExperimentalAutomationResumeInput, ExperimentalAutomationRunInput,
    LocationQueryInput,
};
use opencode_ui::dialog::{DIALOG_INSET, DIALOG_LIST_INSET, DialogCx, FooterAction, FooterProps, footer, layout_view};
use opencode_ui::motion::Spinner;
use opencode_ui::select::{ActionDisabled, ActionRun, Gutter, Select, SelectAction, Truncate};
use opencode_util::time::{self, Zone};
use serde_json::Value;

use crate::dialogs::execute::{self, guttered};
use crate::dialogs::session_list::{basename, dialog_theme};
use crate::prelude::*;
use crate::routes::session::shell_output::{
    PreviewLines, collapse_command, collapse_dense_command, collapse_tool_output,
};
use format::{Offered, Tone};

/// The dialog's key, for the list and the open automation alike.
pub const KEY: &str = "automations";
/// The server's command that asks the agent to create an automation.
const CREATE: &str = "automation";
/// The widths of the schedule, last run and next run columns.
const SCHEDULE: usize = 26;
const LAST: usize = 15;
const NEXT: usize = 12;

pub fn show(tui: &Tui) {
    let dialog = Rc::new(Automations {
        tui: tui.weak(),
        directory: crate::features::location::active(tui).directory,
        select: RefCell::new(None),
        state: RefCell::new(State::default()),
        scrolled: RefCell::new(None),
    });
    dialog.show_list(None);
    dialog.fetch();
    dialog.fetch_commands();
}

struct Automations {
    tui: Weak<Tui>,
    directory: String,
    select: RefCell<Option<Select<String>>>,
    state: RefCell<State>,
    /// Where the open automation was scrolled as its view closed, so drawing it again keeps the place.
    scrolled: RefCell<Option<(String, f64)>>,
}

#[derive(Default)]
struct State {
    listing: Listing,
    /// Only the newest list read can publish after a newer action's acknowledgement.
    list_read: Option<Rc<()>>,
    /// The server has the command that creates one.
    creatable: bool,
    /// The rows with a request in flight, and of those the runs.
    busy: HashSet<String>,
    running: HashSet<String>,
    /// The row whose delete waits for a second press.
    armed: Option<String>,
    /// The row whose last action the server refused, and its answer.
    refused: Option<(String, String)>,
    /// The automation open in place of the list.
    open: Option<String>,
}

#[derive(Default)]
enum Listing {
    #[default]
    Loading,
    Ready(Vec<RowSlot>),
    // An unsuccessful read hides the rows but remembers their places for the next successful read.
    Error {
        message: String,
        order: Vec<AutomationID>,
    },
}

enum RowSlot {
    Visible(Rc<AutomationInfo>),
    // The delete succeeded; keep its place until the list read returns.
    Missing(AutomationID),
}

impl RowSlot {
    fn id(&self) -> &AutomationID {
        match self {
            Self::Visible(row) => &row.id,
            Self::Missing(id) => id,
        }
    }

    fn into_id(self) -> AutomationID {
        match self {
            Self::Visible(row) => Rc::try_unwrap(row).map_or_else(|row| row.id.clone(), |row| row.id),
            Self::Missing(id) => id,
        }
    }

    fn visible(&self) -> Option<&Rc<AutomationInfo>> {
        match self {
            Self::Visible(row) => Some(row),
            Self::Missing(_) => None,
        }
    }
}

impl Listing {
    fn ids(&self) -> impl Iterator<Item = &AutomationID> {
        let (slots, failed) = match self {
            Self::Loading => (&[][..], &[][..]),
            Self::Ready(slots) => (slots.as_slice(), &[][..]),
            Self::Error { order, .. } => (&[][..], order.as_slice()),
        };
        slots.iter().map(RowSlot::id).chain(failed)
    }

    fn into_ids(self) -> Vec<AutomationID> {
        match self {
            Self::Loading => Vec::new(),
            Self::Ready(slots) => slots.into_iter().map(RowSlot::into_id).collect(),
            Self::Error { order, .. } => order,
        }
    }

    fn slots(&self) -> &[RowSlot] {
        match self {
            Self::Ready(slots) => slots,
            _ => &[],
        }
    }

    fn rows(&self) -> impl Iterator<Item = &AutomationInfo> {
        self.slots().iter().filter_map(RowSlot::visible).map(Rc::as_ref)
    }

    fn row(&self, id: &str) -> Option<&Rc<AutomationInfo>> {
        self.slots().iter().filter_map(RowSlot::visible).find(|row| row.id.as_str() == id)
    }

    fn accept(&mut self, reply: Result<Vec<AutomationInfo>, String>) {
        let previous = std::mem::take(self);
        *self = match reply {
            Err(message) => Self::Error { message, order: previous.into_ids() },
            Ok(rows) => {
                // For duplicate IDs the first server row supplies the payload, but the first
                // sorted occurrence supplies the order of a newly seen ID.
                let mut first = HashMap::new();
                for (index, row) in rows.iter().enumerate() {
                    first.entry(row.id.as_str()).or_insert(index);
                }
                let mut indices = Vec::with_capacity(first.len());
                indices.extend(previous.ids().filter_map(|id| first.remove(id.as_str())));
                let mut added: Vec<_> = rows.iter().filter(|row| first.contains_key(row.id.as_str())).collect();
                added.sort_by(|a, b| format::order(a, b));
                indices.extend(added.into_iter().filter_map(|row| first.remove(row.id.as_str())));
                let mut rows: Vec<_> = rows.into_iter().map(Some).collect();
                Self::Ready(
                    indices
                        .into_iter()
                        .filter_map(|index| rows[index].take())
                        .map(|row| RowSlot::Visible(Rc::new(row)))
                        .collect(),
                )
            }
        };
    }

    fn acted(&mut self, id: &str, result: Option<AutomationInfo>) {
        let Self::Ready(slots) = self else { return };
        let target = result.as_ref().map_or(id, |row| row.id.as_str());
        let Some(slot) = slots.iter_mut().find(|slot| slot.visible().is_some_and(|row| row.id.as_str() == target))
        else {
            return;
        };
        *slot = result.map_or_else(|| RowSlot::Missing(slot.id().clone()), |row| RowSlot::Visible(Rc::new(row)));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Toggle,
    Run,
    Delete,
}

impl Automations {
    fn fetch(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let client = tui.data.client().clone();
        let input = ExperimentalAutomationListInput { session_id: None, directory: Some(self.directory.clone()) };
        let read = Rc::new(());
        self.state.borrow_mut().list_read = Some(read.clone());
        tui.app.spawn(
            async move { client.experimental_automation_list(&input).await.map_err(|error| error.tui_message()) },
            bind!(self, |dialog, _, rows| dialog.arrived(&read, rows)),
        );
    }

    /// The server's commands where the list opened: they say whether it can create an automation.
    fn fetch_commands(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let client = tui.data.client().clone();
        let input = CommandListInput { location: Some(LocationQueryInput { directory: Some(self.directory.clone()) }) };
        tui.app.spawn(
            async move { client.command_list(&input).await },
            bind!(self, |dialog, _, commands| {
                let creatable =
                    commands.is_ok_and(|commands| commands.data.iter().any(|command| command.name == CREATE));
                dialog.state.borrow_mut().creatable = creatable;
                dialog.refresh();
            }),
        );
    }

    /// Takes a read of the list; rows it has not seen go after the ones it keeps in place.
    fn arrived(self: &Rc<Self>, read: &Rc<()>, rows: Result<Vec<AutomationInfo>, String>) {
        let mut state = self.state.borrow_mut();
        if state.list_read.take_if(|latest| Rc::ptr_eq(latest, read)).is_none() {
            return;
        }
        state.listing.accept(rows);
        drop(state);
        self.refresh();
    }

    fn row(&self, id: &str) -> Option<Rc<AutomationInfo>> {
        self.row_in(&self.state.borrow(), id).cloned()
    }

    /// Runs `act` on the row if it offers it. A delete runs on the second press on the same row.
    fn act(self: &Rc<Self>, id: &str, act: Act) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(row) = self.row(id) else { return };
        let offered = format::offered(&row);
        {
            let mut state = self.state.borrow_mut();
            state.refused = None;
            let armed = state.armed.take().is_some_and(|armed| armed == id);
            let applies = match act {
                Act::Toggle => offered.pause || offered.resume,
                Act::Run => offered.run,
                Act::Delete => offered.delete,
            };
            if !applies || state.busy.contains(id) {
                drop(state);
                return self.refresh();
            }
            if act == Act::Delete && !armed {
                state.armed = Some(id.to_owned());
                drop(state);
                return self.refresh();
            }
            state.busy.insert(id.to_owned());
            if act == Act::Run {
                state.running.insert(id.to_owned());
            }
        }
        let client = tui.data.client().clone();
        let automation_id = row.id.clone();
        let resume = offered.resume;
        let request = async move {
            match act {
                Act::Toggle if resume => client
                    .experimental_automation_resume(&ExperimentalAutomationResumeInput { automation_id })
                    .await
                    .map(Some),
                Act::Toggle => client
                    .experimental_automation_pause(&ExperimentalAutomationPauseInput { automation_id })
                    .await
                    .map(Some),
                Act::Run => client
                    .experimental_automation_run(&ExperimentalAutomationRunInput { automation_id })
                    .await
                    .map(Some),
                Act::Delete => client
                    .experimental_automation_delete(&ExperimentalAutomationDeleteInput { automation_id })
                    .await
                    .map(|()| None),
            }
            .map_err(|error| error.tui_message())
        };
        let id = id.to_owned();
        tui.app.spawn(request, bind!(self, |dialog, _, result| dialog.acted(&id, result)));
        self.refresh();
    }

    /// Takes the server's answer to an action: the row as it now is, none after a delete, or its refusal. The list is
    /// read again after, as another row may have changed meanwhile.
    fn acted(self: &Rc<Self>, id: &str, result: Result<Option<AutomationInfo>, String>) {
        let closed = {
            let mut state = self.state.borrow_mut();
            state.busy.remove(id);
            state.running.remove(id);
            match result {
                Ok(info) => state.listing.acted(id, info),
                Err(error) => state.refused = Some((id.to_owned(), first_line(&error).to_owned())),
            }
            state.open.as_deref() == Some(id) && self.row_in(&state, id).is_none()
        };
        if closed {
            self.back(None);
        } else {
            self.refresh();
        }
        self.fetch();
    }

    fn row_in<'a>(&self, state: &'a State, id: &str) -> Option<&'a Rc<AutomationInfo>> {
        state.listing.row(id)
    }

    /// Draws the list or the open automation again, while the dialog is open.
    fn refresh(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        if tui.dialogs.key().as_deref() != Some(KEY) {
            return;
        }
        let open = self.state.borrow().open.clone();
        match open {
            Some(id) => {
                tui.app.defer(bind!(self, |dialog, _| dialog.show_open(&id)));
            }
            None => {
                let select = self.select.borrow().clone();
                if let Some(select) = select {
                    select.set_options(self.options());
                }
            }
        }
    }

    fn show_list(self: &Rc<Self>, focus: Option<String>) {
        let Some(tui) = self.tui.upgrade() else { return };
        self.state.borrow_mut().open = None;
        let size = size(&tui);
        let dialog = self.clone();
        tui.dialogs.replace(move |cx| dialog.list(cx, focus.clone()), None, DialogOptions::new(size).key(KEY));
        // The open view saved its place as it closed; the next one opened starts at the top.
        self.scrolled.take();
    }

    /// Fits the dialog to the terminal while it is open, as the select follows a resize: the wider size from 120
    /// columns, and the list's columns or the open automation drawn again for the new width.
    fn follow_resize(self: &Rc<Self>, cx: &Rc<DialogCx>) {
        let weak = Rc::downgrade(self);
        let resized = cx.app.on_resize(move |cx, _, _| {
            let Some(dialog) = weak.upgrade() else { return };
            cx.app().defer(bind!(dialog, |dialog, _| {
                let Some(tui) = dialog.tui.upgrade() else { return };
                if tui.dialogs.key().as_deref() != Some(KEY) {
                    return;
                }
                if tui.dialogs.size() != size(&tui) {
                    tui.dialogs.set_size(size(&tui));
                }
                dialog.refresh();
            }));
        });
        let app = cx.app.clone();
        cx.on_close(Disposer::new(move || {
            app.remove_handler(resized);
        }));
    }

    /// Opens `id` in place of the list.
    fn open(self: &Rc<Self>, id: &str) {
        let Some(tui) = self.tui.upgrade() else { return };
        {
            let mut state = self.state.borrow_mut();
            state.open = Some(id.to_owned());
            state.armed = None;
            state.refused = None;
        }
        let id = id.to_owned();
        tui.app.defer(bind!(self, |dialog, _| dialog.show_open(&id)));
    }

    /// Back to the list from the open automation, on its row.
    fn back(self: &Rc<Self>, focus: Option<String>) {
        let Some(tui) = self.tui.upgrade() else { return };
        {
            let mut state = self.state.borrow_mut();
            if state.open.take().is_none() {
                return;
            }
            state.armed = None;
            state.refused = None;
        }
        tui.app.defer(bind!(self, |dialog, _| {
            let Some(tui) = dialog.tui.upgrade() else { return };
            if tui.dialogs.key().as_deref() == Some(KEY) && dialog.state.borrow().open.is_none() {
                dialog.show_list(focus);
            }
        }));
    }

    fn show_open(self: &Rc<Self>, id: &str) {
        let Some(tui) = self.tui.upgrade() else { return };
        // A refresh scheduled by the old detail cannot bring it back after Back or a new selection.
        if tui.dialogs.key().as_deref() != Some(KEY) || self.state.borrow().open.as_deref() != Some(id) {
            return;
        }
        let Some(row) = self.row(id) else { return self.show_list(None) };
        let dialog = self.clone();
        tui.dialogs.replace(move |cx| dialog.opened(cx, &row), None, DialogOptions::new(size(&tui)).key(KEY));
    }

    fn list(self: &Rc<Self>, cx: &Rc<DialogCx>, focus: Option<String>) -> View {
        let weak = Rc::downgrade(self);
        let options = weak.clone();
        let mut props = SelectProps::dynamic(
            "Automations",
            Rc::new(move |_: &str| options.upgrade().map(|dialog| dialog.options()).unwrap_or_default()),
        );
        props.search_in_title = true;
        props.title_placeholder = Some(match basename(&self.directory) {
            "" => "Search automations".to_owned(),
            name => format!("Search automations in {name}"),
        });
        props.focus_target = focus;
        props.preserve_selection = true;
        props.on_select =
            Some(Rc::new(bind!(weak, |dialog, option: &SelectOption<String>| dialog.open(&option.value))));
        props.on_move = Some(Rc::new(bind!(weak, |dialog, _: &SelectOption<String>| {
            let cleared = {
                let mut state = dialog.state.borrow_mut();
                state.armed.take().is_some() | state.refused.take().is_some()
            };
            if cleared && let Some(tui) = dialog.tui.upgrade() {
                tui.app.defer(bind!(dialog, |dialog, _| dialog.refresh()));
            }
        })));
        props.actions = self.actions(&weak);
        let empty = |matching: bool| -> Rc<dyn Fn() -> AnyWidget> {
            let (weak, app, theme) = (weak.clone(), cx.app.clone(), cx.theme.clone());
            Rc::new(move || {
                let (text, error) = weak.upgrade().map(|dialog| dialog.empty(matching)).unwrap_or_default();
                let color = if error { theme.text.feedback.error.base } else { theme.text.muted };
                View::new(&app).padding_x(DIALOG_LIST_INSET).child(&Text::new(&app, text).fg(color)).as_any()
            })
        };
        props.empty_view = Some(empty(false));
        props.no_match_view = Some(empty(true));
        let (view, select) = select::select(cx, props);
        *self.select.borrow_mut() = Some(select);
        // The dialog holds this list; its handlers hold it weakly.
        let closed = self.clone();
        cx.on_dismiss(move || drop(closed.select.borrow_mut().take()));
        self.follow_resize(cx);
        view
    }

    fn actions(&self, weak: &Weak<Self>) -> Vec<SelectAction<String>> {
        let on = |act: Act| bind!(weak, |dialog, option: &SelectOption<String>| dialog.act(&option.value, act));
        // Hidden on the rows that do not offer it, and a key that types a character while the search has text, so the
        // key goes on to the list or the search there.
        let unless = |key: &str, offers: fn(&Offered) -> bool| -> ActionDisabled<String> {
            let (weak, typing) = (weak.clone(), types(key));
            Rc::new(move |option: Option<&SelectOption<String>>| {
                let Some(dialog) = weak.upgrade() else { return true };
                let row = option.and_then(|option| dialog.row(&option.value));
                !row.is_some_and(|row| offers(&format::offered(&row))) || (typing && dialog.searching())
            })
        };
        let keyed = |command: &str, title: &str, key: &str, act: Act, offers: fn(&Offered) -> bool| SelectAction {
            bind: Some(key.to_owned()),
            hidden_when: Some(unless(key, offers)),
            ..SelectAction::new(command, title, on(act))
        };
        let new = {
            let (run, hidden) = (weak.clone(), weak.clone());
            SelectAction {
                bind: Some("ctrl+a".to_owned()),
                run: ActionRun::Dialog(Rc::new(move || {
                    if let Some(tui) = run.upgrade().and_then(|dialog| dialog.tui.upgrade()) {
                        tui.app.defer(bind!(tui, |tui, _| draft(&tui, format!("/{CREATE} "))));
                    }
                })),
                hidden_when: Some(Rc::new(move |_| !hidden.upgrade().is_some_and(|dialog| dialog.creatable()))),
                ..SelectAction::new("automations.new", "new", |_: &SelectOption<String>| {})
            }
        };
        let paused = weak.clone();
        let toggle = SelectAction {
            title: Rc::new(move |option: Option<&SelectOption<String>>| {
                let row = paused.upgrade().zip(option).and_then(|(dialog, option)| dialog.row(&option.value));
                (if row.is_some_and(|row| format::offered(&row).resume) { "resume" } else { "pause" }).to_owned()
            }),
            ..keyed("automations.toggle", "pause", "space", Act::Toggle, |offered| offered.pause || offered.resume)
        };
        vec![
            new,
            toggle,
            keyed("automations.run", "run now", "ctrl+r", Act::Run, |offered| offered.run),
            keyed("automations.delete", "delete", "ctrl+d", Act::Delete, |offered| offered.delete),
        ]
    }

    /// Whether the search has text.
    fn searching(&self) -> bool {
        self.select.borrow().as_ref().is_some_and(|select| !select.filter().is_empty())
    }

    /// Whether "new" applies: the server has the command, and has not turned automations off.
    fn creatable(&self) -> bool {
        let state = self.state.borrow();
        state.creatable && !matches!(&state.listing, Listing::Error { message, .. } if disabled(message))
    }

    /// What an empty list says, and whether it is an error.
    fn empty(&self, matching: bool) -> (String, bool) {
        let state = self.state.borrow();
        match &state.listing {
            Listing::Loading => ("Loading automations…".to_owned(), false),
            Listing::Ready(_) if matching && state.listing.rows().next().is_some() => {
                ("No automation matches".to_owned(), false)
            }
            Listing::Ready(_) => ("No automations in this project yet".to_owned(), false),
            Listing::Error { message, .. } if disabled(message) => {
                ("Automations are turned off on the server".to_owned(), false)
            }
            Listing::Error { message, .. } => (format!("Could not load automations: {}", first_line(message)), true),
        }
    }

    /// The rows. Their columns fit the dialog's width: name, schedule, last run and next run; below about 80 columns
    /// without the schedule, and below about 50 one cell at the right, where a failure wins over the next run.
    fn options(&self) -> Vec<SelectOption<String>> {
        let Some(tui) = self.tui.upgrade() else { return Vec::new() };
        let theme = dialog_theme(&tui);
        let (now, zone) = (time::now_ms() as f64, Zone::Local);
        let width = tui.dialogs.size().width().min(u32::from(tui.app.size().0).saturating_sub(2));
        // The row's text and right cell: the dialog less its insets, the selection bar and the gap between them.
        let text = width.saturating_sub(2 * DIALOG_LIST_INSET) as usize;
        let spinner: Gutter = Rc::new(|app: &App, color: Color| Spinner::new(app).color(color).as_any());
        let delete_key = "ctrl+d";
        let state = self.state.borrow();
        let mut options = Vec::with_capacity(state.listing.slots().len());
        options.extend(state.listing.rows().map(|row| {
            let id = row.id.as_str();
            let cells = cells(row, text, now, zone);
            let mut option = SelectOption::new(cells.name, id.to_owned());
            option.truncate = Truncate::None;
            option.search_text = Some(cells.search);
            option.description_spans = (!cells.middle.is_empty())
                .then(|| cells.middle.into_iter().map(|(cell, tone)| (cell, tone_color(&theme, tone))).collect());
            option.footer_fg = cells.right.as_ref().and_then(|(_, tone)| tone_color(&theme, *tone));
            option.footer = cells.right.map(|(cell, _)| cell);
            if state.running.contains(id) {
                option.gutter = Some(spinner.clone());
            }
            if state.armed.as_deref() == Some(id) {
                option.title = format!("Press {delete_key} again to confirm");
                option.description_spans = None;
                option.bg = Some(theme.background.action.destructive.focused);
                option.fg = Some(theme.text.action.destructive.focused);
            }
            if let Some((_, refused)) = state.refused.as_ref().filter(|(refused, _)| refused == id) {
                option.description_spans = Some(vec![(refused.clone(), Some(theme.text.feedback.error.base))]);
                option.footer = None;
            }
            option
        }));
        options
    }

    /// One automation in the dialog's frame: its last run, its schedule and next run, what it does, and its last
    /// output, with the keys that apply to it. Escape goes back to the list, on its row.
    fn opened(self: &Rc<Self>, cx: &Rc<DialogCx>, row: &Rc<AutomationInfo>) -> View {
        let (app, theme) = (&cx.app, &cx.theme);
        let (now, zone) = (time::now_ms() as f64, Zone::Local);
        let id = row.id.as_str().to_owned();
        let weak = Rc::downgrade(self);
        let (running, armed, refused) = {
            let state = self.state.borrow();
            let refused = state.refused.as_ref().filter(|(refused, _)| *refused == id).map(|(_, text)| text.clone());
            (state.running.contains(&id), state.armed.as_deref() == Some(id.as_str()), refused)
        };
        let back: Rc<dyn Fn()> = {
            let (weak, id) = (weak.clone(), id.clone());
            Rc::new(move || {
                if let Some(dialog) = weak.upgrade() {
                    dialog.back(Some(id.clone()));
                }
            })
        };
        let title = Text::new(app, vec!["Automations › ".fg(theme.text.muted), row.name.clone().fg(theme.text.base)])
            .fg(theme.text.base)
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .wrap(WrapMode::None)
            .truncate(true);
        let head = header(
            cx,
            HeaderProps {
                title_view: Some(title.as_any()),
                gap: Some(2),
                on_close: Some(back.clone()),
                ..HeaderProps::default()
            },
        );

        let tone = |tone: Tone| tone_color(theme, tone).unwrap_or(theme.text.base);
        let status = if running {
            View::new(app)
                .row()
                .gap(1)
                .child(&Spinner::new(app).color(theme.text.base))
                .child(&Text::new(app, "Running…").fg(theme.text.base))
        } else {
            let (text, kind) = format::last_line(row, now, zone);
            View::new(app).child(&Text::new(app, text).fg(tone(kind)))
        };
        // The next run on a line of its own where the schedule and it do not fit on one.
        let schedule_line = format::schedule_line(row, now, zone);
        let room =
            cx.dialogs.size().width().min(u32::from(cx.width()).saturating_sub(2)).saturating_sub(2 * DIALOG_INSET);
        let schedule_line = match schedule_line.split_once(" · ") {
            Some((schedule, next)) if schedule_line.chars().count() > room as usize => format!("{schedule}\n{next}"),
            _ => schedule_line,
        };
        let schedule_line_rows = schedule_line.lines().count();
        let facts = View::new(app)
            .child(&status)
            .child(&Text::new(app, schedule_line).fg(theme.text.base).wrap(WrapMode::Word));
        let mut more = Vec::new();
        if row.directory != self.directory {
            more.push(tilde(&row.directory));
        }
        if let Some(expires) = format::expires(row, zone).filter(|_| row.status != AutomationStatus::Done) {
            more.push(format!("stops {expires}"));
        }
        if !more.is_empty() {
            facts.add(&Text::new(app, more.join(" · ")).fg(theme.text.muted).wrap(WrapMode::Word));
        }
        let refused_shown = refused.is_some();
        if let Some(refused) = refused {
            facts.add(&Text::new(app, refused).fg(theme.text.feedback.error.base).wrap(WrapMode::Word));
        }
        let content = View::new(app).gap(1).child(&facts);
        // Each body shows as many lines as leave the whole view on one screen, then the full view has the rest.
        let rows = i32::from(app.size().1);
        let most = (rows - rows / 4 - 10).max(3) as usize;
        let width = cx
            .dialogs
            .size()
            .width()
            .min(u32::from(cx.width()).saturating_sub(2))
            .saturating_sub(2 * DIALOG_INSET)
            .max(20) as usize;
        let output = format::output(row);
        let quiet = output.is_none() && row.run_count > 0 && format::run_session(row).is_none();
        let blocks = 1 + usize::from(output.is_some() || quiet);
        let facts_rows = 1 + schedule_line_rows + usize::from(!more.is_empty()) + usize::from(refused_shown);
        let lines = (most.saturating_sub(facts_rows) / blocks).saturating_sub(2).clamp(1, 6);
        let heading = |label: String, total: usize, shown: usize| {
            let text = if total > shown { format!("{label} · {total} lines") } else { label };
            Text::new(app, text).fg(theme.text.muted)
        };
        let mut cut = false;
        let tui = self.tui.upgrade();
        let (label, filetype) = match &row.action {
            AutomationAction::Prompt(prompt) => {
                let to = match &prompt.to {
                    AutomationTarget::Object(target) => {
                        let title = tui.as_ref().and_then(|tui| {
                            tui.data
                                .read(|store| store.session(&target.session).map(crate::dialogs::session_list::title))
                        });
                        title.map_or_else(|| "Prompt to its session".to_owned(), |title| format!("Prompt to “{title}”"))
                    }
                    AutomationTarget::Object2(target) => {
                        format!("Prompt to a new {} subagent each run", target.subagent.as_str())
                    }
                    AutomationTarget::Unknown(_) => "Prompt".to_owned(),
                };
                // Its paragraphs without the blank lines between them, so the lines shown are words.
                let (preview, over) = collapse_dense_command(&prompt.prompt, lines, width);
                cut |= over;
                let total = prompt.prompt.lines().count();
                content.add(
                    &View::new(app).child(&heading(to, total, if over { 0 } else { total })).child(
                        &Text::new(app, preview).fg(theme.text.base).wrap(WrapMode::Word).max_height(lines as u32),
                    ),
                );
                ("Prompt", None)
            }
            AutomationAction::Code(code) => {
                let total = code.code.lines().count();
                // The arguments take a line of their own only where the code shows more than one.
                let args = code.args.as_ref().filter(|_| lines > 1);
                let shown = if args.is_some() { lines.saturating_sub(1).max(1) } else { lines }.min(total);
                let digits = shown.max(1).to_string().len();
                let room = width.saturating_sub(digits + 1).max(1);
                let mut preview = Vec::with_capacity(shown);
                preview.extend(code.code.lines().take(shown).map(|line| select::truncate(line, room)));
                if total > shown
                    && let Some(last) = preview.last_mut()
                {
                    *last = format!("{}…", select::truncate(last, room.saturating_sub(1)).trim_end_matches('…'));
                }
                cut |= total > shown;
                let syntax = opencode_ui::code::syntax_theme(theme);
                let block = View::new(app).child(&heading("Code".to_owned(), total, shown)).child(&guttered(
                    app,
                    theme,
                    &syntax,
                    &preview.join("\n"),
                    "typescript",
                    digits,
                    room,
                ));
                if let Some(args) = args {
                    let (line, over) = args_preview(args, width);
                    cut |= over;
                    block.add(&Text::new(app, line).fg(theme.text.muted).wrap(WrapMode::None));
                }
                content.add(&block);
                ("Code", Some("typescript"))
            }
            AutomationAction::Shell(shell) => {
                let (preview, over, _) = collapse_command(&format!("$ {}", shell.command), 2, width);
                cut |= over;
                content.add(
                    &View::new(app)
                        .child(&Text::new(app, "Shell").fg(theme.text.muted))
                        .child(&Text::new(app, preview).fg(theme.text.base).wrap(WrapMode::Char)),
                );
                ("Command", Some("bash"))
            }
            AutomationAction::Unknown(_) => {
                content.add(&Text::new(app, format!("A {} action", row.action.tag())).fg(theme.text.muted));
                ("Action", None)
            }
        };
        let failed = row.last_outcome == Some(AutomationOutcome::Failed);
        if let Some(output) = output {
            // A shell's log ends with what matters, as the transcript shows it; a script's result or error comes first.
            let shell = matches!(row.action, AutomationAction::Shell(_));
            let output = PreviewLines::new(output);
            let total = output.count();
            let preview = output_preview(&output, shell, lines, width);
            let over = total > lines;
            cut |= over;
            let color = if failed { theme.text.feedback.error.base } else { theme.text.base };
            content.add(
                &View::new(app)
                    .child(&heading("Output".to_owned(), total, if over && !(shell && lines > 1) { 0 } else { total }))
                    .child(&Text::new(app, preview).fg(color).wrap(WrapMode::None).max_height(lines as u32)),
            );
        } else if quiet {
            content.add(
                &View::new(app)
                    .child(&Text::new(app, "Output").fg(theme.text.muted))
                    .child(&Text::new(app, "No output").fg(theme.text.muted)),
            );
        }
        let whole: Option<Rc<dyn Fn()>> = cut.then(|| {
            // Keep the displayed snapshot, but materialize its full output only when the key is pressed.
            // The full view holds the automations while it is open: it replaces the dialog that did.
            let (dialog, id, row) = (self.clone(), id.clone(), row.clone());
            let tui = self.tui.clone();
            Rc::new(move || {
                let Some(tui) = tui.upgrade() else { return };
                let given = execute::Given {
                    title: row.name.clone(),
                    status: format::last_line(&row, now, zone).0,
                    label,
                    filetype,
                    body: detail_body(&row.action),
                    output: format::output(&row).map(str::to_owned),
                    failed,
                };
                let (dialog, id) = (dialog.clone(), id.clone());
                let back: Rc<dyn Fn()> = Rc::new(move || dialog.open(&id));
                let app = tui.app.clone();
                app.defer(move |_| execute::show_given(&tui, given, back));
            }) as Rc<dyn Fn()>
        });
        let scroll = cx.scroll_box().scrollbars(false).max_height(most as u32);
        scroll.content_view().min_height(0);
        scroll.add(&content);
        // An action draws the view again; it keeps its place, as the error details keep theirs through a rebuild. A new
        // box clamps a move to its last layout, so the place is restored once its content is laid out.
        let pending = Rc::new(Cell::new(self.scrolled.take().filter(|(open, _)| *open == id).map(|(_, y)| y)));
        let (restore, moved) = (pending.clone(), scroll.clone());
        scroll.content_view().on_resize(move |_, _| {
            if let Some(y) = restore.take() {
                moved.scroll_to(0.0, y);
            }
        });
        let (kept, open, saved) = (scroll.clone(), id.clone(), weak.clone());
        cx.on_close(Disposer::new(move || {
            if let Some(dialog) = saved.upgrade() {
                let y = pending.get().unwrap_or(kept.scroll_position().1);
                dialog.scrolled.replace(Some((open, y)));
            }
        }));
        // The keys that apply, as the footer lists them and the layer binds them.
        let offered = format::offered(row);
        let session = format::run_session(row);
        let run = |act: Act| -> Rc<dyn Fn()> {
            let (weak, id) = (weak.clone(), id.clone());
            Rc::new(move || {
                if let Some(dialog) = weak.upgrade() {
                    dialog.act(&id, act);
                }
            })
        };
        let leave = |text: Option<String>, session: Option<String>| -> Rc<dyn Fn()> {
            let tui = weak.upgrade().map(|dialog| dialog.tui.clone()).unwrap_or_default();
            Rc::new(move || {
                let (text, session) = (text.clone(), session.clone());
                if let Some(tui) = tui.upgrade() {
                    tui.app.defer(bind!(tui, |tui, _| {
                        if let Some(text) = text.clone() {
                            draft(&tui, text);
                        }
                        if let Some(session) = session.clone() {
                            tui.dialogs.clear();
                            tui.show_session(SessionID(session));
                        }
                    }));
                }
            })
        };
        // Short titles where the dialog is narrow, so the keys keep to one row.
        let narrow = cx.width() < 80;
        let title = |long: &str, short: &str| (if narrow { short } else { long }).to_owned();
        let mut keys: Vec<Key> = Vec::new();
        if failed {
            keys.push(("f", title("fix in session", "fix"), leave(Some(format::fix_prompt(row)), None), None, true));
        }
        if let Some(whole) = whole {
            keys.push(("v", title("show all", "all"), whole, None, true));
        }
        if let Some(session) = session {
            keys.push(("o", title("open session", "open"), leave(None, Some(session)), None, true));
        }
        if offered.run && !running {
            keys.push(("ctrl+r", title("run now", "run"), run(Act::Run), None, false));
        }
        if offered.pause || offered.resume {
            keys.push((
                "space",
                (if offered.resume { "resume" } else { "pause" }).to_owned(),
                run(Act::Toggle),
                None,
                false,
            ));
        }
        if armed {
            let color = Some(theme.text.action.destructive.base);
            keys.push(("ctrl+d", title("press ctrl+d again to delete", "confirm"), run(Act::Delete), color, false));
        } else {
            keys.push(("ctrl+d", "delete".to_owned(), run(Act::Delete), None, false));
        }
        let group = |elsewhere: bool| -> Vec<FooterAction> {
            keys.iter()
                .filter(|key| key.4 == elsewhere)
                .map(|(key, title, run, color, _)| {
                    let run = run.clone();
                    FooterAction {
                        color: *color,
                        ..FooterAction::new(title.clone()).key(*key).on_trigger(move || run())
                    }
                })
                .collect()
        };
        let foot = footer(cx, FooterProps { secondary: group(true), primary: group(false), ..FooterProps::default() });

        let mut commands: Vec<TuiCommand> = keys
            .into_iter()
            .map(|(key, title, run, _, _)| TuiCommand::inline(key, move |_, _| run()).title(title).group("Dialog"))
            .collect();
        let escape = TuiCommand::inline("escape", move |_, _| back()).title("Back").group("Dialog");
        let [up, down, previous, next] = super::scroll_steps(&scroll, ["up", "down"], "Dialog", || 10.0);
        commands.extend([escape, up, down, previous, next]);
        cx.layer(KeymapLayer::new(commands));
        self.follow_resize(cx);
        layout_view(cx, &head, &View::new(app).child(&scroll), Some(&foot), DIALOG_INSET, 1)
    }
}

/// A row's text in `text` cells: the name padded to its column, then the schedule (from 76 cells) and the last run in
/// their columns with the next run at the right; below 43 cells only one cell at the right, where a failure or a skip
/// says more than the next run.
#[derive(Debug)]
struct Cells {
    name: String,
    search: String,
    /// The columns after the name, each padded to its width.
    middle: Vec<(String, Tone)>,
    right: Option<(String, Tone)>,
}

fn output_preview(output: &PreviewLines<'_>, shell: bool, lines: usize, width: usize) -> String {
    if shell && lines == 1 {
        // The selected line can be large; copy only its displayed prefix.
        let line = output.as_str().lines().rev().find(|line| !line.trim().is_empty()).unwrap_or_default();
        return select::truncate(line, width);
    }
    let preview = if shell {
        output.tail(lines, lines * width).0
    } else {
        collapse_tool_output(output.as_str(), lines, lines * width).0
    };
    preview.lines().map(|line| select::truncate(line, width)).collect::<Vec<_>>().join("\n")
}

/// A borrowed projection of the visible prefix; never used for execution or full details.
struct PreviewValue<'a>(&'a Value, usize);

impl serde::Serialize for PreviewValue<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            Value::String(text) => serializer.serialize_str(preview_prefix(text, self.1)),
            Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&PreviewValue(item, self.1))?;
                }
                seq.end()
            }
            Value::Object(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(preview_prefix(key, self.1), &PreviewValue(value, self.1))?;
                }
                map.end()
            }
            other => other.serialize(serializer),
        }
    }
}

// At most three bytes are lost at this boundary. With a 4*(width+1) prefix there
// are still enough characters to decide clipping. JSON escaping can only add characters.
fn preview_prefix(text: &str, cap: usize) -> &str {
    &text[..text.floor_char_boundary(cap.min(text.len()))]
}

fn args_preview(args: &Value, width: usize) -> (String, bool) {
    const PREFIX: &str = "args ";
    let cap = 4 * (width + 1);
    let mut bytes = vec![0; cap.max(PREFIX.len())];
    bytes[..PREFIX.len()].copy_from_slice(PREFIX.as_bytes());
    let mut writer = std::io::Cursor::new(bytes.as_mut_slice());
    writer.set_position(PREFIX.len() as u64);
    let written = serde_json::to_writer(&mut writer, &PreviewValue(args, cap));
    let len = writer.position() as usize;
    let line = if written.is_ok() || written.is_err_and(|error| error.is_io() && len == bytes.len()) {
        let prefix = &bytes[..len];
        match std::str::from_utf8(prefix) {
            Ok(line) => line,
            Err(error) => std::str::from_utf8(&prefix[..error.valid_up_to()]).unwrap_or_default(),
        }
    } else {
        PREFIX
    };
    (select::truncate(line, width), line.chars().nth(width).is_some())
}

/// Materialize the full action when the open-details control is activated.
fn detail_body(action: &AutomationAction) -> String {
    match action {
        AutomationAction::Prompt(prompt) => prompt.prompt.clone(),
        AutomationAction::Code(code) => match &code.args {
            Some(args) => {
                format!("{}\n\n// args: {}", code.code.trim_end(), serde_json::to_string(args).unwrap_or_default())
            }
            None => code.code.clone(),
        },
        AutomationAction::Shell(shell) => shell.command.clone(),
        AutomationAction::Unknown(_) => String::new(),
    }
}

fn cells(row: &AutomationInfo, text: usize, now: f64, zone: Zone) -> Cells {
    let last = format::last_run(row, now, zone);
    let next = format::next_run(row, now, zone);
    let wide = text >= 56 + 20;
    let middle = !wide && text >= 29 + 14;
    let name_width = if wide {
        text - 56
    } else if middle {
        text - 29
    } else {
        text.saturating_sub(LAST + 1)
    };
    // Cut to leave two cells before the next column.
    let padded = |text: &str, width: usize| format!("{:<width$}", cut(text, width.saturating_sub(2)));
    let name = padded(&row.name, name_width);
    let (schedule, shorter) = format::row_schedule(row, zone, wide.then_some(SCHEDULE - 2));
    let search = format!("{} {schedule}", row.name);
    if !wide && !middle {
        let (cell, tone) = match last {
            Some((text, tone)) if tone != Tone::Plain => (text, tone),
            _ => (next, Tone::Plain),
        };
        let right = (!cell.is_empty()).then(|| (format!("{:>LAST$}", cut(&cell, LAST)), tone));
        return Cells { name, search, middle: Vec::new(), right };
    }
    let (last, tone) = last.unwrap_or((String::new(), Tone::Plain));
    let mut columns = Vec::new();
    if wide {
        columns.push((padded(shorter.as_deref().unwrap_or(&schedule), SCHEDULE), Tone::Plain));
    }
    columns.push((format!("{:>LAST$}", cut(&last, LAST)), tone));
    let right = (!next.is_empty()).then(|| (format!("{next:>NEXT$}"), Tone::Plain));
    Cells { name, search, middle: columns, right }
}

/// A key of the open automation: its key, its footer title, what it runs, the title's color when not the default, and
/// whether it goes somewhere else (the footer's left group) rather than acting on the automation.
type Key = (&'static str, String, Rc<dyn Fn()>, Option<Color>, bool);

/// The dialog's size: the widest from 120 columns, so long names show more.
fn size(tui: &Tui) -> DialogSize {
    if tui.app.size().0 >= 120 { DialogSize::XLarge } else { DialogSize::Large }
}

fn tone_color(theme: &Theme, tone: Tone) -> Option<Color> {
    match tone {
        Tone::Plain => None,
        Tone::Warning => Some(theme.text.feedback.warning.base),
        Tone::Error => Some(theme.text.feedback.error.base),
    }
}

/// Closes the dialog for a new home prompt holding `text`, unsent, as the error details' investigate does.
fn draft(tui: &Tui, text: String) {
    tui.dialogs.clear();
    let location = crate::features::location::current(tui);
    crate::features::location::navigate_home(tui, location);
    let composer = tui.prompt.current.borrow().upgrade();
    if let Some(composer) = composer {
        let mut value = opencode_local::jsonl::empty_prompt();
        value["text"] = Value::String(text);
        composer.history.reset();
        composer.restore(value);
        composer.textarea.set_cursor_offset(u32::MAX);
    }
}

/// `directory` with the home directory as `~`.
fn tilde(directory: &str) -> String {
    let home = std::env::home_dir();
    match home.as_deref().and_then(|home| std::path::Path::new(directory).strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => directory.to_owned(),
    }
}

/// `text` cut to `width` characters, the last a `…` with no space before it.
fn cut(text: &str, width: usize) -> String {
    let cut = select::truncate(text, width);
    match cut.strip_suffix('…') {
        Some(kept) => format!("{}…", kept.trim_end()),
        None => cut,
    }
}

/// Whether pressing `key` types a character, which a search with text takes.
fn types(key: &str) -> bool {
    key == "space" || key.chars().count() == 1
}

/// The server turns automations off with a 403 whose message says so.
fn disabled(error: &str) -> bool {
    error.contains("Automations are disabled")
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use format::tests::{NOW, automation};
    use opencode_util::rng::SplitMix64;

    #[test]
    fn code_args_preview_matches_full_compact_json_at_utf8_boundaries() {
        let large = "🧭é日\r\n\u{0000}".repeat(2000);
        let cases = [
            serde_json::json!({"a": true, "b": ["some", null, 1.0]}),
            serde_json::json!({"payload": large, "trailing": false}),
            serde_json::json!({(large): ["nested", "unchanged"]}),
        ];
        for args in &cases {
            let full = format!("args {}", serde_json::to_string(args).unwrap());
            for width in [0, 1, 4, 5, 19, 20, 31, 32, 33, 67, 80, 130] {
                assert_eq!(
                    args_preview(args, width),
                    (select::truncate(&full, width), full.chars().count() > width)
                );
            }
        }
    }

    #[test]
    fn detail_snapshot_shares_its_output_until_the_listing_changes() {
        let mut rng = SplitMix64(31);
        let mut row = automation(&mut rng, 7);
        row.last_output = Some("old output\n".repeat(64_000));
        let mut listing = Listing::default();
        listing.accept(Ok(vec![row]));
        let detail = listing.row("aut_7").unwrap().clone();
        let action = listing.row("aut_7").unwrap().clone();
        assert!(Rc::ptr_eq(&detail, &action));
        assert_eq!(detail.last_output.as_ref().unwrap().as_ptr(), action.last_output.as_ref().unwrap().as_ptr());

        let mut changed = automation(&mut rng, 7);
        changed.last_output = Some("new output".to_owned());
        listing.acted("aut_7", Some(changed));
        assert_eq!(listing.row("aut_7").unwrap().last_output.as_deref(), Some("new output"));
        assert!(detail.last_output.as_deref().unwrap().starts_with("old output"));
        listing.acted("aut_7", None);
        assert!(listing.row("aut_7").is_none());
        assert!(detail.last_output.as_deref().unwrap().starts_with("old output"));
    }

    #[test]
    fn a_rows_cells_fill_their_columns_and_fit_the_row_at_any_width() {
        let mut rng = SplitMix64(29);
        for id in 0..3000 {
            let mut row = automation(&mut rng, id);
            row.name = "ab ".repeat(rng.below(50) as usize);
            let text = 30 + rng.below(100) as usize;
            let cells = cells(&row, text, NOW, Zone::Fixed(rng.below(50_400) as i32 - 25_200));
            assert!(cells.search.starts_with(&format!("{} ", row.name)));
            let width = |cell: &str| cell.chars().count();
            let columns: Vec<usize> = cells.middle.iter().map(|(cell, _)| width(cell)).collect();
            let expected: &[usize] = match text {
                76.. => &[SCHEDULE, LAST],
                43.. => &[LAST],
                _ => &[],
            };
            assert_eq!(columns, expected, "{text}: {cells:?}");
            let middle = if columns.is_empty() { 0 } else { 1 + columns.iter().sum::<usize>() };
            let right = cells.right.as_ref().map_or(0, |(cell, _)| 1 + width(cell));
            assert!(width(&cells.name) + middle + right <= text, "{text}: {cells:?}");
        }
    }
}
