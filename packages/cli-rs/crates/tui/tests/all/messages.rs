//! Transcript messages, notices, errors, retries, and interaction with their rows.

use crate::support::{self, Fake, Harness, Log, WAIT, deref_harness, user};

use std::sync::Arc;
use std::time::Duration;

use opencode_api::generated::SessionMessageInfo;
use opencode_local::cli_config::{Info, Session, Verbosity};
use opencode_tui::{Deps, Route};
use serde_json::{Value, json};

const ID: &str = "ses_m";

/// Serves one session, its messages, its pending inbox items, and the revert clear.
fn fake(session: Value, messages: Vec<Value>, inbox: Vec<Value>) -> Fake {
    Fake::new(move |seen| {
        let path = format!("/api/session/{ID}");
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/api/session") => (200, json!({ "data": [], "cursor": {} })),
            ("GET", p) if p == path => (200, json!({ "data": session })),
            ("GET", p) if p == format!("{path}/message") => {
                let page: Vec<_> = messages.iter().rev().cloned().collect();
                (200, json!({ "data": page, "cursor": {} }))
            }
            ("GET", p) if p.starts_with(&format!("{path}/message/")) => {
                let id = p.rsplit('/').next().unwrap_or_default();
                match messages.iter().find(|message| message["id"] == id) {
                    Some(message) => (200, json!({ "data": message })),
                    None => support::not_found(),
                }
            }
            ("GET", p) if p == format!("{path}/inbox") => (200, json!({ "data": inbox })),
            ("DELETE", p) if p == format!("{path}/revert") => (204, Value::Null),
            ("GET", "/api/shell/shl_poll_fixture/output") => (
                200,
                support::list("/project", json!({ "output": "poll fixture output\n", "cursor": 20, "size": 20, "truncated": false })),
            ),
            // A subagent's session, which a completion opens; one the server lacks would close again.
            ("GET", "/api/session/ses_child") => (
                200,
                json!({ "data": support::merge(support::session("ses_child", "Explore"), json!({ "parentID": ID })) }),
            ),
            _ => support::not_found(),
        }
    })
}

fn session(extra: Value) -> Value {
    support::merge(support::merge(support::session(ID, "Messages"), json!({ "agent": "build" })), extra)
}

fn assistant(id: &str, created: u64, content: Value) -> Value {
    json!({
        "id": id, "type": "assistant", "agent": "build",
        "model": { "providerID": "provider", "id": "model" },
        "time": { "created": created }, "content": content,
    })
}

struct Screen {
    harness: Harness,
    log: Log,
}

deref_harness!(Screen);

fn open(height: u16, session: Value, messages: Vec<Value>, inbox: Vec<Value>, info: Info) -> Screen {
    // A message that does not decode would drop its whole page.
    for message in &messages {
        if let Err(error) = serde_json::from_value::<SessionMessageInfo>(message.clone()) {
            panic!("{message} does not decode: {error}");
        }
    }
    let fake = fake(session, messages, inbox);
    let log = fake.log();
    let deps = Deps {
        config: support::config(Info { animations: Some(false), ..info }),
        route: Route::Session { id: opencode_api::generated::SessionID(ID.into()) },
        ..support::deps(Arc::new(fake))
    };
    Screen { harness: support::mount(80, height, deps), log }
}

impl Screen {
    fn apply(&self, kind: &str, seq: u64, data: Value) {
        self.tui.data.apply(vec![support::event(ID, kind, seq, data)]);
    }

    fn row(&self, text: &str) -> u16 {
        self.app
            .text()
            .lines()
            .position(|line| line.contains(text))
            .unwrap_or_else(|| panic!("{text:?} is not on screen")) as u16
    }
}

fn in_order(screen: &str, texts: &[&str]) {
    let positions: Vec<_> =
        texts.iter().map(|text| screen.find(text).unwrap_or_else(|| panic!("{text:?} missing:\n{screen}"))).collect();
    assert!(positions.is_sorted(), "{texts:?} out of order:\n{screen}");
}

