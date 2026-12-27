//! Keeping loaded transcript history when the newest page is read again (mirrors `solid-data.test.ts`).

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use common::*;
use opencode_api::generated::{LocationPublicRef, SessionID};
use opencode_store::{CreateSession, Data, LoadMore, Options};
use serde_json::{Value, json};

const SESSION: &str = "ses_refresh";

fn session_id() -> SessionID {
    SessionID(SESSION.into())
}

fn note(n: usize) -> Value {
    json!({
        "id": format!("msg_{n:03}"),
        "type": "user",
        "text": format!("Message {n}"),
        "time": { "created": n },
    })
}

fn notes(first: usize, last: usize) -> Vec<Value> {
    (first..=last).map(note).collect()
}

fn note_ids(messages: &[Value]) -> Vec<String> {
    messages.iter().map(|message| message["id"].as_str().unwrap().to_owned()).collect()
}

fn session_json() -> Value {
    json!({
        "id": SESSION, "projectID": "project", "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "time": { "created": 0, "updated": 0 }, "location": { "directory": "/project" },
    })
}

struct Server {
    messages: Vec<Value>,
    requests: Vec<String>,
    hold: Option<(String, Slot<()>)>,
    hold_details: HashMap<String, Slot<()>>,
}

struct Setup {
    data: Data,
    server: Arc<Mutex<Server>>,
}

impl Setup {
    fn new(messages: Vec<Value>) -> Self {
        let server =
            Arc::new(Mutex::new(Server { messages, requests: Vec::new(), hold: None, hold_details: HashMap::new() }));
        let shared = server.clone();
        let data = data(
            handler(move |req: Req| {
                let shared = shared.clone();
                async move {
                    let path = req
                        .path
                        .strip_prefix(&format!("/api/session/{SESSION}/"))
                        .or_else(|| req.path.strip_prefix("/api/session"))
                        .unwrap_or(&req.path)
                        .trim_start_matches('/');
                    if path.is_empty() {
                        return ok(json!({ "data": session_json() }));
                    }
                    if path == "inbox" {
                        return ok(json!({ "data": [] }));
                    }
                    let query = req.query.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
                    let request = if query.is_empty() { path.to_owned() } else { format!("{path}?{query}") };
                    let gate = {
                        let mut server = shared.lock().unwrap();
                        server.requests.push(request.clone());
                        server.hold_details.get(path).cloned().or_else(|| {
                            server
                                .hold
                                .as_ref()
                                .filter(|(needle, _)| request.ends_with(needle))
                                .map(|(_, gate)| gate.clone())
                        })
                    };
                    if let Some(gate) = gate {
                        gate.wait().await;
                    }
                    let server = shared.lock().unwrap();
                    if path != "message" {
                        let found = server
                            .messages
                            .iter()
                            .find(|msg| format!("message/{}", msg["id"].as_str().unwrap()) == path);
                        return match found {
                            Some(message) => ok(json!({ "data": message })),
                            None => Reply::Json(
                                404,
                                json!({ "_tag": "MessageNotFoundError", "messageID": path, "message": "not found" }),
                            ),
                        };
                    }
                    let cursor = req.param("cursor");
                    let limit: usize = req.param("limit").and_then(|v| v.parse().ok()).unwrap_or(20);
                    let end = match cursor {
                        Some(cursor) => match server.messages.iter().position(|msg| msg["id"].as_str() == Some(cursor))
                        {
                            Some(at) => at,
                            None => return ok(json!({ "data": [], "cursor": {} })),
                        },
                        None => server.messages.len(),
                    };
                    let start = end.saturating_sub(limit);
                    let page: Vec<Value> = server.messages[start..end].iter().rev().cloned().collect();
                    let next = page.last().map(|msg| json!({ "next": msg["id"] })).unwrap_or_else(|| json!({}));
                    ok(json!({ "data": page, "cursor": next }))
                }
            }),
            Options::default(),
        );
        Self { data, server }
    }

    fn ids(&self) -> Vec<String> {
        self.data.read(|state| state.messages(&session_id()).iter().map(|item| item.id().to_owned()).collect())
    }

