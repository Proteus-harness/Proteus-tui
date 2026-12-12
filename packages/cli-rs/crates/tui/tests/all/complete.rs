//! Exercise completion through key bindings, submitted parts, and persisted recents.

use crate::support::{self, DIRECTORY, Fake, Harness, Log, WAIT, deref_harness, list};

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use opencode_tui::Deps;
use opencode_ui::path::Flavor;
use opencode_ui::prompt_input::parse::file_url;
use serde_json::{Value, json};

fn fake() -> Fake {
    Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/agent") => (
            200,
            list(
                DIRECTORY,
                json!([
                    support::agent("build", "primary", false),
                    support::agent("general", "subagent", false),
                    support::agent("explore", "all", false),
                    support::agent("secret", "subagent", true),
                ]),
            ),
        ),
        ("GET", "/api/command") => {
            (200, list(DIRECTORY, json!([{ "name": "review", "description": "Review changes" }])))
        }
        ("GET", "/api/skill") => (
            200,
            list(
                DIRECTORY,
                json!([{
                    "id": "release-notes", "name": "release-notes", "description": "Write release notes.",
                    "path": "/skills/release-notes/SKILL.md", "content": "",
                }]),
            ),
        ),
        ("GET", "/api/reference") => (
            200,
            list(
                DIRECTORY,
                json!([
                    { "name": "docs", "path": "/refs/docs", "source": { "type": "local", "path": "/refs/docs" } },
                    { "name": "hidden", "path": "/refs/h", "hidden": true, "source": { "type": "local", "path": "/refs/h" } },
                ]),
            ),
        ),
        ("GET", "/api/fs/find") => (
            200,
            list(DIRECTORY, json!([{ "path": "src/main.rs", "type": "file" }, { "path": "src", "type": "directory" }])),
        ),
        // The location's directory lists as it is; a subdirectory is `path.resolve`d, `D:\project\packages` on
        // Windows.
        ("GET", "/api/fs/list") => {
            let path = seen.param("path");
            let entries = match path.as_str() {
                "/project" => json!([
                    { "path": "packages", "type": "directory" }, { "path": ".git", "type": "directory" },
                    { "path": "README.md", "type": "file" },
                ]),
                path if path == Flavor::NATIVE.resolve(&["/project/packages"]) => json!([
                    { "path": "packages/tui", "type": "directory" }, { "path": "packages/cli", "type": "directory" },
                ]),
                _ => json!([]),
            };
            (200, list(DIRECTORY, entries))
        }
        ("GET", "/api/vcs") => (200, list(DIRECTORY, json!({ "branch": { "current": "main", "default": "main" } }))),
        ("POST", path) if path.ends_with("/prompt") => {
            (200, support::prompted(seen, seen.body["delivery"].as_str().unwrap_or("steer")))
        }
        ("POST", path) if path.ends_with("/command") || path.ends_with("/move") => (204, Value::Null),
        _ => support::base(seen, DIRECTORY),
    })
}

struct Setup {
    harness: Harness,
    seen: Log,
    home: opencode_util::temp::TempDir,
}

deref_harness!(Setup);

impl Setup {
    fn new() -> Self {
        Self::with_home(opencode_util::temp::tempdir().unwrap())
    }

    fn with_home(home: opencode_util::temp::TempDir) -> Self {
        let fake = fake();
        let seen = fake.log();
        let deps =
            Deps { roots: support::roots(support::paths(home.path()), "latest"), ..support::deps(Arc::new(fake)) };
        let setup = Self { harness: support::mount(90, 30, deps), seen, home };
        setup.wait_for("Model M");
        setup
    }

