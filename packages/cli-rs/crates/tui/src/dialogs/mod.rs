pub mod agent;
pub mod automations;
pub mod debug;
pub mod error_details;
pub mod execute;
pub mod experiments;
pub mod export;
pub mod file_changes;
pub mod fork;
pub mod free_models;
pub mod go_upsell;
pub mod go_upsell_art;
pub mod highlights;
pub mod image_preview;
pub mod integration;
pub mod mcp;
pub mod message;
pub mod model;
pub mod open;
pub mod pair;
pub mod palette;
pub mod pending_steer;
pub mod queued;
pub mod rename;
pub mod session_list;
pub mod settings;
pub mod shell_output;
pub mod skill;
pub mod stash;
pub mod status;
pub mod theme_list;
pub mod timeline;
pub mod update;
pub mod usage;
pub mod usage_model;
pub mod variant;
pub mod working_directory;
pub mod worktree_name;
pub mod worktrees;

use opencode_local::cli_config::Info;
use opencode_ui::keymap::TuiCommand;
use opencode_ui::scroll;
use opentui::widget::ScrollBox;

/// TS `getScrollAcceleration(config)`: `scroll.acceleration` first, then `scroll.speed`, else 3 rows a step.
pub fn scroll_config(info: &Info) -> scroll::Config {
    let config = info.scroll.as_ref();
    scroll::Config {
        speed: config.and_then(|config| config.speed).map_or(3.0, |speed| speed.0),
        acceleration: config.and_then(|config| config.acceleration) == Some(true),
    }
}

/// Bind vertical navigation without taking over the dialog's actions. A resizable panel
/// supplies its current page height; a fixed dialog captures its original height.
pub(crate) fn scroll_steps(
    scroll: &ScrollBox,
    [up, down]: [&str; 2],
    group: &str,
    page: impl Fn() -> f64 + Clone + 'static,
) -> [TuiCommand; 4] {
    let step = |key: &str, sign: f64, whole_page: bool| {
        let scroll = scroll.clone();
        let page = page.clone();
        TuiCommand::inline(key, move |_, _| {
            let rows = if whole_page { page() } else { 1.0 };
            scroll.scroll_by(0.0, sign * rows);
        })
        .group(group)
    };
    [step(up, -1.0, false), step(down, 1.0, false), step("pageup", -1.0, true), step("pagedown", 1.0, true)]
}

/// Not every scrollable dialog binds Home and End.
pub(crate) fn scroll_edges(scroll: &ScrollBox, group: &str) -> [TuiCommand; 2] {
    [("home", 0.0), ("end", f64::MAX)].map(|(key, row)| {
        let scroll = scroll.clone();
        TuiCommand::inline(key, move |_, _| {
            scroll.scroll_to(0.0, row);
        })
        .group(group)
    })
}
