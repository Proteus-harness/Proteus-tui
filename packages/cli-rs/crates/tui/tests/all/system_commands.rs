//! System commands, clipboard actions, and working-directory interactions.

use crate::support::{self, Fake, WAIT, wait_for};

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use opencode_local::cli_config::{CliConfig, Info};
use opencode_tui::app::Roots;
use opencode_tui::features::links::testing;
use opencode_tui::{Deps, Route, Tui};
use opentui::prelude::*;
use opentui::testing::TestApp;
use serde_json::{Value, json};

fn keybinds() -> Value {
    json!({
        "app.toggle.animations": "f5",
        "app.toggle.diffwrap": "f6",
        "app.toggle.file_context": "f7",
        "app.toggle.paste_summary": "f8",
        "terminal.title.toggle": "f9",
    })
}

fn mount(app: &TestApp, info: Info, roots: Option<Roots>) -> Rc<Tui> {
    let fake = Fake::new(|seen| match seen.path.as_str() {
        "/api/session" => (200, json!({ "data": [], "cursor": {} })),
        "/api/location/reload" => (204, Value::Null),
        _ => support::not_found(),
    });
    opencode_tui::mount(
        app,
        Deps { config: support::config(info), roots, route: Route::Home, ..support::deps(Arc::new(fake)) },
    )
}

/// Explicitly enable copy-on-select on every platform.
fn select() -> Info {
    support::component_info(json!({ "terminal": { "copy": "select" } }))
}

/// The cell of the first `needle` on screen.
fn find(app: &TestApp, needle: &str) -> (u16, u16) {
    let screen = wait_for(app, needle);
    screen
        .lines()
        .enumerate()
        .find_map(|(y, line)| {
            let at = line.find(needle)?;
            Some((line[..at].chars().count() as u16, y as u16))
        })
        .unwrap()
}

#[test]
fn copy_on_select_copies_the_drag_and_ctrl_c_clears_it_then_exits() {
    let capture = testing::capture();
    let app = TestApp::new(100, 30);
    let _tui = mount(&app, select(), None);
    let (x, y) = find(&app, "/project");
    app.drag((x, y), (x + 7, y));
    wait_for(&app, "Copied to clipboard");
    assert_eq!(*capture.0.copied.borrow(), ["/project"]);
    assert_eq!(app.app().selected_text().as_deref(), Some("/project"));

    app.press("ctrl+c");
    assert_eq!(app.app().selected_text(), None);
    assert!(app.app().is_quitting());
    assert_eq!(capture.0.copied.borrow().len(), 1);
}

#[test]
fn a_drag_inside_a_dialog_copies_and_keeps_it_open() {
    let capture = testing::capture();
    let app = TestApp::new(100, 30);
    let tui = mount(&app, select(), None);
    tui.keymap.dispatch("help.show", None);
    let (x, y) = find(&app, "Press ctrl+p");
    app.drag((x, y), (x + 11, y));
    assert_eq!(*capture.0.copied.borrow(), ["Press ctrl+p"]);
    assert!(tui.dialogs.is_open(), "{}", app.text());
}

#[test]
fn manual_copy_waits_for_ctrl_c_or_a_right_click_and_escape_clears() {
    let capture = testing::capture();
    let app = TestApp::new(100, 30);
    let _tui = mount(&app, support::component_info(json!({ "terminal": { "copy": "manual" } })), None);
    let (x, y) = find(&app, "/project");
    app.drag((x, y), (x + 7, y));
    assert!(capture.0.copied.borrow().is_empty());

    app.press("ctrl+c");
    wait_for(&app, "Copied to clipboard");
    assert!(!app.app().is_quitting());
    app.mouse(MouseEventKind::Down(MouseButton::Right), x, y);
    assert_eq!(*capture.0.copied.borrow(), ["/project", "/project"]);

    app.press("escape");
    assert_eq!(app.app().selected_text(), None);
    app.press("ctrl+c");
    assert!(app.app().is_quitting());
}

#[test]
fn copies_drop_nul() {
    let capture = testing::capture();
    let app = TestApp::new(80, 24);
    let tui = mount(&app, support::component_info(json!({})), None);
    assert!(opencode_tui::features::selection::copy(&tui, "a\0b", "Copied to clipboard"));
    assert_eq!(*capture.0.copied.borrow(), ["ab"]);
}

fn navigation(width: u16, route: Route, keys: Value) -> support::Harness {
    let fake = Fake::new(|seen| support::base(seen, support::DIRECTORY));
    let config = support::config(support::component_info(json!({
        "keybinds": keys, "terminal": {"copy": "manual"}, "tabs": {"mode": "off"}
    })));
    support::mount_still(width, 30, Deps { route, config, ..support::deps(Arc::new(fake)) })
}

