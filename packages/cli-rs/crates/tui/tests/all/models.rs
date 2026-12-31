//! Proteus model selection, reasoning levels and preferences on a synthetic Core catalog.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use opencode_local::model_pref::Model;
use opencode_tui::dialogs::model;
use opencode_tui::local::Local;
use opencode_tui::{Deps, Route};
use opencode_ui::select;
use opentui::prelude::{Attributes, MousePointer, Widget};
use serde_json::{Value, json};

use crate::support::{self, DIRECTORY, Harness, Log, WAIT, deref_harness};

struct Models {
    harness: Harness,
    log: Log,
    available: Arc<AtomicBool>,
    state: PathBuf,
    _home: opencode_util::temp::TempDir,
}

deref_harness!(Models);

fn model_ref(provider: &str, model: &str) -> Value {
    json!({ "providerID": provider, "modelID": model })
}

fn preferences() -> Value {
    json!({
        "recent": [model_ref("anthropic", "claude-haiku")],
        "favorite": [model_ref("openai", "gpt-5")],
        "variant": {},
    })
}

/// The bridge exports only the current profile, its models and the effort IDs each supports.
/// No integration, prices, release dates or context limits are inferred on the terminal side.
fn profile_model(provider: &str, id: &str, name: &str, efforts: &[&str]) -> Value {
    let variants: Vec<_> = efforts.iter().map(|id| json!({ "id": id })).collect();
    support::merge(
        support::model(provider, id, name),
        json!({"package": "proteus", "limit": {"context": 0, "output": 0}, "variants": variants}),
    )
}

fn profile_provider(id: &str) -> Value {
    json!({"id": id, "name": id, "activation": "enabled", "package": "proteus", "settings": {}})
}

fn mount() -> Models {
    mount_with(true, preferences())
}

fn mount_with(available: bool, saved: Value) -> Models {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::home_paths(home.path());
    std::fs::create_dir_all(&paths.state).unwrap();
    std::fs::write(paths.state.join("model.json"), saved.to_string()).unwrap();
    let state = paths.state.clone();
    let ready = Arc::new(AtomicBool::new(available));
    let serving = ready.clone();
    let fake = support::Fake::new(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/session") => (200, json!({ "data": [], "cursor": {} })),
        ("GET", "/api/model" | "/api/provider") if !serving.load(Ordering::SeqCst) => {
            (200, support::list(DIRECTORY, json!([])))
        }
        ("GET", "/api/model") => (
            200,
            support::list(
                DIRECTORY,
                json!([
                    profile_model("anthropic", "claude-sonnet", "Claude Sonnet", &["low", "high"]),
                    profile_model("anthropic", "claude-haiku", "Claude Haiku", &[]),
                    profile_model("openai", "gpt-5", "GPT-5", &[]),
                    profile_model("openai", "gpt-5-mini", "GPT-5 mini", &[]),
                    profile_model("openai_codex", "astra", "Astra", &["low", "medium", "persistent"]),
                ]),
            ),
        ),
        ("GET", "/api/provider") => (
            200,
            support::list(
                DIRECTORY,
                json!([profile_provider("anthropic"), profile_provider("openai"), profile_provider("openai_codex")]),
            ),
        ),
        ("GET", "/api/agent") => {
            let model = serving
                .load(Ordering::SeqCst)
                .then(|| json!({"providerID": "anthropic", "id": "claude-sonnet", "variant": "high"}));
            let agent = support::merge(
                support::agent("proteus", "primary", false),
                json!({
                    "name": "Proteus", "description": "Профиль Proteus", "model": model
                }),
            );
            (200, support::list(DIRECTORY, json!([agent])))
        }
        ("POST", "/api/session") => {
            let body = &seen.body;
            let session = support::merge(
                support::session(body["id"].as_str().unwrap(), "Test"),
                json!({
                    "agent": body["agent"], "model": body["model"],
                }),
            );
            (200, json!({"data": session}))
        }
        _ => support::base(seen, DIRECTORY),
    });
    let log = fake.log();
    let deps = Deps { roots: support::roots(paths, "test"), route: Route::Home, ..support::deps(Arc::new(fake)) };
    let h = Models { harness: support::mount(100, 34, deps), log, available: ready, state, _home: home };
    let local = &h.tui.local;
    h.wait("the profile catalog", || {
        local.ready()
            && local.catalog_ready()
            && local.integrations().is_some()
            && !local.agents().is_empty()
            && local.providers(|providers| providers.is_empty() != available)
    });
    h.wait_for(if available { "Proteus · Claude Sonnet" } else { "Модель не выбрана" });
    h
}

impl Models {
    fn model_json(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.state.join("model.json")).unwrap()).unwrap()
    }

    /// Waits until model.json satisfies the predicate. Writes run on a worker thread.
    fn wait_file(&self, check: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        let found = self.app.wait_until(WAIT, || {
            last = self.model_json();
            check(&last)
        });
        assert!(found, "model.json never matched: {last}");
        last
    }

    fn picker(&self) -> String {
        self.leader("m");
        self.wait_for("Search models")
    }

    fn choose(&self, query: &str, label: &str) {
        self.picker();
        self.app.type_text(query);
        self.wait_for(label);
        self.app.press("return");
        self.wait_gone("Search models");
    }

    fn no_writes(&self) {
        let seen = self.log.lock().unwrap();
        for request in &*seen {
            assert_eq!(request.method, "GET", "unexpected mutation of {}", request.path);
            assert!(!request.path.contains("session/stats") && !request.path.contains("/usage"), "{}", request.path);
        }
    }

    /// Exercise the complete home submit. Core receives the model in both the creation and
    /// the subsequent selection, and the prompt must come after the selection succeeds.
    fn submit(&self, expected: Value) {
        self.no_writes();
        self.app.type_text("hello");
        self.app.press("return");
        self.wait("a prompt after selecting the model", || {
            self.log.lock().unwrap().iter().any(|r| r.method == "POST" && r.path.ends_with("/prompt"))
        });
        let log = self.log.lock().unwrap();
        let posts: Vec<_> = log.iter().filter(|r| r.method == "POST").collect();
        assert_eq!(posts.len(), 3, "{posts:?}");
        assert_eq!(posts[0].path, "/api/session");
        assert_eq!(posts[0].body["agent"], "proteus");
        assert_eq!(posts[0].body["model"], expected);
        let id = posts[0].body["id"].as_str().unwrap();
        assert_eq!(posts[1].path, format!("/api/session/{id}/model"));
        assert_eq!(posts[1].body, json!({"model": expected}));
        assert_eq!(posts[2].path, format!("/api/session/{id}/prompt"));
        assert_eq!(posts[2].body["text"], "hello");
    }
}