#[test]
fn compactions_show_their_status_summary_and_queue() {
    let messages = vec![
        user("msg_1", 1000, "First question"),
        json!({
            "id": "msg_2", "type": "compaction", "status": "completed", "reason": "manual",
            "summary": "The user asked about **parsing**.", "time": { "created": 2000 },
            "tokens": { "input": 1200, "output": 300, "reasoning": 0, "cache": { "read": 50, "write": 0 } },
        }),
        json!({
            "id": "msg_3", "type": "compaction", "status": "running", "reason": "auto",
            "summary": "", "time": { "created": 2500 },
        }),
        user("msg_4", 3000, "Second question"),
        json!({
            "id": "msg_5", "type": "compaction", "status": "failed", "reason": "manual",
            "error": { "type": "provider", "message": "context too large" }, "time": { "created": 4000 },
        }),
        json!({
            "id": "msg_6", "type": "compaction", "status": "failed", "reason": "manual",
            "error": { "type": "aborted", "message": "aborted" }, "time": { "created": 5000 },
        }),
    ];
    let inbox = vec![json!({
        "id": "msg_9", "type": "compaction", "sessionID": ID, "time": { "created": 6000 },
        "payload": {}, "delivery": "queue",
    })];
    let h = open(40, session(json!({})), messages, inbox, Info::default());
    let screen = h.wait_for_all(&[
        "─ Compaction · 1.3K in · 300 out ─",
        "   The user asked about parsing.",
        "─ ✗ Compaction ─",
        "   context too large",
        "─ Compaction · cancelled ─",
        "─ ⋯ Compaction ─",
        "─ ◇ Compaction queued ─",
    ]);
    // The running compaction waits for the turn, after the rest; the queued one comes last.
    in_order(&screen, &["1.3K in", "Second question", "✗ Compaction", "cancelled", "⋯ Compaction", "◇"]);
    assert!(support::lines(&h.log).contains(&format!("GET /api/session/{ID}/inbox")));
}


#[test]
fn expanding_finished_shell_row_without_printed_output_reads_its_page() {
    let messages = vec![json!({
        "id": "msg_1", "type": "shell", "shellID": "shl_poll_fixture", "command": "fixture-shell",
        "status": "exited", "exit": 0, "time": { "created": 1000, "completed": 1200 },
    })];
    let h = open(36, session(json!({})), messages, Vec::new(), Info::default());
    h.wait_for("fixture-shell");
    let request = "GET /api/shell/shl_poll_fixture/output";
    let reads = || support::lines(&h.log).iter().filter(|path| path.starts_with(request)).count();
    assert_eq!(reads(), 0);
    h.app.click(10, h.row("fixture-shell"));
    h.wait_for("poll fixture output");
    assert_eq!(reads(), 1);
}

#[test]
fn long_shell_message_keeps_both_title_previews_and_its_output() {
    let command = format!("fixture-command {} HIDDEN_COMMAND_END", "x ".repeat(64 * 1024));
    let messages = vec![json!({
        "id":"msg_1","type":"shell","shellID":"shl_1","command":command,
        "status":"exited","exit":0,"time":{"created":1000,"completed":1200},
        "output":{"output":"fixture result\n","cursor":15,"size":15,"truncated":false}
    })];
    let h = open(50, session(json!({})), messages, Vec::new(), Info::default());
    let screen = h.wait_for("fixture-command");
    assert!(screen.contains('…'));
    assert!(!screen.contains("HIDDEN_COMMAND_END") && !screen.contains("fixture result"));
    h.app.click(10, h.row("fixture-command"));
    let expanded = h.wait_for("fixture result");
    assert!(expanded.contains("fixture-command") && expanded.contains('…'));
    assert!(!expanded.contains("HIDDEN_COMMAND_END"));
    h.app.advance(Duration::from_secs(1));
    h.app.click(10, h.row("fixture-command"));
    assert!(h.app.wait_until(WAIT, || !h.app.text().contains("fixture result")));
}