    fn requests(&self, method: &str, suffix: &str) -> Vec<(String, Value)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.method == method && seen.path.ends_with(suffix))
            .map(|seen| (seen.query.clone(), seen.body.clone()))
            .collect()
    }

    fn wait_request(&self, method: &str, suffix: &str, count: usize) -> Vec<(String, Value)> {
        let found = self.app.wait_until(WAIT, || self.requests(method, suffix).len() >= count);
        assert!(found, "no {method} …{suffix}: {:?}\n{}", self.seen.lock().unwrap(), self.app.text());
        self.requests(method, suffix)
    }

    fn state_file(&self, name: &str) -> String {
        std::fs::read_to_string(self.home.path().join("state").join(name)).unwrap_or_default()
    }

    fn wait_file(&self, name: &str, text: &str) -> String {
        let found = self.app.wait_until(WAIT, || self.state_file(name).contains(text));
        assert!(found, "{name} has {:?}\n{}", self.state_file(name), self.app.text());
        self.state_file(name)
    }
}
#[test]
fn slash_lists_commands_and_enter_runs_one_without_arguments() {
    let setup = Setup::new();
    setup.app.type_text("/");
    let screen = setup.wait_for("/clear");
    for option in ["/copy", "/exit", "/help", "/models"] {
        assert!(screen.contains(option), "{option:?} missing:\n{screen}");
    }
    for unavailable in ["/agents", "/btw", "/cd", "/compact", "/connect", "/debug"] {
        assert!(!screen.contains(unavailable), "unexpected {unavailable:?}:\n{screen}");
    }
    setup.app.type_text("re");
    setup.wait_for("Review changes");
    for _ in 0..2 {
        setup.app.press("backspace");
    }
    // One row per command, under the alias the search names.
    setup.app.type_text("resu");
    let screen = setup.wait_for("/resume");
    assert_eq!((screen.matches("Выбрать чат").count(), screen.contains("/sessions")), (1, false), "{screen}");
    setup.app.press("return");
    setup.wait_for("Fix the parser");
    assert_eq!(setup.text(), "");
    assert!(setup.requests("POST", "/prompt").is_empty());
}

/// Check the complete local registry, including aliases, before adding Core commands.
#[test]
fn slash_names_and_aliases_match_the_proteus_session() {
    let setup = Setup::new();
    let mut expected = vec![
        ("app.exit", "exit", vec!["q", "quit"]),
        ("help.show", "help", vec![]),
        ("messages.copy", "copy", vec![]),
        ("model.list", "models", vec!["model"]),
        ("opencode.settings", "settings", vec![]),
        ("session.clear", "clear", vec![]),
        ("session.export", "export", vec![]),
        ("session.list", "sessions", vec!["continue", "resume"]),
        ("session.new", "new", vec![]),
        ("session.timeline", "timeline", vec![]),
        ("theme.switch", "themes", vec![]),
        ("variant.list", "effort", vec!["thinking", "variants"]),
    ];
    if ["VISUAL", "EDITOR"].iter().any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty())) {
        expected.push(("prompt.editor", "editor", vec![]));
    }
    let mut expected: Vec<_> =
        expected.into_iter().map(|(id, name, aliases)| format!("{id} /{name} {aliases:?}")).collect();
    expected.sort();
    let mut actual: Vec<_> = setup
        .tui
        .keymap
        .commands()
        .into_iter()
        .filter_map(|command| {
            let slash = command.slash?;
            let mut aliases = slash.aliases;
            aliases.sort();
            Some(format!("{} /{} {aliases:?}", command.id, slash.name))
        })
        .collect();
    actual.sort();
    assert_eq!(actual, expected);
}

fn core_catalog(commands: Value) -> crate::prompt::Setup {
    let setup = crate::prompt::Setup::serving(
        crate::prompt::session_route(),
        vec![("/api/command", list(DIRECTORY, commands))],
        100,
    );
    setup.ready();
    setup.wait("Core command catalog", || {
        setup.tui.data.read(|state| state.location(None).is_some_and(|location| location.command.is_some()))
    });
    setup
}