#[test]
fn catalog_read_completion_does_not_bypass_the_store_flush() {
    let h = mount();
    let at = opencode_store::location::Location::new(DIRECTORY);
    h.wait("all initial catalog writes settled", || {
        h.tui.synced() && h.tui.data.read(|store| store.location(Some(&at)).is_some_and(|at| at.config.is_some()))
    });
    let notices = Rc::new(std::cell::Cell::new(0));
    let _listen = h.tui.local.subscribe({
        let notices = notices.clone();
        move || notices.set(notices.get() + 1)
    });
    h.tui.hold_sync(true);
    let revision = h.tui.data.revision();
    h.tui.local.load_integrations();
    h.wait("a completed catalog read in the store", || h.tui.data.revision() > revision);
    // The held store does not notify listeners. Pump the completion callback,
    // which used to trigger a second publication independently of the store.
    assert!(!h.app.wait_until(Duration::from_millis(300), || notices.get() != 0));
    h.tui.hold_sync(false);
    assert_eq!(notices.get(), 1);
    assert!(h.tui.synced());
    h.no_writes();
}

#[test]
fn a_connection_reads_the_catalogs_again_after_the_server_answered_before_its_providers() {
    let h = mount_with(false, preferences());
    let local = &h.tui.local;
    assert!(local.current().is_none());
    assert!(model::options(local, "").is_empty());
    let reads = || h.log.lock().unwrap().iter().filter(|r| r.path == "/api/model").count();
    let before = reads();
    h.available.store(true, Ordering::SeqCst);
    local.sync(&opencode_store::Changes::everything(&h.tui.data));
    h.wait("the active model after reconnect", || local.current() == Some(Model::new("anthropic", "claude-sonnet")));
    h.wait_for("Proteus · Claude Sonnet");
    assert_eq!(reads(), before + 1);
    assert_eq!(local.variant().as_deref(), Some("high"));
    h.no_writes();
}

#[test]
fn closing_the_model_and_reasoning_dialogs_frees_their_rows() {
    let h = mount();
    let marker = Rc::new(());
    h.picker();
    h.wait_for("Claude Haiku");
    support::mark_at(&h.app, "Claude Haiku", 3, &marker);
    h.app.type_text("astra");
    h.wait_for("Astra");
    h.app.press("return");
    h.wait_for("По умолчанию");
    support::mark_at(&h.app, "По умолчанию", 3, &marker);
    h.app.press("escape");
    h.wait("closed dialogs release their rows", || Rc::strong_count(&marker) == 1);
    assert!(!h.tui.dialogs.is_open());
    h.no_writes();
}

#[test]
fn effort_aliases_open_the_same_picker_and_escape_keeps_the_profile_default() {
    let h = mount();
    for alias in ["/effort", "/variants", "/thinking"] {
        h.app.type_text(alias);
        h.wait_for("Глубина рассуждений");
        h.app.press("return");
        let screen = h.wait_for_all(&["По умолчанию", "low", "high"]);
        assert_eq!(screen.matches("По умолчанию").count(), 1, "{screen}");
        assert!(!screen.contains("persistent"), "{screen}");
        h.app.press("escape");
        h.wait_gone("По умолчанию");
        assert_eq!(h.text(), "");
        assert_eq!(h.tui.local.variant().as_deref(), Some("high"));
    }
    assert_eq!(h.model_json(), preferences());
    h.no_writes();
}

#[test]
fn choosing_an_effort_from_the_dialog_updates_the_preference_and_submission() {
    let h = mount();
    h.dispatch("variant.list");
    h.wait_for("По умолчанию");
    h.app.press("up");
    h.app.press("return");
    h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "low");
    assert_eq!(h.tui.local.variant().as_deref(), Some("low"));
    h.submit(json!({"providerID": "anthropic", "id": "claude-sonnet", "variant": "low"}));
}

#[test]
fn choosing_default_resets_the_saved_override_and_omits_the_wire_variant() {
    let mut saved = preferences();
    saved["variant"]["anthropic/claude-sonnet"] = json!("low");
    let h = mount_with(true, saved);
    assert_eq!(h.tui.local.variant().as_deref(), Some("low"));
    h.dispatch("variant.list");
    h.wait_for("По умолчанию");
    h.app.press("up");
    h.app.press("return");
    h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "default");
    assert_eq!(h.tui.local.variant(), None);
    h.submit(json!({"providerID": "anthropic", "id": "claude-sonnet"}));
}

#[test]
fn core_effort_ids_survive_model_search_and_submission() {
    let h = mount();
    h.choose("astra persistent", "Astra");
    assert!(!h.tui.dialogs.is_open());
    assert_eq!(h.tui.local.variant().as_deref(), Some("persistent"));
    h.wait_file(|file| file["variant"]["openai_codex/astra"] == "persistent");
    h.submit(json!({"providerID": "openai_codex", "id": "astra", "variant": "persistent"}));
}

#[test]
fn a_saved_effort_is_scoped_to_its_model_and_reused_without_prompting_again() {
    let h = mount();
    h.choose("astra medium", "Astra");
    h.wait_file(|file| file["variant"]["openai_codex/astra"] == "medium");
    h.choose("mini", "GPT-5 mini");
    assert_eq!(h.tui.local.variant(), None);
    assert!(h.tui.local.variants().is_empty());
    h.choose("sonnet", "Claude Sonnet");
    assert_eq!(h.tui.local.variant().as_deref(), Some("high"));
    h.choose("astra", "Astra");
    assert!(!h.tui.dialogs.is_open());
    assert_eq!(h.tui.local.variant().as_deref(), Some("medium"));
    h.no_writes();
}

#[test]
fn an_unsupported_saved_level_is_never_offered_or_submitted() {
    let mut saved = preferences();
    saved["variant"]["anthropic/claude-sonnet"] = json!("retired");
    let h = mount_with(true, saved);
    assert_eq!(h.tui.local.variant(), None);
    h.dispatch("variant.list");
    let screen = h.wait_for_all(&["По умолчанию", "low", "high"]);
    assert!(!screen.contains("retired"), "{screen}");
    h.app.press("escape");
    h.submit(json!({"providerID": "anthropic", "id": "claude-sonnet"}));
}

