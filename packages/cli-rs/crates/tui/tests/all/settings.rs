//! Settings, experiment, debug, and developer-tool interactions.

use crate::support::{self, WAIT, wait_for};

use std::rc::Rc;

use opencode_local::cli_config::CliConfig;
use opencode_parity::{Fixture, fixtures_dir};
use opencode_tui::app::Roots;
use opencode_tui::dialogs::{debug, experiments, settings};

use opentui::prelude::{MouseButton, MouseEventKind};
use opentui::testing::TestApp;
use serde_json::json;

/// Compares the dialog panel with the fixture: every cell inside the bounding box of the cells that carry the
/// panel background (the background under the fixture's first title letter).
#[track_caller]
fn assert_dialog(app: &TestApp, name: &str, title: &str) {
    let mut expected = Fixture::load(fixtures_dir().join(format!("{name}.json"))).unwrap();
    let at = (0..expected.height)
        .find_map(|y| {
            let row: String = (0..expected.width).map(|x| expected.cell(x, y).unwrap().symbol.clone()).collect();
            row.find(title).map(|x| (x as u32, y))
        })
        .unwrap_or_else(|| panic!("{title:?} is not in {name}"));
    // A selected result has its own highlight. Use the first panel row
    // above the title so a highlighted title does not shrink the bounds.
    let backdrop = expected.cell(0, 0).unwrap().bg;
    let panel =
        (0..=at.1).map(|y| expected.cell(expected.width / 2, y).unwrap().bg).find(|bg| *bg != backdrop).unwrap();
    // The native picker occupies the same cells as the old fixture. Its
    // blank top and bottom lines now carry the rounded frame.
    let bounds =
        |row: u32| (0..expected.width).filter(|&x| expected.cell(x, row).unwrap().bg == panel).collect::<Vec<_>>();
    let lines: Vec<_> = (0..expected.height).filter(|&row| !bounds(row).is_empty()).collect();
    let (top, bottom) = (lines[0], *lines.last().unwrap());
    let cols = bounds(top);
    let (left, right) = (cols[0], *cols.last().unwrap());
    let actual = Fixture::from_capture(&app.render());
    for (row, a, b) in [(top, "╭", "╮"), (bottom, "╰", "╯")] {
        assert_eq!(actual.cell(left - 1, row).unwrap().symbol, a, "{name}");
        assert_eq!(actual.cell(right + 1, row).unwrap().symbol, b, "{name}");
        for x in left..=right {
            let cell = expected.cell_mut(x, row).unwrap();
            assert_eq!(cell.symbol, " ", "{name}: content cell unexpectedly replaced");
            cell.symbol = "─".to_owned();
            cell.fg = opentui::prelude::Color::rgb(0x45, 0x45, 0x45);
        }
    }
    // Proteus uses full-size triangles in the same two selector cells.
    for row in top..=bottom {
        for x in left..=right {
            let cell = expected.cell_mut(x, row).unwrap();
            match cell.symbol.as_str() {
                "‹" => cell.symbol = "◀".into(),
                "›" => cell.symbol = "▶".into(),
                _ => {}
            }
        }
    }
    if let Err(message) = support::panel_diff(app, name, &expected, |cell| cell.bg == panel) {
        panic!("{message}");
    }
}

