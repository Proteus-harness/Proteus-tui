//! Proteus keeps the linked plugin registry and its subscriptions. The external
//! plugin manager and its package actions are not reachable through the TUI.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use opencode_plugin::abi::{self, Command};
use opencode_tui::plugins::host::host;
use opencode_tui::plugins::manager::ID;
use opencode_tui::{Deps, Route};

use crate::support::{self, Fake, Harness, Log};

fn open(plugins: &[&str]) -> (Harness, Log) {
    open_with(serde_json::json!({ "plugins": plugins }), Vec::new())
}

/// Home with `config` beside `animations: false` and the built-ins with `extra`.
fn open_with(config: serde_json::Value, extra: Vec<opencode_plugin::Builtin>) -> (Harness, Log) {
    let fake = Fake::new(|seen| match seen.path.as_str() {
        "/api/plugin" => (200, serde_json::json!({ "location": support::location("/tmp/app"), "data": [] })),
        _ => support::base(seen, "/tmp/app"),
    });
    let log = fake.log();
    let config = support::merge(serde_json::json!({ "animations": false }), config);
    let mut builtins = support::deps(Arc::new(support::empty())).builtins;
    builtins.extend(extra);
    let deps = Deps {
        route: Route::Home,
        config: support::config(support::decode(&config.to_string())),
        builtins,
        ..support::deps(Arc::new(fake))
    };
    let harness = support::mount(100, 30, deps);
    // The budget is not what these rows check. On the wall clock a loaded machine's stall in a call (memory reclaim,
    // swap), which is no wait on a run queue, is charged: enough of them make a plugin slow, a change of the plugin list
    // a reader hears beside the step's own. A call here takes no time; the slow row sets its own clock.
    let now = std::time::Instant::now();
    harness.tui.plugins.monitor().set_clock(move || now);
    settle(&harness);
    // Distinguish the host's initial read from requests a hidden command must not cause.
    harness.wait("the host's own read", || reads(&log) >= 1);
    (harness, log)
}

fn settle(harness: &Harness) {
    for _ in 0..3 {
        harness.app.advance(Duration::from_millis(1));
        harness.app.render();
    }
}

fn reads(log: &Log) -> usize {
    log.lock().unwrap().iter().filter(|seen| seen.path == "/api/plugin" && seen.method == "GET").count()
}

fn commands(harness: &Harness) -> BTreeSet<String> {
    harness.tui.keymap.commands().into_iter().map(|command| command.id).collect()
}

fn screen(harness: &Harness) -> String {
    harness.app.render().text()
}

fn assert_no_manager(harness: &Harness) {
    let names = commands(harness);
    assert!(names.iter().all(|id| !id.starts_with("plugins.") && !id.starts_with("opencode.plugins.")), "{names:?}");
    harness.dispatch("plugins.list");
    settle(harness);
    assert!(!harness.tui.dialogs.is_open(), "{}", screen(harness));
    let text = screen(harness);
    assert!(!text.contains("/plugins") && !text.contains("Open plugins"), "{text}");
}

fn assert_no_package_actions(log: &Log) {
    let log = log.lock().unwrap();
    assert!(log.iter().all(|seen| !seen.path.starts_with("/api/plugin/")), "{log:?}");
}

fn toggle(harness: &Harness, id: &str, active: bool) {
    let host = host(&harness.tui);
    assert_eq!(harness.tui.plugins.toggle(&host, id, active), Some(Ok(())), "{id}");
    host.remount();
    settle(harness);
}

#[test]
fn a_disabled_manager_holds_nothing_and_matches_one_never_enabled() {
    let (harness, log) = open(&[]);
    let before = reads(&log);
    let manager = opencode_plugin::Entry::plugin_key(ID);
    assert_eq!(status_of(&harness, &manager), Some((opencode_plugin::Status::Active, true)));
    assert_no_manager(&harness);
    toggle(&harness, ID, false);
    assert_eq!(status_of(&harness, &manager), Some((opencode_plugin::Status::Inactive, false)));
    let (twin, _) = open(&["-opencode.plugins"]);
    assert_eq!(commands(&harness), commands(&twin));
    assert_eq!(screen(&harness), screen(&twin));
    harness.tui.plugins.tell_plugins();
    assert_no_manager(&harness);
    toggle(&harness, ID, true);
    assert_eq!(status_of(&harness, &manager), Some((opencode_plugin::Status::Active, true)));
    assert_no_manager(&harness);
    assert_eq!(reads(&log), before);
    assert_no_package_actions(&log);
    harness.app.press("ctrl+p");
    harness.wait_for("Search commands");
    harness.app.type_text("plugins");
    let shown = screen(&harness);
    assert!(!shown.contains("Plugins") && !shown.contains("check for updates"), "{shown}");
    harness.app.press("escape");
    harness.wait_gone("Search commands");
}