#[test]
fn a_model_without_effort_options_does_not_offer_a_fake_choice() {
    let h = mount();
    h.choose("haiku", "Claude Haiku");
    assert!(h.tui.local.variants().is_empty());
    h.dispatch("variant.list");
    h.wait_for("Глубина рассуждений недоступна");
    assert!(!h.tui.dialogs.is_open());
    h.app.press("ctrl+t");
    assert_eq!(h.tui.local.variant(), None);
    assert!(h.model_json()["variant"].get("anthropic/claude-haiku").is_none());
    h.no_writes();
}

#[test]
fn dialogs_only_read_the_current_project_catalog_without_account_or_usage_calls() {
    let h = mount();
    h.picker();
    h.app.press("escape");
    h.dispatch("variant.list");
    h.wait_for("По умолчанию");
    h.app.press("escape");
    h.no_writes();
    assert!(h.tui.local.usage().is_none());
    assert!(h.tui.local.limit_label().is_none());
    let log = h.log.lock().unwrap();
    for path in ["/api/model", "/api/provider", "/api/agent", "/api/integration", "/api/config"] {
        let requests = log.iter().filter(|r| r.path == path).collect::<Vec<_>>();
        assert!(!requests.is_empty(), "missing catalog read for {path}");
        for request in requests {
            assert_eq!(request.param("location[directory]"), DIRECTORY, "{path}");
        }
    }
    assert!(!log.iter().any(|r| r.path.contains("/account") || r.path.contains("/auth")));
}

/// Exercise the actual hit region and the underline independently of the command registry.
fn click_label(h: &Harness, label: &str) {
    let (x, y) = h.find(label);
    h.app.hover(x, y);
    let underlined =
        || h.app.render().cell(u32::from(x), u32::from(y)).unwrap().attributes.contains(Attributes::UNDERLINE);
    assert_eq!(h.app.app().mouse_pointer(), MousePointer::POINTER, "{label}");
    assert!(underlined(), "{label}");
    h.app.hover(0, 0);
    assert!(!underlined(), "{label}");
    h.app.click(x, y);
}

#[test]
fn clicking_home_model_and_provider_opens_the_picker_without_changing_the_draft() {
    let h = mount();
    h.app.type_text("keep this draft");
    h.app.press("left");
    let cursor = h.textarea().cursor_offset();
    h.wait_for("Claude Sonnet anthropic · high");
    click_label(&h, "Claude Sonnet");
    h.wait_for("Search models");
    h.app.press("escape");
    h.wait_gone("Search models");
    assert_eq!(h.tui.local.current(), Some(Model::new("anthropic", "claude-sonnet")));
    click_label(&h, "anthropic");
    h.wait_for("Search models");
    h.app.type_text("mini");
    h.wait_for("GPT-5 mini");
    h.app.press("return");
    h.wait_gone("Search models");
    h.wait_for("GPT-5 mini openai");
    let (x, y) = h.find("GPT-5 mini openai");
    let line = h.app.render().row(u32::from(y));
    assert!(!line.contains(" · auto") && !line.contains("high"), "{line}");
    h.app.hover(x + "GPT-5 mini openai".len() as u16 + 2, y);
    assert_ne!(h.app.app().mouse_pointer(), MousePointer::POINTER);
    assert_eq!(h.tui.local.current(), Some(Model::new("openai", "gpt-5-mini")));
    assert_eq!(h.text(), "keep this draft");
    assert_eq!(h.textarea().cursor_offset(), cursor);
    assert!(h.textarea().is_focused());
    h.no_writes();
}

#[test]
fn clicking_an_effort_opens_the_picker_in_a_narrow_prompt_and_can_reset_it() {
    let h = mount();
    h.app.resize(36, 26);
    h.wait_for("Claude Sonnet · high");
    let (x, y) = h.find("Claude Sonnet");
    let line = h.app.render().row(u32::from(y));
    assert!(!line.contains("anthropic"), "{line}");
    // A drag across the labels and a click on their separator open neither action.
    h.app.drag((x, y), h.find("high"));
    h.app.click(x + "Claude Sonnet ".len() as u16, y);
    assert!(!h.tui.dialogs.is_open());
    click_label(&h, "high");
    h.wait_for_all(&["По умолчанию", "low", "high"]);
    assert_eq!(h.tui.local.variant().as_deref(), Some("high"), "clicking must not cycle the level");
    h.app.press("up");
    h.app.press("up");
    h.app.press("return");
    h.wait_for("Claude Sonnet · auto");
    h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "default");
    assert!(h.tui.local.variant().is_none());
    h.app.resize(100, 34);
    h.wait_for("Claude Sonnet anthropic · auto");
    click_label(&h, "auto");
    h.wait_for("По умолчанию");
    h.app.press("escape");
    assert!(h.tui.local.variant().is_none());
    h.no_writes();
}

#[test]
fn clicking_session_labels_keeps_the_draft_and_applies_the_effort_only_on_submit() {
    let h = crate::prompt::Setup::new(crate::prompt::session_route());
    h.ready();
    h.app.type_text("message in progress");
    h.wait_for("Model M p · auto");
    click_label(&h, "Model M");
    h.wait_for("Search models");
    h.app.press("escape");
    h.wait_gone("Search models");
    click_label(&h, "auto");
    h.wait_for_all(&["По умолчанию", "high"]);
    assert_eq!(h.tui.local.variant(), None);
    h.app.press("down");
    h.app.press("return");
    h.wait_for("Model M p · high");
    assert_eq!(h.text(), "message in progress");
    assert!(h.textarea().is_focused());
    assert!(h.requests("POST", "/model").is_empty());
    assert!(h.requests("POST", "/prompt").is_empty());
    h.app.press("return");
    let sent = h.wait_request("POST", "/api/session/ses_a/prompt", 1);
    assert_eq!(sent[0]["text"], "message in progress");
    let selected = h.requests("POST", "/api/session/ses_a/model");
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0]["model"], json!({"providerID": "p", "id": "m", "variant": "high"}));
}