#[test]
fn proteus_catalog_duplicates_have_one_slash_and_palette_entry() {
    let setup = core_catalog(json!([
        { "name": "review", "description": "First review" },
        { "name": "review", "description": "Repeated review" },
        { "name": "model", "description": "Duplicate alias" },
        { "name": "models", "description": "Duplicate picker" },
    ]));
    setup.app.type_text("/rev");
    let screen = setup.wait_for("First review");
    assert_eq!(screen.matches("/review").count(), 1, "{screen}");
    assert!(!screen.contains("Repeated review"), "{screen}");
    setup.app.press("ctrl+c");
    setup.app.type_text("/model");
    let screen = setup.wait_for("Выбрать модель");
    assert_eq!(screen.matches("Выбрать модель").count(), 1, "{screen}");
    assert!(!screen.contains("Duplicate"), "{screen}");
    setup.app.press("return");
    setup.wait_for("Search models");
    setup.app.press("escape");
    setup.wait_gone("Search models");

    setup.app.press("ctrl+p");
    setup.wait_for("Search commands");
    setup.app.type_text("review");
    let screen = setup.wait_for("/review");
    assert_eq!(screen.matches("/review").count(), 1, "{screen}");
    assert!(!screen.contains("Repeated review"), "{screen}");
    setup.app.press("escape");
    setup.wait_gone("Search commands");
    setup.app.press("ctrl+p");
    setup.wait_for("Search commands");
    setup.app.type_text("model");
    let screen = setup.wait_for("Switch model");
    assert!(!screen.contains("/model") && !screen.contains("Duplicate"), "{screen}");
    assert!(setup.requests("POST", "/command").is_empty());
    assert!(setup.requests("POST", "/prompt").is_empty());
}

#[test]
fn proteus_exact_mode_command_beats_model_picker_on_enter_and_tab() {
    for key in ["return", "tab"] {
        let setup = core_catalog(json!([
            { "name": "mode", "description": "Показать или выбрать режим разрешений" },
            { "name": "model", "description": "Select by name" },
        ]));
        setup.app.type_text("/mode");
        let screen = setup.wait_for_all(&["Показать или выбрать режим", "Выбрать модель"]);
        assert!(screen.find("Показать или выбрать режим") < screen.find("Выбрать модель"), "{key}: {screen}");
        setup.app.press(key);
        assert_eq!(setup.text(), "/mode ", "{key}: {}", setup.app.text());
        assert!(!setup.tui.dialogs.is_open());
        assert!(setup.requests("POST", "/command").is_empty());
        setup.app.press("return");
        let sent = setup.wait_request("POST", "/api/session/ses_a/command", 1);
        assert_eq!(sent[0]["name"], "mode");
        assert_eq!(sent[0]["text"], "");
        assert!(setup.requests("POST", "/prompt").is_empty());

        setup.app.type_text("/model");
        setup.wait_for("Выбрать модель");
        setup.app.press("return");
        setup.wait_for("Search models");
        assert_eq!(setup.requests("POST", "/command").len(), 1);
    }
}

#[test]
fn proteus_model_arguments_need_a_catalog_entry_and_preserve_the_argument_text() {
    let setup = core_catalog(json!([{ "name": "models" }]));
    setup.app.type_text("/model blue");
    setup.app.press("return");
    setup.wait_for("Неизвестная команда");
    assert_eq!(setup.textarea().text(), "/model blue");
    assert!(setup.requests("POST", "/command").is_empty());
    assert!(setup.requests("POST", "/prompt").is_empty());

    let setup = core_catalog(json!([{ "name": "model" }]));
    setup.app.type_text("/model  family/opaque");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/command", 1);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["name"], "model");
    assert_eq!(sent[0]["text"], " family/opaque");
    assert!(setup.requests("POST", "/prompt").is_empty());
}

#[test]
fn proteus_reserved_commands_do_not_reach_the_server_even_when_advertised() {
    for name in ["help", "clear", "exit", "quit", "q"] {
        let setup = core_catalog(json!([{ "name": name, "description": "Remote collision" }]));
        setup.app.type_text(&format!("/{name} extra"));
        setup.app.press("return");
        setup.wait_for("Неизвестная команда");
        assert_eq!(setup.text(), format!("/{name} extra"));
        assert!(!setup.app.app().is_quitting());
        assert!(setup.requests("POST", "/command").is_empty());
        assert!(setup.requests("POST", "/prompt").is_empty());
        setup.app.press("ctrl+c");
        setup.app.type_text(&format!("/{name}"));
        assert!(!setup.app.text().contains("Remote collision"));
        setup.app.press("return");
        match name {
            "help" => setup.wait("local help", || setup.tui.dialogs.is_open()),
            "clear" => setup.wait("local new session", || *setup.tui.route() == opencode_tui::Route::Home),
            _ => assert!(setup.app.app().is_quitting(), "/{name} did not exit"),
        }
        assert!(setup.requests("POST", "/command").is_empty());
        assert!(setup.requests("POST", "/prompt").is_empty());
    }
}

