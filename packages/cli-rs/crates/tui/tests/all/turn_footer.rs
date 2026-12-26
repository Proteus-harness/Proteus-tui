//! A Proteus history page has one assistant message per fragment, each marked
//! `stop`. Only the idle event (or a legacy input boundary) ends a turn.

use std::sync::Arc;

use crate::support::{self, Fake, Harness, user};
use serde_json::{Value, json};

const MODEL: &str = "Proteus · provider/model";

fn open(messages: Vec<Value>) -> Harness {
    let fake = Fake::new(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/session") => (200, json!({ "data": [], "cursor": {} })),
        ("GET", "/api/session/ses_a") => (200, json!({ "data": support::test_session("ses_a", "Turn footer") })),
        ("GET", "/api/session/ses_a/message") => {
            (200, support::message_page(&messages, &seen.param("limit"), &seen.param("order"), &seen.param("cursor")))
        }
        ("GET", "/api/session/ses_a/inbox" | "/api/session/ses_a/permission") => (200, json!({ "data": [] })),
        _ => support::not_found(),
    });
    support::mount(96, 42, support::deps(Arc::new(fake)))
}

fn fragment(id: &str, at: u64, part: Value) -> Value {
    json!({
        "id": id, "type": "assistant", "agent": "proteus", "finish": "stop",
        "model": { "providerID": "provider", "id": "model" },
        "time": { "created": at, "completed": at }, "content": [part],
    })
}

fn tool(id: &str, at: u64) -> Value {
    fragment(
        id,
        at,
        json!({
            "type": "tool", "id": format!("call_{id}"), "name": "read",
            "state": { "status": "completed", "input": { "path": format!("{id}.rs") }, "content": [] },
            "time": { "created": at - 100, "completed": at },
        }),
    )
}

fn idle(id: &str, at: u64, outcome: &str) -> Value {
    json!({ "id": id, "type": "idle", "outcome": outcome, "time": { "created": at } })
}

#[test]
fn a_single_footer_follows_the_answer_and_precedes_the_next_prompt() {
    let mut answer = fragment("msg_05", 6_000, json!({ "type": "text", "text": "Final answer" }));
    // Provider time is already summed across every model call. It excludes
    // time spent in tools, which the five-second wall clock includes.
    answer["metadata"] = json!({ "proteus": { "modelElapsedMs": 2_000 } });
    answer["tokens"] = json!({
        "input": 100, "output": 40, "reasoning": 10, "cache": { "read": 0, "write": 0 },
    });
    let h = open(vec![
        user("msg_01", 1_000, "First prompt"),
        tool("msg_02", 2_000),
        tool("msg_03", 3_000),
        tool("msg_04", 4_000),
        answer,
        idle("msg_06", 6_000, "succeeded"),
        user("msg_07", 9_000, "Second prompt"),
        tool("msg_08", 11_000),
        idle("msg_09", 11_000, "succeeded"),
    ]);
    let screen = h.wait_for_all(&["First prompt", "Final answer", "Second prompt", "Proteus · provider/model · 2.0s"]);
    assert_eq!(screen.matches(MODEL).count(), 2, "{screen}");
    assert_eq!(screen.matches("✓ Инструменты · 3  ▶").count(), 1, "{screen}");
    let (first, second) = screen.split_once("Second prompt").unwrap();
    assert!(
        first.split_once("Final answer").unwrap().1.contains("Proteus · provider/model · 5.0s · 20.0 tok/s"),
        "{screen}"
    );
    assert!(second.contains("Proteus · provider/model · 2.0s"), "{screen}");
}

#[test]
fn steering_keeps_zero_output_on_the_tool_and_unknown_output_off_the_answer() {
    let mut before = tool("msg_02", 2_000);
    before["metadata"] = json!({ "proteus": { "modelElapsedMs": 500 } });
    before["tokens"] = json!({
        "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 },
    });
    let mut after = fragment("msg_05", 6_000, json!({ "type": "text", "text": "Final answer" }));
    after["metadata"] = json!({ "proteus": { "modelElapsedMs": 750 } });
    let h = open(vec![
        user("msg_01", 1_000, "First prompt"),
        before,
        idle("msg_03", 2_000, "succeeded"),
        user("msg_04", 3_000, "Change direction"),
        after,
        idle("msg_06", 6_000, "succeeded"),
    ]);
    let screen =
        h.wait_for_all(&["First prompt", "Change direction", "Final answer", "Proteus · provider/model · 3.0s"]);
    let (first, second) = screen.split_once("Change direction").unwrap();
    assert!(first.contains("Proteus · provider/model · 1.0s · 0.0 tok/s"), "{screen}");
    assert!(!second.contains("tok/s"), "{screen}");
}