#[test]
fn clicking_the_model_dismisses_completion_without_running_or_erasing_the_pending_command() {
    let h = mount();
    h.app.type_text("/mo");
    h.wait_for("Выбрать модель");
    click_label(&h, "Claude Sonnet");
    h.wait_for("Search models");
    h.app.press("escape");
    h.wait_gone("Search models");
    assert_eq!(h.text(), "/mo");
    assert!(h.textarea().is_focused());
    assert!(!h.app.text().contains("Выбрать модель"));
    h.no_writes();
}

#[test]
fn leader_m_picks_a_model_and_saves_it_as_recent() {
    let h = mount();
    let local = h.tui.local.clone();
    assert_eq!(local.current(), Some(Model::new("anthropic", "claude-sonnet")));
    assert_eq!(local.variant().as_deref(), Some("high"));
    h.app.press("ctrl+x");
    h.app.press("m");
    h.wait_for("Search models");
    h.app.type_text("mini");
    h.wait_for("GPT-5 mini");
    h.app.press("return");
    let file = h.wait_file(|file| file["recent"][0] == model_ref("openai", "gpt-5-mini"));
    assert_eq!(file["recent"][1], model_ref("anthropic", "claude-haiku"));
    assert_eq!(file["favorite"], json!([model_ref("openai", "gpt-5")]));
    assert!(!h.tui.dialogs.is_open(), "no variants, so the dialog closes");
    assert_eq!(local.current(), Some(Model::new("openai", "gpt-5-mini")));
    h.no_writes();
}

#[test]
fn the_model_picker_only_offers_supported_actions() {
    let h = mount();
    h.picker();
    let screen = h.wait_for("favorite ctrl+f");
    for text in ["usage ctrl+u", "connect integration", "view all integrations", "subscribe", "OpenCode Go"] {
        assert!(!screen.contains(text), "{text:?} showed:\n{screen}");
    }
    for (id, key) in [("model.dialog.provider", "ctrl+a"), ("model.dialog.usage", "ctrl+u")] {
        assert!(h.tui.keymap.shortcut_all(id).is_none(), "{id}");
        h.app.press(key);
        h.app.render();
        assert!(h.app.text().contains("Search models"), "{key} left the picker:\n{}", h.app.text());
    }
    assert!(h.tui.keymap.shortcut_all("model.dialog.favorite").is_some());
    h.no_writes();
}

#[test]
fn the_prompt_shows_and_submits_the_model_picked_in_the_dialog() {
    let h = mount();
    h.choose("mini", "GPT-5 mini");
    h.wait_for("Proteus · GPT-5 mini");
    h.submit(json!({ "providerID": "openai", "id": "gpt-5-mini" }));
}

#[test]
fn ctrl_f_favorites_the_selected_model() {
    let h = mount();
    h.app.press("ctrl+x");
    h.app.press("m");
    h.wait_for("Search models");
    h.app.type_text("haiku");
    h.wait_for("Claude Haiku");
    h.app.press("ctrl+f");
    h.wait_file(|file| file["favorite"][0] == model_ref("anthropic", "claude-haiku"));
    // The favorite shows in the list at once: the row's action turns into unfavorite.
    h.wait_for("unfavorite");
    h.no_writes();
}

#[test]
fn cycle_commands_move_through_recents_and_favorites_without_changing_profile() {
    let h = mount();
    let local = &h.tui.local;
    h.app.press("f2");
    assert_eq!(local.current(), Some(Model::new("anthropic", "claude-haiku")));
    h.dispatch("model.cycle_favorite");
    assert_eq!(local.current(), Some(Model::new("openai", "gpt-5")));
    h.wait_file(|file| file["recent"][0] == model_ref("openai", "gpt-5"));
    h.dispatch("model.cycle_recent_reverse");
    assert_eq!(local.current(), Some(Model::new("anthropic", "claude-haiku")));
    h.dispatch("model.cycle_favorite_reverse");
    assert_eq!(local.current(), Some(Model::new("openai", "gpt-5")));
    assert_eq!(local.agent().unwrap().id.as_str(), "proteus");
    h.no_writes();
}

#[test]
fn ctrl_t_cycles_the_variant_and_saves_it() {
    let h = mount();
    let local = h.tui.local.clone();
    assert_eq!(local.variants(), ["low", "high"]);
    // `high` is the last variant, so the cycle goes back to the default.
    h.app.press("ctrl+t");
    assert_eq!(local.variant(), None);
    h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "default");
    h.app.press("ctrl+t");
    assert_eq!(local.variant().as_deref(), Some("low"));
    h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "low");
}

#[test]
fn a_reload_that_read_the_file_before_a_pending_write_keeps_the_change() {
    let h = mount();
    let local = h.tui.local.clone();
    // Holding the lock keeps the variant's write from landing.
    let file = h.state.join("model.json");
    let lock = opencode_local::lock::acquire(
        &h.state.join("locks"),
        &file.to_string_lossy(),
        &opencode_local::lock::Options::default(),
    )
    .unwrap();
    h.app.press("ctrl+t");
    assert_eq!(local.variant(), None);
    // Another writer touches the file: the watcher reloads it, without the variant.
    let before = h.model_json();
    std::fs::write(&file, before.to_string()).unwrap();
    h.app.wait_until(Duration::from_millis(500), || false);
    assert_eq!(local.variant(), None, "the reload kept the pending change");
    lock.release().unwrap();
    h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "default");
    assert!(h.app.wait_until(WAIT, || local.variant().is_none()));
    // Once the write landed, a reload applies again.
    let mut changed = h.model_json();
    changed["variant"]["anthropic/claude-sonnet"] = json!("low");
    std::fs::write(&file, changed.to_string()).unwrap();
    assert!(h.app.wait_until(WAIT, || local.variant().as_deref() == Some("low")));
}