/// A configured library is visible as a skipped entry, never a runnable plugin.
#[test]
fn a_native_library_is_listed_as_skipped() {
    let root = opencode_util::temp::tempdir().unwrap();
    let library = root.path().join(format!("probe.{}", std::env::consts::DLL_EXTENSION));
    std::fs::write(&library, b"never opened").unwrap();
    let target = library.to_string_lossy().into_owned();
    let (harness, _) = open(&[&target]);
    let external = opencode_tui::plugins::host::External {
        config_dir: root.path().join("config"),
        cwd: root.path().to_path_buf(),
    };
    opencode_tui::plugins::host::external(&harness.tui, external);
    settle(&harness);
    let entry = harness.tui.plugins.entries().into_iter().find(|entry| entry.target.as_deref() == Some(&*target));
    let skipped = opencode_plugin::Status::Skipped(opencode_plugin::SKIPPED_NATIVE.to_owned());
    assert_eq!(entry.map(|entry| entry.status), Some(skipped));
    let screen = harness.wait_for_all(&["1 plugin not loaded", "probe"]);
    let toast = harness.tui.toasts.current().unwrap();
    assert!(toast.action.is_none() && toast.message.contains("внешние библиотеки плагинов"), "{screen}");
    assert!(!toast.message.contains(&*root.path().to_string_lossy()));
    assert!(!harness.tui.plugins.loaded(&target));
    assert_no_manager(&harness);
}

/// A linked test plugin uses the normal ABI to show a keyed select, including
/// real host toggles. This exercises filtering, focus and updates without
/// enabling the legacy manager or registering its commands.
fn inspector() -> abi::Plugin {
    fn show(host: &dyn abi::Host) {
        let mut rows = host.plugins();
        rows.retain(|entry| entry.id.starts_with("test.") || entry.origin == abi::PluginOrigin::Configured);
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        let options = rows
            .into_iter()
            .map(|entry| {
                let footer = format!("{:?}", entry.status).to_ascii_lowercase();
                let row = abi::SelectOption::new(entry.id, entry.key.clone()).footer(footer);
                // Select omits disabled rows. Configured entries use the read-only
                // refresh action; only linked plugins get a toggle.
                if entry.origin == abi::PluginOrigin::Configured { row } else { row.toggle(entry.key) }
            })
            .collect();
        let select = abi::Select::new("Native registry", options, abi::Action::command("inspect.open")).key("inspect");
        host.dialog(abi::Dialog::Select(select));
    }
    fn setup(setup: &mut abi::Setup) -> Result<(), String> {
        setup.command(Command::new("inspect.open"), |host, _| show(host));
        setup.on_plugins(|host| {
            if host.dialog_open("inspect") {
                show(host);
            }
        });
        Ok(())
    }
    abi::Plugin { id: "registry.inspector", setup }
}

#[test]
fn a_native_select_observes_skipped_entries_without_activating_them() {
    let (harness, log) = open_with(serde_json::json!({"plugins":["legacy-report"]}), vec![inspector().into()]);
    harness.tui.plugins.tell_plugins();
    settle(&harness);
    assert_no_manager(&harness);
    let read = reads(&log);
    harness.dispatch("inspect.open");
    let shown = harness.wait_for_all(&["Native registry", "legacy-report", "skipped"]);
    assert!(!shown.contains("check for updates"), "{shown}");
    harness.app.press("enter");
    settle(&harness);
    harness.wait_for_all(&["Native registry", "legacy-report", "skipped"]);
    let skipped = "target:legacy-report";
    assert_eq!(
        status_of(&harness, skipped),
        Some((opencode_plugin::Status::Skipped(opencode_plugin::SKIPPED_OFF.into()), false))
    );
    assert_eq!(harness.tui.plugins.toggle_entry(&host(&harness.tui), skipped, true), None);
    opencode_tui::plugins::host::add(&harness.tui, watcher().into());
    harness.wait_for("test.watch");
    toggle(&harness, "test.watch", false);
    harness.wait_for_all(&["test.watch", "inactive", "legacy-report", "skipped"]);
    harness.app.press("escape");
    harness.wait_gone("Native registry");
    toggle(&harness, "test.watch", true);
    assert_no_manager(&harness);
    assert_eq!(reads(&log), read);
    assert_no_package_actions(&log);
}

