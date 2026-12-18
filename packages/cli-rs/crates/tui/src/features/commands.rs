//! The bundled terminal runs against Proteus Core. This policy applies to local keymap IDs only.
//! The current location's command catalog is authoritative for server actions, including names
//! such as "compact" that also existed in the original client.

use std::collections::HashSet;

use opencode_api::generated::CommandInfo;
use opencode_ui::keymap::{CommandView, Slash};

pub(crate) fn editor_command() -> Option<String> {
    ["VISUAL", "EDITOR"].into_iter().find_map(|key| std::env::var(key).ok().filter(|value| !value.trim().is_empty()))
}

pub(crate) fn supported(id: &str) -> bool {
    if id == "prompt.editor" {
        // The bundled frontend clears these variables. A standalone client
        // with an explicitly configured editor can still use it.
        return editor_command().is_some();
    }
    !matches!(
        id,
        "open.menu"
            | "opencode.debug"
            | "app.debug"
            | "app.console"
            | "automations.list"
            | "agent.list"
            | "agent.cycle"
            | "agent.cycle.reverse"
            | "usage.show"
            | "provider.connect"
            | "model.dialog.provider"
            | "model.dialog.usage"
            | "mcp.list"
            | "opencode.highlights"
            | "opencode.status"
            | "opencode.update"
            | "server.pair"
            | "service.restart"
            | "location.reload"
            | "docs.open"
            | "stats.open"
            | "diff.open"
            | "session.rename"
            | "session.delete"
            | "session.move"
            | "session.cd"
            | "session.fork"
            | "session.compact"
            | "session.undo"
            | "session.redo"
            | "session.revert"
            | "session.share"
            | "session.unshare"
            | "session.background"
            | "session.aside"
            | "session.terminal"
            | "terminal.toggle"
            | "terminal.select"
            | "terminal.close"
            | "prompt.skills"
    ) && ![
        "prompt.goal.",
        "plugins.",
        "opencode.plugins.",
        "dialog.plugins.",
        "dialog.integration.",
        "dialog.mcp.",
        "dialog.worktree.",
        "dialog.move_session.",
        "composer.shell.",
        "composer.terminal.",
        "composer.script.",
        "account.",
        "cloud.",
        "migration.",
    ]
    .iter()
    .any(|prefix| id.starts_with(prefix))
}

/// One name table for completion, the command palette and typed input.
/// Registration order is the keymap's reachability order, including plugins.
#[derive(Default)]
pub(crate) struct Menu {
    pub local: Vec<Local>,
    names: HashSet<String>,
}

pub(crate) struct Local {
    pub id: String,
    pub slash: Slash,
    pub description: Option<String>,
}

impl Menu {
    pub fn new(commands: Vec<CommandView>) -> Self {
        let mut menu = Self::default();
        for command in commands {
            let Some(mut slash) = command.slash.filter(|_| command.enabled) else { continue };
            let mut names =
                std::iter::once(slash.name).chain(slash.aliases).filter(|name| menu.names.insert(name.clone()));
            let Some(name) = names.next() else { continue };
            slash.name = name;
            slash.aliases = names.collect();
            let description = caption(&command.id).map(str::to_owned).or(command.description).or(command.title);
            menu.local.push(Local { id: command.id, slash, description });
        }
        menu
    }

    pub fn local_action(&self, text: &str) -> Option<(String, String)> {
        let (name, arguments) = slash_head(text)?;
        self.local.iter().find_map(|entry| {
            let slash = &entry.slash;
            ((slash.arguments || arguments.trim().is_empty())
                && (slash.name == name || slash.aliases.iter().any(|alias| alias == name)))
            .then(|| (entry.id.clone(), arguments.to_owned()))
        })
    }

    fn reserved(&self, name: &str) -> bool {
        // Never fall through to Core's history-clearing /clear, including
        // while layers are changing or the input contains extra arguments.
        matches!(name, "clear" | "help" | "exit" | "quit" | "q" | "models" | "model") || self.names.contains(name)
    }