#[test]
fn a_session_switched_to_a_hidden_agent_reports_it_as_current_without_listing_it() {
    use opencode_api::memory::{Memory, Route as MemoryRoute};
    let dir = "/project";
    let location = json!({ "directory": dir, "project": { "id": "p", "directory": dir, "canonical": dir } });
    let list = |data: Value| json!({ "location": location, "data": data });
    let session = json!({
        "id": "ses_hidden", "title": "Hidden", "agent": "helper", "projectID": "p", "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "time": { "created": 1, "updated": 1 }, "location": { "directory": dir },
    });
    let mut routes = vec![
        MemoryRoute::json("GET", "/api/location", 200, &location),
        MemoryRoute::json("GET", "/api/session", 200, &json!({ "data": [session], "cursor": {} })),
        MemoryRoute::json(
            "GET",
            "/api/agent",
            200,
            &list(json!([
                support::agent("build", "primary", false),
                support::agent("plan", "primary", false),
                support::agent("helper", "primary", true),
            ])),
        ),
        MemoryRoute::json("GET", "/api/provider", 200, &list(json!([{ "id": "demo", "name": "Demo" }]))),
        MemoryRoute::json("GET", "/api/model", 200, &list(json!([support::model("demo", "first", "First")]))),
        MemoryRoute::body("POST", "/api/session/ses_hidden/agent", 204, None, ""),
        MemoryRoute::body("POST", "/api/session/ses_hidden/model", 204, None, ""),
    ];
    routes.extend(support::session_routes(&session));
    let deps = Deps {
        directory: dir.into(),
        route: support::session_route("ses_hidden"),
        events: true,
        ..support::deps(Arc::new(Memory::new(routes)))
    };
    let h = support::mount(100, 30, deps);
    h.wait("hidden agent is active", || h.tui.local.agent().is_some_and(|agent| agent.id.0 == "helper"));
    let listed: Vec<String> = h.tui.local.agents().into_iter().map(|agent| agent.id.0).collect();
    assert_eq!(listed, ["build", "plan"]);
    h.tui.local.move_agent(1);
    assert_eq!(h.tui.local.agent().map(|agent| agent.id.0).as_deref(), Some("build"));
}

#[test]
fn the_profile_cannot_be_switched_by_local_agent_actions() {
    let h = mount();
    let before = h.tui.local.current();
    for id in ["agent.list", "agent.cycle", "agent.cycle.reverse"] {
        assert!(h.tui.keymap.commands().iter().all(|item| item.id != id));
        assert!(h.tui.keymap.shortcut_all(id).is_none(), "{id}");
        h.dispatch(id);
        assert!(!h.tui.dialogs.is_open());
        assert_eq!(h.tui.local.agent().unwrap().id.as_str(), "proteus");
    }
    h.leader("a");
    h.app.render();
    assert!(!h.tui.dialogs.is_open());
    assert_eq!(h.tui.local.current(), before);
    h.no_writes();
}

#[test]
fn local_billing_and_provider_commands_are_not_registered() {
    let h = mount();
    for id in ["usage.show", "provider.connect"] {
        assert!(h.tui.keymap.commands().iter().all(|item| item.id != id));
        assert!(h.tui.keymap.shortcut_all(id).is_none());
        h.dispatch(id);
        assert!(!h.tui.dialogs.is_open());
    }
    h.picker();
    let screen = h.wait_for_all(&["Claude Haiku", "GPT-5 mini", "Astra"]);
    for text in ["$0", "per 1M tokens", "0 context", "Jan 1970", "Free", "subscribe"] {
        assert!(!screen.contains(text), "invented {text:?} in\n{screen}");
    }
    for row in model::options(&h.tui.local, "") {
        if let Some(detail) = row.detail {
            assert!(matches!(detail, select::Detail::Text(text) if text.is_empty()), "{}", row.title);
        }
    }
    h.no_writes();
}

#[test]
fn model_json_round_trips_an_independent_update_and_notifies_the_watcher() {
    let h = mount();
    h.app.press("ctrl+x");
    h.app.press("m");
    h.wait_for("Search models");
    h.app.type_text("haiku");
    h.wait_for("Claude Haiku");
    h.app.press("ctrl+f");
    h.wait_file(|file| file["favorite"][0] == model_ref("anthropic", "claude-haiku"));
    h.app.press("escape");
    h.app.press("ctrl+t");
    h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "default");
    let read = h.model_json();
    assert_eq!(
        read,
        json!({
            "recent": [model_ref("anthropic", "claude-haiku")],
            "favorite": [model_ref("anthropic", "claude-haiku"), model_ref("openai", "gpt-5")],
            "variant": { "anthropic/claude-sonnet": "default" },
        })
    );
    // An independent writer uses the same lock; the TUI should pick up its update through the watcher.
    let second = opencode_local::model_pref::ModelPreferences::new(&h.state);
    second.add_recent(&Model::new("openai", "gpt-5-mini")).unwrap();
    let updated = h.model_json();
    assert_eq!(updated["recent"][0], model_ref("openai", "gpt-5-mini"));
    assert_eq!(updated["recent"][1], read["recent"][0]);
    assert_eq!(updated["favorite"], read["favorite"]);
    assert_eq!(updated["variant"], read["variant"]);
    let local = h.tui.local.clone();
    let reloaded = h.app.wait_until(WAIT, || local.recent().first() == Some(&Model::new("openai", "gpt-5-mini")));
    assert!(reloaded, "the watcher never reloaded: {:?}", local.recent());
    assert_eq!(local.favorite().len(), 2);
}

#[test]
fn a_saved_default_survives_reopening_the_profile_even_with_a_configured_level() {
    let h = mount();
    h.app.press("ctrl+t");
    let saved = h.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "default");
    drop(h);
    let reopened = mount_with(true, saved);
    assert_eq!(reopened.tui.local.variant(), None);
    assert_eq!(reopened.tui.local.variants(), ["low", "high"]);
    reopened.app.press("ctrl+t");
    assert_eq!(reopened.tui.local.variant().as_deref(), Some("low"));
    reopened.wait_file(|file| file["variant"]["anthropic/claude-sonnet"] == "low");
    reopened.no_writes();
}

#[test]
fn the_same_model_id_from_different_providers_keeps_its_provider_and_efforts() {
    let providers = json!([profile_provider("alpha"), profile_provider("beta")]);
    let models = json!([
        profile_model("alpha", "shared", "Shared", &["low"]),
        profile_model("beta", "shared", "Shared", &["high"]),
    ]);
    let (h, _home) = serve(providers, models);
    for (provider, level) in [("beta", "high"), ("alpha", "low")] {
        h.leader("m");
        h.wait_for("Search models");
        h.app.type_text(&format!("{provider}/shared {level}"));
        h.wait_for(&format!("Shared {provider}"));
        h.app.press("return");
        h.wait_gone("Search models");
        assert_eq!(h.tui.local.current(), Some(Model::new(provider, "shared")));
        assert_eq!(h.tui.local.variants(), [level]);
        assert_eq!(h.tui.local.variant().as_deref(), Some(level));
    }
}