/// Freeze the paths, defaults and ordering used in this client, including native scrolling.
#[test]
fn settings_table_omits_service_highlights_and_advertises_only_command_hints() {
    let hints = settings::SETTINGS.iter().find(|setting| setting.path == ["prompt", "hints"]).unwrap();
    assert_eq!(hints.description, "Whether command shortcuts are shown under the prompt");
    assert!(!hints.keywords.contains(&"tab agents"));
    let unavailable: &[&[&str]] = &[
        &["highlights"],
        &["session", "permissions"],
        &["session", "footer_cost"],
        &["diffs", "view"],
        &["diffs", "tree"],
        &["diffs", "single"],
    ];
    assert!(settings::SETTINGS.iter().all(|setting| !unavailable.contains(&setting.path)));
    let expected = [
        ("theme.name", json!("opencode")),
        ("theme.mode", json!("system")),
        ("animations", json!(true)),
        ("session.sidebar", json!("auto")),
        ("session.scrollbar", json!(false)),
        ("session.submit_scroll", json!("bottom")),
        ("session.thinking", json!("hide")),
        ("session.markdown", json!("rendered")),
        ("session.grouping", json!("auto")),
        ("session.verbosity", json!("low")),
        ("session.image_preview", json!(false)),
        ("session.tps", json!(true)),
        ("session.new_location", json!("launch")),
        ("tabs.mode", json!("auto")),
        ("tabs.scope", json!("cwd")),
        ("tabs.layout", json!("auto")),
        ("tabs.indicators", json!("status")),
        ("diffs.wrap", json!("word")),
        ("scroll.kitty_smooth", json!(true)),
        ("scroll.middle_button", json!(true)),
        ("scroll.speed", json!(3)),
        ("scroll.acceleration", json!(false)),
        ("mouse", json!(true)),
        ("prompt.editor", json!(true)),
        ("prompt.paste", json!("compact")),
        ("prompt.image_preview", json!(false)),
        ("prompt.hints", json!(true)),
        ("leader.timeout", json!(2000)),
        ("attention.notifications", json!(false)),
        ("attention.sound", json!(false)),
        ("attention.volume", json!(0.4)),
        ("terminal.title", json!(true)),
        ("terminal.copy", json!(if cfg!(windows) { "manual" } else { "select" })),
        ("debug.devtools", json!(false)),
    ];
    assert_eq!(settings::SETTINGS.len(), expected.len());
    for (setting, (id, default)) in settings::SETTINGS.iter().zip(expected) {
        assert_eq!(setting.id(), id);
        assert!(opencode_local::jsonc::same(&setting.default.value(), &default), "{id}");
        assert!(!setting.title.is_empty() && !setting.category.is_empty() && !setting.description.is_empty(), "{id}");
        assert!(setting.labels.is_empty() || setting.labels.len() == setting.values.len(), "{id}");
        if id != "theme.name" && setting.range.is_none() {
            assert!(setting.values.contains(&setting.default), "{id}");
        }
        let rich = matches!(id, "prompt.image_preview" | "session.image_preview").then(|| json!(true));
        assert_eq!(setting.rich_media_default.map(|value| value.value()), rich, "{id}");
        if let Some(range) = setting.range {
            let (min, max, step, label) = match id {
                "scroll.speed" => (0.25, 10., 0.25, "3.00"),
                "leader.timeout" => (250., 10_000., 250., "2000 ms"),
                "attention.volume" => (0., 1., 0.1, "40%"),
                _ => panic!("unexpected numeric setting {id}"),
            };
            assert_eq!((range.min, range.max, range.step), (min, max, step), "{id}");
            assert_eq!((range.format)(default.as_f64().unwrap()), label, "{id}");
        }
    }
}

#[test]
fn settings_dialog_keeps_the_opening_panel_and_finds_native_scrolling() {
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    settings::show(&tui, None);
    wait_for(&app, "Search settings");
    assert_dialog(&app, "E.18a/settings", "Search settings");

    app.press("down");
    app.press("down");
    assert_dialog(&app, "E.18a/settings-down", "Search settings");

    settings::show(&tui, None);
    app.type_text("scroll");
    support::wait_for_all(&app, &["Scrollbar", "Прокрутка", "Плавная прокрутка в Kitty"]);
}

#[test]
fn settings_dialog_shows_configured_speed_and_image_options() {
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(
        &app,
        support::component_info(json!({
            "animations": true,
            "session": { "sidebar": "hide" },
            "scroll": { "speed": 2.5 },
            "leader": { "timeout": 2250 },
        })),
        None,
    );
    settings::show(&tui, None);
    app.type_text("speed");
    wait_for(&app, "Скорость прокрутки");
    assert_eq!(footer(&app, "Скорость прокрутки"), "2.50");

    let app = TestApp::new(80, 30);
    let tui =
        support::mount_empty(&app, support::component_info(json!({ "experimental": { "rich_media": true } })), None);
    settings::show(&tui, None);
    app.type_text("images");
    assert_dialog(&app, "E.18a/settings-rich-media", "Transcript images");
}

#[test]
fn proteus_scroll_preferences_default_on_without_overriding_animation_or_mouse_settings() {
    let info = opencode_local::cli_config::Info::default();
    assert!(info.kitty_smooth_scroll());
    assert!(info.middle_button_scroll());
    assert_eq!(info.to_value(), json!({}));

    let app = TestApp::new(100, 30);
    let info = support::component_info(json!({"mouse": false, "scroll": {"speed": 2, "acceleration": true}}));
    let tui = support::mount_empty(&app, info, None);
    app.type_text("/settings");
    wait_for(&app, "Настройки");
    app.press("return");
    wait_for(&app, "Search settings");
    app.type_text("kitty");
    support::wait_for_all(&app, &["Прокрутка", "Плавная прокрутка в Kitty", "без tmux"]);
    assert_eq!(footer(&app, "Плавная прокрутка в Kitty"), "вкл");
    app.press("left");
    assert!(!tui.settings.info().kitty_smooth_scroll());
    assert!(tui.settings.info().middle_button_scroll());
    app.press("right");
    assert!(tui.settings.info().kitty_smooth_scroll());
    assert_eq!(tui.settings.info().animations, Some(false));
    assert_eq!(tui.settings.info().mouse, Some(false));
}

