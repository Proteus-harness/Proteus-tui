//! Inspect, steer, undo, or delete queued prompts.

use opencode_ui::select::{FooterHint, Group, Select, SelectAction};

use crate::prelude::*;
use crate::routes::session::queued::{self, Action};

pub(crate) fn show(tui: &Tui, view: &Rc<queued::Inner>) {
    // A large picker benefits from sharing its full titles across filters.
    // Keep the ordinary owned path for small queues.
    let shared = tui.data.read(|state| {
        queued::users(state, &view.session).map(|user| user.payload.text.len()).sum::<usize>() >= 128 * 1024
    });
    let list = Rc::new(List {
        tui: tui.weak(),
        view: Rc::downgrade(view),
        select: RefCell::default(),
        options: RefCell::default(),
    });
    let this = list.clone();
    tui.dialogs.replace(
        move |cx| {
            // Filtering asks the provider again; do not let it resurrect the opening snapshot.
            let weak = Rc::downgrade(&this);
            let owned = weak.clone();
            let mut props = SelectProps::dynamic(
                "Queued prompts",
                Rc::new(move |_| owned.upgrade().map_or_else(Vec::new, |list| list.options())),
            );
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
            let (view, handle) = if shared {
                select::select_shared_dynamic(
                    cx,
                    props,
                    Rc::new(move |_| weak.upgrade().map_or_else(Rc::default, |list| list.shared_options())),
                )
            } else {
                select::select(cx, props)
            };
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
    options: RefCell<Option<(Option<u64>, Weak<Vec<SelectOption<String>>>)>>,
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

    fn shared_options(&self) -> Rc<Vec<SelectOption<String>>> {
        let (Some(tui), Some(view)) = (self.tui.upgrade(), self.view.upgrade()) else { return Rc::default() };
        let revision = tui.data.flushed_revision();
        let mut cache = self.options.borrow_mut();
        if let Some((Some(previous), options)) = cache.as_ref()
            && revision == Some(*previous)
            && let Some(options) = options.upgrade()
        {
            return options;
        }
        tui.data.read(|state| {
            let users = queued::users(state, &view.session);
            let count = users.clone().count();
            if let Some((previous, options)) = cache.as_mut()
                && let Some(options) = options.upgrade()
                && count == options.len()
                && users.clone().zip(options.iter()).all(|(user, option)| {
                    user.id.0 == option.value && user.payload.text == option.title
                })
            {
                *previous = revision;
                return options;
            }
            let options: Rc<Vec<_>> = Rc::new(users.enumerate().map(|(index, user)| {
                SelectOption::new(user.payload.text.clone(), user.id.0.clone()).footer(format!("{} of {count}", index + 1))
            }).collect());
            *cache = Some((revision, Rc::downgrade(&options)));
            options
        })
    }

    /// Refreshes the options after each store flush that touched the inbox, while the dialog is open.
    fn sync(&self, changes: &Changes) {
        let Some(view) = self.view.upgrade() else { return };
        if changes.has(&view.session, Touched::PENDING) {
            let select = self.select.borrow().clone();
            if let Some(select) = select {
                select.reload();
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
        let owner = Rc::downgrade(self);
        let (session, removed) = (view.session.clone(), inbox.to_owned());
        queued::mutate(&tui, &view.session, Action::Cancel, inbox, None, move |tui, cancelled| {
            // The store can change during the request, and the HTTP response can precede the inbox event.
            if cancelled && tui.data.read(|state| queued::ids(state, &session).all(|id| id == removed)) {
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