#[test]
fn a_profile_catalog_needs_no_separate_integration_or_sign_in() {
    let h = mount();
    let local = &h.tui.local;
    assert!(local.integrations().unwrap().is_empty());
    assert!(local.connected());
    let rows = grouped(local);
    let listed: Vec<_> = rows.into_iter().map(|row| row.value).collect();
    let available =
        local.models(|items| items.iter().map(|item| Model::new(&item.provider_id.0, &item.id)).collect::<Vec<_>>());
    assert_eq!(listed.len(), 5);
    assert!(available.iter().all(|model| listed.contains(model)), "{listed:?}");
    h.no_writes();
}

#[test]
fn search_ties_keep_the_servers_newest_first_order() {
    // Every row matches `openai` only through its provider name, so all three score the same; fuzzysort's heap
    // returns such ties permuted, and the picker keeps the server's order (newest first) instead.
    let provider = json!({ "id": "openai", "name": "OpenAI", "activation": "enabled", "package": "openai" });
    let (h, _home) = picker(
        provider,
        json!([
            support::model("openai", "gpt-6.2-sol", "GPT-6.2 Sol"),
            support::model("openai", "gpt-6.1-terra", "GPT-6.1 Terra"),
            support::model("openai", "gpt-5.6-luna", "GPT-5.6 Luna"),
        ]),
    );
    h.app.type_text("openai");
    // The provider shows inline only on search rows.
    let screen = h.wait_for("Luna OpenAI");
    let at = |name: &str| screen.find(name).unwrap_or_else(|| panic!("no {name}:\n{screen}"));
    assert!(at("GPT-6.2 Sol") < at("GPT-6.1 Terra") && at("GPT-6.1 Terra") < at("GPT-5.6 Luna"), "{screen}");
    h.app.press("return");
    assert_eq!(h.tui.local.current(), Some(Model::new("openai", "gpt-6.2-sol")));
}

#[test]
fn equal_title_matches_keep_the_profile_order() {
    let provider = profile_provider("local");
    let models = ["Pickle 3", "Pickle 2", "Pickle 1", "Grok"].map(|name| profile_model("local", name, name, &[]));
    let (h, _home) = picker(provider, json!(models));
    h.wait_for("Grok");
    h.app.type_text("pickle");
    h.wait_gone("Grok");
    let screen = h.app.text();
    let at = |name: &str| screen.find(name).unwrap_or_else(|| panic!("no {name}:\n{screen}"));
    assert!(at("Pickle 3") < at("Pickle 2") && at("Pickle 2") < at("Pickle 1"), "{screen}");
    h.app.press("return");
    assert_eq!(h.tui.local.current(), Some(Model::new("local", "Pickle 3")));
}

#[test]
fn a_large_model_picker_keeps_its_filter_and_variant_selection_on_local_refresh() {
    use opencode_store::{Catalog, Location};
    use std::sync::Mutex;
    let rows: Vec<_> = (0..300).map(|i| {
        profile_model("local", &format!("m{i}"), &format!("Model {i}"), &["low", "high"])
    }).collect();
    let models = Arc::new(Mutex::new(json!(rows)));
    let providers = Arc::new(Mutex::new(json!([profile_provider("local")])));
    let (model_reply, provider_reply) = (models.clone(), providers.clone());
    let fake = support::Fake::new(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/location") => (200, support::location(DIRECTORY)),
        ("GET", "/api/session") => (200, json!({"data":[],"cursor":{}})),
        ("GET", "/api/model") => (200, support::list(DIRECTORY, model_reply.lock().unwrap().clone())),
        ("GET", "/api/provider") => (200, support::list(DIRECTORY, provider_reply.lock().unwrap().clone())),
        _ => support::base(seen, DIRECTORY),
    });
    let home = opencode_util::temp::tempdir().unwrap();
    let deps = Deps {
        directory: DIRECTORY.into(),
        roots: support::roots(support::home_paths(home.path()), "test"),
        route: Route::Home,
        ..support::deps(Arc::new(fake))
    };
    let h = support::mount(100, 34, deps);
    let local = h.tui.local.clone();
    assert!(h.app.wait_until(WAIT, || {
        local.ready() && local.catalog_ready() && local.models(|models| models.len() == 300)
            && local.connected() && !local.agents().is_empty()
    }));
    local.set(&Model::new("local", "m0"), false);
    model::show(&local, None);
    h.wait_for("Search models");
    h.app.type_text("Model 299 high");
    h.wait_for("Model 299");
    // A variant-only change notifies Local's listeners without changing
    // the model list, providers, favorite/recent order or current model.
    local.set_variant(Some("low"));
    h.wait_for("Model 299");
    local.toggle_favorite(&Model::new("local", "m299"));
    h.wait_for("Model 299");

    // Changed owner identities must rebuild the derived catalog, even
    // though the highlighted model ID and the query remain unchanged.
    let location = Location::new(DIRECTORY);
    models.lock().unwrap()[299]["name"] = json!("Model 299 updated");
    h.tui.data.catalog_invalidate(Catalog::Model, Some(&location));
    let read = h.tui.data.catalog_sync(Catalog::Model, Some(&location));
    h.tui.app.runtime().spawn(read);
    h.wait_for("Model 299 updated");
    providers.lock().unwrap()[0]["name"] = json!("Renamed provider");
    h.tui.data.catalog_invalidate(Catalog::Provider, Some(&location));
    let read = h.tui.data.catalog_sync(Catalog::Provider, Some(&location));
    h.tui.app.runtime().spawn(read);
    h.wait_for("Renamed provider");
    h.app.press("return");
    h.wait_gone("Search models");
    assert_eq!(local.current(), Some(Model::new("local", "m299")));
    assert_eq!(local.variant().as_deref(), Some("high"));
    assert!(local.is_favorite(&Model::new("local", "m299")));
}