#[test]
fn shell_skill_notice_and_switch_messages_render_as_one_line_each() {
    let output: Vec<String> = (1..=15).map(|line| format!("out {line}")).collect();
    let messages = vec![
        json!({
            "id": "msg_1", "type": "shell", "shellID": "shl_1", "command": "seq 15",
            "status": "exited", "exit": 0, "time": { "created": 1000, "completed": 1100 },
            "output": { "output": output.join("\n"), "cursor": 0, "size": 0, "truncated": false },
        }),
        json!({
            "id": "msg_2", "type": "shell", "shellID": "shl_2", "command": "false",
            "status": "exited", "exit": 1, "time": { "created": 1200, "completed": 1300 },
            "output": { "output": "", "cursor": 0, "size": 0, "truncated": false },
        }),
        json!({ "id": "msg_3", "type": "skill", "skill": "skl_1", "name": "rust", "text": "", "time": { "created": 1400 } }),
        json!({ "id": "msg_4", "type": "agent-switched", "agent": "plan", "previous": "build", "time": { "created": 1500 } }),
        json!({ "id": "msg_5", "type": "model-switched", "model": { "providerID": "openai", "id": "gpt-5" }, "time": { "created": 1600 } }),
        json!({ "id": "msg_6", "type": "location-switched", "location": { "directory": "/elsewhere" }, "time": { "created": 1700 } }),
        json!({ "id": "msg_7", "type": "system", "text": "", "time": { "created": 1800 } }),
        json!({
            "id": "msg_8", "type": "synthetic", "text": "", "time": { "created": 1900 },
            "description": "Review   the\ndiff",
            "metadata": { "source": "subagent", "state": "completed", "agent": "explore", "childID": "ses_child" },
        }),
        json!({
            "id": "msg_9", "type": "synthetic", "text": "", "time": { "created": 2000 },
            "description": "ran every test of the workspace twice over, then once more under load, slowly",
            "metadata": { "source": "shell", "state": "completed" },
        }),
    ];
    let h = open(50, session(json!({})), messages, Vec::new(), Info::default());
    let screen = h.wait_for("Explore finished");
    // A long completion summary is cut to the row.
    let finished = screen.lines().find(|line| line.contains("Shell finished")).unwrap_or_default();
    assert!(finished.trim_end().ends_with('…') && !screen.contains("slowly"), "{screen}");
    assert!(screen.contains("✓ $ seq 15"), "{screen}");
    assert!(screen.contains("✗ $ false"), "{screen}");
    assert!(!screen.contains("out 1\n"), "{screen}");
    assert!(screen.contains("   → Skill rust"), "{screen}");
    assert!(screen.contains("   Switched agent from Build to Plan"), "{screen}");
    assert!(screen.contains("   Switched model to openai/gpt-5"), "{screen}");
    assert!(screen.contains("   ↳ Moved to /elsewhere"), "{screen}");
    assert!(screen.contains("   ◈ Instructions updated"), "{screen}");
    assert!(screen.contains("   ↳ Explore finished · Review   the"), "{screen}");

    h.app.click(10, h.row("$ seq 15"));
    let open = h.wait_for_all(&["out 1\n", "out 12\n", "Показать ещё 3 строки"]);
    assert!(!open.contains("out 15\n"), "{open}");
    let (x, y) = h.find("Показать ещё");
    h.app.click(x, y);
    h.wait_for_all(&["out 15\n", "Свернуть"]);
    let (x, y) = h.find("Свернуть");
    h.app.click(x, y);
    h.wait_gone("out 15\n");
    let (x, y) = h.find("$ false");
    h.app.click(x, y);
    h.wait_for("Command exited with code 1");

    h.app.click(8, h.row("Explore finished"));
    assert!(h.app.wait_until(WAIT, || matches!(
        &*h.tui.route(),
        Route::Session { id } if id.0 == "ses_child"
    )));
}