thread_local! {
    static HEARD: RefCell<Vec<Vec<String>>> = const { RefCell::new(Vec::new()) };
}

/// A plugin that logs the plugin list at each change it hears of, and one command that panics.
fn watcher() -> abi::Plugin {
    fn setup(setup: &mut abi::Setup) -> Result<(), String> {
        setup.on_plugins(|host| HEARD.with_borrow_mut(|heard| heard.push(listed(&host.plugins()))));
        let command = Command::new("watch.boom");
        setup.command(command, |_, _| -> () { panic!("the watcher's command panics") });
        Ok(())
    }
    abi::Plugin { id: "test.watch", setup }
}

/// A plugin that panics on its command, which the delivery steps fail.
fn boom() -> abi::Plugin {
    fn setup(setup: &mut abi::Setup) -> Result<(), String> {
        setup.command(Command::new("boom.boom"), |_, _| -> () { panic!("boom") });
        Ok(())
    }
    abi::Plugin { id: "test.boom", setup }
}

fn listed(plugins: &[abi::PluginEntry]) -> Vec<String> {
    plugins
        .iter()
        .map(|entry| format!("{} {:?} {}{}", entry.id, entry.status, entry.active, slow(entry.slow.is_some())))
        .collect()
}

fn slow(slow: bool) -> &'static str {
    if slow { " slow" } else { "" }
}

/// The registry as the watcher would read it.
fn registry(harness: &Harness) -> Vec<String> {
    let entries = harness.tui.plugins.entries();
    entries
        .iter()
        .map(|entry| {
            let status = match entry.status {
                opencode_plugin::Status::Active => abi::PluginStatus::Active,
                opencode_plugin::Status::Inactive => abi::PluginStatus::Inactive,
                opencode_plugin::Status::Skipped(_) => abi::PluginStatus::Skipped,
                opencode_plugin::Status::Failed(_) => abi::PluginStatus::Failed,
                opencode_plugin::Status::Pending => abi::PluginStatus::Pending,
                opencode_plugin::Status::Declined => abi::PluginStatus::Declined,
            };
            format!("{} {status:?} {}{}", entry.id, entry.active, slow(entry.slow.is_some()))
        })
        .collect()
}

#[test]
fn a_plugin_hears_each_change_of_the_plugin_list_once() {
    for seed in 0..6u32 {
        let (harness, _) = open(&[]);
        opencode_tui::plugins::host::add(&harness.tui, watcher().into());
        settle(&harness);
        HEARD.take();
        let (mut n, mut added, mut expected) = (seed, false, Vec::new());
        let mut before = registry(&harness);
        for _ in 0..10 {
            n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let step = (n >> 16) % 6;
            match step {
                0 => {
                    let id = "opencode.home.footer";
                    let active = harness.tui.plugins.entries().iter().any(|entry| entry.id == id && entry.active);
                    toggle(&harness, id, !active);
                }
                1 => {
                    let active = harness.tui.plugins.entries().iter().any(|e| e.id == "opencode.stats" && e.active);
                    toggle(&harness, "opencode.stats", !active);
                }
                2 if !added => {
                    added = true;
                    opencode_tui::plugins::host::add(&harness.tui, boom().into());
                }
                2 | 3 => {
                    // Deliberately panic in the plugin. The host catches the first call,
                    // revokes the command and keeps the observer alive for later changes.
                    harness.dispatch("boom.boom");
                    if added {
                        assert!(matches!(
                            status_of(&harness, "plugin:test.boom"),
                            Some((opencode_plugin::Status::Failed(_), true))
                        ));
                        assert_eq!(
                            status_of(&harness, "plugin:test.watch"),
                            Some((opencode_plugin::Status::Active, true))
                        );
                    }
                }
                4 => assert_no_manager(&harness),
                _ => {
                    opencode_tui::plugins::host::tell_plugins(&harness.tui);
                    settle(&harness);
                    opencode_tui::plugins::host::tell_plugins(&harness.tui);
                }
            }
            settle(&harness);
            let after = registry(&harness);
            if after != before {
                expected.push(after.clone());
            }
            before = after;
            let heard = HEARD.with_borrow(Clone::clone);
            assert_eq!(heard, expected, "seed {seed}, step {step}");
        }
    }
}