/// The model picker's measure: each query a person types for a model lists that
/// model on row 1.
#[test]
fn model_picker_corpus() {
    const CORPUS: &[(&str, &str, &str)] = &[
        ("openai", "openai", "gpt-6.2-sol"),
        ("sol", "openai", "gpt-6.2-sol"),
        ("6.2", "openai", "gpt-6.2-sol"),
        ("luna", "openai", "gpt-6-luna"),
        ("opus", "anthropic", "claude-opus-5-5"),
        ("claude", "anthropic", "claude-fable-5-2"),
        ("gpt-6.2-sol", "openai", "gpt-6.2-sol"),
        ("gpt-6.1-terra", "openai", "gpt-6.1-terra"),
        ("openai/gpt", "openai", "gpt-6.2-sol"),
        ("openai/6.2", "openai", "gpt-6.2-sol"),
        ("astra high", "openai", "gpt-6-astra"),
        ("x-ai/grok", "openrouter", "x-ai/grok-4.7"),
    ];
    let (providers, models) = corpus_catalog();
    let (h, _home) = serve(providers, models);
    for &(query, provider, id) in CORPUS {
        let results = model::options(&h.tui.local, query);
        let wanted = Model::new(provider, id);
        assert_eq!(results.first().map(|row| &row.value), Some(&wanted), "{query}");
        assert_eq!(results.iter().filter(|row| row.value == wanted).count(), 1, "{query}");
    }
}

#[test]
fn the_detail_line_lists_the_facts_of_each_model() {
    let (providers, models) = corpus_catalog();
    let (h, _home) = serve(providers, models.clone());
    for info in models.as_array().unwrap() {
        let value = Model::new(info["providerID"].as_str().unwrap(), info["id"].as_str().unwrap());
        let date = opencode_util::time::Date::from_days(info["time"]["released"].as_i64().unwrap() / 86_400_000);
        let month = format!("{} {}", opencode_util::time::MONTHS[date.month as usize - 1], date.year);
        // The catalog's models have a 1K context, no price unless free, and no status tag.
        let free = (value.provider_id == "opencode").then_some("Free");
        let facts = ["1K context"].into_iter().chain(free).chain([month.as_str()]).collect::<Vec<_>>().join(" · ");
        let listed = model::options(&h.tui.local, info["name"].as_str().unwrap());
        let row = listed.iter().find(|row| row.value == value).unwrap();
        assert!(matches!(&row.detail, Some(select::Detail::Text(text)) if *text == facts), "{value:?}");
    }
}

#[test]
fn the_current_model_is_marked_once() {
    let (providers, models) = corpus_catalog();
    let all = models_of(&models);
    let (h, _home) = serve(providers, models);
    let local = h.tui.local.clone();
    h.app.resize(100, 200);
    local.set(&all[0], true);
    model::show(&local, None);
    assert_eq!(h.wait_for("Search models").matches('▪').count(), 1);
}

#[test]
fn a_title_word_and_a_variant_select_the_model_with_that_variant() {
    let (providers, models) = corpus_catalog();
    let (h, _home) = serve(providers, models.clone());
    let local = h.tui.local.clone();
    for info in
        models.as_array().unwrap().iter().filter(|info| info["variants"].as_array().is_some_and(|v| !v.is_empty()))
    {
        let model = Model::new(info["providerID"].as_str().unwrap(), info["id"].as_str().unwrap());
        for variant in info["variants"].as_array().unwrap().iter().map(|variant| variant["id"].as_str().unwrap()) {
            for word in info["name"].as_str().unwrap().split_whitespace() {
                h.tui.dialogs.clear();
                model::show(&local, None);
                h.wait_for("esc");
                h.app.type_text(&format!("{word} {variant}"));
                h.app.press("return");
                assert_eq!(
                    (local.current(), local.variant().as_deref()),
                    (Some(model.clone()), Some(variant)),
                    "{word}"
                );
            }
        }
    }
}

#[test]
fn folding_keeps_every_model_and_never_folds_the_current_favorite_or_recent_ones() {
    let (providers, models) = corpus_catalog();
    let all = models_of(&models);
    let (h, _home) = serve(providers, models);
    let local = h.tui.local.clone();
    // The models the groups show, and how many their `+N more` rows fold.
    let listed = || {
        let (more, shown): (Vec<_>, Vec<_>) =
            grouped(&local).into_iter().partition(|row| row.value.model_id.is_empty());
        let folded: usize = more.iter().filter_map(|row| row.title[1..].split(' ').next()?.parse::<usize>().ok()).sum();
        (shown.into_iter().map(|row| row.value).collect::<Vec<_>>(), folded)
    };
    assert!(listed().1 > 0);
    let mut rng = support::model::Rng::new(2);
    for _ in 0..12 {
        pin(&local, &mut rng, &all);
        let (shown, folded) = listed();
        assert_eq!(shown.len() + folded, all.len());
        for model in local.recent().into_iter().chain(local.favorite()).chain(local.current()) {
            assert!(shown.contains(&model), "{model:?} folded");
        }
    }
    // Enter on a `+N more` row lists the folded versions in place of it.
    h.app.resize(100, 200);
    let rows = model::options(&local, "");
    let from = rows.iter().position(|row| Some(&row.value) == local.current().as_ref()).unwrap();
    let to = rows.iter().position(|row| row.value.model_id.is_empty()).unwrap();
    model::show(&local, None);
    let more = h.wait_for(" more").matches(" more").count();
    (0..from.abs_diff(to)).for_each(|_| h.app.press(if to > from { "down" } else { "up" }));
    h.app.press("return");
    h.wait("the group to expand", || h.app.text().matches(" more").count() == more - 1);
}

/// Makes a random one of `all` the model used last, or toggles it as a favorite.
fn pin(local: &Local, rng: &mut support::model::Rng, all: &[Model]) {
    let model = rng.pick(all);
    if rng.below(2) == 0 {
        local.set(model, true);
    } else {
        local.toggle_favorite(model);
    }
}

/// The rows of the list without a search, outside Favorites and Recent.
fn grouped(local: &Local) -> Vec<select::SelectOption<Model>> {
    let rows = model::options(local, "").into_iter();
    rows.filter(|row| !matches!(row.category.as_deref(), Some("Favorites" | "Recent"))).collect()
}

fn models_of(models: &Value) -> Vec<Model> {
    let models = models.as_array().unwrap().iter();
    models.map(|m| Model::new(m["providerID"].as_str().unwrap(), m["id"].as_str().unwrap())).collect()
}