#[test]
fn errors_notices_and_retries_follow_the_footer_rules() {
    let failed = |id: &str, created: u64, error: Value| {
        let mut message = assistant(id, created, json!([]));
        message["error"] = error;
        message["time"]["completed"] = json!(created + 100);
        message
    };
    let mut retrying = assistant("msg_8", 8000, json!([]));
    retrying["retry"] = json!({
        "attempt": 2, "at": 1000,
        "error": { "type": "provider", "message": "overloaded" },
    });
    let messages = vec![
        user("msg_1", 1000, "Go"),
        failed("msg_2", 2000, json!({ "type": "provider", "message": "bad request" })),
        json!({
            "id": "msg_3", "type": "idle", "outcome": "failed", "time": { "created": 2500 },
            "error": { "type": "execution", "message": "the runner crashed" },
        }),
        failed(
            "msg_4",
            3000,
            json!({ "type": "provider.free-limit", "message": "free limit", "retryAfterMs": 3_600_000 }),
        ),
        failed(
            "msg_5",
            4000,
            json!({
                "type": "provider.budget-limit", "message": "budget",
                "response": { "body": r#"{"error":{"resetsAt" : "2026-01-15T12:00:00Z","limitName":"weekly"}}"# },
            }),
        ),
        failed(
            "msg_6",
            6000,
            json!({
                "type": "provider.go-limit", "message": "allowance exhausted",
                "response": { "body": r#"{"error":{"workspace":"wrk_fixture","limitName":"weekly"}}"# },
            }),
        ),
        failed("msg_7", 7000, json!({ "type": "provider.go-access", "message": "access denied" })),
        retrying,
    ];
    let h = open(50, session(json!({})), messages, Vec::new(), Info::default());
    let screen = h.wait_for("Retry due");
    assert!(screen.contains("   Error: bad request"), "{screen}");
    assert!(screen.contains("   Error: the runner crashed"), "{screen}");
    // Free-limit delays and budget refusal timestamps must both remain visible.
    let words = screen.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains("Лимит бесплатных запросов исчерпан. Сброс в"), "{screen}");
    assert!(screen.contains("   Сменить модель → /models"), "{screen}");
    assert_eq!(screen.matches("  ┃ Лимит запросов исчерпан").count(), 2, "{screen}");
    assert!(screen.contains("  ┃ Сброс в "), "{screen}");
    assert!(screen.contains("  ┃ Нет доступа к этой модели"), "{screen}");
    assert_eq!(words.matches("Сменить модель → ctrl+x m").count(), 3, "{screen}");
    for unavailable in ["OpenCode Go", "/connect", "opencode.ai/console", "Extra Usage"] {
        assert!(!screen.contains(unavailable), "{screen}");
    }
    assert!(screen.contains("   ⚠ Retry due · attempt 2 · overloaded"), "{screen}");
    in_order(
        &screen,
        &["bad request", "runner crashed", "Лимит бесплатных", "Лимит запросов", "Нет доступа", "Retry due"],
    );
}

#[test]
fn the_revert_banner_counts_reverted_prompts_and_a_click_clears_it() {
    let messages = vec![
        user("msg_1", 1000, "Keep this"),
        user("msg_2", 2000, "Undo this"),
        assistant("msg_3", 3000, json!([{ "type": "text", "text": "Edited the file" }])),
        user("msg_4", 4000, "And this"),
    ];
    let revert = json!({ "revert": {
        "messageID": "msg_2",
        "files": [
            { "file": "src/parser.rs", "patch": "", "additions": 4, "deletions": 2, "status": "modified" },
            { "file": "src/new.rs", "patch": "", "additions": 10, "deletions": 0, "status": "added" },
        ],
    }});
    let h = open(30, session(revert), messages, Vec::new(), Info::default());
    // Wait for messages as well as the session before checking the revert count.
    let screen = h.wait_for("┃  2 messages reverted");
    assert!(screen.contains("┃  M src/parser.rs +4 -2"), "{screen}");
    assert!(screen.contains("┃  A src/new.rs +10"), "{screen}");
    assert!(screen.contains("or /redo to restore"), "{screen}");
    assert!(screen.contains("Keep this"), "{screen}");
    assert!(!screen.contains("Undo this"), "{screen}");

    h.app.click(10, h.row("messages reverted"));
    assert!(
        h.app.wait_until(WAIT, || { support::lines(&h.log).contains(&format!("DELETE /api/session/{ID}/revert")) })
    );
}

#[test]
fn a_staged_revert_at_a_queued_prompt_keeps_the_reply_delivered_before_it() {
    // msg_3 was queued during the first turn, so it keeps an ID older than msg_4, the reply delivered ahead of it.
    let messages = vec![
        user("msg_1", 1000, "First prompt"),
        assistant("msg_2", 2000, json!([{ "type": "text", "text": "Ran a command" }])),
        assistant("msg_4", 4000, json!([{ "type": "text", "text": "First answer" }])),
        user("msg_3", 4500, "Queued prompt"),
        assistant("msg_5", 5000, json!([{ "type": "text", "text": "Queued answer" }])),
    ];
    let h = open(30, session(json!({ "revert": { "messageID": "msg_3" } })), messages, Vec::new(), Info::default());
    let screen = h.wait_for("┃  1 message reverted");
    assert!(screen.contains("First answer"), "{screen}");
    assert!(!screen.contains("Queued prompt"), "{screen}");
    assert!(!screen.contains("Queued answer"), "{screen}");
}
#[test]
fn a_theme_switch_restyles_these_rows_in_place() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
    let image = |name: &str, data: &str| json!({ "data": data, "mime": "image/png", "name": name, "source": { "type": "inline" } });
    let mut pictures = user("msg_00", 500, "Look at these");
    pictures["files"] =
        json!([image("a.png", png), image("b.png", "bm90IGFuIGltYWdl"), image("c.png", png), image("d.png", png)]);
    let output: Vec<String> = (1..=15).map(|line| format!("out {line}")).collect();
    let failed = |id: &str, created: u64, error: Value| {
        let mut message = assistant(id, created, json!([]));
        message["error"] = error;
        message["time"]["completed"] = json!(created + 100);
        message
    };
    let messages = vec![
        pictures,
        json!({
            "id": "msg_01", "type": "compaction", "status": "completed", "reason": "manual",
            "summary": "The user asked about **parsing**.", "time": { "created": 1000 },
            "tokens": { "input": 1200, "output": 300, "reasoning": 0, "cache": { "read": 50, "write": 0 } },
        }),
        json!({
            "id": "msg_02", "type": "compaction", "status": "failed", "reason": "manual",
            "error": { "type": "provider", "message": "context too large" }, "time": { "created": 1100 },
        }),
        json!({
            "id": "msg_03", "type": "shell", "shellID": "shl_1", "command": "seq 15",
            "status": "exited", "exit": 1, "time": { "created": 1200, "completed": 1300 },
            "output": { "output": output.join("\n"), "cursor": 0, "size": 0, "truncated": false },
        }),
        json!({ "id": "msg_04", "type": "skill", "skill": "skl_1", "name": "rust", "text": "", "time": { "created": 1400 } }),
        json!({ "id": "msg_05", "type": "agent-switched", "agent": "plan", "previous": "build", "time": { "created": 1500 } }),
        json!({ "id": "msg_06", "type": "location-switched", "location": { "directory": "/elsewhere" }, "time": { "created": 1600 } }),
        json!({
            "id": "msg_07", "type": "synthetic", "text": "", "time": { "created": 1700 },
            "description": "Review the diff",
            "metadata": { "source": "subagent", "state": "completed", "agent": "explore", "childID": "ses_child" },
        }),
        user("msg_08", 1800, "Go"),
        failed("msg_09", 2000, json!({ "type": "provider", "message": "bad request" })),
        json!({
            "id": "msg_10", "type": "idle", "outcome": "failed", "time": { "created": 2500 },
            "error": { "type": "execution", "message": "the runner crashed" },
        }),
        failed("msg_11", 3000, json!({ "type": "provider.free-limit", "message": "free limit" })),
        failed("msg_12", 4000, json!({ "type": "provider.budget-limit", "message": "budget" })),
        user("msg_13", 5000, "Build it"),
        assistant(
            "msg_14",
            6000,
            json!([{
                "type": "tool", "id": "call_1", "name": "bash",
                "state": { "status": "running", "input": { "command": "make" }, "metadata": {} },
                "time": { "created": 6000, "ran": 6000 },
            }]),
        ),
        user("msg_15", 7000, "Undo this"),
    ];
    let inbox = vec![json!({
        "id": "msg_99", "type": "compaction", "sessionID": ID, "time": { "created": 8000 },
        "payload": {}, "delivery": "queue",
    })];
    let revert = json!({ "revert": {
        "messageID": "msg_15",
        "files": [{ "file": "src/parser.rs", "patch": "", "additions": 4, "deletions": 2, "status": "modified" }],
    }});
    let on = Info { session: Some(Session { image_preview: Some(true), ..Session::default() }), ..Info::default() };
    support::assert_restyles_in_place(
        || open(160, session(revert.clone()), messages.clone(), inbox.clone(), on.clone()),
        |h| {
            h.wait_for_all(&["$ seq 15", "Compaction queued", "1 message reverted", "+1 more", "Running command…"]);
            h.app.click(10, h.row("$ seq 15"));
        },
        |screen| {
            screen.contains("out 1\n")
                && screen.contains("Лимит запросов исчерпан")
                && screen.contains("Running command…")
                && !screen.contains("to the background")
        },
    );
}