    fn message(&self, id: &str) -> Value {
        self.data.read(|state| serde_json::to_value(state.message(&session_id(), id).unwrap()).unwrap())
    }

    fn requests(&self) -> Vec<String> {
        self.server.lock().unwrap().requests.clone()
    }
}

#[tokio::test(flavor = "local")]
async fn reading_the_newest_page_again_keeps_the_loaded_history() {
    let reverted: Vec<Value> = notes(1, 25).into_iter().chain(notes(36, 38)).collect();
    let cases = [
        ("with nothing new", 30, notes(1, 30), vec!["message?limit=20&order=desc"]),
        ("after fewer new messages than a page", 30, notes(1, 35), vec!["message?limit=20&order=desc"]),
        (
            "after more new messages than a page",
            30,
            notes(1, 60),
            vec!["message?limit=20&order=desc", "message?limit=20&cursor=msg_041"],
        ),
        ("without the messages a revert removed", 30, reverted, vec!["message?limit=20&order=desc"]),
    ];
    for (name, loaded, server, expected_requests) in cases {
        let setup = Setup::new(notes(1, loaded));
        let session = session_id();
        setup.data.message_sync(&session).await.unwrap();
        setup.data.message_load_more(&session, LoadMore { all: true, cancel: None, keep: None }).await.unwrap();
        assert_eq!(setup.ids(), note_ids(&notes(1, loaded)), "{name}");
        let first = || setup.data.read(|state| state.messages(&session_id())[0].id().as_ptr());
        let kept = first();

        {
            let mut state = setup.server.lock().unwrap();
            state.messages = server.clone();
            state.requests.clear();
        }
        setup.data.message_invalidate(&session);
        setup.data.message_sync(&session).await.unwrap();

        assert_eq!(setup.ids(), note_ids(&server), "{name}");
        assert_eq!(setup.requests(), expected_requests, "{name}");
        // The history was loaded to its start, and still is.
        assert!(!setup.data.read(|state| state.has_more_messages(&session)), "{name}");
        // It stayed in place: a long history is not copied to be compared.
        assert_eq!(first(), kept, "{name}");
    }
}

#[tokio::test(flavor = "local")]
async fn a_newest_page_too_far_ahead_replaces_loaded_history_and_restarts_an_older_load() {
    let older = Slot::<()>::default();
    let setup = Setup::new(notes(1, 40));
    let session = session_id();
    setup.data.message_sync(&session).await.unwrap();
    setup.server.lock().unwrap().hold = Some(("cursor=msg_021".into(), older.clone()));
    let paging = {
        let (data, session) = (setup.data.clone(), session.clone());
        tokio::spawn(data.message_load_more(&session, LoadMore::default()))
    };
    wait(|| setup.requests().len() == 2).await;

    setup.server.lock().unwrap().messages = notes(1, 340);
    setup.data.message_invalidate(&session);
    setup.data.message_sync(&session).await.unwrap();
    // Messages 41 to 120 were never read, so nothing before them may show; the read gives up after three older pages.
    assert_eq!(setup.ids(), note_ids(&notes(121, 340)));
    assert_eq!(
        &setup.requests()[2..],
        [
            "message?limit=20&order=desc",
            "message?limit=20&cursor=msg_321",
            "message?limit=40&cursor=msg_301",
            "message?limit=140&cursor=msg_261",
        ]
    );
    // Releasing the stale older load drops its [1..20] page and restarts from the new cursor (O89-older-page).
    older.resolve(());
    paging.await.unwrap().unwrap();
    assert_eq!(setup.ids(), note_ids(&notes(101, 340)));
}