/// A sample of model families with release dates, in server order (newest first). Each provider is one
/// family, so a model's versions are those whose titles differ only in their version numbers.
fn corpus_catalog() -> (Value, Value) {
    const PROVIDERS: &[(&str, &str)] = &[
        ("opencode", "OpenCode"),
        ("openai", "OpenAI"),
        ("anthropic", "Anthropic"),
        ("github-copilot", "GitHub Copilot"),
        ("openrouter", "OpenRouter"),
        ("digitalocean", "DigitalOcean"),
    ];
    const MODELS: &[(&str, &str, &str, &str)] = &[
        ("opencode", "big-pickle", "Big Pickle", "2025-10-17"),
        ("openai", "gpt-6.2-sol", "GPT-6.2 Sol", "2026-11-17"),
        ("openai", "gpt-6.2-astra", "GPT-6.2 Astra", "2026-11-17"),
        ("openai", "gpt-6.1-terra", "GPT-6.1 Terra", "2026-10-26"),
        ("openai", "gpt-6.1-sol", "GPT-6.1 Sol", "2026-09-29"),
        ("openai", "gpt-6-sol", "GPT-6 Sol", "2026-09-22"),
        ("openai", "gpt-6-luna", "GPT-6 Luna", "2026-09-22"),
        ("openai", "gpt-6-astra", "GPT-6 Astra", "2026-09-04"),
        ("openai", "gpt-5.6-luna", "GPT-5.6 Luna", "2026-07-09"),
        ("anthropic", "claude-fable-5-2", "Claude Fable 5.2", "2026-11-09"),
        ("anthropic", "claude-haiku-5-5", "Claude Haiku 5.5", "2026-10-07"),
        ("anthropic", "claude-sonnet-5-5", "Claude Sonnet 5.5", "2026-09-28"),
        ("anthropic", "claude-opus-5-5", "Claude Opus 5.5", "2026-09-22"),
        ("github-copilot", "gpt-6.2-sol", "GPT-6.2 Sol", "2026-11-17"),
        ("github-copilot", "claude-opus-5.5", "Claude Opus 5.5", "2026-09-22"),
        ("openrouter", "openai/gpt-6.2-sol", "GPT-6.2 Sol", "2026-11-17"),
        ("openrouter", "x-ai/grok-4.7", "Grok 4.7", "2026-09-21"),
        ("digitalocean", "openai-gpt-6.2-sol", "OpenAI GPT-6.2 Sol", "2026-11-17"),
        ("digitalocean", "openai-gpt-5", "OpenAI GPT-5", "2025-08-07"),
    ];
    let mut models = MODELS.to_vec();
    models.sort_by(|a, b| b.3.cmp(a.3));
    let models: Vec<Value> = models
        .iter()
        .map(|&(provider, id, name, date)| {
            let released = opencode_util::time::Date::parse(date).unwrap().days() * 86_400_000;
            let mut extra = json!({ "time": { "released": released }, "family": provider });
            if provider == "opencode" {
                extra["cost"] = json!([{ "input": 0, "output": 0, "cache": { "read": 0, "write": 0 } }]);
            }
            if id == "gpt-6-astra" {
                extra["variants"] = json!([{ "id": "low" }, { "id": "medium" }, { "id": "high" }]);
            }
            support::merge(support::model(provider, id, name), extra)
        })
        .collect();
    let providers: Vec<Value> = PROVIDERS
        .iter()
        .map(|(id, name)| json!({ "id": id, "name": name, "activation": "enabled", "package": "@ai-sdk/test" }))
        .collect();
    (json!(providers), json!(models))
}
/// Opens the model picker on a server with one provider and `models` in server order. The directory is the home.
fn picker(provider: Value, models: Value) -> (support::Harness, opencode_util::temp::TempDir) {
    let (h, home) = serve(json!([provider]), models);
    model::show(&h.tui.local, None);
    h.wait_for("esc");
    (h, home)
}

/// Mounts the TUI on a server with `providers` and `models` in server order. The directory is the home.
fn serve(providers: Value, models: Value) -> (support::Harness, opencode_util::temp::TempDir) {
    let dir = DIRECTORY;
    let fake = support::Fake::new(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/location") => (200, support::location(dir)),
        ("GET", "/api/session") => (200, json!({ "data": [], "cursor": {} })),
        ("GET", "/api/provider") => (200, support::list(dir, providers.clone())),
        ("GET", "/api/model") => (200, support::list(dir, models.clone())),
        _ => support::base(seen, dir),
    });
    let home = opencode_util::temp::tempdir().unwrap();
    let deps = Deps {
        directory: dir.into(),
        roots: support::roots(support::home_paths(home.path()), "test"),
        route: Route::Home,
        ..support::deps(Arc::new(fake))
    };
    let h = support::mount(100, 34, deps);
    let local = h.tui.local.clone();
    assert!(h.app.wait_until(WAIT, || {
        local.ready()
            && local.catalog_ready()
            && !local.agents().is_empty()
            && !local.providers(|providers| providers.is_empty())
    }));
    (h, home)
}
#[test]
fn an_empty_profile_keeps_the_draft_and_never_opens_a_subscription() {
    let h = mount_with(false, preferences());
    assert!(h.tui.local.current().is_none());
    assert!(model::options(&h.tui.local, "").is_empty());
    let screen = h.picker();
    assert!(!screen.contains("Free models") && !screen.contains("connect integration"), "{screen}");
    h.app.press("escape");
    h.wait_gone("Search models");
    h.app.type_text("keep my draft");
    h.app.press("return");
    h.wait_for("Откройте /models");
    assert_eq!(h.text(), "keep my draft");
    assert!(!h.tui.dialogs.is_open());
    h.no_writes();
}

#[test]
fn stale_favorites_and_recents_are_not_selectable_or_overwritten() {
    let mut saved = preferences();
    let stale = model_ref("old", "retired");
    for key in ["favorite", "recent"] {
        saved[key].as_array_mut().unwrap().insert(0, stale.clone());
    }
    let h = mount_with(true, saved.clone());
    let local = &h.tui.local;
    let absent = Model::new("old", "retired");
    assert!(model::options(local, "").iter().all(|row| row.value != absent));
    assert!(model::options(local, "retired").is_empty());
    local.set(&absent, true);
    local.toggle_favorite(&absent);
    assert_eq!(local.current(), Some(Model::new("anthropic", "claude-sonnet")));
    assert_eq!(local.favorite().first(), Some(&absent));
    h.app.press("f2");
    assert_eq!(local.current(), Some(Model::new("anthropic", "claude-haiku")));
    assert_eq!(h.model_json(), saved);
    h.no_writes();
}