fn status_of(harness: &Harness, key: &str) -> Option<(opencode_plugin::Status, bool)> {
    let entries = harness.tui.plugins.entries();
    entries.into_iter().find(|entry| entry.key == key).map(|entry| (entry.status, entry.active))
}

/// Hold the one background catalog read open while a stale keybinding
/// attempts to dispatch the manager. No second read or dialog may appear.
struct Gated {
    inner: Fake,
    held: std::sync::Mutex<Vec<tokio::sync::oneshot::Sender<opencode_api::transport::Response>>>,
}

impl opencode_api::transport::Transport for Gated {
    fn send(
        &self,
        request: opencode_api::transport::Request,
    ) -> opencode_api::transport::BoxFuture<'_, Result<opencode_api::transport::Response, String>> {
        if request.method != "GET" || request.url.path() != "/api/plugin" {
            return self.inner.send(request);
        }
        let (send, answer) = tokio::sync::oneshot::channel();
        self.held.lock().unwrap().push(send);
        Box::pin(async move { answer.await.map_err(|error| error.to_string()) })
    }
}

#[test]
fn a_late_catalog_reply_reports_an_unavailable_plugin_without_opening_a_manager() {
    let root = opencode_util::temp::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let inner = Fake::new(|seen| support::base(seen, support::DIRECTORY));
    let log = inner.log();
    let gated = Arc::new(Gated { inner, held: Default::default() });
    let deps = Deps { route: Route::Home, ..support::deps(gated.clone()) };
    let harness = support::mount_still(100, 30, deps);
    harness.wait("a pending catalog read", || !gated.held.lock().unwrap().is_empty());
    opencode_tui::plugins::host::external(
        &harness.tui,
        opencode_tui::plugins::host::External {
            config_dir: root.path().join("config"),
            cwd: root.path().to_path_buf(),
        },
    );
    for _ in 0..2 {
        assert_no_manager(&harness);
    }
    let mut pending = std::mem::take(&mut *gated.held.lock().unwrap());
    assert_eq!(pending.len(), 1);
    let plugins = serde_json::json!([{
        "id":"late", "source":{"type":"package","target":"late.pkg","version":"1.0.0"},
        "features":{"server":true,"tui":true}, "state":{"status":"active"},
    }]);
    let body = support::list(support::DIRECTORY, plugins);
    assert!(pending.pop().unwrap().send(support::respond(200, &body)).is_ok());
    let shown = harness.wait_for_all(&["late.pkg", "1 plugin not loaded"]);
    assert!(!shown.contains("check for updates"), "{shown}");
    assert_eq!(
        status_of(&harness, "target:late.pkg"),
        Some((opencode_plugin::Status::Skipped(opencode_plugin::SKIPPED_OFF.into()), false))
    );
    assert_no_manager(&harness);
    assert!(gated.held.lock().unwrap().is_empty());
    assert_no_package_actions(&log);
}

fn quiet(id: &'static str) -> abi::Plugin {
    fn setup(_: &mut abi::Setup) -> Result<(), String> {
        Ok(())
    }
    abi::Plugin { id, setup }
}