#[tokio::test(flavor = "local")]
async fn a_kept_message_that_was_still_running_is_read_again() {
    let tool = |state: Value| {
        json!({
            "id": "msg_005",
            "type": "assistant",
            "agent": "build",
            "model": { "providerID": "provider", "id": "model" },
            "time": { "created": 5, "completed": 5 },
            "content": [{ "type": "tool", "id": "call_shell", "name": "shell", "time": { "created": 5, "ran": 5 }, "state": state }],
        })
    };
    let initial: Vec<Value> = notes(1, 4)
        .into_iter()
        .chain([tool(json!({ "status": "running", "input": {}, "metadata": {} }))])
        .chain(notes(6, 30))
        .collect();
    let setup = Setup::new(initial);
    let session = session_id();
    setup.data.message_sync(&session).await.unwrap();
    setup.data.message_load_more(&session, LoadMore { all: true, cancel: None, keep: None }).await.unwrap();

    let updated: Vec<Value> = notes(1, 4)
        .into_iter()
        .chain([tool(json!({ "status": "completed", "input": {}, "content": [{ "type": "text", "text": "done" }] }))])
        .chain(notes(6, 33))
        .collect();
    {
        let mut state = setup.server.lock().unwrap();
        state.messages = updated;
        state.requests.clear();
    }
    setup.data.message_invalidate(&session);
    setup.data.message_sync(&session).await.unwrap();

    let refreshed = setup.message("msg_005");
    assert_eq!(refreshed["content"][0]["state"]["status"], "completed");
    assert_eq!(setup.requests(), ["message?limit=20&order=desc", "message/msg_005"]);
}

#[tokio::test(flavor = "local")]
async fn a_head_refresh_limits_parked_detail_reads_without_waiting_for_the_first() {
    const ROWS: usize = 24;
    let assistant = |n: usize, completed: bool| {
        let time = if completed { json!({ "created": n, "completed": n }) } else { json!({ "created": n }) };
        json!({
            "id": format!("msg_{n:03}"),
            "type": "assistant",
            "agent": "build",
            "model": { "providerID": "provider", "id": "model" },
            "time": time,
            "content": [],
        })
    };
    let initial = (1..=ROWS).map(|n| assistant(n, false)).chain(notes(ROWS + 1, ROWS + 20)).collect();
    let setup = Setup::new(initial);
    let session = session_id();
    setup.data.message_sync(&session).await.unwrap();
    setup.data.message_load_more(&session, LoadMore { all: true, ..Default::default() }).await.unwrap();
    let gates: Vec<Slot<()>> = (0..ROWS).map(|_| Slot::default()).collect();
    {
        let mut server = setup.server.lock().unwrap();
        // The second saved row returns the declared "message not found" response.
        server.messages =
            (1..=ROWS).filter(|&n| n != 2).map(|n| assistant(n, true)).chain(notes(ROWS + 1, ROWS + 20)).collect();
        server.requests.clear();
        server
            .hold_details
            .extend(gates.iter().enumerate().map(|(at, gate)| (format!("message/msg_{:03}", at + 1), gate.clone())));
    }
    setup.data.message_invalidate(&session);
    let refresh = tokio::spawn(setup.data.message_sync(&session));
    let started = || setup.requests().into_iter().filter(|req| req.starts_with("message/msg_")).count();
    wait(|| started() >= 8).await;
    settle().await;
    println!("parked per-message transport reads: {}", started());
    assert_eq!(started(), 8, "parked per-message transport reads");
    // Let the missing second response finish while the first is still parked: a later read can start.
    gates[1].resolve(());
    wait(|| started() == 9).await;
    assert!(setup.message("msg_001")["time"]["completed"].is_null(), "no partial publication");
    assert!(setup.message("msg_003")["time"]["completed"].is_null(), "no partial publication");
    for gate in gates.iter().skip(1) {
        gate.resolve(());
    }
    wait(|| started() == ROWS).await;
    assert!(!refresh.is_finished());
    assert!(setup.message("msg_003")["time"]["completed"].is_null(), "no partial publication");
    gates[0].resolve(());
    refresh.await.unwrap().unwrap();
    assert_eq!(started(), ROWS);
    assert_eq!(setup.ids(), note_ids(&notes(1, ROWS + 20)));
    assert!(setup.message("msg_002")["time"]["completed"].is_null(), "missing detail does not erase a kept row");
    for n in (1..=ROWS).filter(|&n| n != 2) {
        assert_eq!(setup.message(&format!("msg_{n:03}"))["time"]["completed"], n);
    }
}