#[test]
fn server_commands_complete_then_send_and_can_be_queued() {
    let setup = Setup::new();
    setup.app.type_text("/rev");
    setup.wait_for("Review changes");
    setup.app.press("return");
    assert_eq!(setup.text(), "/review ");
    setup.wait_gone("Review changes");
    setup.app.type_text("now");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/command", 1);
    assert_eq!(sent[0].1["name"], "review");
    assert_eq!(sent[0].1["text"], "now");
    assert_eq!(sent[0].1["delivery"], "steer");

    // `prompt.queue` (<leader>return) on an open list completes the server command first.
    setup.app.type_text("/rev");
    setup.wait_for("Review changes");
    setup.app.press("ctrl+x");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/command", 2);
    assert_eq!(sent[1].1["name"], "review");
    assert_eq!(sent[1].1["delivery"], "queue");
}

#[test]
fn agent_mentions_are_one_unit_and_are_sent_as_parts() {
    let setup = Setup::new();
    setup.app.type_text("ask @");
    let screen = setup.wait_for("@general");
    assert!(screen.contains("@explore"), "{screen}");
    assert!(!screen.contains("@build") && !screen.contains("@secret"), "{screen}");
    setup.app.type_text("gen");
    setup.wait_gone("@explore");
    setup.app.press("return");
    assert_eq!(setup.text(), "ask @general ");
    let marks = setup.textarea().extmarks();
    assert_eq!(marks.len(), 1);
    assert_eq!((marks[0].start, marks[0].end), (4, 12));
    assert!(marks[0].options.atomic && marks[0].options.style.is_some());
    setup.app.press("backspace");
    setup.app.press("backspace");
    assert_eq!(setup.text(), "ask ");
    assert!(setup.textarea().extmarks().is_empty());

    // Tab picks too; the part moves with the text typed before it.
    setup.app.type_text("@gen");
    setup.wait_for("@general");
    setup.app.press("tab");
    setup.app.type_text("now");
    setup.app.press("ctrl+a");
    setup.app.type_text("please ");
    setup.app.press("ctrl+e");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/prompt", 1);
    assert_eq!(sent[0].1["text"], "please ask @general now");
    assert_eq!(
        sent[0].1["agents"],
        json!([{ "name": "general", "mention": { "start": 11, "end": 19, "text": "@general" } }])
    );
    assert_eq!(sent[0].1["files"], json!([]));

    setup.app.press("up");
    assert_eq!(setup.text(), "please ask @general now");
    let marks = setup.textarea().extmarks();
    assert_eq!(marks.len(), 1);
    assert_eq!((marks[0].start, marks[0].end), (11, 19));
}

#[test]
fn a_theme_switch_restyles_mentions_and_the_popup_in_place() {
    support::assert_restyles_in_place(
        Setup::new,
        |setup| {
            setup.app.type_text("ask @gen");
            setup.wait_for("@general");
            setup.app.press("return");
            setup.app.type_text("and @ex");
        },
        |screen| screen.contains("@explore") && screen.contains("ask @general and @ex"),
    );
}

#[test]
fn a_mention_keeps_its_part_through_a_theme_switch() {
    let setup = Setup::new();
    setup.app.type_text("ask @gen");
    setup.wait_for("@general");
    setup.app.press("return");
    let before = setup.textarea().extmarks()[0];
    assert!(setup.tui.theme.borrow_mut().set("tokyonight"));
    setup.tui.theme_changed();
    let after = setup.textarea().extmarks();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].range(), before.range());
    assert!(after[0].options.atomic);
    let style = opencode_ui::code::syntax_theme(&setup.tui.page()).get("extmark.agent");
    assert_eq!(after[0].options.style, style);
    assert_ne!(after[0].options.style, before.options.style);
    setup.app.type_text("now");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/prompt", 1);
    assert_eq!(sent[0].1["text"], "ask @general now");
    assert_eq!(
        sent[0].1["agents"],
        json!([{ "name": "general", "mention": { "start": 4, "end": 12, "text": "@general" } }])
    );
}