#[test]
fn toggles_in_one_filtered_open_reach_the_selected_plugin_alone() {
    let (harness, log) = open_with(serde_json::json!({"plugins":["legacy-report"]}), vec![inspector().into()]);
    for id in ["test.a", "test.b"] {
        opencode_tui::plugins::host::add(&harness.tui, quiet(id).into());
    }
    opencode_tui::plugins::host::add(&harness.tui, boom().into());
    settle(&harness);
    harness.dispatch("inspect.open");
    harness.wait_for_all(&["Native registry", "legacy-report", "test.boom"]);
    harness.app.type_text("test.");
    harness.wait_gone("legacy-report");
    harness.wait_for("test.boom");
    let state = |harness: &Harness| -> Vec<(String, bool)> {
        ["test.a", "test.b", "test.boom"]
            .iter()
            .map(|id| {
                let (status, active) = status_of(harness, &opencode_plugin::Entry::plugin_key(id)).unwrap();
                (format!("{id} {status:?}"), active)
            })
            .collect()
    };
    let selected = |harness: &Harness| -> String {
        let text = harness.app.text();
        let row = text.lines().find(|line| line.contains('┃') && line.contains("test.")).unwrap_or_default();
        row.split_whitespace().find(|word| word.starts_with("test.")).unwrap_or_default().to_owned()
    };
    let row = |harness: &Harness, id: &str| -> String {
        let text = harness.app.text();
        text.lines().find(|line| line.split_whitespace().any(|word| word == id)).unwrap_or_default().to_owned()
    };
    harness.app.press("enter");
    settle(&harness);
    assert!(row(&harness, "test.a").contains("inactive"), "{}", harness.app.text());
    assert_eq!(selected(&harness), "test.a");
    assert_eq!(state(&harness).iter().map(|(_, active)| *active).collect::<Vec<_>>(), [false, true, true]);
    harness.app.press("down");
    harness.app.press("enter");
    settle(&harness);
    assert_eq!(selected(&harness), "test.b");
    assert_eq!(state(&harness).iter().map(|(_, active)| *active).collect::<Vec<_>>(), [false, false, true]);
    harness.app.press("down");
    settle(&harness);
    harness.dispatch("boom.boom");
    settle(&harness);
    assert!(row(&harness, "test.boom").contains("failed"), "{}", harness.app.text());
    assert_eq!(selected(&harness), "test.boom");
    assert!(state(&harness)[2].0.contains("Failed") && state(&harness)[2].1);
    assert_eq!(state(&harness)[..2].iter().map(|(_, active)| *active).collect::<Vec<_>>(), [false, false]);
    harness.app.press("enter");
    settle(&harness);
    assert!(!state(&harness)[2].1, "the failed plugin stayed active");
    assert_eq!(selected(&harness), "test.boom");
    assert_no_package_actions(&log);
}

#[test]
fn the_managers_own_commands_open_nothing() {
    let (harness, log) = open(&[]);
    let read = reads(&log);
    for name in ["internal", "check", "update", "error", "back", "asked"] {
        harness.tui.keymap.dispatch(&format!("opencode.plugins.{name}"), Some("tui:plugin:opencode.stats"));
        settle(&harness);
        assert!(!harness.tui.dialogs.is_open(), "{name}: {}", harness.app.text());
    }
    assert_eq!(reads(&log), read);
    assert_no_package_actions(&log);
}

#[test]
fn a_slow_built_in_gets_no_toast_and_an_added_plugin_does() {
    let (harness, _) = open(&[]);
    opencode_tui::plugins::host::add(&harness.tui, slowly().into());
    while harness.tui.toasts.current().is_some() {
        harness.tui.toasts.dismiss();
    }
    opencode_plugin::Host::slow(&*harness.tui, "opencode.stats", "2.0 ms a frame");
    assert!(harness.tui.toasts.current().is_none());
    opencode_plugin::Host::slow(&*harness.tui, "test.slowly", "2.0 ms a frame");
    let toast = harness.tui.toasts.current().expect("the added plugin was slow");
    assert_eq!(toast.title.as_deref(), Some("Plugin is slow: test.slowly"));
    assert_eq!(toast.message, "2.0 ms a frame");
    let action = toast.action.expect("the local disable action");
    assert_eq!(action.label, "Disable");
    (action.run)();
    settle(&harness);
    assert_eq!(status_of(&harness, "plugin:test.slowly"), Some((opencode_plugin::Status::Inactive, false)));
    assert_no_manager(&harness);
}

#[test]
fn a_skipped_entry_added_to_the_config_is_heard() {
    let (harness, _) = open(&[]);
    let root = opencode_util::temp::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let external = opencode_tui::plugins::host::External {
        config_dir: root.path().join("config"),
        cwd: root.path().to_path_buf(),
    };
    opencode_tui::plugins::host::external(&harness.tui, external);
    opencode_tui::plugins::host::add(&harness.tui, watcher().into());
    settle(&harness);
    HEARD.take();
    opencode_tui::dialogs::settings::update(&harness.tui, |draft| {
        opencode_tui::dialogs::settings::set_path(draft, &["plugins"], serde_json::json!(["legacy-added"]));
    });
    settle(&harness);
    let heard = HEARD.take();
    assert!(
        heard.last().is_some_and(|list| list.iter().any(|row| row.starts_with("legacy-added Skipped"))),
        "{heard:?}"
    );
}

