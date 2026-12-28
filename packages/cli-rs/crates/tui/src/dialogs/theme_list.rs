//! Preview themes while browsing; persist the choice only on Enter.

use opencode_ui::select::select;

use crate::dialogs::settings::{set_path, update};
use crate::prelude::*;

pub fn install(tui: &Rc<Tui>) {
    let command = TuiCommand::new("theme.switch", bind!(tui, |tui, _, _| show(&tui, None)))
        .bind(Bind::Off)
        .title("Switch theme")
        .group("System")
        .palette()
        .slash("themes");
    tui.keymap
        .install("theme list", [KeymapLayer::global(vec![command]), KeymapLayer::default().bindings(["theme.switch"])]);
}

/// `DialogThemeList`, in place of any open dialog. `on_close` returns to the caller (Settings) on Escape and
/// after a pick, instead of closing every dialog.
pub fn show(tui: &Tui, on_close: Option<Rc<dyn Fn()>>) {
    let list = Rc::new(List {
        tui: tui.weak(),
        initial: tui.theme.borrow().selected().to_owned(),
        on_close,
        confirmed: Cell::new(false),
    });
    list.open();
}

struct List {
    tui: Weak<Tui>,
    /// The theme the dialog opened with, restored unless a theme is picked.
    initial: String,
    on_close: Option<Rc<dyn Fn()>>,
    confirmed: Cell<bool>,
}

impl List {
    fn open(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let list = self.clone();
        // The theme names in `localeCompare` base order.
        let mut names = tui.theme.borrow().names();
        names.sort_by(|left, right| compare_theme_names(left, right));
        let rows: Vec<_> = names.into_iter().map(|name| SelectOption::new(name.clone(), name)).collect();
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Themes", rows.clone());
                props.search_in_title = true;
                props.title_placeholder = Some("Search themes".to_owned());
                props.current = Some(list.initial.clone());
                props.on_move = Some(Rc::new({
                    let list = Rc::downgrade(&list);
                    bind!(list, |list, option| list.preview(&option.value))
                }));
                props.on_select = Some(Rc::new({
                    let list = Rc::downgrade(&list);
                    bind!(list, |list, option| list.pick(&option.value))
                }));
                props.on_filter = Some(Rc::new({
                    let list = Rc::downgrade(&list);
                    bind!(list, |list, query: &str| {
                        // The select moves to the first match itself; on_move already previews it.
                        if query.is_empty() {
                            list.preview(&list.initial);
                        }
                    })
                }));
                props.on_cancel = list.on_close.clone();
                let (view, _) = select(cx, props);
                // The dialog owns the list; its callbacks hold weak references.
                let owner = list.clone();
                cx.on_dismiss(move || owner.closed());
                view
            },
            None,
            DialogOptions::default(),
        );
    }

    /// `themes.set(name)` without the write.
    fn preview(&self, name: &str) {
        let Some(tui) = self.tui.upgrade() else { return };
        if tui.theme.borrow().selected() == name {
            return;
        }
        tui.theme.borrow_mut().config_name(name);
        tui.theme_changed();
    }

    fn pick(self: &Rc<Self>, name: &str) {
        let Some(tui) = self.tui.upgrade() else { return };
        self.confirmed.set(true);
        if tui.theme.borrow().selected() != name {
            tui.theme.borrow_mut().config_name(name);
            tui.theme_changed();
        }
        let name = Value::from(name);
        update(&tui, move |draft| set_path(draft, &["theme", "name"], name));
        match &self.on_close {
            Some(on_close) => on_close(),
            None => tui.dialogs.clear(),
        }
    }

    /// Restore the opening theme on cancel.
    fn closed(&self) {
        if self.confirmed.get() {
            return;
        }
        let Some(tui) = self.tui.upgrade() else { return };
        if tui.theme.borrow().selected() == self.initial {
            return;
        }
        tui.theme.borrow_mut().config_name(&self.initial);
        tui.theme_changed();
    }
}

fn compare_theme_names(left: &str, right: &str) -> std::cmp::Ordering {
    for (a, b) in left.bytes().zip(right.bytes()) {
        if !(a | b).is_ascii() {
            // Unicode lowercasing can be contextual (e.g. Greek sigma).
            return left.to_lowercase().cmp(&right.to_lowercase());
        }
        let order = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
        if !order.is_eq() {
            return order;
        }
    }
    // One string ended in the identical ASCII prefix; lowercase does not
    // erase the other string's remaining characters.
    left.len().cmp(&right.len())
}
