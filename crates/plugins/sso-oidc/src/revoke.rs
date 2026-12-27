//! What a change revokes (spec 011 I7), always in the change's own transaction: the sessions that
//! signed in with the method, the proofs of it, and the keys issued under it. Each revoked session
//! is announced on its person's topic, so open streams and consoles end at once.

use ever_one_core::{AccountId, PendingEvent};
use ever_one_db::{OutboxWriter, PgConnection};
use ever_one_http_api::ApiResult;
use serde_json::json;

use crate::db;

/// How much a revocation took away.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Revoked {
    pub(crate) sessions: usize,
    pub(crate) keys: u64,
}

/// Revokes everything that depends on `method` (of one account, or of everyone).
pub(crate) async fn method(
    conn: &mut PgConnection,
    method: &str,
    account: Option<AccountId>,
) -> ApiResult<Revoked> {
    let sessions = ever_one_auth::sessions::revoke_by_method(conn, method, account)
        .await
        .map_err(db)?;
    let keys = ever_one_auth::api_keys::revoke_by_method(conn, method, account)
        .await
        .map_err(db)?;
    for (account, session) in &sessions {
        OutboxWriter::append(
            &mut *conn,
            &PendingEvent::new(
                format!("user:{account}"),
                "session.revoked",
                json!({ "session_id": session.to_string() }),
            ),
        )
        .await
        .map_err(db)?;
    }
    Ok(Revoked {
        sessions: sessions.len(),
        keys,
    })
}
