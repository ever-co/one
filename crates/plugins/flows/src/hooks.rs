//! A webhook trigger's hook (spec 082 / H61): its address, and its secret, revealed once and
//! rotated.
//!
//! **The address**. `POST /v1/hooks/flows/{hook}`, on the platform's root router (no
//! session, a query string never read), starts the hook's workflow. A call signs what it sends
//! with the hook's secret, as the platform's other hooks sign the time: `X-Ever-Timestamp: <Unix
//! seconds>` and `X-Ever-Signature-256: sha256=<hex HMAC-SHA256(secret, timestamp "." body)>`, or
//! of `timestamp "." delivery "." body` when it sends `X-Ever-Delivery`, the timestamp within five
//! minutes of the engine's clock. The plan (§7.2) named a signature of the body alone
//! (`X-Ever-Signature`); the time is signed as well so that a request seen once cannot start the
//! workflow again later, and the delivery id so that it cannot be sent again under another one. A
//! call whose proof does not hold answers 401 and starts nothing.
//!
//! - The body is empty or a JSON object, at most 64 KiB (413 past it). The keys the trigger's
//!   filter lists (`fields`) reach the run as `trigger.body.<key>`, each a string of at most
//!   1 KiB (400 otherwise, naming the key); the others are dropped unread.
//! - One run per delivery (`trigger.delivery`): the caller's `X-Ever-Delivery` (1 to 128 of
//!   `A-Z a-z 0-9 . _ : -`), else the SHA-256 of what was signed; the run's key is the hook's
//!   (`hook:<hook>:<delivery>`). The same delivery sent again answers the run it started; the same
//!   body sent at another time is another call.
//! - At most 60 calls a minute per hook whose proof holds (429 past them). A delivery already run
//!   (`duplicate`) and a call whose body or delivery id does not read (400) are not counted, so a
//!   request seen once, resent as it was or with its delivery id moved into its body (which the
//!   proof still covers, and which never reads), cannot use up the sender's minute.
//! - Ten failed proofs within a minute from one address against one hook block that address's
//!   failing calls to that hook for 15 minutes: they answer 429, uncounted. A call whose proof
//!   holds is never blocked (the proof is checked first, and a hook's secret cannot be guessed),
//!   so failures from an address others share, a sending pool or a NAT, never stop a hook's own
//!   sender, nor reach another hook. An id no hook has counts against the
//!   address alone. The address is kept as its SHA-256 only, a pseudonym rather than anonymous (an
//!   IPv4 address is found again from its hash by trying them all), and forgotten an hour after it
//!   last failed.
//! - The start is the trigger engine's (`runs::start_triggered`), as for an event; the answer
//!   (202) says what came of it: `run`, `skipped`, `refused`, `duplicate` or `ignored`, with the
//!   run's id and, for a run that did not start, the reason's code.
//!
//! **The secret.** A save that creates a hook answers its address and where to fetch its secret,
//! never the secret: an action's answer reaches the assistant's history and MCP clients, which pass
//! it to a model. The secret is revealed by `POST /v1/flows/{workflow}/hooks/{hook}/secret`, a REST
//! route only (no action, so no tool), to whoever saved the trigger that made the hook (someone who
//! may write workflows), the first time it is asked for. `flows.hooks.rotate` gives the hook a
//! new secret, the old one failing from then on, and answers where to fetch it: it is revealed
//! once, to whoever rotated it.

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_crypto::sigv4::sha256_hex;
use serde_json::{Map, Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::kinds::WEBHOOK;
use crate::runs::{self, Fire, Launched};
use crate::store::{self, pg};
use crate::triggers::BODY_TEXT;
use crate::{Deps, errors, ids, save};

/// The largest body a call sends.
pub(crate) const MAX_BODY: usize = 64 * 1024;
/// Calls a minute per hook whose proof holds.
const CALLS_PER_MINUTE: i32 = 60;
/// Failed proofs within a minute from one address against one hook that block it there.
const FAILURES_PER_MINUTE: i32 = 10;
/// How long a blocked address waits, in minutes.
const BLOCK_MINUTES: i32 = 15;
/// Where the failures against ids no hook has are counted (no hook id is empty).
const NO_HOOK: &str = "";
/// How far a call's timestamp may be from the engine's clock, in seconds.
const WINDOW: u64 = 300;
/// The longest delivery id a caller sends.
const DELIVERY_MAX: usize = 128;

/// Where a hook is called.
pub(crate) fn address(hook: &str) -> String {
    format!("/v1/hooks/flows/{hook}")
}

/// Where whoever made or rotated a hook fetches its secret, once.
pub(crate) fn reveal_at(workflow: &str, hook: &str) -> String {
    format!("/v1/flows/{workflow}/hooks/{hook}/secret")
}

/// What a call sends besides its body: its headers.
#[derive(Debug, Default, Clone)]
pub(crate) struct Call {
    /// `X-Ever-Timestamp`.
    pub(crate) timestamp: Option<String>,
    /// `X-Ever-Signature-256`.
    pub(crate) signature: Option<String>,
    /// `X-Ever-Delivery`.
    pub(crate) delivery: Option<String>,
}

/// What a call answers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Called {
    /// `202`: what came of the start.
    Started(Value),
    /// `400`: the body or the delivery id.
    Invalid(String),
    /// `401`: the proof does not hold.
    Unauthorized,
    /// `404`: no such hook, or its workflow is gone.
    Gone,
    /// `429`: too many calls, or the address is blocked.
    TooMany,
}