#[test]
fn proteus_scroll_preferences_survive_reopen_without_rewriting_legacy_options() {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::xdg_paths(home.path());
    std::fs::create_dir_all(&paths.config).unwrap();
    let file = CliConfig::with_content(&paths, None);
    std::fs::write(
        file.path(),
        r#"{
  // keep existing preferences
  "scroll": { "speed": 2.5, "acceleration": true },
  "session": { "permissions": "prompt", "footer_cost": true },
  "diffs": { "view": "split", "tree": false, "single": true }
}
"#,
    )
    .unwrap();
    let info = file.get().unwrap();
    assert!(info.kitty_smooth_scroll() && info.middle_button_scroll());
    let app = TestApp::new(100, 30);
    let tui = support::mount_empty(&app, info, Some(Roots { paths: paths.clone(), storage_channel: "test".into() }));
    for (id, title) in
        [("scroll.kitty_smooth", "Плавная прокрутка в Kitty"), ("scroll.middle_button", "Прокрутка средней кнопкой")]
    {
        settings::show(&tui, Some(id));
        wait_for(&app, title);
        assert_eq!(footer(&app, title), "вкл");
        app.press("return");
        assert!(app.wait_until(WAIT, || tui.settings.pending_writes() == 0 && footer(&app, title) == "выкл"));
        app.press("escape");
    }
    let saved = CliConfig::with_content(&paths, None).get().unwrap();
    assert!(!saved.kitty_smooth_scroll() && !saved.middle_button_scroll());
    let value = saved.to_value();
    assert_eq!(
        value["scroll"],
        json!({"speed": 2.5, "acceleration": true, "kitty_smooth": false, "middle_button": false})
    );
    assert_eq!(value["session"]["permissions"], "prompt");
    assert_eq!(value["session"]["footer_cost"], true);
    assert_eq!(value["diffs"], json!({"view":"split","tree":false,"single":true}));
    assert!(std::fs::read_to_string(file.path()).unwrap().contains("// keep existing preferences"));
}

#[test]
fn a_wheel_step_in_a_dialog_scrolls_by_scroll_speed() {
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({ "scroll": { "speed": 2 } })), None);
    settings::show(&tui, None);
    let row = |title: &str| {
        wait_for(&app, title);
        app.text().lines().position(|line| line.contains(title)).unwrap() as i32
    };
    let before = row("Scrollbar");
    app.scroll(40, before as u16, true);
    app.advance(std::time::Duration::from_millis(1));
    let after = row("Scrollbar");
    assert_eq!(before - after, 2, "one wheel step did not move two rows:\n{}", app.text());
}

#[test]
fn experiments_dialog_matches_recorded_cells() {
    let app = TestApp::new(80, 24);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    experiments::show(&tui);
    wait_for(&app, "Experiments");
    assert_dialog(&app, "E.18a/experiments", "Experiments");

    let app = TestApp::new(80, 24);
    let tui =
        support::mount_empty(&app, support::component_info(json!({ "experimental": { "client-mcp": true } })), None);
    experiments::show(&tui);
    app.press("down");
    assert_dialog(&app, "E.18a/experiments-on", "Experiments");

    let app = TestApp::new(80, 24);
    let tui =
        support::mount_empty(&app, support::component_info(json!({ "experimental": { "all_flags": true } })), None);
    experiments::show(&tui);
    wait_for(&app, "Experiments");
    assert_dialog(&app, "E.18a/experiments-flag", "Experiments");
}

fn column(line: &str, needle: &str) -> u16 {
    line[..line.find(needle).unwrap()].chars().count() as u16
}

/// The footer of the row titled `title`, without the marks of the selected row's `◀ value ▶` or `value ↵`.
fn footer(app: &TestApp, title: &str) -> String {
    // The home logo may be visible on either side of a centered dialog.
    // Only match text belonging to the panel, including its selection gutter.
    let screen = app.render();
    let width = opencode_ui::dialog::DialogSize::Medium.width().min(screen.width);
    let left = (screen.width - width) / 2;
    let panel: Vec<_> = (0..screen.height)
        .map(|y| screen.row(y).chars().skip(left as usize).take(width as usize).collect::<String>())
        .collect();
    let line = panel
        .iter()
        .find_map(|line| {
            let at = line.find(title)?;
            let gutter = line[..at].trim().trim_end_matches('▪');
            gutter.chars().all(|char| char == '┃' || char.is_whitespace()).then(|| &line[at..])
        })
        .unwrap_or_else(|| panic!("no {title:?} row:\n{screen}"));
    let value = line[title.len()..].trim();
    let value = value.strip_prefix("◀ ").and_then(|value| value.strip_suffix(" ▶")).unwrap_or(value);
    value.trim_end_matches(" ↵").to_owned()
}