/// Both labels remain selectable. Finishing a drag must not run the click.
fn assert_selectable_action(h: &support::Harness, x: u16, y: u16, word: &str) {
    let color = || h.app.render().cell(u32::from(x), u32::from(y)).unwrap().fg;
    let idle = color();
    h.app.hover(x, y);
    assert_eq!(h.app.mouse_pointer(), MousePointer::POINTER);
    assert_ne!(color(), idle, "no hover on {word}:\n{}", h.app.text());
    h.app.hover(0, 0);
    assert_eq!(color(), idle);
    h.app.drag((x, y), (x + word.chars().count() as u16 - 1, y));
    assert_eq!(h.tui.app.selected_text().as_deref(), Some(word));
    assert!(!h.tui.dialogs.is_open(), "a drag opened a dialog:\n{}", h.app.text());
    h.app.press("escape");
    h.app.advance(Duration::from_millis(600));
}

#[test]
fn the_prompt_hint_opens_the_palette_on_home_and_in_a_session() {
    for (route, keys, shortcut) in [
        (Route::Home, json!({}), "ctrl+p"),
        (support::session_route("ses_a"), json!({"command.palette.show": "f4"}), "f4"),
    ] {
        let h = navigation(100, route, keys);
        let screen = h.wait_for(&format!("{shortcut} commands"));
        let (x, y) = support::at(&screen, &format!("{shortcut} commands")).unwrap();
        let label = x + shortcut.len() as u16 + 1;
        assert_selectable_action(&h, label, y, "commands");
        h.app.type_text("draft");
        for cell in [x, label] {
            h.app.click(cell, y);
            h.wait_for("Search commands");
            h.app.press("escape");
            h.wait_gone("Search commands");
            assert_eq!(h.text(), "draft");
            h.app.advance(Duration::from_millis(600));
        }
    }
}

#[test]
fn the_sidebar_title_opens_sessions_and_preserves_the_current_chat() {
    for width in [100, 170] {
        let h = navigation(width, support::session_route("ses_a"), json!({}));
        h.wait_for("ctrl+p commands");
        h.app.type_text("draft");
        if width == 100 {
            h.dispatch("session.sidebar.toggle");
        }
        h.wait_for("Fix the parser");
        let (x, y) = h.find("Fix the parser");
        assert!(x > width / 2, "expected the sidebar title:\n{}", h.app.text());
        assert_selectable_action(&h, x, y, "Fix");
        h.app.click(x, y);
        h.wait_for("Search sessions");
        h.app.press("escape");
        h.wait_gone("Search sessions");
        assert_eq!(*h.tui.route(), support::session_route("ses_a"));
        assert_eq!(h.text(), "draft");
        assert!(h.app.text().contains("Fix the parser"));
    }
}

#[test]
fn the_location_opens_the_working_directory_dialog() {
    let capture = testing::capture();
    let app = TestApp::new(100, 30);
    let _tui = mount(&app, support::component_info(json!({})), None);
    let (x, y) = find(&app, "/project");
    app.click(x + 2, y);
    let dialog = wait_for(&app, "Working directory");
    assert!(!dialog.contains("Workspaces") && !dialog.contains("to another working directory"), "{dialog}");
    for row in ["Copy path", "Open folder", "in system file manager"] {
        assert!(dialog.contains(row), "{row}: {dialog}");
    }
    app.press("return");
    wait_for(&app, "Path copied to clipboard");
    assert!(!app.text().contains("Working directory"));
    assert_eq!(*capture.0.copied.borrow(), ["/project"]);

    // Past the double-click window, which would select a word instead.
    app.advance(Duration::from_millis(600));
    app.click(x + 2, y);
    wait_for(&app, "Working directory");
    app.press("down");
    app.press("return");
    assert_eq!(*capture.0.opened.borrow(), ["/project"]);
    assert!(!app.text().contains("Working directory"));

    // A drag over the location selects it instead of opening the dialog.
    app.drag((x, y), (x + 7, y));
    assert!(!app.text().contains("Working directory"));
}

#[test]
fn a_plain_click_opens_a_link_and_modified_clicks_and_drags_do_not() {
    let capture = testing::capture();
    let app = TestApp::new(80, 24);
    let _tui = mount(&app, support::component_info(json!({})), None);
    let link = Text::new(app.app(), "");
    link.set_text(vec![Span::raw("docs").link("https://opencode.ai/docs")]);
    app.app().root().add(&link);
    let screen = app.text();
    let y = screen.lines().position(|line| line.starts_with("docs")).unwrap() as u16;
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        x: 1,
        y,
        modifiers: Modifiers::SHIFT,
    }));
    app.mouse(MouseEventKind::Up(MouseButton::Left), 1, y);
    app.drag((0, y), (3, y));
    assert!(capture.0.opened.borrow().is_empty());
    assert_eq!(opencode_tui::features::links::link_at(app.app(), 1, y).as_deref(), Some("https://opencode.ai/docs"));
    app.advance(Duration::from_millis(600));
    app.click(1, y);
    assert_eq!(*capture.0.opened.borrow(), ["https://opencode.ai/docs"]);
}