#[tokio::test(flavor = "local")]
async fn a_transcript_anchor_depends_on_session_creation() {
    let cases = [
        ("events alone", None, 16, true),
        ("session.created event", Some("event"), 11, false),
        ("local session_create", Some("here"), 11, false),
    ];
    for (name, created, first, more) in cases {
        let setup = Setup::new(notes(if created.is_some() { 11 } else { 1 }, 35));
        let session = session_id();
        if created == Some("here") {
            let (_, task) = setup.data.session_create(CreateSession {
                id: Some(session.clone()),
                location: Some(LocationPublicRef { directory: "/project".into() }),
                ..Default::default()
            });
            task.await.unwrap();
        }
        if created == Some("event") {
            emit(
                &setup.data,
                json!({
                    "id": "evt_created", "created": 0, "type": "session.created",
                    "durable": { "aggregateID": SESSION, "seq": 0, "version": 1 },
                    "data": {
                        "sessionID": SESSION, "projectID": "project",
                        "location": { "directory": "/project" }, "slug": "refresh", "version": "2",
                    },
                }),
            );
        }
        for (index, item) in notes(11, 35).iter().enumerate() {
            let id = item["id"].as_str().unwrap().replace("msg_", "evt_");
            emit(
                &setup.data,
                json!({
                    "id": id, "created": item["time"]["created"], "type": "session.synthetic",
                    "durable": { "aggregateID": SESSION, "seq": index + 1, "version": 1 },
                    "data": { "sessionID": SESSION, "text": "Synthetic" },
                }),
            );
        }
        assert_eq!(setup.ids(), note_ids(&notes(11, 35)), "{name}");

        setup.data.message_invalidate(&session);
        setup.data.message_sync(&session).await.unwrap();
        assert_eq!(setup.ids(), note_ids(&notes(first, 35)), "{name}");
        assert_eq!(setup.data.read(|state| state.has_more_messages(&session)), more, "{name}");
    }
}

#[tokio::test(flavor = "local")]
async fn an_input_does_not_misplace_loaded_history() {
    for delivered in [false, true] {
        let input = json!({ "id": "msg_input", "type": "user", "text": "Queued", "time": { "created": 31 } });
        let steps: Vec<Value> = (1..=25)
            .map(|i| json!({ "id": format!("msg_step_{i:02}"), "type": "synthetic", "text": "Synthetic", "time": { "created": 31 + i } }))
            .collect();
        let setup = Setup::new(notes(1, 30));
        let session = session_id();
        setup.data.message_sync(&session).await.unwrap();
        emit(
            &setup.data,
            json!({
                "id": "evt_input", "created": 31, "type": "session.inbox.enqueued",
                "durable": { "aggregateID": SESSION, "seq": 1, "version": 1 },
                "data": {
                    "sessionID": SESSION, "inboxID": "msg_input",
                    "item": { "type": "user", "delivery": "queue", "payload": { "text": "Queued" } },
                },
            }),
        );
        for (index, step) in steps.iter().enumerate() {
            let id = step["id"].as_str().unwrap().replace("msg_", "evt_");
            emit(
                &setup.data,
                json!({
                    "id": id, "created": step["time"]["created"], "type": "session.synthetic",
                    "durable": { "aggregateID": SESSION, "seq": index + 2, "version": 1 },
                    "data": { "sessionID": SESSION, "text": "Synthetic" },
                }),
            );
        }
        let expected_before: Vec<Value> =
            notes(11, 30).into_iter().chain([input.clone()]).chain(steps.clone()).collect();
        assert_eq!(setup.ids(), note_ids(&expected_before), "delivered={delivered}");

        let mut server_messages: Vec<Value> = notes(1, 30).into_iter().chain(steps.clone()).collect();
        if delivered {
            server_messages.push(input.clone());
            server_messages.extend(notes(57, 75));
        }
        setup.server.lock().unwrap().messages = server_messages.clone();
        if delivered {
            setup.data.pending_sync(&session).await.unwrap();
        }
        assert_eq!(setup.data.read(|state| state.has_input(&session, "msg_input")), !delivered);
        setup.data.message_invalidate(&session);
        setup.data.message_sync(&session).await.unwrap();

        let expected: Vec<Value> = if delivered {
            server_messages[10..].to_vec()
        } else {
            notes(11, 30).into_iter().chain(steps).chain([input]).collect()
        };
        assert_eq!(setup.ids(), note_ids(&expected), "delivered={delivered}");
        if !delivered {
            continue;
        }
        // The read placed the input, so the next read keeps it with the rest of the history.
        let mut extended = server_messages;
        extended.extend(notes(76, 85));
        setup.server.lock().unwrap().messages = extended.clone();
        setup.data.message_invalidate(&session);
        setup.data.message_sync(&session).await.unwrap();
        assert_eq!(setup.ids(), note_ids(&extended[10..]));
    }
}

