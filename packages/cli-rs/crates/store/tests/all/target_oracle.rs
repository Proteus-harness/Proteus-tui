//! The live frontend's explicit session lookup, through the generated HTTP client.

use crate::common::{Log, Reply, client, handler};
use opencode_api::generated::SessionID;
use opencode_store::target::find_session;
use serde_json::json;

#[tokio::test(flavor = "local")]
async fn an_explicit_session_uses_one_read_and_only_the_declared_not_found_is_absence() {
    let session = SessionID("ses_resume".into());
    let found = json!({"data":{
        "id":session.0, "projectID":"project", "title":"saved", "location":{"directory":"/project"},
        "cost":0, "tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
        "time":{"created":1,"updated":2}
    }});
    let cases = [
        (Reply::Json(200, found), Ok(true)),
        (Reply::Json(404, json!({"_tag":"SessionNotFoundError","sessionID":session.0})), Ok(false)),
        (Reply::Json(404, json!({"message":"a different missing record"})), Err("DeclaredError")),
        (Reply::Json(401, json!({"_tag":"UnauthorizedError"})), Err("UnauthorizedError")),
        (Reply::Text(502, "down".into()), Err("UnexpectedStatus")),
        (Reply::Json(200, json!({"data":null})), Err("MalformedResponse")),
        (Reply::Fail("disconnected".into()), Err("Transport")),
    ];
    for (reply, expected) in cases {
        let reads = Log::<()>::default();
        let seen = reads.clone();
        let api = client(handler(move |request| {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/api/session/ses_resume");
            assert!(request.query.is_empty());
            assert!(request.body.is_none());
            seen.push(());
            std::future::ready(reply.clone())
        }));
        let result = find_session(&api, &session).await;
        let outcome = match &result {
            Ok(Some(info)) => {
                assert_eq!(info.id, session);
                assert_eq!(info.location.directory.0, "/project");
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) => Err(error.reason()),
        };
        assert_eq!(outcome, expected);
        assert_eq!(reads.len(), 1);
    }
}
