//! Terminal picker for the current session.

use super::{Inner, Page, Row, RowState, Tab};
use opencode_api::generated::PersistentPtyInfo;

use crate::prelude::*;

#[derive(Default)]
pub(super) struct State {
    entries: Rc<Vec<PersistentPtyInfo>>,
    visible: Option<String>,
    /// An index into the entries and the "+ New terminal" row after them.
    selected: Option<usize>,
    offset: usize,
    /// Inactive updates keep the entries, but reopening resets the selection.
    was_active: bool,
}

pub(super) fn update(inner: &Rc<Inner>, tui: &Tui) {
    let session = &inner.session.0;
    let entries = tui.terminals.list_snapshot(session);
    let visible = crate::frame::terminal_shown(tui).then(|| tui.terminals.selected(session)).flatten();
    let mut state = inner.terminals.borrow_mut();
    let active = inner.is_active(Tab::Terminals);
    let reset = active
        && (!state.was_active
            || state.visible != visible
            || (!Rc::ptr_eq(&state.entries, &entries)
                && !state.entries.iter().map(|terminal| &terminal.id.0).eq(entries.iter().map(|terminal| &terminal.id.0))));
    state.entries = entries;
    state.visible = visible;
    state.was_active = active;
    if reset {
        state.selected = state.entries.iter().position(|terminal| Some(&terminal.id.0) == state.visible.as_ref());
        state.offset = 0;
    }
    if active {
        state.offset =
            state.selected.map_or(0, |selected| super::settle_offset(state.entries.len() + 1, state.offset, selected));
    }
}

pub(super) fn commands(inner: &Rc<Inner>) -> Vec<TuiCommand> {
    vec![
        inner.command("composer.terminal.up", "Previous terminal", |inner, tui| {
            {
                let mut state = inner.terminals.borrow_mut();
                let len = state.entries.len();
                state.selected = Some((state.selected.unwrap_or(0) + len) % (len + 1));
            }
            inner.refresh(tui);
        }),
        inner.command("composer.terminal.down", "Next terminal", |inner, tui| {
            {
                let mut state = inner.terminals.borrow_mut();
                let len = state.entries.len();
                state.selected = Some(state.selected.map_or(0, |index| index + 1) % (len + 1));
            }
            inner.refresh(tui);
        }),
        inner.command("composer.terminal.select", "Select terminal", select),
    ]
}

enum Target {
    Existing(String),
    New,
}

fn select(inner: &Rc<Inner>, tui: &Tui) {
    let target = inner.terminals.borrow().target();
    if let Some(target) = target {
        activate(inner, tui, target);
    }
}

fn activate(inner: &Rc<Inner>, tui: &Tui, target: Target) {
    let session = inner.session.clone();
    if let Target::Existing(id) = &target
        && !tui.terminals.list_snapshot(&session.0).iter().any(|terminal| terminal.id.0 == *id)
    {
        // A vanished row is not the command to create a new terminal.
        return;
    }
    inner.close(tui);
    match target {
        Target::Existing(id) => crate::terminal::select(tui, &session.0, Some(&id), true),
        Target::New => crate::terminal::create(tui, &session, true, |_, _| {}),
    }
}

impl State {
    fn target(&self) -> Option<Target> {
        let index = self.selected?;
        if index == self.entries.len() {
            Some(Target::New)
        } else {
            self.entries.get(index).map(|terminal| Target::Existing(terminal.id.0.clone()))
        }
    }

    fn visible_rows(&self) -> std::ops::Range<usize> {
        super::window(self.entries.len() + 1, self.offset)
    }

    pub(super) fn point(&mut self, slot: usize) -> super::Hit {
        super::point(self.visible_rows(), slot, &mut self.selected)
    }
}

pub(super) fn click(inner: &Rc<Inner>, tui: &Tui, slot: usize) {
    let target = {
        let mut state = inner.terminals.borrow_mut();
        if state.point(slot) == super::Hit::Outside {
            return;
        }
        state.target()
    };
    let Some(target) = target else { return };
    // The list or hovered index can change before this runs. Keep the clicked action, not its position.
    tui.app.defer(bind!(inner, |inner, _| {
        if inner.is_active(Tab::Terminals)
            && let Some(tui) = inner.tui.upgrade()
        {
            activate(&inner, &tui, target);
        }
    }));
}

pub(super) fn page(inner: &Rc<Inner>, _tui: &Tui) -> Page {
    let state = inner.terminals.borrow();
    let rows = state
        .visible_rows()
        .map(|index| {
            let terminal = state.entries.get(index);
            let current = terminal.is_some_and(|terminal| Some(&terminal.id.0) == state.visible.as_ref());
            let state = if Some(index) == state.selected {
                RowState::Focused
            } else if current {
                RowState::Selected
            } else {
                RowState::Base
            };
            let text = match terminal {
                Some(terminal) => terminal.foreground_process.clone().unwrap_or_else(|| terminal.title.clone()),
                None => "+ New terminal".to_owned(),
            };
            Row { state, text, status: None, clickable: true }
        })
        .collect();
    Page { empty: None, rows, hints: Vec::new() }
}