fn revert(to: &str) -> Value {
    json!({
        "id": "evt_revert", "created": 100, "type": "session.revert.committed",
        "durable": { "aggregateID": SESSION, "seq": 100, "version": 1 },
        "data": { "sessionID": SESSION, "to": to },
    })
}

#[tokio::test(flavor = "local")]
async fn a_committed_revert_keeps_an_automation_message_before_its_boundary() {
    let automation = json!({ "id": "msg_aut_1_1", "type": "user", "text": "Automation", "time": { "created": 2 } });
    let messages: Vec<Value> = [note(1), automation].into_iter().chain(notes(3, 5)).collect();
    let setup = Setup::new(messages.clone());
    let session = session_id();
    setup.data.message_sync(&session).await.unwrap();
    assert_eq!(setup.ids(), note_ids(&messages));

    emit(&setup.data, revert("msg_004"));
    assert_eq!(setup.ids(), note_ids(&messages[..3]));
}

#[tokio::test(flavor = "local")]
async fn a_committed_revert_at_an_automation_message_reads_the_inbox_again_for_prompts_queued_after_it() {
    let automation = json!({ "id": "msg_aut_1_1", "type": "user", "text": "Automation", "time": { "created": 2 } });
    let setup = Setup::new(vec![note(1), automation]);
    let session = session_id();
    setup.data.message_sync(&session).await.unwrap();
    let pending =
        || setup.data.read(|state| state.pending(&session).iter().map(|item| item.id().to_owned()).collect::<Vec<_>>());
    // An `ascending()` ID minted after the automation prompt sorts below it.
    emit(
        &setup.data,
        json!({
            "id": "evt_input", "created": 3, "type": "session.inbox.enqueued",
            "durable": { "aggregateID": SESSION, "seq": 3, "version": 1 },
            "data": {
                "sessionID": SESSION, "inboxID": "msg_002",
                "item": { "type": "user", "delivery": "queue", "payload": { "text": "Queued" } },
            },
        }),
    );
    assert_eq!(pending(), ["msg_002"]);

    emit(&setup.data, revert("msg_aut_1_1"));
    // The projector deleted the queued prompt, which the inbox no longer lists.
    wait(|| pending().is_empty()).await;
    assert_eq!(setup.ids(), ["msg_001"]);
}