#[test]
fn zero_provider_duration_never_falls_back_to_the_last_fragment() {
    let mut answer = fragment("msg_02", 3_000, json!({ "type": "text", "text": "Final answer" }));
    answer["time"] = json!({ "created": 1_500, "streamed": 2_500, "completed": 3_000 });
    answer["metadata"] = json!({ "proteus": { "modelElapsedMs": 0 } });
    answer["tokens"] = json!({
        "input": 0, "output": 10, "reasoning": 0, "cache": { "read": 0, "write": 0 },
    });
    let h = open(vec![user("msg_01", 1_000, "Prompt"), answer, idle("msg_03", 3_000, "succeeded")]);
    let screen = h.wait_for_all(&["Final answer", "Proteus · provider/model · 2.0s"]);
    assert!(!screen.contains("tok/s"), "{screen}");
}

#[test]
fn code_mode_preserves_the_chain_across_history_fragments_and_does_not_add_footers() {
    let mut root = tool("msg_02", 2_000);
    root["content"][0]["name"] = json!("code_mode");
    root["content"][0]["state"]["input"] = json!({"code":"return query()"});
    let mut nested = tool("msg_03", 3_000);
    nested["content"][0]["name"] = json!("read_file");
    nested["content"][0]["state"]["metadata"] = json!({"proteus":{"parentCallId":"call_msg_02"}});
    let h = open(vec![
        user("msg_01", 1_000, "Run"),
        root,
        nested,
        fragment("msg_04", 4_000, json!({"type":"text","text":"Answer"})),
        idle("msg_05", 4_000, "succeeded"),
    ]);
    let click = |label: &str| {
        let screen = h.wait_for(label);
        let (x, y) = support::at(&screen, label).unwrap();
        h.app.click(x, y);
        x
    };
    let group_x = click("Инструменты · 1");
    let script_x = click("Code Mode");
    let screen = h.wait_for_all(&["read_file", "return query()", "Answer"]);
    let file_x = support::at(&screen, "read_file").unwrap().0;
    assert!(group_x < script_x && script_x < file_x, "{screen}");
    assert_eq!(screen.matches(MODEL).count(), 1, "{screen}");
    assert!(screen.contains("Инструменты · 1"), "{screen}");
    click("Code Mode");
    assert!(h.app.wait_until(support::WAIT, || !h.app.text().contains("read_file")));
    assert!(h.app.text().contains("Answer"));
}

#[test]
fn a_group_with_a_failed_tool_keeps_its_status_when_toggled() {
    let mut failed = tool("msg_03", 3_000);
    failed["content"][0]["state"] = json!({
        "status": "error", "input": { "path": "missing.rs" },
        "error": { "type": "unknown", "message": "File missing" }
    });
    let h = open(vec![
        user("msg_01", 1_000, "Two calls"),
        tool("msg_02", 2_000),
        failed,
        fragment("msg_04", 4_000, json!({ "type": "text", "text": "Result" })),
        idle("msg_05", 4_000, "succeeded"),
    ]);
    let closed = "✗ Инструменты · 2  ▶";
    let opened = "✗ Инструменты · 2  ▼";
    let screen = h.wait_for("Result");
    let (x, y) = support::at(&screen, closed).unwrap_or_else(|| panic!("{screen}"));
    h.app.click(x + 2, y);
    let screen = h.wait_for(opened);
    assert_eq!(screen.matches(MODEL).count(), 1, "{screen}");
    let (x, y) = support::at(&screen, opened).unwrap();
    h.app.click(x + 2, y);
    let screen = h.wait_for(closed);
    assert_eq!(screen.matches(MODEL).count(), 1, "{screen}");
}

#[test]
fn a_finished_tool_does_not_put_a_footer_above_a_streaming_answer() {
    let mut streaming = fragment("msg_03", 3_000, json!({ "type": "text", "text": "Partial answer" }));
    streaming["finish"] = Value::Null;
    streaming["time"]["completed"] = Value::Null;
    let h = open(vec![user("msg_01", 1_000, "Read this"), tool("msg_02", 2_000), streaming]);
    let screen = h.wait_for("Partial answer");
    assert!(!screen.contains(MODEL), "{screen}");
}

#[test]
fn errors_stay_visible_once_and_an_interruption_survives_a_successful_tool() {
    let error = json!({ "type": "provider", "message": "fixture failure" });
    let mut failed = fragment("msg_02", 2_000, json!({ "type": "text", "text": "Partial result" }));
    failed["error"] = error.clone();
    let mut failure = idle("msg_03", 2_000, "failed");
    failure["error"] = error;
    let h = open(vec![
        user("msg_01", 1_000, "First prompt"),
        failed,
        failure,
        user("msg_04", 3_000, "Second prompt"),
        tool("msg_05", 4_000),
        idle("msg_06", 4_000, "interrupted"),
    ]);
    let screen = h.wait_for_all(&["Partial result", "Error: fixture failure", "interrupted"]);
    assert_eq!(screen.matches("fixture failure").count(), 1, "{screen}");
    assert_eq!(screen.matches(MODEL).count(), 2, "{screen}");
}