/// Switch themes between a store update and its next UI flush.
#[test]
fn a_theme_switch_before_the_sync_restyles_against_the_messages_the_store_holds() {
    let messages = vec![
        user("msg_1", 1000, "Keep this"),
        assistant("msg_2", 2000, json!([{ "type": "text", "text": "Edited the file" }])),
        user("msg_3", 3000, "Undo this"),
    ];
    let h = open(30, session(json!({})), messages, Vec::new(), Info::default());
    h.wait_for("Undo this");
    h.apply("session.revert.staged", 1, json!({ "sessionID": ID, "revert": { "messageID": "msg_3" } }));
    assert!(h.tui.theme.borrow_mut().set("tokyonight"));
    h.tui.theme_changed();
    // The restyle shows the banner at once; the rows follow at the sync.
    h.wait("the reverted rows", || {
        let screen = h.app.text();
        screen.contains("1 message reverted") && !screen.contains("Undo this")
    });
}

#[test]
fn a_long_running_shell_call_tracks_completion_without_offering_background() {
    let messages = vec![
        user("msg_1", 1000, "Build it"),
        assistant(
            "msg_2",
            2000,
            json!([{
                "type": "tool", "id": "call_1", "name": "bash",
                "state": { "status": "running", "input": { "command": "make" }, "metadata": {} },
                "time": { "created": 2000, "ran": 2000 },
            }]),
        ),
    ];
    let h = open(20, session(json!({})), messages, Vec::new(), Info::default());
    // The call's age exceeds the upstream three-second hint delay. Proteus
    // has no session.background operation, so only the live status belongs here.
    let screen = h.wait_for("Running command…");
    assert!(h.tui.keymap.shortcut("session.background").is_none());
    assert!(!screen.contains("ctrl+b") && !screen.contains("to the background"), "{screen}");
    assert!(!screen.contains("✓ Инструменты · 1"), "{screen}");
    h.apply(
        "session.tool.success",
        1,
        json!({
            "sessionID": ID, "assistantMessageID": "msg_2", "id": "call_1",
            "executed": true, "content": [{ "type": "text", "text": "done" }],
        }),
    );
    let screen = h.wait_for("✓ Инструменты · 1");
    assert!(!screen.contains("Running command…") && !screen.contains("to the background"), "{screen}");
    h.app.click(8, h.row("✓ Инструменты · 1"));
    let screen = h.wait_for("$ make");
    assert!(!screen.contains("done"), "{screen}");
    h.app.click(10, h.row("$ make"));
    h.wait_for("done");
}