#[test]
fn proteus_does_not_offer_upstream_server_or_developer_actions() {
    let capture = testing::capture();
    let app = TestApp::new(100, 30);
    let tui = mount(&app, support::component_info(json!({})), None);
    app.press("ctrl+p");
    app.type_text("open docs");
    assert!(!app.text().contains("Open docs"));
    app.press("escape");
    for id in ["location.reload", "docs.open", "app.console", "app.debug"] {
        assert!(!tui.keymap.commands().iter().any(|command| command.id == id && command.palette), "{id}");
        tui.keymap.dispatch(id, None);
    }
    app.render();
    assert!(capture.0.opened.borrow().is_empty());
    assert!(!app.app().console().is_visible());
    assert!(app.app().debug_overlay().is_none());
    assert!(!app.text().contains("Configuration reloaded"));
    tui.keymap.dispatch("opencode.settings", None);
    wait_for(&app, "Search settings");
    assert!(tui.dialogs.is_open());
}

#[test]
fn ctrl_y_in_the_console_copies_its_selection() {
    let capture = testing::capture();
    let app = TestApp::new(100, 30);
    let _tui = mount(&app, select(), None);
    app.app().console().log(opentui::console::LogLevel::Info, "hello from the console");
    // The console is intentionally omitted from the Proteus palette. Exercise
    // the underlying copy handler independently of the hidden opener.
    app.app().console().show();
    assert!(app.app().console().is_visible());
    let (x, y) = find(&app, "hello from the console");
    app.drag((x, y), (x + 4, y));
    // The drag copied once on release; Ctrl+Y copies again with the toast and clears the selection.
    app.press("ctrl+y");
    assert_eq!(*capture.0.copied.borrow(), ["hello", "hello"]);
    assert_eq!(app.app().selected_text(), None);
    wait_for(&app, "Copied to clipboard");
}

#[test]
fn toggles_persist_in_cli_json_and_survive_a_fresh_mount() {
    let original = format!(
        "{{\n  // my settings\n  \"keybinds\": {},\n  \"prompt\": {{ \"image_preview\": true }}\n}}\n",
        keybinds()
    );
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::xdg_paths(home.path());
    std::fs::create_dir_all(&paths.config).unwrap();
    let file = paths.config.join("cli.json");
    std::fs::write(&file, &original).unwrap();
    let app = TestApp::new(100, 30);
    let tui = mount(
        &app,
        CliConfig::new(&paths).get().unwrap(),
        Some(Roots { paths: paths.clone(), storage_channel: "test".into() }),
    );
    wait_for(&app, "/project");
    // Wait between writes because the settings dialog ignores changes during a save.
    let toggles: [(&str, &[&str], Value); 5] = [
        ("f5", &["animations"], json!(false)),
        ("f6", &["diffs", "wrap"], json!("none")),
        ("f7", &["prompt", "editor"], json!(false)),
        ("f8", &["prompt", "paste"], json!("full")),
        ("f9", &["terminal", "title"], json!(false)),
    ];
    for (key, path, value) in &toggles {
        app.press(key);
        let landed = app.wait_until(WAIT, || {
            let config = tui.settings.info().to_value();
            path.iter().try_fold(&config, |node, key| node.get(*key)) == Some(value)
        });
        assert!(landed, "{key} did not write {path:?}");
    }
    let text = std::fs::read_to_string(&file).unwrap();
    // A TUI started on the written file reads every toggle as off and names each by what it turns on.
    let started = TestApp::new(100, 30);
    let off = mount(&started, CliConfig::new(&paths).get().unwrap(), None);
    let title = |id: &str| off.keymap.commands().into_iter().find(|command| command.id == id).and_then(|c| c.title);
    for (id, expected) in [
        ("terminal.title.toggle", "Enable terminal title"),
        ("app.toggle.animations", "Enable animations"),
        ("app.toggle.file_context", "Enable file context"),
        ("app.toggle.diffwrap", "Enable diff wrapping"),
        ("app.toggle.paste_summary", "Enable paste summary"),
    ] {
        assert_eq!(title(id).as_deref(), Some(expected), "{id}");
    }

    // Check the file independently of the config loader. Setting a nested field
    // must keep the sibling that was already present and every custom key binding.
    assert!(text.contains("// my settings"), "{text}");
    let raw = opencode_local::jsonc::parse(&text).unwrap();
    assert_eq!(raw["keybinds"], keybinds());
    assert_eq!(raw["prompt"]["image_preview"], true);
    for (_, path, expected) in &toggles {
        assert_eq!(path.iter().try_fold(&raw, |node, key| node.get(*key)), Some(expected), "{path:?} in {text}");
    }

    app.press("f6");
    assert!(app.wait_until(WAIT, || { tui.settings.info().to_value()["diffs"]["wrap"] == json!("word") }));
}