#[tokio::test(flavor = "local")]
async fn a_committed_revert_older_than_the_loaded_history_reads_it_again() {
    let setup = Setup::new(notes(1, 30));
    let session = session_id();
    setup.data.message_sync(&session).await.unwrap();
    assert_eq!(setup.ids(), note_ids(&notes(11, 30)));

    setup.server.lock().unwrap().messages = notes(1, 4);
    setup.server.lock().unwrap().requests.clear();
    emit(&setup.data, revert("msg_005"));
    wait(|| setup.ids() == note_ids(&notes(1, 4))).await;
    assert_eq!(setup.requests(), vec!["message?limit=20&order=desc"]);
}
// Append to Store tests/all/history.rs in a disposable source tree.
// Scripted Transport exercises real Client request encoding and Store driver, not a TCP listener or UI.
#[tokio::test(flavor = "local")]
async fn archive_ready_rechecks_one_head_then_the_reader_can_request_an_older_page() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let ready = Arc::new(AtomicBool::new(false));
    let requests = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let input = ready.clone();
    let log = requests.clone();
    let data = data(
        handler(move |req: Req| {
            let input = input.clone();
            let log = log.clone();
            async move {
                if req.path == format!("/api/session/{SESSION}") {
                    return ok(json!({ "data": session_json() }));
                }
                if req.path != format!("/api/session/{SESSION}/message") {
                    return ok(json!({ "data": [] }));
                }
                let cursor = req.param("cursor").map(str::to_owned);
                log.lock().unwrap().push((req.path.clone(), cursor.clone()));
                let (messages, cursor) = if cursor.as_deref() == Some("db_2") {
                    (notes(1, 2).into_iter().rev().collect::<Vec<_>>(), json!({}))
                } else if input.load(Ordering::Acquire) {
                    (notes(3, 4).into_iter().rev().collect::<Vec<_>>(), json!({ "next": "db_2" }))
                } else {
                    (notes(3, 4).into_iter().rev().collect::<Vec<_>>(), json!({}))
                };
                ok(json!({ "data": messages, "cursor": cursor }))
            }
        }),
        Options::default(),
    );
    let session = session_id();
    data.session_sync(&session, false).await.unwrap();
    data.message_sync(&session).await.unwrap();
    assert!(!data.read(|state| state.has_more_messages(&session)));
    data.message_load_more(&session, Default::default()).await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
    let hint =
        json!({ "id": "evt_archive", "type": "proteus.history.archive_ready", "data": { "sessionID": SESSION } });
    ready.store(true, Ordering::Release);
    emit(&data, hint.clone());
    emit(&data, hint);
    wait(|| data.read(|state| state.has_more_messages(&session))).await;
    data.message_load_more(&session, Default::default()).await.unwrap();
    let got = data.read(|state| state.messages(&session).iter().map(|row| row.id().to_owned()).collect::<Vec<_>>());
    assert_eq!(got, note_ids(&notes(1, 4)));
    assert_eq!(
        requests.lock().unwrap().iter().map(|(_, c)| c.as_deref()).collect::<Vec<_>>(),
        [None, None, Some("db_2")]
    );
}
// Append to the exact Store tests/all/history.rs in the W81 disposable source.
fn cursor_conflict_driver() -> (Data, Arc<std::sync::atomic::AtomicUsize>, Log<String>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let stage = Arc::new(AtomicUsize::new(0));
    let requests = Log::default();
    let (stage_for_server, log) = (stage.clone(), requests.clone());
    let store = data(
        handler(move |req: Req| {
            let (stage, log) = (stage_for_server.clone(), log.clone());
            async move {
                if req.path == format!("/api/session/{SESSION}") {
                    return ok(json!({"data":session_json()}));
                }
                if req.path != format!("/api/session/{SESSION}/message") {
                    return ok(json!({"data":[]}));
                }
                let cursor = req.param("cursor");
                let order = req.param("order");
                log.push(cursor.or(order).unwrap_or("head").to_owned());
                let stage = stage.load(Ordering::Acquire);
                if let Some(cursor) = cursor {
                    if cursor.ends_with(".p7") {
                        let tag = if stage == 1 { "OtherBadRequest" } else { "ProteusHistoryCursorStale" };
                        return Reply::Json(400, json!({"_tag":tag, "message":"History changed; go to End"}));
                    }
                    assert_eq!(cursor, "db_2.n8");
                    return ok(json!({"data":[note(2),note(1)],"cursor":{}}));
                }
                if order == Some("asc") {
                    return ok(json!({"data":notes(1,60), "cursor":{"next":"aa_60.p7"}}));
                }
                let cursor = if stage >= 2 { "db_2.n8" } else { "db_2.p7" };
                ok(json!({"data":[note(4),note(3)],"cursor":{"next":cursor}}))
            }
        }),
        Options::default(),
    );
    (store, stage, requests)
}