#[test]
fn external_plugins_are_reported_once_and_listed() {
    let fake = Fake::new(|seen| match seen.path.as_str() {
        "/api/plugin" => {
            let energy = serde_json::json!({
                "id": "energy", "source": { "type": "package", "target": "opencode-energy@1.0.0" },
                "features": { "server": true, "tui": true }, "state": { "status": "active" },
            });
            (200, serde_json::json!({ "location": support::location("/tmp/app"), "data": [energy] }))
        }
        _ => support::base(seen, "/tmp/app"),
    });
    let log = fake.log();
    let config = serde_json::json!({ "animations": false, "plugins": ["opencode-tokens@0.1.3"] });
    let deps = Deps {
        route: Route::Home,
        config: support::config(support::decode(&config.to_string())),
        ..support::deps(Arc::new(fake))
    };
    let harness = support::mount(120, 30, deps);
    settle(&harness);
    let root = opencode_util::temp::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let pulse = root.path().join("config").join("plugins").join("pulse");
    std::fs::create_dir_all(&pulse).unwrap();
    std::fs::write(pulse.join("package.json"), r#"{ "name": "opencode-pulse-ticker" }"#).unwrap();
    let external = opencode_tui::plugins::host::External {
        config_dir: root.path().join("config"),
        cwd: root.path().to_path_buf(),
    };
    opencode_tui::plugins::host::external(&harness.tui, external);
    harness.wait("the notice", || {
        settle(&harness);
        harness.tui.toasts.current().is_some()
    });
    let toast = harness.tui.toasts.current().expect("the notice");
    assert_eq!(toast.title.as_deref(), Some("3 plugins not loaded"));
    // Entries from config, local discovery and the server share a single reason.
    let shown = harness.wait_for("3 plugins not loaded");
    assert!(toast.action.is_none());
    assert!(toast.message.contains("Внешние плагины в Proteus отключены."), "{shown}");
    let entries = harness.tui.plugins.entries();
    for name in ["opencode-tokens@0.1.3", "opencode-pulse-ticker", "opencode-energy@1.0.0"] {
        assert_eq!(toast.message.matches(name).count(), 1, "{name} in {:?}", toast.message);
        let entry = entries.iter().find(|entry| entry.id == name).unwrap();
        assert!(!entry.active && matches!(entry.status, opencode_plugin::Status::Skipped(_)));
        assert!(entry.key.starts_with("target:"));
        assert_eq!(harness.tui.plugins.toggle_entry(&host(&harness.tui), &entry.key, true), None);
    }
    assert!(!toast.message.contains(&*pulse.to_string_lossy()));
    assert_no_manager(&harness);
    harness.tui.toasts.dismiss();
    opencode_tui::plugins::host::reconcile(&harness.tui);
    settle(&harness);
    assert!(harness.tui.toasts.current().is_none(), "told again");
    assert_no_package_actions(&log);
}

#[test]
fn server_package_states_never_offer_unsupported_checks_or_updates() {
    for (status, version, updating) in [
        ("failed", "0123456789abcdef0123456789abcdef01234567", false),
        ("active", "1.0.0", true),
        ("active", "1.0.0", false),
    ] {
        let root = opencode_util::temp::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let fake = Fake::new(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/api/plugin") => {
                let state = if status == "failed" {
                    serde_json::json!({"status":"failed","error":"unavailable package"})
                } else {
                    serde_json::json!({"status":"active"})
                };
                let packages = serde_json::json!([{
                    "id":"pkg", "source":{"type":"package", "target":"pkg", "version":version, "outdated":true, "updating":updating},
                    "features":{"server":true, "tui":true}, "state":state
                }]);
                (200, support::list(support::DIRECTORY, packages))
            }
            ("POST", "/api/plugin/check" | "/api/plugin/update") => {
                (500, serde_json::json!({"_tag":"Broken","message":"the registry is down"}))
            }
            _ => support::base(seen, support::DIRECTORY),
        });
        let log = fake.log();
        let deps = Deps { route: Route::Home, ..support::deps(Arc::new(fake)) };
        let h = support::mount_still(100, 30, deps);
        opencode_tui::plugins::host::external(
            &h.tui,
            opencode_tui::plugins::host::External {
                config_dir: root.path().join("config"),
                cwd: root.path().to_path_buf(),
            },
        );
        let shown = if status == "failed" {
            h.wait_for_all(&["Plugin failed: pkg", "⊙ 1 plugin failed"])
        } else {
            h.wait_for_all(&["1 plugin not loaded", "pkg"])
        };
        assert!(h.tui.toasts.current().is_some_and(|notice| notice.action.is_none()), "{shown}");
        for missing in
            ["update ctrl+u", "view error enter", "checking for updates", "update available", "updating", "01234567"]
        {
            assert!(!shown.contains(missing), "{shown}");
        }
        let initial = reads(&log);
        assert_no_manager(&h);
        for action in ["check", "check", "update"] {
            h.tui.keymap.dispatch(&format!("opencode.plugins.{action}"), Some("server:pkg"));
            settle(&h);
        }
        assert_eq!(reads(&log), initial);
        assert_no_package_actions(&log);
        assert!(!h.tui.dialogs.is_open());
    }
}

