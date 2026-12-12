//! Lists commands reachable from the active keymap.

use crate::dialog::{DIALOG_LIST_INSET, DialogCx, DialogKeymap, Dialogs};
use crate::keymap::COMMAND_PALETTE_COMMAND;
use crate::select::{Select, SelectOption, SelectProps, select};
use opentui::prelude::*;
use std::rc::Rc;

/// Runs a picked command by its id, in place of dispatching it at once.
pub type Run = Rc<dyn Fn(&str)>;

/// The palette's rows for the commands `keymap` can reach now; a pick goes to `run` when given.
pub fn command_options(keymap: &Rc<DialogKeymap>, run: Option<&Run>) -> Vec<(SelectOption<String>, bool)> {
    keymap
        .commands()
        .into_iter()
        .filter(|command| command.palette && command.id != COMMAND_PALETTE_COMMAND)
        .map(|command| {
            let footer = keymap.shortcut_all(&command.id);
            let slashes = command
                .slash
                .iter()
                .flat_map(|slash| std::iter::once(&slash.name).chain(&slash.aliases).map(|name| format!("/{name}")));
            let search_text = [Some(command.id.clone()), command.description.clone()]
                .into_iter()
                .flatten()
                .chain(slashes)
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let search_footer = [command.group.clone(), footer.clone()]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let id = command.id.clone();
            let run_keymap = Rc::downgrade(keymap);
            let run = run.cloned();
            let mut option =
                SelectOption::new(command.title.clone().unwrap_or_else(|| command.id.clone()), command.id.clone())
                    .search_text(search_text)
                    .on_select(move |dialogs: &Dialogs| {
                        dialogs.clear();
                        match &run {
                            Some(run) => run(&id),
                            None => {
                                if let Some(keymap) = run_keymap.upgrade() {
                                    keymap.dispatch(&id, None);
                                }
                            }
                        }
                    });
            option.description = command.description.clone();
            option.category = command.group.clone();
            option.footer = footer;
            option.search_footer = Some(search_footer);
            (option, command.suggested)
        })
        .collect()
}

/// Rows a caller finds from the filter itself, shown before the commands while filtering.
pub trait Lookup {
    /// Move suggestions to the top instead of adding a second shortcut for each of them.
    fn pin_suggestions(&self) -> bool {
        false
    }

    /// Additional application actions shown alongside registered commands, also before filtering.
    fn commands(&self) -> Vec<SelectOption<String>> {
        Vec::new()
    }

    fn options(&self, filter: &str) -> Vec<SelectOption<String>>;
    fn on_filter(self: Rc<Self>, filter: &str);
    /// Shown in place of `No results found`.
    fn no_match(&self) -> &'static str;
}

/// Settings and `lookup`'s rows appear only while filtering.
pub fn palette(
    cx: &Rc<DialogCx>,
    settings: Vec<SelectOption<String>>,
    run: Option<&Run>,
    lookup: Option<Rc<dyn Lookup>>,
) -> (View, Select<String>) {
    let mut commands = command_options(&cx.keymap, run);
    if let Some(source) = &lookup {
        commands.extend(source.commands().into_iter().map(|option| (option, false)));
    }
    let pin_suggestions = lookup.as_ref().is_some_and(|lookup| lookup.pin_suggestions());
    let found = lookup.clone();
    let options = Rc::new(move |filter: &str| {
        if !filter.is_empty() {
            return found
                .iter()
                .flat_map(|lookup| lookup.options(filter))
                .chain(commands.iter().map(|(option, _)| option.clone()))
                .chain(settings.iter().cloned())
                .collect();
        }
        initial_rows(&commands, pin_suggestions)
    });
    let mut props = SelectProps::dynamic("Commands", options);
    props.search_in_title = true;
    props.title_placeholder = Some("Search commands".into());
    props.flat = true;
    props.filter_threshold = 0.7;
    if let Some(lookup) = lookup {
        let (app, theme) = (cx.app.clone(), cx.theme.clone());
        props.on_filter = Some(Rc::new({
            let lookup = lookup.clone();
            move |filter: &str| lookup.clone().on_filter(filter)
        }));
        props.no_match_view = Some(Rc::new(move || {
            View::new(&app)
                .padding_x(DIALOG_LIST_INSET)
                .child(&Text::new(&app, lookup.no_match()).fg(theme.text.muted))
                .as_any()
        }));
    }
    select(cx, props)
}

fn initial_rows(commands: &[(SelectOption<String>, bool)], pin_suggestions: bool) -> Vec<SelectOption<String>> {
    let suggested = commands.iter().filter(|(_, suggested)| *suggested).map(|(option, _)| {
        let mut option = option.clone();
        option.value = format!("suggested:{}", option.value);
        option.category = Some("Suggested".to_owned());
        option
    });
    let rest = commands.iter().filter(|(_, suggested)| !pin_suggestions || !*suggested);
    suggested.chain(rest.map(|(option, _)| option.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_actions_keep_their_order_and_do_not_repeat_under_their_old_group() {
        let commands = vec![
            (SelectOption::new("Help", "help".to_owned()), false),
            (SelectOption::new("Models", "models".to_owned()), true),
            (SelectOption::new("Settings", "settings".to_owned()), true),
        ];
        let rows = initial_rows(&commands, true);
        assert_eq!(rows.iter().map(|row| row.title.as_str()).collect::<Vec<_>>(), ["Models", "Settings", "Help"]);
        assert_eq!(commands[1].0.value, "models");
    }
}