#[test]
fn left_and_right_cycle_values_and_numbers_step_within_bounds() {
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    settings::show(&tui, Some("animations"));
    wait_for(&app, "Animations");
    assert_eq!(footer(&app, "Animations"), "off");
    app.press("right");
    assert_eq!(footer(&app, "Animations"), "on");
    assert_eq!(tui.settings.info().animations, Some(true));
    app.press("return");
    assert_eq!(footer(&app, "Animations"), "off");

    settings::show(&tui, Some("session.verbosity"));
    app.type_text("verbosity");
    assert_eq!(footer(&app, "Verbosity"), "low");
    app.press("left");
    assert_eq!(footer(&app, "Verbosity"), "high");
    app.press("right");
    assert_eq!(footer(&app, "Verbosity"), "low");

    settings::show(&tui, None);
    app.type_text("volume");
    for _ in 0..8 {
        app.press("right");
    }
    assert_eq!(footer(&app, "Volume"), "100%");
    assert_eq!(tui.settings.info().to_value()["attention"]["volume"].as_f64(), Some(1.0));
    settings::show(&tui, None);
    app.type_text("leader");
    app.press("right");
    assert_eq!(footer(&app, "Leader timeout"), "2250 ms");

    settings::show(&tui, Some("theme.mode"));
    app.type_text("color mode");
    app.press("right");
    assert_eq!(footer(&app, "Color mode"), "light");
    assert_eq!(tui.theme.borrow().mode(), opencode_ui::theme::ThemeMode::Light);
}

#[test]
fn the_palette_lists_settings_while_filtering_and_opens_the_one_chosen() {
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    app.press("ctrl+p");
    let palette = wait_for(&app, "Open settings");
    assert_eq!(palette.matches("Open settings").count(), 1, "{palette}");
    assert!(!palette.contains("Settings · "), "{palette}");
    app.type_text("reasoning");
    let filtered = wait_for(&app, "Settings · Session");
    assert!(filtered.contains("Thinking"), "{filtered}");
    app.press("return");
    wait_for(&app, "Search settings");
    app.press("right");
    assert_eq!(footer(&app, "Thinking"), "show");
    assert!(tui.dialogs.is_open());
}

#[test]
fn experiments_toggle_and_new_designs_graduated() {
    let app = TestApp::new(80, 24);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    // The new designs are the only ones: `opencode` is the new theme, `opencode-classic` the old one, and the
    // experiment is gone.
    let names = tui.theme.borrow().names();
    assert!(!names.iter().any(|name| name == "opencode2"));
    assert!(names.iter().any(|name| name == "opencode-classic"));
    experiments::show(&tui);
    wait_for(&app, "TUI tools");
    assert!(!app.text().contains("New designs"));
    app.press("right");
    assert!(tui.settings.experiment("client-mcp"));
    wait_for(&app, "TUI tools");
    assert_eq!(footer(&app, "TUI tools"), "on");
    app.press("return");
    assert!(!tui.settings.experiment("client-mcp"));
}

/// Toggling the Rich media entry writes the config unless `OPENCODE_FLAGS` decides the flag, which no setting
/// overrides: then it says so and leaves the config alone, whatever the config held.
#[test]
fn opencode_flags_keeps_an_experiment_from_changing() {
    // `OPENCODE_FLAGS`, and whether it decides `rich_media`.
    let lists = [
        (None, false),
        (Some("rich_media"), true),
        (Some("-rich_media"), true),
        (Some("all"), true),
        (Some(" all , -rich_media "), true),
        (Some("-all"), false),
        (Some("todo"), false),
    ];
    for (flags, decides) in lists {
        for configured in [None, Some(true), Some(false)] {
            let info = match configured {
                Some(on) => json!({ "experimental": { "rich_media": on } }),
                None => json!({}),
            };
            let deps = opencode_tui::Deps {
                config: support::config(support::component_info(info)),
                roots: None,
                route: opencode_tui::Route::Home,
                ..support::deps(std::sync::Arc::new(support::empty()))
            };
            let args = opencode_tui::Args { flags: flags.map(str::to_owned), ..opencode_tui::Args::default() };
            let h = support::mount_on(TestApp::new(100, 24), deps, args);
            let before = h.tui.settings.info().experimental.and_then(|flags| flags.get("rich_media").copied());
            experiments::show(&h.tui);
            wait_for(&h.app, "Rich media");
            h.app.type_text("Rich media");
            h.app.press("return");
            let after = h.tui.settings.info().experimental.and_then(|flags| flags.get("rich_media").copied());
            let case = format!("OPENCODE_FLAGS={flags:?}, experimental.rich_media={configured:?}");
            let warned = h.app.text().contains("OPENCODE_FLAGS sets Rich media");
            assert_eq!(warned, decides, "{case}:\n{}", h.app.text());
            if decides {
                assert_eq!(after, before, "{case} wrote the config");
            } else {
                assert!(after.is_some() && after != before, "{case} did not write the config: {after:?}");
            }
        }
    }
}