#[tokio::test(flavor = "local")]
async fn only_exact_managed_cursor_rejection_refreshes_the_attached_head() {
    use std::sync::atomic::Ordering;
    let (store, stage, requests) = cursor_conflict_driver();
    let id = session_id();
    store.session_sync(&id, false).await.unwrap();
    store.message_sync(&id).await.unwrap();
    stage.store(1, Ordering::Release);
    let error = store.message_load_more(&id, Default::default()).await.unwrap_err();
    assert_eq!(error.reason(), "OtherBadRequest");
    assert_eq!(store.read(|s| s.older_messages(&id).unwrap().0.to_owned()), "db_2.p7");
    stage.store(2, Ordering::Release);
    let error = store.message_load_more(&id, Default::default()).await.unwrap_err();
    assert_eq!(error.reason(), "ProteusHistoryCursorStale");
    wait(|| store.read(|s| s.older_messages(&id).is_some_and(|(cursor, _)| cursor == "db_2.n8"))).await;
    assert_eq!(std::mem::take(&mut *requests.0.lock().unwrap()), ["desc", "db_2.p7", "db_2.p7", "desc"]);
    store.message_load_more(&id, Default::default()).await.unwrap();
    let got = store.read(|s| s.messages(&id).iter().map(|row| row.id().to_owned()).collect::<Vec<_>>());
    assert_eq!(got, note_ids(&notes(1, 4)));
    assert_eq!(std::mem::take(&mut *requests.0.lock().unwrap()), ["db_2.n8"]);
}

#[tokio::test(flavor = "local")]
async fn detached_rejection_leaves_the_window_until_explicit_end() {
    use opencode_store::Window;
    use std::sync::atomic::Ordering;
    let (store, stage, requests) = cursor_conflict_driver();
    let id = session_id();
    store.session_sync(&id, false).await.unwrap();
    store.message_sync(&id).await.unwrap();
    assert!(store.message_window(&id, Window::First, None).await.unwrap());
    let before = store.read(|s| s.messages(&id).iter().map(|row| row.id().to_owned()).collect::<Vec<_>>());
    assert_eq!(before, note_ids(&notes(1, 60)));
    stage.store(2, Ordering::Release);
    let hint = json!({"type":"proteus.history.archive_ready", "id":"evt_ready","data":{"sessionID":SESSION}});
    emit(&store, hint);
    let error = store.message_window(&id, Window::Newer, None).await.unwrap_err();
    assert_eq!(error.reason(), "ProteusHistoryCursorStale");
    assert!(store.read(|s| s.has_newer_messages(&id)));
    assert_eq!(store.read(|s| s.messages(&id).iter().map(|row| row.id().to_owned()).collect::<Vec<_>>()), before);
    assert_eq!(std::mem::take(&mut *requests.0.lock().unwrap()), ["desc", "asc", "aa_60.p7"]);
    store.message_latest(&id).await.unwrap();
    assert!(!store.read(|s| s.has_newer_messages(&id)));
    assert_eq!(
        store.read(|s| s.messages(&id).iter().map(|row| row.id().to_owned()).collect::<Vec<_>>()),
        note_ids(&notes(3, 4))
    );
    assert_eq!(std::mem::take(&mut *requests.0.lock().unwrap()), ["desc"]);
}
// Append to Store tests/all/history.rs in a disposable exact #191+W82 build.
fn named_conflict_driver() -> (Data, Arc<std::sync::atomic::AtomicUsize>, Log<String>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let stage = Arc::new(AtomicUsize::new(0));
    let requests = Log::default();
    let (remote_stage, log) = (stage.clone(), requests.clone());
    let store = data(
        handler(move |req: Req| {
            let (stage, log) = (remote_stage.clone(), log.clone());
            async move {
                if req.path == format!("/api/session/{SESSION}") {
                    return ok(json!({"data":session_json()}));
                }
                if req.path != format!("/api/session/{SESSION}/message") {
                    return ok(json!({"data":[]}));
                }
                let cursor = req.param("cursor");
                let order = req.param("order");
                let stage = stage.load(Ordering::Acquire);
                log.push(cursor.or(order).unwrap_or("head").to_owned());
                if let Some(cursor) = cursor {
                    assert!(matches!(cursor, "db_2.n8" | "db_2.n9" | "aa_60.n8"));
                    let tag = if stage == 1 { "OtherBadRequest" } else { "ProteusHistoryCursorStale" };
                    return Reply::Json(400, json!({"_tag":tag, "message":"History changed; go to End"}));
                }
                if order == Some("asc") {
                    return ok(json!({"data":notes(1,60), "cursor":{"next":"aa_60.n8"}}));
                }
                let cursor = if stage >= 2 { "db_2.n9" } else { "db_2.n8" };
                ok(json!({"data":[note(4),note(3)],"cursor":{"next":cursor}}))
            }
        }),
        Options::default(),
    );
    (store, stage, requests)
}

