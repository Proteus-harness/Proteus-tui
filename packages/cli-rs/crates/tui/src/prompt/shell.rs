//! Shell-mode prompt and bindings.

use opencode_ui::dialog::FocusId;

use super::editor::{Inner, Mode};

use crate::prelude::*;

pub fn layers(inner: &Rc<Inner>, target: FocusId) -> Vec<KeymapLayer<FocusId>> {
    let when = |check: fn(&Inner) -> bool| Condition::when(bind!(inner, |prompt| check(&prompt)));
    // Restored shell drafts can return to normal editing. New "!" input is literal text.
    let leave = |key: &str| {
        TuiCommand::inline(
            key,
            bind!(inner, |prompt, _: Option<&str>, _: Option<&KeyEvent>| { prompt.set_mode(Mode::Normal) }),
        )
        .title("Exit shell mode")
        .group("Prompt")
    };
    vec![
        KeymapLayer::new(vec![
            leave("escape"),
            leave("ctrl+c").enabled(when(|prompt| prompt.textarea.text().is_empty())),
        ])
        .enabled(when(|prompt| prompt.mode.get() == Mode::Shell))
        .target(target)
        .priority(1),
        KeymapLayer::new(vec![leave("backspace")])
            .enabled(when(|prompt| prompt.mode.get() == Mode::Shell && prompt.textarea.cursor_offset() == 0))
            .target(target),
    ]
}