impl Called {
    /// The status and the body it answers.
    pub(crate) fn answer(self) -> (u16, Value) {
        match self {
            Self::Started(started) => (202, started),
            Self::Invalid(why) => (400, json!({ "error": why })),
            Self::Unauthorized => (401, json!({ "error": "unauthorized" })),
            Self::Gone => (404, json!({ "error": "no such hook" })),
            Self::TooMany => (429, json!({ "error": "too many calls" })),
        }
    }
}

/// What is signed: the timestamp, a dot, the delivery id and a dot when the call sends one, the
/// body. A delivery id has no `{` and no white space, and a body that reads is empty or begins with
/// one, so the same bytes split another way never make a call that reads.
fn signed(timestamp: &str, delivery: Option<&str>, body: &[u8]) -> Vec<u8> {
    let delivered = delivery.map_or(0, |d| d.len() + 1);
    let mut signed = Vec::with_capacity(timestamp.len() + 1 + delivered + body.len());
    signed.extend_from_slice(timestamp.as_bytes());
    signed.push(b'.');
    if let Some(delivery) = delivery {
        signed.extend_from_slice(delivery.as_bytes());
        signed.push(b'.');
    }
    signed.extend_from_slice(body);
    signed
}

/// Whether the call's proof holds for `secret` over its delivery id and `body` at `now` (Unix
/// seconds).
fn verified(call: &Call, secret: &str, body: &[u8], now: i64) -> bool {
    let (Some(timestamp), Some(signature)) = (&call.timestamp, &call.signature) else {
        return false;
    };
    let Ok(at) = timestamp.parse::<i64>() else {
        return false;
    };
    now.abs_diff(at) <= WINDOW
        && ever_one_crypto::hmac_sha256_verify(
            secret.as_bytes(),
            &signed(timestamp, call.delivery.as_deref(), body),
            signature,
        )
}

/// Whether `id` is a delivery id a caller may send.
fn delivery_id(id: &str) -> bool {
    (1..=DELIVERY_MAX).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The keys of `body` that the trigger's `filter` lists, each a string of at most
/// [`BODY_TEXT`] bytes; the others are dropped unread.
fn body_fields(body: &[u8], filter: &Value) -> Result<Map<String, Value>, String> {
    let object = if body.iter().all(u8::is_ascii_whitespace) {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(object)) => object,
            _ => return Err("the body is a JSON object".into()),
        }
    };
    let listed = filter
        .get("fields")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let mut out = Map::new();
    for key in listed {
        match object.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) if text.len() <= BODY_TEXT => {
                out.insert(key.to_owned(), Value::String(text.clone()));
            }
            Some(_) => {
                return Err(format!("`{key}` is a string of at most {BODY_TEXT} bytes"));
            }
        }
    }
    Ok(out)
}