#[test]
fn image_previews_show_three_and_count_the_rest() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
    let image = |name: &str, data: &str| json!({ "data": data, "mime": "image/png", "name": name, "source": { "type": "inline" } });
    let mut message = user("msg_1", 1000, "Look at these");
    message["files"] =
        json!([image("a.png", png), image("b.png", "bm90IGFuIGltYWdl"), image("c.png", png), image("d.png", png),]);
    let on = Info { session: Some(Session { image_preview: Some(true), ..Session::default() }), ..Info::default() };
    let h = open(24, session(json!({})), vec![message.clone()], Vec::new(), on);
    let screen = h.wait_for("+1 more");
    assert!(screen.contains("No preview"), "{screen}");
    in_order(&screen, &["No preview", "+1 more", "Look at these"]);

    // Off by default: only the chips.
    let h = open(24, session(json!({})), vec![message], Vec::new(), Info::default());
    let screen = h.wait_for("Look at these");
    assert!(!screen.contains("more"), "{screen}");
    assert!(screen.contains("file  a.png"), "{screen}");
}

#[test]
fn inline_media_preview_loads_server_image_and_shows_refusal() {
    use opencode_api::memory::{Memory, Route as MemoryRoute};
    use opencode_api::transport::{BoxFuture, Request, Response, Transport};

    struct ImageRoutes(Fake, Memory);
    impl Transport for ImageRoutes {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
            if request.url.path().starts_with("/api/experimental/media/") {
                self.1.send(request)
            } else {
                self.0.send(request)
            }
        }
    }

    let accepted = "a".repeat(64);
    let refused = "b".repeat(64);
    let mut message = user("msg_1", 1000, "Look at these");
    message["files"] = json!([&accepted, &refused].map(|hash| json!({
        "data": format!("media:{hash}"), "mime": "image/png", "source": { "type": "inline" },
    })));
    let good = format!("/api/experimental/media/{accepted}");
    let bad = format!("/api/experimental/media/{refused}");
    let memory = Memory::new(vec![
        MemoryRoute::body("GET", &good, 200, Some("image/png"), &include_bytes!("fixtures/media/image.png")[..]),
        MemoryRoute::json("GET", &bad, 404, &json!({"message":"missing"})),
    ]);
    let on = Session { image_preview: Some(true), ..Session::default() };
    let routes = ImageRoutes(fake(session(json!({})), vec![message], Vec::new()), memory.clone());
    let deps = Deps {
        config: support::config(Info { animations: Some(false), session: Some(on), ..Info::default() }),
        route: Route::Session { id: opencode_api::generated::SessionID(ID.into()) },
        ..support::deps(Arc::new(routes))
    };
    let h = support::mount(80, 24, deps);
    let count = |path: &str| memory.requests().iter().filter(|request| request.path == path).count();
    h.wait_for("Look at these");
    let screen = h.wait_for("No preview");
    assert_eq!(screen.matches("No preview").count(), 1);
    assert_eq!((count(&good), count(&bad)), (1, 1));
}