#[test]
fn debug_names_the_model_and_plugin_copies_drop_nul() {
    let fake = support::Fake::new(|seen| support::base(seen, support::DIRECTORY));
    let deps = opencode_tui::Deps { route: opencode_tui::Route::Home, ..support::deps(std::sync::Arc::new(fake)) };
    let harness = support::mount(100, 30, deps);
    harness.wait_for("Model M");
    let entries = debug::entries(&harness.tui);
    assert_eq!(entries.last(), Some(&("Model", "p/m".to_owned())));

    let capture = opencode_tui::features::links::testing::capture();
    let host = opencode_tui::plugins::host::host(&harness.tui);
    assert!(host.copy("a\0b"));
    assert_eq!(*capture.0.copied.borrow(), ["ab"]);
}

#[test]
fn slash_and_palette_offer_settings_and_leave_developer_commands_unregistered() {
    let app = TestApp::new(100, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    for id in ["opencode.debug", "app.debug", "app.console"] {
        assert!(!tui.keymap.commands().iter().any(|item| item.id == id), "{id}");
        assert!(tui.keymap.shortcut_all(id).is_none(), "{id}");
        tui.keymap.dispatch(id, None);
        assert!(!tui.dialogs.is_open(), "{id}");
    }
    assert!(!app.app().console().is_visible());
    assert!(app.app().debug_overlay().is_none());
    app.type_text("/settings");
    wait_for(&app, "Настройки");
    app.press("return");
    wait_for(&app, "Search settings");
    app.press("escape");
    app.press("ctrl+p");
    wait_for(&app, "Search commands");
    app.type_text("Open settings");
    wait_for(&app, "Open settings");
    app.press("return");
    wait_for(&app, "Search settings");
}

#[test]
fn internal_debug_dialog_still_reports_session_details_and_copy_failures() {
    let app = TestApp::new(100, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    debug::show(&tui);
    let screen = wait_for(&app, "Share this when reporting an issue");
    for label in ["Version", "Date", "OS", "Terminal", "Session ID", "Model"] {
        assert!(screen.contains(label), "{label}: {screen}");
    }
    assert!(screen.contains(&format!("{} (", debug::VERSION)), "{screen}");
    assert!(screen.contains("copy c"), "{screen}");
    // Copy fails in the headless fixture because it has no terminal.
    app.press("c");
    wait_for(&app, "Failed to copy to clipboard");
    assert!(app.text().contains("copy c"));
}

/// The terminal row names the program, its version and the multiplexer from the environment, so it runs in a child.
#[test]
fn the_debug_dialog_names_the_terminal_from_the_environment() {
    if std::env::var_os("OPENCODE_RS_TERMINAL_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "settings::the_debug_dialog_names_the_terminal_from_the_environment"])
            .env("OPENCODE_RS_TERMINAL_CHILD", "1")
            .env("TERM_PROGRAM", "ghostty")
            .env("TERM_PROGRAM_VERSION", "1.2")
            .env("TMUX", "/tmp/tmux")
            .env_remove("STY")
            .output()
            .unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        return;
    }
    let app = TestApp::new(100, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    debug::show(&tui);
    wait_for(&app, "ghostty 1.2 in tmux");
}

#[test]
fn the_devtools_bar_follows_the_setting_and_opens_panels() {
    let app = TestApp::new(100, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({ "debug": { "devtools": true } })), None);
    let screen = wait_for(&app, "Experiments");
    let bar = screen.lines().last().unwrap();
    assert_eq!(bar.trim_end(), " ↻ Server  ○ UI  Theme  Tools  Experiments", "{screen}");

    let row = app.size().1 - 1;
    app.click(column(bar, "Theme"), row);
    let panel = wait_for(&app, "Name");
    assert!(panel.contains("opencode"), "{panel}");
    assert!(panel.contains("Switch to light"), "{panel}");
    app.press("escape");
    assert!(!app.text().contains("Switch to light"));

    app.click(column(bar, "Tools"), row);
    wait_for(&app, "[ ] Time to first draw");
    let text = app.text();
    let (y, line) = text.lines().enumerate().find(|(_, line)| line.contains("[ ] Time to first draw")).unwrap();
    app.click(column(line, "["), y as u16);
    wait_for(&app, "[x] Time to first draw");
    assert_eq!(tui.settings.info().debug.and_then(|debug| debug.timing), Some(true));
    wait_for(&app, "Time to first draw: ");
    app.press("escape");
    // A click hits what the last frame drew.
    app.render();

    app.click(column(bar, "Experiments"), row);
    wait_for(&app, "TUI tools");
    app.press("escape");
    settings::show(&tui, Some("debug.devtools"));
    app.type_text("developer");
    app.press("right");
    app.press("escape");
    assert!(!app.text().contains("Experiments"), "{}", app.text());
}

#[test]
fn the_devtools_bar_hides_over_stats() {
    let app = TestApp::new(100, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({ "debug": { "devtools": true } })), None);
    wait_for(&app, "Experiments");
    tui.navigate(opencode_tui::Route::Plugin { id: "opencode.stats".into(), name: "stats".into() });
    app.render();
    assert!(!app.text().contains("Experiments"), "{}", app.text());
    tui.navigate(opencode_tui::Route::Home);
    wait_for(&app, "Experiments");
}

#[test]
fn the_devtools_bar_frees_what_it_draws_again() {
    let app = TestApp::new(100, 30);
    let _tui = support::mount_empty(&app, support::component_info(json!({ "debug": { "devtools": true } })), None);
    let bar = wait_for(&app, "Experiments").lines().last().unwrap().to_owned();
    let marker = Rc::new(());
    support::mark_at(&app, "Theme", 2, &marker);
    app.click(column(&bar, "Tools"), app.size().1 - 1);
    wait_for(&app, "[ ] Time to first draw");
    support::mark_at(&app, "[ ] Time to first draw", 2, &marker);
    app.press("escape");
    // A click hits what the last frame drew.
    app.render();
    app.click(column(&bar, "Theme"), app.size().1 - 1);
    wait_for(&app, "Switch to light");
    app.press("escape");
    app.render();
    assert_eq!(Rc::strong_count(&marker), 1);
}

#[test]
fn a_devtools_click_survives_redraws_between_press_and_release() {
    for (redraws, frames) in [(2, false), (5, false), (2, true), (5, true)] {
        let app = TestApp::new(100, 30);
        let tui = support::mount_empty(&app, support::component_info(json!({ "debug": { "devtools": true } })), None);
        let bar = wait_for(&app, "Experiments").lines().last().unwrap().to_owned();
        let (x, y) = (column(&bar, "Experiments"), app.size().1 - 1);
        app.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
        for redraw in 0..redraws {
            settings::update(&tui, move |draft| {
                settings::set_path(draft, &["debug", "timing"], json!(redraw % 2 == 0))
            });
            if frames {
                app.render();
            }
        }
        app.mouse(MouseEventKind::Up(MouseButton::Left), x, y);
        wait_for(&app, "TUI tools");
    }
}

const ORIGINAL: &str = "{\n  // my settings\n  \"$schema\": \"https://opencode.ai/v2/cli.json\",\n  \"session\": { \"thinking\": \"hide\" }\n}\n";

#[test]
fn settings_writes_preserve_comments_and_reload_external_changes() {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::xdg_paths(home.path());
    std::fs::create_dir_all(&paths.config).unwrap();
    let file = paths.config.join("cli.json");
    std::fs::write(&file, ORIGINAL).unwrap();
    let info = CliConfig::new(&paths).get().unwrap();
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(&app, info, Some(Roots { paths: paths.clone(), storage_channel: "test".into() }));

    settings::show(&tui, Some("session.thinking"));
    app.type_text("thinking");
    app.press("right");
    assert!(app.wait_until(WAIT, || footer(&app, "Thinking") == "show"));
    app.press("escape");
    experiments::show(&tui);
    wait_for(&app, "TUI tools");
    app.press("right");
    assert!(app.wait_until(WAIT, || { tui.settings.experiment("client-mcp") }));
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        text,
        "{\n  // my settings\n  \"$schema\": \"https://opencode.ai/v2/cli.json\",\n  \"session\": {\n    \"thinking\": \"show\"\n  },\n  \"experimental\": {\n    \"client-mcp\": true\n  }\n}\n"
    );
    // A whole number is written without a fractional suffix.
    settings::show(&tui, None);
    app.type_text("leader");
    app.press("right");
    let written = || std::fs::read_to_string(&file).unwrap();
    assert!(app.wait_until(WAIT, || written().contains("\"timeout\": 2250\n")), "{}", written());

    let second = CliConfig::with_content(&paths, None);
    let read = second.get().unwrap().to_value();
    assert_eq!(read["session"]["thinking"], "show");
    assert_eq!(read["experimental"]["client-mcp"], true);
    assert_eq!(read["leader"]["timeout"], 2250);
    second.update_value(|draft| draft["mouse"] = json!(false)).unwrap();
    let persisted = written();
    assert!(persisted.contains("// my settings"));
    let raw = opencode_local::jsonc::parse(&persisted).unwrap();
    assert_eq!(raw["mouse"], false);
    assert_eq!(raw["session"], read["session"]);
    assert_eq!(raw["experimental"], read["experimental"]);
    assert_eq!(raw["leader"], read["leader"]);
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(&app, CliConfig::new(&paths).get().unwrap(), None);
    settings::show(&tui, None);
    app.type_text("mouse capture");
    assert_eq!(footer(&app, "Mouse"), "off");
}