/// What came of a start, as a call answers it: never a refusal's text (it names the workflow's
/// steps and values), only its code.
fn started(workflow: &str, launched: &Launched) -> Value {
    let code = |reason: &str| {
        let code = reason.split(':').next().unwrap_or_default();
        (!code.is_empty() && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
            .then(|| code.to_owned())
    };
    let (run, reason) = match launched {
        Launched::Run { run, .. } | Launched::Duplicate { run } => (Some(run), None),
        Launched::Skipped { run, reason } => (Some(run), Some((*reason).to_owned())),
        Launched::Refused { run, reason } => (Some(run), code(reason)),
        Launched::Ignored(reason) => (None, code(reason)),
    };
    json!({ "workflow": workflow, "result": launched.name(), "run": run, "reason": reason })
}

/// A failed proof from an address (its SHA-256) against `hook` ([`NO_HOOK`] for an id no hook
/// has): `true` when the address is blocked there, the failure then not counted; otherwise it is
/// counted, and the tenth within a minute blocks the address there for [`BLOCK_MINUTES`].
/// Addresses that neither count nor block any more are forgotten.
async fn failed(
    deps: &Deps,
    addr: &str,
    hook: &str,
    now: OffsetDateTime,
) -> Result<bool, OneError> {
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_flows.hook_failures
                         WHERE addr_hash = $1 AND hook_id = $2 AND blocked_until > $3)",
    )
    .bind(addr)
    .bind(hook)
    .bind(now)
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    if blocked {
        return Ok(true);
    }
    sqlx::query(
        "INSERT INTO p_flows.hook_failures (addr_hash, hook_id, count, since) VALUES ($1, $5, 1, $2)
         ON CONFLICT (addr_hash, hook_id) DO UPDATE SET
           count = CASE WHEN p_flows.hook_failures.since <= $2 - interval '1 minute'
                        THEN 1 ELSE p_flows.hook_failures.count + 1 END,
           since = CASE WHEN p_flows.hook_failures.since <= $2 - interval '1 minute'
                        THEN $2 ELSE p_flows.hook_failures.since END,
           blocked_until = CASE
             WHEN p_flows.hook_failures.since > $2 - interval '1 minute'
              AND p_flows.hook_failures.count + 1 >= $3
             THEN $2 + make_interval(mins => $4) ELSE p_flows.hook_failures.blocked_until END",
    )
    .bind(addr)
    .bind(now)
    .bind(FAILURES_PER_MINUTE)
    .bind(BLOCK_MINUTES)
    .bind(hook)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    sqlx::query(
        "DELETE FROM p_flows.hook_failures
          WHERE since < $1 - interval '1 hour' AND (blocked_until IS NULL OR blocked_until < $1)",
    )
    .bind(now)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(false)
}

/// One call to a hook's address, from `addr` (the caller's address as rate limits key it).
///
/// # Errors
/// Storage failures; a hook secret that does not open.
pub(crate) async fn called(
    deps: &Deps,
    hook: &str,
    addr: &str,
    call: &Call,
    body: &[u8],
) -> Result<Called, OneError> {
    let now = deps.starter.now();
    let addr = sha256_hex(addr.as_bytes());
    let row = if ids::valid(hook, ids::HOOK) {
        sqlx::query(
            "SELECT h.workflow_id, h.trigger_idx, h.workspace_id, h.secret_sealed, t.filter
               FROM p_flows.hooks h
               JOIN p_flows.workflows w ON w.id = h.workflow_id AND w.deleted_at IS NULL
               JOIN p_flows.triggers t ON t.workflow_id = h.workflow_id AND t.idx = h.trigger_idx
              WHERE h.id = $1",
        )
        .bind(hook)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?
    } else {
        None
    };
    let Some(row) = row else {
        // An id no hook has: counted against the address alone.
        let blocked = failed(deps, &addr, NO_HOOK, now).await?;
        return Ok(if blocked {
            Called::TooMany
        } else {
            Called::Gone
        });
    };
    let sealed: String = row.try_get("secret_sealed").map_err(pg)?;
    let secret = deps
        .sealer
        .open(&sealed, &save::hook_aad(hook))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| OneError::Internal(format!("hook {hook}'s secret does not open")))?;
    if !verified(call, &secret, body, now.unix_timestamp()) {
        let blocked = failed(deps, &addr, hook, now).await?;
        return Ok(if blocked {
            Called::TooMany
        } else {
            Called::Unauthorized
        });
    }
    // The proof holds, so no block applies: the secret cannot be guessed, and the failures that
    // blocked this address there were someone else's.
    accepted(deps, hook, &row, call, body, now).await
}