// Undo restores the mention and its attachment (#63989's `rebindChip`).
#[test]
fn undo_brings_a_mention_back_with_its_attachment() {
    let setup = Setup::new();
    setup.app.type_text("ask @gen");
    setup.wait_for("@general");
    setup.app.press("return");
    let mark = setup.textarea().extmarks()[0];
    setup.app.press("backspace");
    setup.app.press("backspace");
    assert_eq!(setup.text(), "ask ");
    setup.app.press("super+z");
    assert_eq!(setup.text(), "ask @general");
    assert_eq!(setup.textarea().extmarks(), [mark]);
    // The space too, which closes the completion the restored mention opened.
    setup.app.press("super+z");
    assert_eq!(setup.text(), "ask @general ");
    setup.wait_gone("@explore");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/prompt", 1);
    assert_eq!(sent[0].1["text"], "ask @general ");
    assert_eq!(
        sent[0].1["agents"],
        json!([{ "name": "general", "mention": { "start": 4, "end": 12, "text": "@general" } }])
    );
}

#[test]
fn file_mentions_search_record_frecency_and_carry_line_ranges() {
    let setup = Setup::new();
    setup.app.type_text("@ma");
    setup.wait_for("src/main.rs");
    // `m`'s results can show before the search for `ma` goes out.
    let searched = setup.app.wait_until(WAIT, || {
        setup
            .requests("GET", "/api/fs/find")
            .iter()
            .any(|(query, _)| query.contains("query=ma") && query.contains("limit=20"))
    });
    assert!(searched, "{:?}", setup.requests("GET", "/api/fs/find"));
    setup.app.press("return");
    assert_eq!(setup.text(), "@src/main.rs ");
    // `path.resolve(cwd, path)`: `D:\project\src\main.rs` on Windows, with the working directory's drive.
    let main = Flavor::NATIVE.resolve(&[DIRECTORY, "src/main.rs"]);
    let frecency = setup.wait_file("frecency.jsonl", &serde_json::to_string(&main).unwrap());
    let line: Value = serde_json::from_str(frecency.lines().next().unwrap()).unwrap();
    assert_eq!(line["path"], main);
    assert_eq!(line["frequency"], 1);

    setup.app.type_text("@src/main.rs#3-5");
    // The list's row, not the typed text: until the search for it lands, Enter picks `#3`.
    setup.wait_for("┃ src/main.rs#3-5 ");
    setup.app.press("return");
    setup.app.type_text("fix");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/prompt", 1);
    assert_eq!(sent[0].1["text"], "@src/main.rs @src/main.rs#3-5 fix");
    assert_eq!(
        sent[0].1["files"],
        json!([
            { "uri": file_url(Flavor::NATIVE, &main), "name": "src/main.rs",
              "mention": { "start": 0, "end": 12, "text": "@src/main.rs" } },
            { "uri": format!("{}?start=3&end=5", file_url(Flavor::NATIVE, &main)), "name": "src/main.rs#3-5",
              "mention": { "start": 13, "end": 29, "text": "@src/main.rs#3-5" } },
        ])
    );
}