// #63577: with previews off the store keeps no tool-result image bytes; turning previews on reads them back.
#[test]
fn tool_result_images_are_dropped_while_previews_are_off_and_restored_when_turned_on() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
    let uri = format!("data:image/png;base64,{png}");
    let shot = |name: &str| json!({ "type": "file", "uri": uri, "mime": "image/png", "name": name });
    let tool = json!({
        "type": "tool", "id": "call_1", "name": "screenshot", "time": { "created": 2000, "ran": 2000 },
        "state": { "status": "completed", "input": {}, "content": [shot("a.png"), shot("b.png"), shot("c.png"), shot("d.png")] },
    });
    let messages = vec![user("msg_1", 1000, "Take screenshots"), assistant("msg_2", 2000, json!([tool]))];
    let verbose = Session { verbosity: Some(Verbosity::High), ..Session::default() };
    let h = open(30, session(json!({})), messages, Vec::new(), Info { session: Some(verbose), ..Info::default() });
    h.wait_for("Take screenshots");
    let stored = || {
        h.tui.data.read(|state| {
            let message = serde_json::to_value(state.message(&opencode_api::generated::SessionID(ID.into()), "msg_2"));
            message.unwrap()["content"][0]["state"]["content"][0]["uri"].as_str().unwrap_or_default().to_owned()
        })
    };
    assert_eq!(stored(), "data:image/png;base64,");
    assert!(!h.app.text().contains("more"), "{}", h.app.text());

    opencode_tui::dialogs::settings::update(&h.tui, |draft| {
        opencode_tui::dialogs::settings::set_path(draft, &["session", "image_preview"], json!(true))
    });
    let screen = h.wait_for("+1 more");
    assert_eq!(stored(), uri);
    assert!(!screen.contains("No preview"), "{screen}");
}