#[tokio::test(flavor = "local")]
async fn exact_named_cursor_rejection_once_per_current_retired_epoch() {
    use std::sync::atomic::Ordering;
    let (store, stage, requests) = named_conflict_driver();
    let id = session_id();
    store.session_sync(&id, false).await.unwrap();
    store.message_sync(&id).await.unwrap();
    stage.store(1, Ordering::Release);
    assert_eq!(store.message_load_more(&id, Default::default()).await.unwrap_err().reason(), "OtherBadRequest");
    assert_eq!(requests.get(), ["desc", "db_2.n8"]);
    stage.store(2, Ordering::Release);
    assert_eq!(
        store.message_load_more(&id, Default::default()).await.unwrap_err().reason(),
        "ProteusHistoryCursorStale"
    );
    wait(|| store.read(|s| s.older_messages(&id).is_some_and(|(cursor, _)| cursor == "db_2.n9"))).await;
    assert_eq!(requests.get(), ["desc", "db_2.n8", "db_2.n8", "desc"]);
    assert_eq!(
        store.message_load_more(&id, Default::default()).await.unwrap_err().reason(),
        "ProteusHistoryCursorStale"
    );
    wait(|| store.read(|s| s.messages_read(&id))).await;
    assert_eq!(requests.get(), ["desc", "db_2.n8", "db_2.n8", "desc", "db_2.n9", "desc"]);
    assert_eq!(
        store.message_load_more(&id, Default::default()).await.unwrap_err().reason(),
        "ProteusHistoryCursorStale"
    );
    assert!(store.read(|s| s.messages_read(&id)));
    assert_eq!(requests.get(), ["desc", "db_2.n8", "db_2.n8", "desc", "db_2.n9", "desc", "db_2.n9"]);
}

#[tokio::test(flavor = "local")]
async fn detached_named_cursor_rejection_keeps_the_old_window_until_end() {
    use opencode_store::Window;
    use std::sync::atomic::Ordering;
    let (store, stage, requests) = named_conflict_driver();
    let id = session_id();
    store.session_sync(&id, false).await.unwrap();
    store.message_sync(&id).await.unwrap();
    assert!(store.message_window(&id, Window::First, None).await.unwrap());
    let rows = || store.read(|s| s.messages(&id).iter().map(|row| row.id().to_owned()).collect::<Vec<_>>());
    assert_eq!(rows(), note_ids(&notes(1, 60)));
    stage.store(2, Ordering::Release);
    assert_eq!(store.message_window(&id, Window::Newer, None).await.unwrap_err().reason(), "ProteusHistoryCursorStale");
    assert!(store.read(|s| s.has_newer_messages(&id)));
    assert_eq!(rows(), note_ids(&notes(1, 60)));
    assert_eq!(requests.get(), ["desc", "asc", "aa_60.n8"]);
    store.message_latest(&id).await.unwrap();
    assert!(!store.read(|s| s.has_newer_messages(&id)));
    assert_eq!(rows(), note_ids(&notes(3, 4)));
    assert_eq!(requests.get(), ["desc", "asc", "aa_60.n8", "desc"]);
}
