//! The running-job store (`packages/client/test/solid-job.test.ts`).

use crate::common;

use common::*;
use opencode_api::generated::*;
use opencode_store::{Data, Options};
use serde_json::{Value, json};

fn job(id: &str, status: &str, session: &str) -> Value {
    json!({ "kind": "codemode", "id": id, "sessionID": session, "status": status, "time": { "started": 1 } })
}

fn running(id: &str) -> Value {
    job(id, "running", "ses_root")
}

/// A store whose job list requests each wait for the test to answer them, in order.
fn setup() -> (Data, Log<Slot<Value>>) {
    let lists = Log::<Slot<Value>>::default();
    let pending = lists.clone();
    let data = data(
        handler(move |req: Req| {
            let pending = pending.clone();
            async move {
                if !req.path.ends_with("/job") {
                    return ok(json!({ "data": [] }));
                }
                assert_eq!(req.param("sessionID"), Some("ses_root"));
                assert_eq!(req.param("status"), Some("running"));
                assert_eq!(req.param("descendants"), Some("true"));
                let slot = Slot::default();
                pending.push(slot.clone());
                ok(json!({ "data": slot.wait().await }))
            }
        }),
        Options::default(),
    );
    (data, lists)
}

fn update(data: &Data, info: Value) {
    let id = format!("evt_{}_{}", info["id"].as_str().unwrap(), info["status"].as_str().unwrap());
    emit(data, json!({ "id": id, "created": 2, "type": "experimental.job.updated", "data": { "info": info } }));
}

fn ids(data: &Data) -> Vec<String> {
    data.read(|state| state.jobs(&SessionID("ses_root".into())).iter().map(|job| job.id().to_owned()).collect())
}

/// The `index`th job list request, once it arrived.
async fn request(lists: &Log<Slot<Value>>, index: usize) -> Slot<Value> {
    wait(|| lists.len() > index).await;
    lists.get()[index].clone()
}

fn root() -> SessionID {
    SessionID("ses_root".into())
}

#[tokio::test(flavor = "local")]
async fn lists_a_trees_running_jobs_and_follows_job_events() {
    let (data, lists) = setup();
    update(&data, running("job_stale"));
    let synced = data.job_sync(&root());
    request(&lists, 0)
        .await
        .resolve(json!([running("job_listed"), job("job_grandchild", "running", "ses_grandchild")]));
    synced.await.unwrap();
    assert_eq!(ids(&data), ["job_listed", "job_grandchild"]);

    update(&data, running("job_live"));
    assert_eq!(ids(&data), ["job_listed", "job_grandchild", "job_live"]);
    update(&data, job("job_grandchild", "completed", "ses_grandchild"));
    update(&data, job("job_listed", "cancelled", "ses_root"));
    assert_eq!(ids(&data), ["job_live"]);
    data.read(|state| {
        let counts = state.running_job_counts(&root());
        assert_eq!(counts.scripts(), 1);
        assert_eq!(counts.owned("ses_root"), 1);
    });
}

/// A subagent job belongs to the session that started it, that session's ancestors, and the child it runs, also while
/// the child's own info, and so its parent, is not loaded.
#[tokio::test(flavor = "local")]
async fn a_subagent_job_is_owned_up_its_tree_and_by_the_child_it_runs() {
    let (data, lists) = setup();
    let child = json!({
        "id": "ses_child", "parentID": "ses_root", "projectID": "project", "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "outcome": "succeeded", "time": { "created": 0, "updated": 0 }, "location": { "directory": "/project" },
    });
    data.remember(serde_json::from_value(child).unwrap());
    let synced = data.job_sync(&root());
    let subagent = json!({
        "kind": "subagent", "id": "job_subagent", "sessionID": "ses_child", "childSessionID": "ses_grandchild",
        "agent": "general", "description": "Nested", "status": "running", "time": { "started": 1 },
    });
    request(&lists, 0).await.resolve(json!([job("job_grandchild", "running", "ses_grandchild"), subagent]));
    synced.await.unwrap();
    let owned = |session: &str| {
        data.read(|state| {
            let jobs = state.jobs(&root());
            let owned = state.owned_jobs(&jobs);
            owned.get(session).into_iter().flatten().map(|job| job.id().to_owned()).collect::<Vec<_>>()
        })
    };
    assert_eq!(owned("ses_child"), ["job_subagent"]);
    assert_eq!(owned("ses_root"), ["job_subagent"]);
    assert_eq!(owned("ses_grandchild"), ["job_grandchild", "job_subagent"]);
    data.read(|state| {
        let counts = state.running_job_counts(&root());
        assert_eq!(counts.owned("ses_child"), 1);
        assert_eq!(counts.owned("ses_root"), 1);
        assert_eq!(counts.owned("ses_grandchild"), 2);
        assert_eq!(counts.owned("missing"), 0);
        assert_eq!(counts.scripts(), 0);
    });
}