#[test]
fn skills_and_references_are_listed_and_sent() {
    let setup = Setup::new();
    setup.app.type_text("@");
    let rows = ["@release-notes", "Write release notes.", "@docs", "/refs/docs", "skill", "reference", "agent"];
    let listed = setup.app.wait_until(WAIT, || {
        let screen = setup.app.text();
        rows.iter().all(|row| screen.contains(row))
    });
    let screen = setup.app.text();
    assert!(listed, "{rows:?} missing:\n{screen}");
    assert!(!screen.contains("@hidden"), "{screen}");
    let finds = setup.requests("GET", "/api/fs/find").len();
    setup.app.type_text("docs");
    setup.wait_gone("@release-notes");
    setup.app.press("return");
    setup.app.type_text("@rel");
    setup.wait_for("@release-notes");
    setup.app.press("return");
    assert_eq!(setup.text(), "@docs @release-notes ");
    assert!(setup.requests("GET", "/api/fs/find").iter().all(|(query, _)| !query.contains("query=docs")), "{finds}");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/prompt", 1);
    assert_eq!(
        sent[0].1["files"],
        json!([{ "uri": file_url(Flavor::NATIVE, "/refs/docs"), "name": "docs",
                 "mention": { "start": 0, "end": 5, "text": "@docs" } }])
    );
    assert_eq!(
        sent[0].1["skills"],
        json!([{ "id": "release-notes", "mention": { "start": 6, "end": 20, "text": "@release-notes" } }])
    );
}

#[test]
fn cd_uses_only_an_advertised_command_and_never_moves_the_native_session() {
    let setup = Setup::new();
    setup.app.type_text("/cd packages/tui/");
    setup.app.press("return");
    setup.wait_for("Неизвестная команда");
    assert_eq!(setup.text(), "/cd packages/tui/");
    assert!(setup.requests("GET", "/api/fs/list").is_empty());
    assert!(setup.requests("POST", "/move").is_empty());
    assert!(setup.requests("POST", "/prompt").is_empty());
    assert!(setup.requests("POST", "/command").is_empty());

    let setup = core_catalog(json!([{ "name": "cd" }]));
    setup.app.type_text("/cd packages/tui/");
    setup.app.press("return");
    let sent = setup.wait_request("POST", "/api/session/ses_a/command", 1);
    assert_eq!(sent[0]["name"], "cd");
    assert_eq!(sent[0]["text"], "packages/tui/");
    assert!(setup.requests("GET", "/api/fs/list").is_empty());
    assert!(setup.requests("POST", "/move").is_empty());
}

#[test]
fn directory_recents_merge_without_exposing_the_filtered_cd_picker() {
    use opencode_local::lock;

    let home = opencode_util::temp::tempdir().unwrap();
    let state = home.path().join("state");
    std::fs::create_dir_all(state.join("latest/tui")).unwrap();
    std::fs::write(
        state.join("latest/tui/directory-recents.json"),
        r#"{"projects":{"project":[{"directory":"/legacy-dir","usedAt":1}]}}"#,
    )
    .unwrap();
    let acquire =
        |locks: &Path, file: &Path| lock::acquire(locks, &file.to_string_lossy(), &lock::Options::default()).unwrap();
    // The startup load waits on the frecency file first, so the touch runs before it reads the recents.
    let frecency = acquire(&state.join("locks"), &state.join("frecency.jsonl"));
    let setup = Setup::with_home(home);
    let recents = acquire(&state.join("latest/locks"), &state.join("latest/tui/directory-recents.json"));
    setup.tui.prompt.complete.touch(&setup.tui, "project", "/new-dir");
    frecency.release().unwrap();
    assert_eq!(setup.tui.prompt.complete.recents("project"), ["/new-dir"]);
    recents.release().unwrap();
    setup.wait("merged recents", || setup.tui.prompt.complete.recents("project").len() == 2);
    assert_eq!(setup.tui.prompt.complete.recents("project"), ["/new-dir", "/legacy-dir"]);
    let recents = setup.wait_file("latest/tui/directory-recents.json", "/new-dir");
    let recents: Value = serde_json::from_str(&recents).unwrap();
    assert_eq!(recents["projects"]["project"][0]["directory"], "/new-dir");
    setup.app.type_text("/cd ");
    setup.app.press("return");
    let screen = setup.wait_for("Неизвестная команда");
    assert!(!screen.contains("/legacy-dir") && !screen.contains("/new-dir"), "{screen}");
    assert!(setup.requests("GET", "/api/fs/list").is_empty());
}

