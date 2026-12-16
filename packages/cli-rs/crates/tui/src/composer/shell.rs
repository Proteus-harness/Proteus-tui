//! Shell tab and its output dialog.

use super::{Inner, Page, Row, RowState, Tab};
use opencode_api::generated::{LocationQueryInput, SessionMessageShellStatus, ShellRemoveInput};
use opencode_store::Shell;

use crate::prelude::*;

#[derive(Default)]
pub(super) struct State {
    entries: Vec<Shell>,
    selected: usize,
    offset: usize,
}

impl State {
    fn visible_rows(&self) -> std::ops::Range<usize> {
        super::window(self.entries.len(), self.offset)
    }

    pub(super) fn point(&mut self, slot: usize) -> super::Hit {
        super::point(self.visible_rows(), slot, &mut self.selected)
    }

    fn settle(&mut self) {
        if self.selected >= self.entries.len() {
            self.selected = self.entries.len().saturating_sub(1);
        }
        let height = self.entries.len().min(super::ROWS) as isize;
        let y = self.selected as isize - self.offset as isize;
        if y >= height || y < 0 {
            self.offset = super::clamp_offset(self.offset as isize + y - height / 2, self.entries.len());
        }
    }
}

pub(super) fn update(inner: &Rc<Inner>, tui: &Tui) {
    let entries = tui.data.read(|state| {
        state
            .session_shells(&inner.session)
            .into_iter()
            .filter(|shell| shell.info.status == SessionMessageShellStatus::Running)
            .cloned()
            .collect()
    });
    let mut state = inner.shell.borrow_mut();
    state.entries = entries;
    if inner.is_active(Tab::Shell) {
        state.settle();
    }
}

pub(super) fn commands(inner: &Rc<Inner>) -> Vec<TuiCommand> {
    vec![
        inner.command("composer.shell.up", "Previous shell", |inner, tui| {
            {
                let mut state = inner.shell.borrow_mut();
                if state.selected == 0 {
                    drop(state);
                    inner.close(tui);
                    return;
                }
                state.selected -= 1;
                state.settle();
            }
            inner.refresh(tui);
        }),
        inner.command("composer.shell.down", "Next shell", |inner, tui| {
            {
                let mut state = inner.shell.borrow_mut();
                if state.entries.is_empty() {
                    return;
                }
                state.selected = (state.selected + 1) % state.entries.len();
                state.settle();
            }
            inner.refresh(tui);
        }),
        inner.command("composer.shell.select", "View shell output", |inner, tui| open(inner, tui)),
        inner.command("composer.shell.kill", "Kill shell command", |inner, tui| {
            let Some(shell) = selected(inner) else { return };
            let client = tui.data.client().clone();
            tui.app.runtime().spawn(async move {
                let input = ShellRemoveInput {
                    id: shell.info.id,
                    location: Some(LocationQueryInput { directory: Some(shell.location.directory) }),
                };
                if let Err(error) = client.shell_remove(&input).await {
                    log::warn!("failed to kill the shell command: {error}");
                }
            });
        }),
    ]
}

fn selected(inner: &Inner) -> Option<Shell> {
    let state = inner.shell.borrow();
    state.entries.get(state.selected).cloned()
}

fn open(inner: &Inner, tui: &Tui) {
    if let Some(shell) = selected(inner) {
        crate::dialogs::shell_output::show(tui, shell.info, shell.location);
    }
}

pub(super) fn click(inner: &Rc<Inner>, tui: &Tui, slot: usize) {
    {
        let mut state = inner.shell.borrow_mut();
        if state.point(slot) == super::Hit::Outside {
            return;
        }
    }
    tui.app.defer(bind!(inner, |inner, _| {
        if let Some(tui) = inner.tui.upgrade() {
            open(&inner, &tui);
        }
    }));
}

pub(super) fn page(inner: &Rc<Inner>, tui: &Tui) -> Page {
    let state = inner.shell.borrow();
    let empty = state.entries.is_empty().then(|| " No shell commands".to_owned());
    let rows = state
        .visible_rows()
        .map(|index| {
            let command = state.entries[index].info.command.split('\n').next().unwrap_or_default();
            Row {
                state: if index == state.selected { RowState::Focused } else { RowState::Base },
                text: command.to_owned(),
                status: None,
                clickable: true,
            }
        })
        .collect();
    let has_selection = state.entries.get(state.selected).is_some();
    drop(state);
    let hints = if !has_selection {
        Vec::new()
    } else {
        vec![
            ("output".to_owned(), tui.keymap.shortcut("composer.shell.select").unwrap_or_default()),
            ("kill".to_owned(), tui.keymap.shortcut("composer.shell.kill").unwrap_or_default()),
        ]
    };
    Page { empty, rows, hints }
}