    fn server_name(&self, name: &str) -> bool {
        !name.is_empty() && !name.chars().any(|c| c == '/' || c.is_whitespace() || c.is_control()) && !self.reserved(name)
    }

    pub fn server<'a>(&'a self, catalog: &'a [CommandInfo]) -> impl Iterator<Item = &'a CommandInfo> {
        let mut seen = HashSet::new();
        catalog.iter().filter(move |item| self.server_name(&item.name) && seen.insert(item.name.as_str()))
    }

    pub fn submit<'a>(&self, text: &'a str, catalog: &[CommandInfo]) -> Option<Submission<'a>> {
        submission(text, |name| {
            // /model is also the native /models alias. Only its argument
            // form belongs to Core, and only if this profile advertises it.
            if name == "model" && slash_head(text).is_some_and(|(_, args)| !args.trim().is_empty()) {
                return catalog.iter().any(|item| item.name == name);
            }
            self.server_name(name) && catalog.iter().any(|item| item.name == name)
        })
    }
}

fn caption(id: &str) -> Option<&'static str> {
    Some(match id {
        "app.exit" => "Выйти",
        "help.show" => "Справка",
        "session.list" => "Выбрать чат",
        "session.new" => "Новый чат",
        "session.clear" => "Закрыть текущую вкладку",
        "model.list" => "Выбрать модель",
        "variant.list" => "Глубина рассуждений",
        "theme.switch" => "Выбрать тему",
        "opencode.settings" => "Настройки",
        "session.timeline" => "Перейти к сообщению",
        "session.find" => "Найти в чате",
        "messages.copy" => "Скопировать последний ответ",
        "session.export" => "Экспортировать чат",
        "prompt.editor" => "Открыть редактор",
        _ => return None,
    })
}

