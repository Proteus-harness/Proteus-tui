//! Terminal titles for home and session routes.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::prelude::*;

pub(super) const APP_NAME: &str = "Proteus";
const NAME_CELLS: usize = 38;

#[derive(Default)]
pub struct Title {
    /// The title last sent, so a sync that changes nothing sends nothing.
    sent: RefCell<Option<String>>,
    /// Cache the last viewed session title for the deletion toast, which follows removal from the store.
    active: RefCell<Option<(SessionID, Option<String>)>>,
}

impl Title {
    fn set(&self, tui: &Tui, title: String) {
        let title = opencode_ui::terminal_title(&title);
        if self.sent.borrow().as_deref() == Some(title.as_str()) {
            return;
        }
        tui.app.set_title(&title);
        *self.sent.borrow_mut() = Some(title);
    }

    /// Return the title if `id` matches the last session shown.
    pub fn active(&self, id: &SessionID) -> Option<String> {
        self.active.borrow().as_ref().filter(|(active, _)| active == id).and_then(|(_, title)| title.clone())
    }
}

pub fn install(tui: &Tui) {
    route_changed(tui);
}

pub fn route_changed(tui: &Tui) {
    let session = match &*tui.route() {
        Route::Session { id } => tui
            .data
            .read(|state| state.session(&id).map(|session| session.title.clone()))
            .map(|title| (id.clone(), title)),
        _ => None,
    };
    if let Some(session) = &session {
        *tui.title.active.borrow_mut() = Some(session.clone());
    }
    if !enabled(tui) {
        return;
    }
    let title = match &*tui.route() {
        Route::Home => APP_NAME.to_owned(),
        Route::Session { .. } => display_title(session.as_ref().and_then(|(_, title)| title.as_deref())),
        Route::Plugin { name, .. } => display_title(Some(name)),
    };
    tui.title.set(tui, title);
}

pub fn sync(tui: &Tui, changes: &Changes) {
    if let Route::Session { id } = &*tui.route()
        && changes.has(id, Touched::INFO)
    {
        route_changed(tui);
    }
}

/// Sends the last title again once the terminal is back from another program: suspending it cleared the title, and
/// the program may have set its own.
pub fn resumed(tui: &Tui) {
    if let Some(title) = tui.title.sent.take() {
        tui.title.set(tui, title);
    }
}

/// A plugin's title (`renderer.setTerminalTitle`), also with `terminal.title: false`. It shows until the TUI sets
/// its own with its next change.
pub fn set_by_plugin(tui: &Tui, title: &str) {
    tui.title.set(tui, title.to_owned());
}

/// Clears the title before the terminal is released, as `destroyRenderer` does whatever `terminal.title` says: the
/// TUI's own, a plugin's, or the one the terminal had.
pub fn clear(tui: &Tui) {
    tui.title.set(tui, String::new());
}

/// Read the latest `terminal.title` setting.
fn enabled(tui: &Tui) -> bool {
    crate::features::system_commands::title_enabled(&tui.config().info)
}

/// The terminal and desktop notifications share a short, single-line title.
/// Keep the stored session name untouched, including for the deletion toast.
pub(super) fn display_title(title: Option<&str>) -> String {
    let Some(title) = title else { return APP_NAME.to_owned() };
    let plain = opencode_ui::terminal_text(title);
    let clean = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = clean.strip_prefix(APP_NAME).and_then(|rest| rest.strip_prefix(" · ")).unwrap_or(&clean);
    if name.is_empty() || name == APP_NAME || is_fallback(name) {
        return APP_NAME.to_owned();
    }

    // Preserve complete graphemes, including combining marks and emoji.
    // Keep one cell for an ellipsis only if the name actually overflows.
    let mut room = NAME_CELLS;
    let mut before_ellipsis = 0;
    for (start, grapheme) in name.grapheme_indices(true) {
        let Some(left) = room.checked_sub(grapheme.width()) else {
            return format!("{APP_NAME} · {}…", name[..before_ellipsis].trim_end());
        };
        room = left;
        if room > 0 {
            before_ellipsis = start + grapheme.len();
        }
    }
    format!("{APP_NAME} · {name}")
}

pub(crate) fn is_fallback(title: &str) -> bool {
    let Some(stamp) = title.strip_prefix("New session - ").or_else(|| title.strip_prefix("Child session - ")) else {
        return false;
    };
    let shape = b"dddd-dd-ddTdd:dd:dd.dddZ";
    stamp.len() == shape.len()
        && stamp.bytes().zip(shape).all(|(byte, expected)| match expected {
            b'd' => byte.is_ascii_digit(),
            other => byte == *other,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_titles_are_single_line_and_do_not_repeat_the_application() {
        for name in [
            None,
            Some("   "),
            Some("Proteus"),
            Some("New session - 2026-12-12T10:22:24.112Z"),
            Some("Child session - 2026-12-12T10:22:24.112Z"),
        ] {
            assert_eq!(display_title(name), "Proteus");
        }
        assert_eq!(display_title(Some("  Работа\n\tс   файлами  ")), "Proteus · Работа с файлами");
        assert_eq!(display_title(Some("Proteus · Задача")), "Proteus · Задача");
        assert_eq!(display_title(Some("\x1b[31mOpenCode\x1b[0m SDK")), "Proteus · OpenCode SDK");
    }

    #[test]
    fn brand_titles_limit_columns_without_splitting_a_grapheme() {
        let fit = "界".repeat(19);
        assert_eq!(display_title(Some(&fit)), format!("Proteus · {fit}"));
        let long = format!("{}е\u{301}я!", "界".repeat(18));
        let result = display_title(Some(&long));
        assert_eq!(result, format!("Proteus · {}е\u{301}…", "界".repeat(18)));
        assert_eq!(result.width(), 48);
    }
}