#[test]
fn an_external_request_does_not_invite_approval_or_open_a_manager() {
    let (h, log) = open(&[]);
    opencode_plugin::Host::pending(&*h.tui, "local-report");
    let shown = h.wait_for("Plugin not loaded: local-report");
    let notice = h.tui.toasts.current().expect("the blocked request");
    assert!(notice.message.contains("Внешние плагины в Proteus отключены.") && notice.action.is_none(), "{shown}");
    assert_no_manager(&h);
    assert_no_package_actions(&log);
}

/// A plugin whose handler of the plugin list panics.
fn panicky() -> abi::Plugin {
    fn setup(setup: &mut abi::Setup) -> Result<(), String> {
        setup.on_plugins(|_| panic!("panicky hears the list"));
        Ok(())
    }
    abi::Plugin { id: "test.panicky", setup }
}

#[test]
fn a_panicking_plugin_list_handler_fails_its_plugin() {
    let (harness, _) = open(&[]);
    let plugin = opencode_plugin::Builtin::Plugin(panicky());
    opencode_tui::plugins::host::add(&harness.tui, plugin.into());
    opencode_tui::plugins::host::add(&harness.tui, quiet("test.a").into());
    settle(&harness);
    let status = status_of(&harness, "plugin:test.panicky").unwrap().0;
    let opencode_plugin::Status::Failed(error) = status else { panic!("{status:?}") };
    assert!(error.contains("on-plugins"), "{error}");
}