#[test]
fn a_live_free_limit_stop_restores_the_prompt_without_opening_a_dialog() {
    let messages = vec![user("msg_1", 1000, "Write the tests"), assistant("msg_2", 2000, json!([]))];
    let h = open(30, session(json!({})), messages, Vec::new(), Info::default());
    h.wait_for("Write the tests");
    h.apply(
        "session.step.failed",
        1,
        json!({
            "sessionID": ID, "assistantMessageID": "msg_2",
            "error": { "type": "provider.free-limit", "message": "free limit", "retryAfterMs": 3_600_000 },
        }),
    );
    let screen = h.wait_for("Сменить модель → /models");
    assert!(screen.contains("Лимит бесплатных запросов исчерпан."), "{screen}");
    assert!(!h.tui.dialogs.is_open(), "{screen}");
    assert!(!screen.contains("OpenCode Go") && !screen.contains("/connect"), "{screen}");
    let prompt = h.tui.textarea.borrow().clone().expect("the prompt is focused");
    assert_eq!(prompt.text(), "Write the tests");
}

#[test]
fn a_wrapped_url_in_a_prompt_opens_in_full_from_any_row_without_the_message_dialog() {
    let capture = opencode_tui::features::links::testing::capture();
    let url =
        "https://example.com/some/really/long/path/segment/that/keeps/going/and/going/index.html?query=value&other=1";
    let messages = vec![user("msg_1", 1000, &format!("Read {url}. Then reply"))];
    let h = open(30, session(json!({})), messages, Vec::new(), Info::default());
    let screen = h.wait_for("Then reply");
    let (head, tail) = (h.row("https://example"), h.row("other=1"));
    assert!(tail > head, "{screen}");
    let column = |row: u16, text: &str| {
        let line = screen.lines().nth(usize::from(row)).unwrap();
        line[..line.find(text).unwrap()].chars().count() as u16
    };
    let link = |x: u16, y: u16| opencode_tui::features::links::link_at(h.app.app(), x, y);
    assert_eq!(link(column(head, "https://example"), head).as_deref(), Some(url));
    assert_eq!(link(column(tail, "other=1"), tail).as_deref(), Some(url));
    // Punctuation after the URL is plain text.
    assert_eq!(link(column(tail, ". Then"), tail), None);

    h.app.click(column(tail, "other=1"), tail);
    assert_eq!(*capture.0.opened.borrow(), [url]);
    assert!(!h.tui.dialogs.is_open(), "{}", h.app.text());

    h.app.advance(std::time::Duration::from_millis(600));
    h.app.click(column(tail, "Then reply") + 2, tail);
    assert!(h.tui.dialogs.is_open(), "{}", h.app.text());
    assert_eq!(capture.0.opened.borrow().len(), 1);
}