/// What a call whose proof held to `hook` (its `row`) starts: one run per delivery, through the
/// trigger engine. A body or a delivery id that does not read (400) and a delivery already run
/// (`duplicate`) are answered before the hook's minute is counted.
async fn accepted(
    deps: &Deps,
    hook: &str,
    row: &sqlx::postgres::PgRow,
    call: &Call,
    body: &[u8],
    now: OffsetDateTime,
) -> Result<Called, OneError> {
    let filter: Value = row.try_get("filter").map_err(pg)?;
    let fields = match body_fields(body, &filter) {
        Ok(fields) => fields,
        Err(why) => return Ok(Called::Invalid(why)),
    };
    let delivery = match (call.delivery.as_deref(), call.timestamp.as_deref()) {
        (Some(id), _) if delivery_id(id) => id.to_owned(),
        (Some(_), _) => {
            return Ok(Called::Invalid(format!(
                "`X-Ever-Delivery` is 1 to {DELIVERY_MAX} of A-Z, a-z, 0-9, `.`, `_`, `:` and `-`"
            )));
        }
        (None, timestamp) => sha256_hex(&signed(timestamp.unwrap_or_default(), None, body)),
    };
    let workflow: String = row.try_get("workflow_id").map_err(pg)?;
    let dedupe = format!("{}{hook}:{delivery}", runs::HOOK_DEDUPE);
    if let Some(run) = runs::delivered(&deps.pool, &workflow, &dedupe, None).await? {
        return Ok(Called::Started(started(
            &workflow,
            &Launched::Duplicate { run },
        )));
    }
    let within: Option<bool> = sqlx::query_scalar(
        "UPDATE p_flows.hooks SET
            calls = CASE WHEN calls_since IS NULL OR calls_since <= $2 - interval '1 minute'
                         THEN 1 ELSE calls + 1 END,
            calls_since = CASE WHEN calls_since IS NULL OR calls_since <= $2 - interval '1 minute'
                               THEN $2 ELSE calls_since END
          WHERE id = $1 RETURNING calls <= $3",
    )
    .bind(hook)
    .bind(now)
    .bind(CALLS_PER_MINUTE)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    match within {
        None => return Ok(Called::Gone),
        Some(false) => return Ok(Called::TooMany),
        Some(true) => {}
    }
    let trigger: i32 = row.try_get("trigger_idx").map_err(pg)?;
    let workspace: WorkspaceId = row
        .try_get::<String, _>("workspace_id")
        .map_err(pg)?
        .parse()
        .map_err(|_| OneError::internal("bad workspace id"))?;
    let mut fired = Map::new();
    fired.insert("body".into(), Value::Object(fields));
    fired.insert("delivery".into(), Value::String(delivery));
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let launched = runs::start_triggered(
        deps,
        &mut tx,
        Fire {
            workspace,
            workflow: workflow.clone(),
            trigger,
            kind: WEBHOOK.id,
            fields: fired,
            dedupe,
            dedupe_by_place: None,
            bucket: String::new(),
            skip: None,
            refuse: None,
            now,
        },
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(Called::Started(started(&workflow, &launched)))
}

/// Gives `hook` of `workflow` in `workspace` a new secret; the old one fails from now on. Answers
/// where to fetch the new one, never the secret: it is revealed once, to whoever rotated it.
///
/// # Errors
/// Not found (another workspace's, no such hook, or its workflow is gone); forbidden without an
/// account; storage and key failures.
pub(crate) async fn rotate(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    workflow: &str,
    hook: &str,
) -> Result<Value, OneError> {
    if !ids::valid(workflow, ids::WORKFLOW) || !ids::valid(hook, ids::HOOK) {
        return Err(OneError::not_found(format!("hook `{hook}`")));
    }
    let account = principal
        .account()
        .ok_or_else(|| OneError::forbidden("sign in required"))?
        .to_string();
    let secret = save::new_secret();
    let sealed = deps
        .sealer
        .seal_str(&secret, &save::hook_aad(hook))
        .map_err(|e| OneError::Internal(format!("sealing a hook secret: {e}")))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let rotated = sqlx::query(
        "UPDATE p_flows.hooks h
            SET secret_sealed = $4, rotated_at = now(), revealed_at = NULL, created_by = $5
           FROM p_flows.workflows w
          WHERE h.id = $1 AND h.workflow_id = $2 AND h.workspace_id = $3
            AND w.id = h.workflow_id AND w.workspace_id = $3 AND w.deleted_at IS NULL",
    )
    .bind(hook)
    .bind(workflow)
    .bind(workspace.to_string())
    .bind(&sealed)
    .bind(&account)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if rotated == 0 {
        return Err(OneError::not_found(format!("hook `{hook}`")));
    }
    store::audit(
        &mut tx,
        principal,
        workspace,
        "flows.hooks.rotate",
        workflow,
        json!({ "hook": hook }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({
        "id": hook,
        "workflow": workflow,
        "address": address(hook),
        "reveal": reveal_at(workflow, hook),
    }))
}

/// Reveals the secret of `hook` of `workflow` in `workspace`, once.
///
/// # Errors
/// Not found (another workspace's, or no such hook); `secret_revealed` the second time; forbidden
/// for the assistant and for anyone but whoever saved the trigger that made the hook; storage and
/// key failures.
pub(crate) async fn reveal(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    workflow: &str,
    hook: &str,
) -> Result<Value, OneError> {
    if matches!(principal, Principal::Assistant { .. }) || !principal.started_by_person() {
        return Err(OneError::forbidden(
            "a hook's secret is shown to a person only, never through the assistant",
        ));
    }
    if !ids::valid(workflow, ids::WORKFLOW) || !ids::valid(hook, ids::HOOK) {
        return Err(OneError::not_found(format!("hook `{hook}`")));
    }
    let account = principal
        .account()
        .ok_or_else(|| OneError::forbidden("sign in required"))?
        .to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // A hook made before its creator was kept: whoever saved the version that made it (saved in
    // the same transaction, so at the same `now()`), never a later saver who took the workflow
    // over.
    let row = sqlx::query(
        "SELECT h.secret_sealed, h.revealed_at IS NOT NULL AS revealed,
                COALESCE(h.created_by,
                         (SELECT v.saved_by FROM p_flows.versions v
                           WHERE v.workflow_id = h.workflow_id AND v.saved_at <= h.created_at
                           ORDER BY v.version DESC LIMIT 1)) AS creator
           FROM p_flows.hooks h JOIN p_flows.workflows w ON w.id = h.workflow_id
          WHERE h.id = $1 AND h.workflow_id = $2 AND h.workspace_id = $3
            AND w.workspace_id = $3 AND w.deleted_at IS NULL
            FOR UPDATE OF h",
    )
    .bind(hook)
    .bind(workflow)
    .bind(workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("hook `{hook}`")))?;
    // Someone else who may write workflows is not shown it (and does not use it up).
    let creator: Option<String> = row.try_get("creator").map_err(pg)?;
    if creator.as_deref() != Some(account.as_str()) {
        return Err(OneError::forbidden(
            "a hook's secret is shown only to whoever saved the trigger that made it; rotate it for a new one",
        ));
    }
    if row.try_get::<bool, _>("revealed").map_err(pg)? {
        return Err(errors::refuse(
            errors::Reason::SecretRevealed,
            "the secret was shown once already; rotate it for a new one",
        ));
    }
    let sealed: String = row.try_get("secret_sealed").map_err(pg)?;
    let secret = deps
        .sealer
        .open(&sealed, &save::hook_aad(hook))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| OneError::Internal(format!("hook {hook}'s secret does not open")))?;
    sqlx::query("UPDATE p_flows.hooks SET revealed_at = now() WHERE id = $1")
        .bind(hook)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    store::audit(
        &mut tx,
        principal,
        workspace,
        "flows.hooks.reveal",
        workflow,
        json!({ "hook": hook }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": hook, "workflow": workflow, "secret": secret }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Call, body_fields, delivery_id, signed, verified};

    fn call(timestamp: &str, signature: &str) -> Call {
        Call {
            timestamp: Some(timestamp.to_owned()),
            signature: Some(signature.to_owned()),
            delivery: None,
        }
    }

    #[test]
    fn a_proof_holds_only_signed_with_the_secret_within_five_minutes() {
        let (secret, body, now) = ("wfs_secret", br#"{"ref":"main"}"#.as_slice(), 1_800_000_000);
        let sign = |at: i64, secret: &str, body: &[u8]| {
            let at = at.to_string();
            let mac = ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), &signed(&at, None, body));
            call(&at, &format!("sha256={mac}"))
        };
        assert!(verified(&sign(now, secret, body), secret, body, now));
        assert!(verified(&sign(now - 300, secret, body), secret, body, now));
        assert!(verified(&sign(now + 300, secret, body), secret, body, now));
        assert!(
            !verified(&sign(now - 301, secret, body), secret, body, now),
            "stale"
        );
        assert!(
            !verified(&sign(now + 301, secret, body), secret, body, now),
            "early"
        );
        assert!(
            !verified(&sign(now, "wfs_other", body), secret, body, now),
            "another key"
        );
        assert!(
            !verified(&sign(now, secret, b"{}"), secret, body, now),
            "another body"
        );
        let mut late = sign(now, secret, body);
        late.timestamp = Some((now + 1).to_string());
        assert!(!verified(&late, secret, body, now), "the time is signed");
        assert!(!verified(&call("x", "sha256=00"), secret, body, now));
        assert!(!verified(
            &call(&i64::MIN.to_string(), "sha256=00"),
            secret,
            body,
            now
        ));
        assert!(!verified(&Call::default(), secret, body, now));
    }

    /// A delivery id is signed between the time and the body, so a request
    /// seen once cannot be sent again under another one.
    #[test]
    fn the_delivery_id_is_signed_with_the_time_and_the_body() {
        let (secret, body, now) = ("wfs_secret", br#"{"ref":"main"}"#.as_slice(), 1_800_000_000);
        let at = now.to_string();
        let mac = |message: &[u8]| {
            let hex = ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), message);
            format!("sha256={hex}")
        };
        let with = |delivery: Option<&str>, signature: String| Call {
            timestamp: Some(at.clone()),
            signature: Some(signature),
            delivery: delivery.map(str::to_owned),
        };
        let delivered = [at.as_bytes(), b".x-1.", body].concat();
        assert!(verified(
            &with(Some("x-1"), mac(&delivered)),
            secret,
            body,
            now
        ));
        assert!(
            !verified(&with(Some("x-2"), mac(&delivered)), secret, body, now),
            "another delivery id"
        );
        assert!(
            !verified(&with(None, mac(&delivered)), secret, body, now),
            "without it"
        );
        // Without one: the time and the body.
        let plain = [at.as_bytes(), b".", body].concat();
        assert!(verified(&with(None, mac(&plain)), secret, body, now));
        assert!(
            !verified(&with(Some("x-1"), mac(&plain)), secret, body, now),
            "one added"
        );
    }

    #[test]
    fn only_listed_keys_reach_the_run_each_a_short_string() {
        let filter = json!({ "fields": ["ref", "commit"] });
        assert_eq!(
            body_fields(
                br#"{"ref":"main","other":{"deep":1},"commit":null}"#,
                &filter
            ),
            Ok(json!({ "ref": "main" }).as_object().unwrap().clone())
        );
        assert_eq!(body_fields(b"", &filter), Ok(serde_json::Map::new()));
        assert!(body_fields(b"[1]", &filter).is_err());
        assert!(body_fields(b"{", &filter).is_err());
        assert_eq!(
            body_fields(br#"{"ref":1}"#, &filter),
            Err("`ref` is a string of at most 1024 bytes".to_owned())
        );
        let long = format!(r#"{{"ref":"{}"}}"#, "a".repeat(1025));
        assert!(body_fields(long.as_bytes(), &filter).is_err());
        let fits = format!(r#"{{"ref":"{}"}}"#, "a".repeat(1024));
        assert!(body_fields(fits.as_bytes(), &filter).is_ok());
        assert_eq!(
            body_fields(br#"{"ref":"main"}"#, &json!({})),
            Ok(serde_json::Map::new())
        );
    }

    #[test]
    fn a_delivery_id_is_short_and_plain() {
        assert!(delivery_id("b7c1e2a0-1f2e-4d5c-9a8b-7c6d5e4f3a2b"));
        assert!(delivery_id("ci.example.com:42_7"));
        assert!(delivery_id(&"a".repeat(128)));
        assert!(!delivery_id(&"a".repeat(129)));
        assert!(!delivery_id(""));
        assert!(!delivery_id("a b"));
        assert!(!delivery_id("a/b"));
    }
}
