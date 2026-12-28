//! Restore or delete stashed prompts.

use opencode_ui::select::{Select, SelectAction};
use opencode_util::time::Zone;

use crate::prelude::*;
use crate::prompt::stash::Entry;

pub type OnSelect = Rc<dyn Fn(&Value)>;

pub fn show(tui: &Tui, on_select: OnSelect) {
    let list = Rc::new(List { tui: tui.weak(), select: RefCell::new(None), to_delete: RefCell::new(None) });
    let built = list.clone();
    tui.dialogs.replace(
        move |cx| {
            let list = built.clone();
            let weak = Rc::downgrade(&list);
            let mut props = SelectProps::new("Stash", list.options());
            props.on_move = Some(Rc::new(bind!(weak, |list, _: &SelectOption<Entry>| {
                if list.to_delete.take().is_some() {
                    list.refresh_later();
                }
            })));
            props.on_select = Some(Rc::new({
                let on_select = on_select.clone();
                bind!(weak, |list, option: &SelectOption<Entry>| {
                    let Some(tui) = list.tui.upgrade() else { return };
                    let entry = option.value.clone();
                    let on_select = on_select.clone();
                    tui.app.defer(bind!(list, |list, _| {
                        if list.select.borrow().is_none() {
                            return;
                        }
                        let Some(tui) = list.tui.upgrade() else { return };
                        if let Some(entry) = tui.prompt.stash.take_entry(&entry) {
                            on_select(&entry);
                            tui.dialogs.clear();
                        }
                    }));
                })
            }));
            props.actions = vec![SelectAction::new(
                "stash.delete",
                "delete",
                bind!(weak, |list, option: &SelectOption<Entry>| list.delete(&option.value)),
            )];
            let (view, select) = select::select(cx, props);
            *list.select.borrow_mut() = Some(select);
            cx.on_close(opentui::keymap::Disposer::new(move || {
                list.select.borrow_mut().take();
            }));
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium),
    );
}

struct List {
    tui: Weak<Tui>,
    select: RefCell<Option<Select<Entry>>>,
    /// The entry the first delete press marked.
    to_delete: RefCell<Option<Entry>>,
}

impl List {
    fn options(&self) -> Vec<SelectOption<Entry>> {
        let Some(tui) = self.tui.upgrade() else { return Vec::new() };
        let theme = tui.page().surface(opencode_ui::theme::Surface::Dialog);
        let key = tui.keymap.shortcut("stash.delete").unwrap_or_default();
        let now = crate::dialogs::session_list::now_ms();
        let deleting = self.to_delete.borrow();
        tui.prompt.stash.read(|entries| {
            entries
                .iter()
                .rev()
                .map(|entry| {
                    let confirming = deleting.as_ref().is_some_and(|marked| marked.same(entry));
                    let value = entry.value();
                    let text = value["prompt"]["text"].as_str().unwrap_or_default();
                    let lines = line_count(text);
                    let title = if confirming { format!("Press {key} again to confirm") } else { preview(text, lines) };
                    let mut option = SelectOption::new(title, entry.clone())
                        .description(relative_time(value["timestamp"].as_f64().unwrap_or(0.0), now));
                    if lines > 1 {
                        option.footer = Some(format!("~{lines} lines"));
                    }
                    if confirming {
                        option.bg = Some(theme.background.action.destructive.focused);
                        option.fg = Some(theme.text.action.destructive.focused);
                    }
                    option
                })
                .collect()
        })
    }

    fn delete(self: &Rc<Self>, selected: &Entry) {
        let Some(tui) = self.tui.upgrade() else { return };
        let marked = self.to_delete.take();
        if marked.as_ref().is_some_and(|marked| marked.same(selected)) {
            tui.prompt.stash.take_entry(selected);
        } else if tui.prompt.stash.read(|entries| entries.contains(selected)) {
            self.to_delete.replace(Some(selected.clone()));
        }
        self.refresh_later();
    }

    /// Refreshes after the current select handler returns.
    fn refresh_later(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        tui.app.defer(bind!(self, |list, _| {
            let select = list.select.borrow().clone();
            if let Some(select) = select {
                select.set_options(list.options());
            }
        }));
    }
}

/// `getStashPreview`: the first line, trimmed, at most 50 characters.
fn preview(text: &str, lines: usize) -> String {
    let first = if lines == 1 { text } else { text.split('\n').next().unwrap_or_default() };
    select::truncate(first.trim(), 50)
}

fn line_count(text: &str) -> usize {
    // The picker needs a count, not the individual match positions.
    memchr::memchr_iter(b'\n', text.as_bytes()).count() + 1
}

fn relative_time(timestamp: f64, now: f64) -> String {
    let seconds = ((now - timestamp) / 1000.0).floor();
    let minutes = (seconds / 60.0).floor();
    let hours = (minutes / 60.0).floor();
    let days = (hours / 24.0).floor();
    if seconds < 60.0 {
        return "just now".to_owned();
    }
    if minutes < 60.0 {
        return format!("{minutes}m ago");
    }
    if hours < 24.0 {
        return format!("{hours}h ago");
    }
    if days < 7.0 {
        return format!("{days}d ago");
    }
    datetime(timestamp)
}

fn datetime(timestamp: f64) -> String {
    let date = Zone::Local.at(timestamp as i64).map(|date| date.numeric_date()).unwrap_or_default();
    format!("{} · {date}", crate::dialogs::timeline::time(timestamp))
}

#[cfg(test)]
mod tests {
    use super::{line_count, preview};

    #[test]
    fn stash_count_counts_only_lf_and_keeps_the_final_empty_line() {
        for (text, lines, title) in [
            ("", 1, ""),
            ("  a\rb  ", 1, "a\rb"),
            ("\n", 2, ""),
            ("   末 🧭 \r\n next\n", 3, "末 🧭"),
            ("a\u{2028}b", 1, "a\u{2028}b"),
        ] {
            assert_eq!(line_count(text), lines);
            assert_eq!(preview(text, lines), title);
        }
        let wide = format!("  {}\r\n{}", "漢".repeat(60), "x\n\n".repeat(8192));
        assert_eq!(line_count(&wide), 16386);
        assert_eq!(preview(&wide, line_count(&wide)), format!("{}…", "漢".repeat(49)));
        let single = format!("  {}  ", "x".repeat(8192));
        assert_eq!(line_count(&single), 1);
        assert_eq!(preview(&single, line_count(&single)), format!("{}…", "x".repeat(49)));
    }
}
