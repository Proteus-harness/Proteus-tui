//! The bundled terminal runs against Proteus Core. This policy applies to local keymap IDs only.
//! The current location's command catalog is authoritative for server actions, including names
//! such as "compact" that also existed in the original client.

pub(crate) fn supported(id: &str) -> bool {
    !matches!(
        id,
        "open.menu"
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
}