#[tokio::test(flavor = "local")]
async fn applies_job_events_that_arrive_while_the_list_is_in_flight() {
    let (data, lists) = setup();
    let synced = data.job_sync(&root());
    let list = request(&lists, 0).await;
    update(&data, running("job_started"));
    update(&data, job("job_settled", "completed", "ses_root"));
    list.resolve(json!([running("job_settled")]));
    synced.await.unwrap();
    assert_eq!(ids(&data), ["job_started"]);
}

#[tokio::test(flavor = "local")]
async fn relists_on_reconnect_and_forgets_a_deleted_tree() {
    let (data, lists) = setup();
    let synced = data.job_sync(&root());
    request(&lists, 0).await.resolve(json!([running("job_a"), running("job_b")]));
    synced.await.unwrap();
    assert_eq!(ids(&data), ["job_a", "job_b"]);

    emit(&data, json!({ "id": "evt_connected", "created": 3, "type": "server.connected", "data": {} }));
    request(&lists, 1).await.resolve(json!([running("job_b")]));
    // The reconnect's list is in flight, so this joins it instead of starting another.
    data.job_sync(&root()).await.unwrap();
    assert_eq!(ids(&data), ["job_b"]);
    assert_eq!(lists.len(), 2);

    emit(
        &data,
        json!({
            "id": "evt_deleted", "created": 4, "type": "session.deleted",
            "durable": { "aggregateID": "ses_root", "seq": 1, "version": 1 }, "data": { "sessionID": "ses_root" },
        }),
    );
    assert!(ids(&data).is_empty());
    emit(&data, json!({ "id": "evt_connected_2", "created": 5, "type": "server.connected", "data": {} }));
    settle().await;
    assert_eq!(lists.len(), 2);
}

/// A late update must keep a job the server listed even if its owner is not loaded. Other late jobs are
/// admitted only by tree ownership; duplicates in the snapshot keep their first place and latest data.
#[tokio::test(flavor = "local")]
async fn applies_snapshot_membership_to_late_updates() {
    let (data, lists) = setup();
    let synced = data.job_sync(&root());
    let list = request(&lists, 0).await;
    update(&data, job("job_remote", "completed", "ses_unloaded"));
    let mut remote_late = job("job_remote", "running", "ses_unloaded");
    remote_late["title"] = "live".into();
    update(&data, remote_late);
    update(&data, running("job_finished"));
    update(&data, job("job_finished", "completed", "ses_root"));
    update(&data, job("job_elsewhere", "running", "ses_elsewhere"));
    update(&data, running("job_new"));

    let mut duplicate = running("job_duplicate");
    duplicate["title"] = "last".into();
    list.resolve(json!([
        job("job_remote", "running", "ses_unloaded"),
        running("job_duplicate"),
        running("job_kept"),
        duplicate,
        running("job_finished"),
    ]));
    synced.await.unwrap();
    data.read(|state| {
        let jobs = state.jobs(&root());
        let rows: Vec<_> = jobs.iter().map(|job| (job.id(), job.title())).collect();
        assert_eq!(
            rows,
            [("job_remote", Some("live")), ("job_new", None), ("job_duplicate", Some("last")), ("job_kept", None)]
        );
    });
}

#[tokio::test(flavor = "local")]
async fn a_failed_job_refresh_keeps_the_previous_tree_until_retry() {
    let (data, lists) = setup();
    let synced = data.job_sync(&root());
    request(&lists, 0).await.resolve(json!([running("job_previous")]));
    synced.await.unwrap();

    emit(&data, json!({ "id": "evt_connected", "created": 3, "type": "server.connected", "data": {} }));
    let failed = request(&lists, 1).await;
    let joined = data.job_sync(&root());
    failed.resolve(Value::Null);
    assert!(joined.await.is_err());
    assert_eq!(ids(&data), ["job_previous"]);

    let retry = data.job_sync(&root());
    request(&lists, 2).await.resolve(json!([running("job_current")]));
    retry.await.unwrap();
    assert_eq!(ids(&data), ["job_current"]);
}