#[test]
fn a_settings_step_while_saving_is_ignored_after_a_theme_change() {
    use opentui::prelude::Event;
    use opentui::theme::ThemeMode;

    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::xdg_paths(home.path());
    std::fs::create_dir_all(&paths.config).unwrap();
    let config = CliConfig::new(&paths);
    std::fs::write(config.path(), "{}\n").unwrap();
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(
        &app,
        config.get().unwrap(),
        Some(Roots { paths: paths.clone(), storage_channel: "test".into() }),
    );
    settings::show(&tui, Some("animations"));
    wait_for(&app, "Animations");
    assert_eq!(footer(&app, "Animations"), "on");
    let lock = opencode_local::lock::acquire(
        &paths.state.join("locks"),
        &config.path().to_string_lossy(),
        &opencode_local::lock::Options::default(),
    )
    .unwrap();
    app.press("right");
    assert_eq!(tui.settings.pending_writes(), 1);
    app.event(Event::ThemeMode(ThemeMode::Light));
    app.press("right");
    assert_eq!(tui.settings.pending_writes(), 1, "the step after the theme change was written too");
    lock.release().unwrap();
    assert!(app.wait_until(WAIT, || tui.settings.pending_writes() == 0));
    assert_eq!(footer(&app, "Animations"), "off");
}