#[test]
fn the_hidden_autocomplete_popup_mounts_no_option_rows() {
    let setup = Setup::new();
    setup.app.type_text("/theme");
    setup.wait_for("Выбрать тему");
    let marker = std::rc::Rc::new(());
    support::mark_at(&setup.app, "Выбрать тему", 1, &marker);
    assert!(std::rc::Rc::strong_count(&marker) > 1, "expected option rows to mount while visible");

    setup.app.press("escape");
    setup.wait_gone("Выбрать тему");
    setup.app.render();
    assert_eq!(std::rc::Rc::strong_count(&marker), 1, "hidden autocomplete popup still has mounted option rows");

    setup.app.press("backspace");
    setup.wait_for("Выбрать тему");
    setup.app.press("return");
    setup.wait_for("Search themes");
}

#[test]
fn escape_hides_and_ctrl_c_dismisses_the_command() {
    let setup = Setup::new();
    setup.app.type_text("/xyz");
    setup.wait_for("Команда не найдена");
    setup.app.press("escape");
    setup.wait_gone("Команда не найдена");
    assert_eq!(setup.text(), "/xyz");
    setup.app.press("backspace");
    setup.wait_for("Команда не найдена");
    setup.app.press("ctrl+c");
    setup.wait_gone("Команда не найдена");
    assert_eq!(setup.text(), "");
    // Up wraps to the last command and scrolls to it; Down wraps back to the first.
    setup.app.type_text("/");
    setup.wait_for("/clear");
    setup.app.press("up");
    setup.wait_gone("/clear");
    assert!(setup.app.text().contains("/timeline"), "{}", setup.app.text());
    setup.app.press("down");
    setup.wait_for("/clear");
}

#[test]
fn an_open_list_stays_open_when_the_route_mounts_again() {
    let setup = Setup::new();
    setup.app.type_text("/se");
    setup.wait_for("/sessions");
    setup.app.press("down");
    let before = setup.app.render().text();
    opencode_plugin::Host::remount(&*opencode_tui::plugins::host::host(&setup.tui));
    assert_eq!(setup.app.render().text(), before);
    setup.app.type_text("ssions");
    setup.wait_for("/sessions");
    setup.app.press("return");
    setup.wait_for("Fix the parser");
    assert_eq!(setup.text(), "");
}

#[test]
fn a_list_typed_before_a_remounted_composer_lays_out_shows_every_row() {
    let screen = |remount: bool| {
        let setup = Setup::new();
        setup.app.render();
        if remount {
            opencode_plugin::Host::remount(&*opencode_tui::plugins::host::host(&setup.tui));
        }
        setup.app.type_text("/se");
        setup.wait_for("Настройки");
        setup.app.render();
        setup.app.advance(Duration::from_millis(50));
        setup.app.render().text()
    };
    let twin = screen(false);
    assert!(twin.contains("/sessions") && twin.contains("/settings"), "{twin}");
    assert_eq!(screen(true), twin);
}

#[test]
fn the_replay_settles_a_list_typed_before_its_composer_laid_out() {
    let screen = |remount: bool| {
        let setup = Setup::new();
        setup.app.render();
        if remount {
            opencode_plugin::Host::remount(&*opencode_tui::plugins::host::host(&setup.tui));
        }
        setup.app.type_text("/se");
        setup.wait_for("Настройки");
        let settled = crate::app::settle(&setup.app, &|| 0, None, |_| true);
        (settled, setup.app.render().text())
    };
    let (twin, text) = screen(false);
    assert!(text.contains("/sessions") && text.contains("/settings"), "{text}");
    let (remounted, after) = screen(true);
    assert!(remounted == twin, "{after}\nthe twin:\n{text}");
}

#[test]
fn an_open_list_keeps_its_height_across_two_remounts_in_one_turn() {
    let setup = Setup::new();
    setup.app.type_text("/se");
    setup.wait_for("/sessions");
    setup.app.press("down");
    let before = setup.app.render().text();
    let host = opencode_tui::plugins::host::host(&setup.tui);
    opencode_plugin::Host::remount(&*host);
    opencode_plugin::Host::remount(&*host);
    assert_eq!(setup.app.render().text(), before);
}