thread_local! {
    static CLOCK: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    static COST: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

fn slowly() -> abi::Plugin {
    fn setup(setup: &mut abi::Setup) -> Result<(), String> {
        setup.command(Command::new("slowly.work"), |_, _| {
            CLOCK.set(CLOCK.get() + COST.get());
        });
        Ok(())
    }
    abi::Plugin { id: "test.slowly", setup }
}

#[test]
fn a_plugin_hears_when_a_plugin_becomes_slow_and_stops() {
    let (harness, _) = open(&[]);
    opencode_tui::plugins::host::add(&harness.tui, watcher().into());
    opencode_tui::plugins::host::add(&harness.tui, slowly().into());
    let monitor = harness.tui.plugins.monitor();
    let base = std::time::Instant::now();
    monitor.set_clock(move || base + CLOCK.get());
    let limits = monitor.limits();
    monitor.set_limits(opencode_plugin::contain::Limits {
        frame: Duration::from_millis(1),
        window: 4,
        slow: 1,
        ..limits
    });
    settle(&harness);
    HEARD.take();
    let slowly = || {
        let heard = HEARD.with_borrow(|heard| heard.last().cloned()).unwrap_or_default();
        heard.iter().find(|row| row.starts_with("test.slowly")).is_some_and(|row| row.ends_with(" slow"))
    };
    let frames = |cost: u64, count: usize| {
        COST.set(Duration::from_micros(cost));
        for _ in 0..count {
            harness.dispatch("slowly.work");
            settle(&harness);
        }
    };
    frames(2000, 4);
    assert!(slowly(), "{:?}", HEARD.with_borrow(Clone::clone));
    let heard = HEARD.with_borrow(Vec::len);
    frames(3000, 2);
    opencode_tui::plugins::host::tell_plugins(&harness.tui);
    settle(&harness);
    assert_eq!(HEARD.with_borrow(Vec::len), heard, "the cost alone was told");
    frames(0, 6);
    assert!(!slowly(), "{:?}", HEARD.with_borrow(Clone::clone));
    frames(2000, 4);
    assert!(slowly(), "the second slow went untold");
    monitor.set_limits(limits);
}

fn titled() -> abi::Plugin {
    fn setup(setup: &mut abi::Setup) -> Result<(), String> {
        setup.command(Command::new("titled.show"), |host, input| {
            let action = abi::Action::command("titled.show");
            let mut select =
                abi::Select::new(input.unwrap_or_default(), vec![abi::SelectOption::new("row", "r")], action);
            select.key = Some("t".to_owned());
            host.dialog(abi::Dialog::Select(select));
        });
        Ok(())
    }
    abi::Plugin { id: "test.titled", setup }
}

#[test]
fn a_keyed_select_shown_again_takes_its_new_title() {
    let (harness, _) = open(&[]);
    opencode_tui::plugins::host::add(&harness.tui, titled().into());
    harness.tui.keymap.dispatch("titled.show", Some("First title"));
    harness.wait_for("First title");
    harness.tui.keymap.dispatch("titled.show", Some("Second title"));
    harness.wait_for("Second title");
}

fn presented() -> abi::Plugin {
    fn setup(setup: &mut abi::Setup) -> Result<(), String> {
        setup.command(Command::new("presented.select"), |host, input| {
            let action = abi::Action::command("presented.select");
            let rows = ["alpha", "beta", "gamma"].map(|row| abi::SelectOption::new(row, row)).to_vec();
            let select =
                abi::Select::new("Presented", rows, action).key("p").when(input == Some("on"), abi::Select::centered);
            host.dialog(abi::Dialog::Select(select));
        });
        setup.command(Command::new("presented.alert"), |host, _| {
            let alert = abi::Alert::new("Told", "said").size(abi::PanelSize::XLarge).centered();
            host.dialog(abi::Dialog::Alert(alert));
        });
        setup.command(Command::new("presented.confirm"), |host, _| {
            let action = abi::Action::command("presented.alert");
            let confirm = abi::Confirm::new("Asked", "sure?", action).size(abi::PanelSize::Large);
            host.dialog(abi::Dialog::Confirm(confirm.centered()));
        });
        Ok(())
    }
    abi::Plugin { id: "test.presented", setup }
}

#[test]
fn a_dialog_takes_its_size_and_centering() {
    let (harness, _) = open(&[]);
    let tui = &harness.tui;
    opencode_tui::plugins::host::add(tui, presented().into());
    let row = |text: &str| support::at(&harness.app.render().text(), text).map(|(_, y)| y);
    tui.keymap.dispatch("presented.select", Some("off"));
    harness.wait_for("Presented");
    assert!(!tui.dialogs.centered());
    let high = row("Presented").unwrap();
    harness.app.type_text("et");
    harness.wait("the filter took", || row("alpha").is_none() && row("beta").is_some());
    tui.keymap.dispatch("presented.select", Some("on"));
    harness.wait("the select moved", || row("Presented").is_some_and(|low| low > high));
    assert!(tui.dialogs.centered());
    assert!(row("beta").is_some() && row("alpha").is_none(), "the filter went:\n{}", harness.app.text());
    tui.keymap.dispatch("presented.alert", None);
    harness.wait_for("Told");
    assert_eq!((tui.dialogs.size(), tui.dialogs.centered()), (opencode_ui::dialog::DialogSize::XLarge, true));
    tui.keymap.dispatch("presented.confirm", None);
    harness.wait_for("Asked");
    assert_eq!((tui.dialogs.size(), tui.dialogs.centered()), (opencode_ui::dialog::DialogSize::Large, true));
    tui.keymap.dispatch("presented.select", Some("off"));
    harness.wait_for("Presented");
    assert_eq!((tui.dialogs.size(), tui.dialogs.centered()), (opencode_ui::dialog::DialogSize::Medium, false));
}
