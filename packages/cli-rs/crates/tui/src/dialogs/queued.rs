//! Inspect, steer, undo, or delete queued prompts.

use opencode_ui::select::{FooterHint, Group, Select, SelectAction};

use crate::prelude::*;
use crate::routes::session::queued::{self, Action};

pub(crate) fn show(tui: &Tui, view: &Rc<queued::Inner>) {
    let list = Rc::new(List { tui: tui.weak(), view: Rc::downgrade(view), select: RefCell::default() });
    let options = list.options();
    let this = list.clone();
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new("Queued prompts", options.clone());
            props.search_in_title = true;
            props.title_placeholder = Some("Search queued prompts".to_owned());
            props.on_select =
                Some(Rc::new(bind!(this, |list, option: &SelectOption<String>| list.steer(&option.value))));
            let action = |command: &str, title: &str, run: fn(&Rc<List>, &str)| {
                SelectAction::new(
                    command,
                    title,
                    bind!(this, |list, option: &SelectOption<String>| run(&list, &option.value)),
                )
            };
            props.actions = vec![
                action("queued_prompt.delete", "delete", List::delete),
                action("queued_prompt.undo", "undo", List::undo),
            ];
            props.footer_hints =
                vec![FooterHint { title: "steer".to_owned(), label: "enter".to_owned(), group: Some(Group::Primary) }];
            let (view, handle) = select::select(cx, props);
            *this.select.borrow_mut() = Some(handle);
            // The dialog owns the list; handlers hold weak references.
            let list = this.clone();
            cx.on_close(opentui::keymap::Disposer::new(move || {
                list.select.borrow_mut().take();
            }));
            if let Some(tui) = this.tui.upgrade() {
                cx.on_close(tui.follow(&this, |list, _, changes| list.sync(changes)));
            }
            view
        },
        None,
        DialogOptions::default(),
    );
}

struct List {
    tui: Weak<Tui>,
    view: Weak<queued::Inner>,
    select: RefCell<Option<Select<String>>>,
}

impl List {
    fn options(&self) -> Vec<SelectOption<String>> {
        let (Some(tui), Some(view)) = (self.tui.upgrade(), self.view.upgrade()) else { return Vec::new() };
        tui.data.read(|state| {
            let users = queued::users(state, &view.session);
            let count = users.clone().count();
            let mut options = Vec::with_capacity(count);
            options.extend(users.enumerate().map(|(index, user)| {
                SelectOption::new(user.payload.text.clone(), user.id.0.clone()).footer(format!("{} of {count}", index + 1))
            }));
            options
        })
    }

    /// Refreshes the options after each store flush that touched the inbox, while the dialog is open.
    fn sync(&self, changes: &Changes) {
        let Some(view) = self.view.upgrade() else { return };
        if changes.has(&view.session, Touched::PENDING) {
            let select = self.select.borrow().clone();
            if let Some(select) = select {
                select.set_options(self.options());
            }
        }
    }

    /// Enter: steers the prompt and closes the dialog once the server took it.
    fn steer(self: &Rc<Self>, inbox: &str) {
        let (Some(tui), Some(view)) = (self.tui.upgrade(), self.view.upgrade()) else { return };
        let owner = Rc::downgrade(self);
        queued::mutate(&tui, &view.session, Action::Steer, inbox, None, move |tui, steered| {
            if steered {
                Self::close_owned(&owner, tui);
            }
        });
    }

    /// Cancel the prompt and close the dialog if the queue is empty.
    fn delete(self: &Rc<Self>, inbox: &str) {
        let (Some(tui), Some(view)) = (self.tui.upgrade(), self.view.upgrade()) else { return };
        let last = tui.data.read(|state| {
            let mut ids = queued::ids(state, &view.session);
            ids.next().is_some() && ids.next().is_none()
        });
        let owner = Rc::downgrade(self);
        queued::mutate(&tui, &view.session, Action::Cancel, inbox, None, move |tui, cancelled| {
            if cancelled && last {
                Self::close_owned(&owner, tui);
            }
        });
    }

    fn undo(self: &Rc<Self>, inbox: &str) {
        if let (Some(tui), Some(view)) = (self.tui.upgrade(), self.view.upgrade()) {
            let owner = Rc::downgrade(self);
            view.undo(&tui, inbox, move |tui| Self::close_owned(&owner, tui));
        }
    }

    // A theme rebuild installs a new select for this list; dismissal retires the list itself. Neither an
    // unrelated dialog nor a newly opened instance of the same picker belongs to this completion.
    fn close_owned(owner: &Weak<Self>, tui: &Tui) -> bool {
        let open = owner.upgrade().is_some_and(|list| list.select.borrow().is_some());
        if open {
            tui.dialogs.clear();
        }
        open
    }
}