#[test]
fn a_dialog_over_an_open_list_keeps_its_keys_across_a_remount() {
    let setup = Setup::new();
    let remount = || opencode_plugin::Host::remount(&*opencode_tui::plugins::host::host(&setup.tui));
    setup.app.type_text("/se");
    setup.wait_for("/sessions");
    for close in ["escape", "ctrl+c"] {
        setup.dispatch("opencode.settings");
        setup.wait_for("Search settings");
        remount();
        assert_eq!(setup.tui.keymap.mode(), "modal", "{close}");
        setup.app.press(close);
        assert!(!setup.tui.dialogs.is_open(), "{close} left the dialog open:\n{}", setup.app.text());
        assert!(!setup.app.app().is_quitting(), "{close} ended the client");
        setup.wait_for("/sessions");
        assert_eq!(setup.text(), "/se");
    }
}

#[test]
fn a_file_list_keeps_its_results_and_selection_across_a_remount() {
    let picked = |remount: bool| {
        let setup = Setup::new();
        setup.app.type_text("@ma");
        let searched = setup.app.wait_until(WAIT, || {
            setup.requests("GET", "/api/fs/find").iter().any(|(query, _)| query.contains("query=ma"))
        });
        assert!(searched, "{:?}", setup.requests("GET", "/api/fs/find"));
        setup.wait_for("src/main.rs");
        let searches = setup.requests("GET", "/api/fs/find").len();
        setup.app.press("down");
        if remount {
            opencode_plugin::Host::remount(&*opencode_tui::plugins::host::host(&setup.tui));
        }
        let again =
            setup.app.wait_until(Duration::from_millis(200), || setup.requests("GET", "/api/fs/find").len() > searches);
        assert!(!again, "searched again: {:?}", setup.requests("GET", "/api/fs/find"));
        setup.app.press("return");
        setup.text()
    };
    let twin = picked(false);
    assert_ne!(twin, "@src/main.rs ", "row 1 is another row than the first");
    assert_eq!(picked(true), twin);
}

fn mention_main(setup: &Setup) {
    setup.app.type_text("@ma");
    setup.wait_for("src/main.rs");
    setup.app.press("return");
    setup.app.press("ctrl+c");
}

#[test]
fn frecency_tracks_visits_from_another_window_and_after_restart() {
    let setup = Setup::new();
    mention_main(&setup);
    mention_main(&setup);
    let rust = setup.wait_file("frecency.jsonl", "\"frequency\":2");
    assert_eq!(rust.lines().count(), 2, "{rust}");
    let state = setup.home.path().join("state");

    // Reopening compacts the file by path before appending two independent visits.
    let main = Flavor::NATIVE.resolve(&[DIRECTORY, "src/main.rs"]);
    let readme = Flavor::NATIVE.resolve(&[DIRECTORY, "README.md"]);
    let mut second = opencode_local::jsonl::Frecency::load(&state, Path::new(DIRECTORY));
    let last = second.data().get(main.as_str()).unwrap();
    assert_eq!(last.frequency, 2.0);
    let now = last.last_open as i64 + 1;
    second.update("src/main.rs", now);
    second.update("README.md", now + 1);
    assert_eq!(second.data()[main.as_str()].frequency, 3.0);
    assert_eq!(second.data()[readme.as_str()].frequency, 1.0);
    let persisted = std::fs::read_to_string(state.join("frecency.jsonl")).unwrap();
    assert_eq!(persisted.lines().next(), rust.lines().nth(1));
    assert_eq!(persisted.lines().count(), 3, "{persisted}");

    let home = opencode_util::temp::TempDir::new().unwrap();
    std::fs::create_dir_all(home.path().join("state")).unwrap();
    std::fs::copy(state.join("frecency.jsonl"), home.path().join("state/frecency.jsonl")).unwrap();
    let again = Setup::with_home(home);
    mention_main(&again);
    let written = again.wait_file("frecency.jsonl", "\"frequency\":4");
    let last: Value = serde_json::from_str(written.lines().last().unwrap()).unwrap();
    assert_eq!((last["path"].clone(), last["frequency"].clone()), (json!(main), json!(4)));
    assert_eq!(written.lines().count(), 3, "{written}");
}
