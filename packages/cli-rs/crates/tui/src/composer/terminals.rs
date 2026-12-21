//! Terminal picker for the current session.

use super::{Inner, Page, Row, RowState, Tab};
use opencode_api::generated::PersistentPtyInfo;

use crate::prelude::*;

#[derive(Default)]
pub(super) struct State {
    entries: Vec<PersistentPtyInfo>,
    visible: Option<String>,
    /// An index into the entries and the "+ New terminal" row after them.
    selected: Option<usize>,
    offset: usize,
    /// Inactive updates keep the entries, but reopening resets the selection.
    was_active: bool,
}

pub(super) fn update(inner: &Rc<Inner>, tui: &Tui) {
    let session = &inner.session.0;
    let entries = tui.terminals.list(session);
    let visible = crate::frame::terminal_shown(tui).then(|| tui.terminals.selected(session)).flatten();
    let mut state = inner.terminals.borrow_mut();
    let active = inner.is_active(Tab::Terminals);
    let reset = active
        && (!state.was_active
            || state.visible != visible
            || !state.entries.iter().map(|terminal| &terminal.id.0).eq(entries.iter().map(|terminal| &terminal.id.0)));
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

fn select(inner: &Rc<Inner>, tui: &Tui) {
    let terminal = {
        let state = inner.terminals.borrow();
        let Some(index) = state.selected else { return };
        state.entries.get(index).map(|terminal| terminal.id.0.clone())
    };
    let session: SessionID = inner.session.clone();
    inner.close(tui);
    match terminal {
        Some(id) => crate::terminal::select(tui, &session.0, Some(&id), true),
        None => crate::terminal::create(tui, &session, true, |_, _| {}),
    }
}

impl State {
    fn visible_rows(&self) -> std::ops::Range<usize> {
        super::window(self.entries.len() + 1, self.offset)
    }

    pub(super) fn point(&mut self, slot: usize) -> super::Hit {
        super::point(self.visible_rows(), slot, &mut self.selected)
    }
}

pub(super) fn click(inner: &Rc<Inner>, tui: &Tui, slot: usize) {
    {
        let mut state = inner.terminals.borrow_mut();
        if state.point(slot) == super::Hit::Outside {
            return;
        }
    }
    tui.app.defer(bind!(inner, |inner, _| {
        if let Some(tui) = inner.tui.upgrade() {
            select(&inner, &tui);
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