#[test]
fn an_experiment_change_while_saving_is_ignored_also_after_a_theme_change() {
    use opentui::prelude::Event;
    use opentui::theme::ThemeMode;

    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::xdg_paths(home.path());
    std::fs::create_dir_all(&paths.config).unwrap();
    let config = CliConfig::new(&paths);
    std::fs::write(config.path(), "{}\n").unwrap();
    let app = TestApp::new(80, 24);
    let tui = support::mount_empty(
        &app,
        config.get().unwrap(),
        Some(Roots { paths: paths.clone(), storage_channel: "test".into() }),
    );
    experiments::show(&tui);
    wait_for(&app, "TUI tools");
    let lock = opencode_local::lock::acquire(
        &paths.state.join("locks"),
        &config.path().to_string_lossy(),
        &opencode_local::lock::Options::default(),
    )
    .unwrap();
    app.press("right");
    assert_eq!(tui.settings.pending_writes(), 1);
    app.press("left");
    app.press("return");
    assert_eq!(tui.settings.pending_writes(), 1, "a change while saving was written too");
    app.event(Event::ThemeMode(ThemeMode::Light));
    app.press("right");
    assert_eq!(tui.settings.pending_writes(), 1, "the change after the theme change was written too");
    lock.release().unwrap();
    assert!(app.wait_until(WAIT, || tui.settings.pending_writes() == 0));
    assert!(tui.settings.experiment("client-mcp"));
    app.press("right");
    assert!(app.wait_until(WAIT, || !tui.settings.experiment("client-mcp")), "the guard ends with the write");
}