/// Consume exactly one separator, keeping all remaining argument whitespace and newlines.
pub(crate) fn slash_head(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('/')?;
    if rest.starts_with('/') {
        return None;
    }
    Some(rest.split_once(char::is_whitespace).unwrap_or((rest, "")))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Submission<'a> {
    Text(&'a str),
    Command { name: &'a str, arguments: &'a str },
}

/// Resolve after reachable local commands. Keep escapes in draft history so recalling a literal
/// message cannot run a command. Only the text passed to the prompt endpoint loses one slash.
pub(crate) fn submission(text: &str, known: impl Fn(&str) -> bool) -> Option<Submission<'_>> {
    match slash_head(text) {
        Some((name, arguments)) if !name.is_empty() && known(name) => Some(Submission::Command { name, arguments }),
        Some(_) => None,
        None => Some(Submission::Text(text.strip_prefix('/').unwrap_or(text))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proteus_keeps_local_shortcuts_and_hides_unavailable_actions() {
        for id in [
            "model.list",
            "model.dialog.favorite",
            "variant.list",
            "session.list",
            "session.tab.rename",
            "session.tab.pin",
            "session.copy",
            "session.export",
            "message.copy",
            "theme.list",
            "opencode.settings",
            "terminal.suspend",
            "session.interrupt",
            "prompt.queue",
            "queued_prompt.delete",
        ] {
            assert!(supported(id), "{id}");
        }
        for id in [
            "open.menu",
            "opencode.update",
            "opencode.debug",
            "app.debug",
            "app.console",
            "opencode.status",
            "docs.open",
            "server.pair",
            "model.dialog.provider",
            "agent.list",
            "provider.connect",
            "session.rename",
            "session.delete",
            "session.move",
            "session.cd",
            "session.fork",
            "session.undo",
            "session.redo",
            "session.compact",
            "session.terminal",
            "terminal.toggle",
            "prompt.goal.set",
            "prompt.skills",
            "plugins.list",
            "dialog.integration.delete",
            "usage.show",
        ] {
            assert!(!supported(id), "{id}");
        }
    }

    #[test]
    fn proteus_core_decides_which_commands_exist_and_receives_exact_arguments() {
        let known = |name: &str| matches!(name, "compact" | "skills" | "пример");
        for (text, name, arguments) in [
            ("/compact", "compact", ""),
            ("/skills  help\nnext", "skills", " help\nnext"),
            ("/пример\u{2003}шаг\t2 ", "пример", "шаг\t2 "),
        ] {
            assert_eq!(submission(text, known), Some(Submission::Command { name, arguments }));
        }
        for text in ["/", "/ text", "/compact", "/gone --flag", "/exit extra"] {
            assert_eq!(submission(text, |_| false), None);
        }
    }

    #[test]
    fn proteus_double_slash_is_literal_even_for_a_known_command() {
        for (input, output) in [
            ("//", "/"),
            ("//model", "/model"),
            ("//skills help", "/skills help"),
            ("///path", "//path"),
            ("some /text", "some /text"),
            ("", ""),
        ] {
            assert_eq!(slash_head(input), None);
            assert_eq!(submission(input, |_| panic!("unexpected lookup")), Some(Submission::Text(output)));
        }
    }

    fn local(id: &str, name: &str, aliases: &[&str]) -> CommandView {
        CommandView {
            id: id.into(),
            title: None,
            description: None,
            group: None,
            enabled: true,
            palette: true,
            slash: Some(Slash::new(name).aliases(aliases.iter().copied())),
            suggested: false,
        }
    }

    fn server(names: &[&str]) -> Vec<CommandInfo> {
        names.iter().map(|name| CommandInfo { name: (*name).into(), description: None }).collect()
    }

    #[test]
    fn names_and_aliases_belong_to_one_menu_row_across_local_and_server_commands() {
        let menu = Menu::new(vec![
            local("help.show", "help", &[]),
            local("session.clear", "clear", &[]),
            local("app.exit", "exit", &["quit", "q"]),
            local("model.list", "models", &["model"]),
            local("session.list", "sessions", &["continue", "resume"]),
            local("session.list", "sessions", &["resume"]),
            local("variant.list", "variants", &["effort", "thinking"]),
        ]);
        assert_eq!(menu.local.len(), 6);
        assert_eq!(menu.local[4].description.as_deref(), Some("Выбрать чат"));
        let mut catalog = server(&[
            "help",
            "clear",
            "model",
            "models",
            "q",
            "exit",
            "quit",
            "sessions",
            "continue",
            "resume",
            "effort",
            "thinking",
            "variants",
            "compact",
            "compact",
            "status",
            "usage",
            "",
            "two words",
        ]);
        catalog[13].description = Some("First".into());
        let offered = menu.server(&catalog).collect::<Vec<_>>();
        assert_eq!(offered.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["compact", "status", "usage"]);
        assert_eq!(offered[0].description.as_deref(), Some("First"));
        for name in ["exit", "quit", "q"] {
            assert_eq!(menu.local_action(&format!("/{name}")), Some(("app.exit".into(), String::new())));
        }
        for (name, id) in [
            ("help", "help.show"),
            ("clear", "session.clear"),
            ("models", "model.list"),
            ("model", "model.list"),
            ("resume", "session.list"),
            ("thinking", "variant.list"),
        ] {
            let text = format!("/{name}");
            assert_eq!(menu.local_action(&text).unwrap().0, id);
            assert_eq!(menu.submit(&text, &catalog), None);
        }
    }

    #[test]
    fn only_a_named_model_can_reach_the_server_through_a_local_alias() {
        let menu = Menu::new(vec![
            local("session.clear", "clear", &[]),
            local("model.list", "models", &["model"]),
            local("help.show", "help", &[]),
        ]);
        let catalog = server(&["clear", "help", "model", "models"]);
        for text in ["/clear all", "/help extra", "/models other", "/model   "] {
            assert_eq!(menu.submit(text, &catalog), None);
        }
        assert_eq!(Menu::default().submit("/clear", &catalog), None);
        assert_eq!(menu.local_action("/model   ").unwrap().0, "model.list");
        assert_eq!(menu.local_action("/model custom"), None);
        assert_eq!(menu.submit("/model custom", &[]), None);
        assert_eq!(
            menu.submit("/model  custom", &catalog),
            Some(Submission::Command { name: "model", arguments: " custom" })
        );
        assert_eq!(menu.submit("//clear", &catalog), Some(Submission::Text("/clear")));
    }
}
