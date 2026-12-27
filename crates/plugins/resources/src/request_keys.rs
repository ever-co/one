//! `request_key` (spec 083 / H62): one key in a workspace answers the first object it made,
//! for 30 days, so a caller that asks again (a durable program after a crash, a client after a
//! lost answer) makes one object.
//!
//! - **Whose and what**: a key is its caller's own (the
//!   account): the same key from another caller is another key, so it neither answers nor blocks
//!   another caller's call (a member who claims a flow's next key first changes nothing for the
//!   flow). For its caller a key answers its object only for the same request (a hash of the
//!   action and its canonical input, without the key and without any secret field); another body
//!   is `request-key-mismatch` (409), which never names the object.
//! - **Claimed before the object**: the key's row is written first, in the transaction that
//!   makes the object, and filled with the object's id before it commits. A concurrent call with
//!   the same key waits on that row, then answers the winner's object; it never meets the
//!   object's own uniqueness (`name-taken`).
//! - **Expiry**: a dead key of the same name goes before a claim, and each claim
//!   also removes up to 100 expired keys of any workspace, so keys of quiet or deleted
//!   workspaces do not stay.

use ever_one_core::{OneError, Principal, WorkspaceId};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row as _};

use crate::store::pg;

/// How long a key answers its object.
pub(crate) const TTL_DAYS: i32 = 30;

/// The longest key.
pub(crate) const MAX_LEN: usize = 64;

/// The key's JSON Schema (an action's `request_key` property).
pub(crate) fn schema() -> serde_json::Value {
    serde_json::json!({ "type": "string", "minLength": 1, "maxLength": MAX_LEN,
        "description": "Makes the call happen once: the same key from the same caller answers the object it made (for 30 days), for the same request. Each caller's keys are their own." })
}

/// Checks a key: 1 to 64 visible ASCII characters.
///
/// # Errors
/// `invalid-input` for anything else.
pub(crate) fn check(key: Option<&str>) -> Result<Option<&str>, OneError> {
    match key {
        None => Ok(None),
        Some(k)
            if !k.is_empty() && k.len() <= MAX_LEN && k.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Ok(Some(k))
        }
        Some(_) => Err(OneError::invalid(
            "invalid-input: `request_key` is 1 to 64 visible ASCII characters",
        )),
    }
}

/// A key with who asks and what for.
#[derive(Debug, Clone)]
pub(crate) struct Claim {
    pub(crate) key: String,
    /// The account that asks (`system` for the platform).
    pub(crate) caller: String,
    /// sha-256 of the action and its canonical input.
    pub(crate) fingerprint: String,
}

impl Claim {
    /// The claim of `key` (checked) by `principal` for `action` with `input`; `None` without a
    /// key. `secret` names input fields whose values never reach the hash (only that they were
    /// given does).
    ///
    /// # Errors
    /// An invalid key.
    pub(crate) fn of(
        key: Option<&str>,
        principal: &Principal,
        action: &str,
        input: &Value,
        secret: &[&str],
    ) -> Result<Option<Self>, OneError> {
        let Some(key) = check(key)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            key: key.to_owned(),
            caller: principal
                .account()
                .map_or_else(|| "system".to_owned(), |a| a.to_string()),
            fingerprint: fingerprint(action, input, secret),
        }))
    }
}

