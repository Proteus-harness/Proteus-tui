//! Lookup for the frontend's explicit `--session` route.

use opencode_api::client::Client;
use opencode_api::generated::{SessionGetInput, SessionID, SessionInfo};

/// A session, or `None` when the server does not know it (`findSession`).
pub async fn find_session(client: &Client, id: &SessionID) -> Result<Option<SessionInfo>, opencode_api::error::Error> {
    match client.session_get(&SessionGetInput { session_id: id.clone() }).await {
        Ok(session) => Ok(Some(session)),
        Err(error)
            if error.declared().is_some_and(|declared| declared.tag.as_deref() == Some("SessionNotFoundError")) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