#[test]
fn an_experiment_write_that_lands_on_a_full_ui_queue_ends_saving() {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::xdg_paths(home.path());
    std::fs::create_dir_all(&paths.config).unwrap();
    let config = CliConfig::new(&paths);
    std::fs::write(config.path(), "{}\n").unwrap();
    let app = TestApp::new(80, 24);
    let tui = support::mount_empty(
        &app,
        config.get().unwrap(),
        Some(Roots { paths: paths.clone(), storage_channel: "test".into() }),
    );
    experiments::show(&tui);
    wait_for(&app, "TUI tools");
    let lock = opencode_local::lock::acquire(
        &paths.state.join("locks"),
        &config.path().to_string_lossy(),
        &opencode_local::lock::Options::default(),
    )
    .unwrap();
    app.press("right");
    assert_eq!(tui.settings.pending_writes(), 1);
    let proxy = tui.app.proxy();
    while proxy.post(|_| {}).is_ok() {}
    lock.release().unwrap();
    let written = || config.get().is_ok_and(|info| info.experiment("client-mcp"));
    let start = std::time::Instant::now();
    while !written() && start.elapsed() < WAIT {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(written(), "the write lands");
    // The worker tries to deliver its result while the queue is still full.
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(app.wait_until(WAIT, || tui.settings.pending_writes() == 0), "the write's result is delivered");
    assert!(tui.settings.experiment("client-mcp"));
    app.press("right");
    assert!(app.wait_until(WAIT, || !tui.settings.experiment("client-mcp")), "the guard ends with the write");
}

#[test]
fn an_outside_theme_change_restyles_each_kind_of_open_dialog_in_place() {
    use opencode_api::generated::SessionID;
    use opencode_tui::dialogs::rename;
    use opentui::prelude::Event;
    use opentui::theme::ThemeMode;

    type Open = fn(&TestApp, &opencode_tui::app::Tui);
    let cases: [(&str, Open); 3] = [
        ("select", |app, tui| {
            experiments::show(tui);
            app.type_text("e");
            app.press("down");
        }),
        ("prompt", |app, tui| {
            rename::show(tui, SessionID("ses_1".into()), Some("Old title".into()));
            app.type_text(" new");
            app.press("left");
        }),
        ("settings", |app, tui| {
            settings::show(tui, None);
            app.type_text("mo");
            app.press("down");
        }),
    ];
    let info =
        || opencode_local::cli_config::merge(&[Some(json!({ "theme": { "name": "opencode" }, "animations": false }))]);
    let rows = |screen: &opentui::native::Capture| -> Vec<Vec<opentui::native::Cell>> {
        (0..screen.height).map(|y| (0..screen.width).map(|x| screen.cell(x, y).unwrap().clone()).collect()).collect()
    };
    let light = |app: &TestApp, tui: &opencode_tui::app::Tui, file: bool| match file {
        true => settings::update(tui, |draft| settings::set_path(draft, &["theme", "mode"], json!("light"))),
        false => app.event(Event::ThemeMode(ThemeMode::Light)),
    };
    for file in [false, true] {
        for (name, open) in cases {
            let app = TestApp::new(80, 30);
            let tui = support::mount_empty(&app, info(), None);
            open(&app, &tui);
            let dark = app.render();
            light(&app, &tui, file);
            let restyled = app.render();
            assert_ne!(restyled, dark, "{name}: the dialog kept its theme");
            let fresh = TestApp::new(80, 30);
            let twin = support::mount_empty(&fresh, info(), None);
            light(&fresh, &twin, file);
            open(&fresh, &twin);
            assert_eq!(rows(&restyled), rows(&fresh.render()), "{name} (cli.json: {file})");
            app.type_text("x");
            fresh.type_text("x");
            assert_eq!(rows(&app.render()), rows(&fresh.render()), "{name} (cli.json: {file}) after typing");
        }
    }
}

#[test]
fn changing_the_color_mode_restyles_the_open_settings_dialog() {
    let app = TestApp::new(80, 30);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    settings::show(&tui, Some("theme.mode"));
    app.type_text("color mode");
    app.press("right");
    assert_eq!(tui.theme.borrow().mode(), opencode_ui::theme::ThemeMode::Light);
    let theme = tui.page().surface(opencode_ui::theme::Surface::Dialog);
    let screen = app.render();
    let y = (0..screen.height).find(|&y| screen.row(y).contains("color mode")).expect("the filter stays");
    let x = column(&screen.row(y), "color mode") as u32;
    let cell = screen.cell(x, y).unwrap();
    assert_eq!((cell.fg, cell.bg), (theme.text.formfield.base, theme.background.formfield.focused));
    let y = (0..screen.height).find(|&y| screen.row(y).contains("Color mode")).unwrap();
    let x = column(&screen.row(y), "Color mode") as u32;
    assert_eq!(screen.cell(x, y).unwrap().bg, theme.background.action.primary.focused);
    assert_eq!(footer(&app, "Color mode"), "light");
}