/// sha-256 of `action` and `input` as canonical JSON (object keys sorted, no whitespace), without
/// `request_key`, with each `secret` field that holds a value replaced by a mark.
pub(crate) fn fingerprint(action: &str, input: &Value, secret: &[&str]) -> String {
    let mut input = input.clone();
    if let Some(map) = input.as_object_mut() {
        map.remove("request_key");
        for field in secret {
            if let Some(v) = map.get_mut(*field)
                && !v.is_null()
            {
                *v = Value::String("(given)".into());
            }
        }
    }
    let mut text = String::from(action);
    text.push('\n');
    canonical(&input, &mut text);
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                canonical(&map[k], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(v, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn mismatch() -> OneError {
    OneError::Conflict(
        "request-key-mismatch: you used this request key for another request; use another key"
            .into(),
    )
}

/// The object a live key of this caller made for this request.
///
/// # Errors
/// `request-key-mismatch` when the caller used the key for another request; storage failures.
pub(crate) async fn find(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    claim: &Claim,
) -> Result<Option<String>, OneError> {
    let row = sqlx::query(
        "SELECT object_id, fingerprint FROM p_resources.request_keys
          WHERE workspace_id = $1 AND caller = $2 AND key = $3
            AND created_at > now() - make_interval(days => $4)",
    )
    .bind(workspace.to_string())
    .bind(&claim.caller)
    .bind(&claim.key)
    .bind(TTL_DAYS)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let fingerprint: String = row.try_get("fingerprint").map_err(pg)?;
    if fingerprint != claim.fingerprint {
        return Err(mismatch());
    }
    let object: String = row.try_get("object_id").map_err(pg)?;
    if object.is_empty() {
        return Err(OneError::internal(
            "a request key was claimed but never filled",
        ));
    }
    Ok(Some(object))
}

/// Claims the key for this caller and request in the transaction that makes the object, before
/// the object; `false` when a live key of this caller holds it (a concurrent call of theirs won:
/// roll back and answer [`find`]'s). Fill it with [`fill`] once the object has its id.
///
/// # Errors
/// Storage failures.
pub(crate) async fn claim(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    claim: &Claim,
) -> Result<bool, OneError> {
    sqlx::query(
        "DELETE FROM p_resources.request_keys
          WHERE workspace_id = $1 AND caller = $2 AND key = $3
            AND created_at <= now() - make_interval(days => $4)",
    )
    .bind(workspace.to_string())
    .bind(&claim.caller)
    .bind(&claim.key)
    .bind(TTL_DAYS)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    sqlx::query(
        "DELETE FROM p_resources.request_keys WHERE ctid IN (
             SELECT ctid FROM p_resources.request_keys WHERE created_at <= now() - make_interval(days => $1)
              LIMIT 100 FOR UPDATE SKIP LOCKED)",
    )
    .bind(TTL_DAYS)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    let done = sqlx::query(
        "INSERT INTO p_resources.request_keys (workspace_id, key, object_id, caller, fingerprint)
         VALUES ($1, $2, '', $3, $4) ON CONFLICT (workspace_id, caller, key) DO NOTHING",
    )
    .bind(workspace.to_string())
    .bind(&claim.key)
    .bind(&claim.caller)
    .bind(&claim.fingerprint)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Fills a claimed key with the object it made, in the same transaction.
///
/// # Errors
/// Storage failures.
pub(crate) async fn fill(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    claim: &Claim,
    object: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_resources.request_keys SET object_id = $4
          WHERE workspace_id = $1 AND caller = $2 AND key = $3",
    )
    .bind(workspace.to_string())
    .bind(&claim.caller)
    .bind(&claim.key)
    .bind(object)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{check, fingerprint};

    #[test]
    fn keys_are_short_and_visible() {
        assert_eq!(check(None).unwrap(), None);
        assert_eq!(
            check(Some("dfl_1:1:project")).unwrap(),
            Some("dfl_1:1:project")
        );
        assert!(check(Some("")).is_err());
        assert!(check(Some("a b")).is_err());
        assert!(check(Some(&"k".repeat(65))).is_err());
    }

    #[test]
    fn the_fingerprint_is_the_request_without_its_key_or_secrets() {
        let a = json!({ "name": "web", "spec": { "b": 1, "a": [1, 2] }, "request_key": "k1" });
        let b = json!({ "request_key": "k2", "spec": { "a": [1, 2], "b": 1 }, "name": "web" });
        assert_eq!(
            fingerprint("x.create", &a, &[]),
            fingerprint("x.create", &b, &[])
        );
        assert_ne!(
            fingerprint("x.create", &a, &[]),
            fingerprint("y.create", &a, &[])
        );
        let c = json!({ "name": "web", "spec": { "b": 2, "a": [1, 2] } });
        assert_ne!(
            fingerprint("x.create", &a, &[]),
            fingerprint("x.create", &c, &[])
        );
        let one = json!({ "host": "h", "token": "secret-1" });
        let two = json!({ "host": "h", "token": "secret-2" });
        assert_eq!(
            fingerprint("c", &one, &["token"]),
            fingerprint("c", &two, &["token"]),
            "a secret's value is not hashed"
        );
        assert_ne!(
            fingerprint("c", &one, &["token"]),
            fingerprint("c", &json!({ "host": "h" }), &["token"]),
            "that it was given is"
        );
    }
}
