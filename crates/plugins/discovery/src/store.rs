//! `p_discovery`: scans, items, item events and adoptions, and the views every surface shows.
//!
//! Every query names the workspace: a scan, an item or an adoption of another workspace is not
//! found (404), so existence never leaks across teams.

use std::collections::HashMap;

use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter};
use ever_one_discovery_api::admission::{self, Candidate};
use ever_one_discovery_api::inventory::ProbeStatus;
use ever_one_discovery_api::{InPlaceOffer, Inventory, Sources, Verb};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// A storage failure as the workspace's error.
pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// RFC 3339, or `None`.
pub(crate) fn ts(t: Option<OffsetDateTime>) -> Option<String> {
    t.and_then(|t| {
        t.format(&time::format_description::well_known::Rfc3339)
            .ok()
    })
}

/// The topic every event of a workspace's discovery is published on.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("discovery:{workspace}")
}

/// Appends one event in the caller's transaction.
pub(crate) async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    payload: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(topic(workspace), kind, payload),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

/// Records an audit entry in the caller's transaction.
pub(crate) async fn audit(
    tx: &mut sqlx::PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    let entry = ever_one_audit::Entry::new(principal, action)
        .target(target.to_owned())
        .data(data)
        .in_workspace(workspace);
    ever_one_audit::record(tx, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

/// The place's lock serialises its scans' claims and ingests and its adoptions: a
/// transaction-scoped advisory lock, which gives the transaction no id of its own beyond what its
/// writes do. Nothing waits for it unbounded: an adoption holds
/// it for as long as it takes, minutes for a large one.
///
/// This one waits at most `wait`: `false` when the place stayed held that long. The wait bounds
/// only this statement; the rest of the transaction waits as it would have. On `false` the
/// transaction is aborted: the caller rolls it back.
pub(crate) async fn lock_source_within(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
    wait: std::time::Duration,
) -> Result<bool, OneError> {
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(format!("{}ms", wait.as_millis().max(1)))
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let locked = sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("discovery:{workspace}:{kind}:{id}"))
        .execute(&mut *tx)
        .await;
    match locked {
        Ok(_) => {}
        // `lock_not_available`: the wait ran out.
        Err(sqlx::Error::Database(d)) if d.code().as_deref() == Some("55P03") => return Ok(false),
        Err(e) => return Err(pg(e)),
    }
    sqlx::query("SET LOCAL lock_timeout TO DEFAULT")
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    Ok(true)
}

/// The place's lock (see [`lock_source_within`]) without waiting: `false` when another
/// transaction holds it (an adoption of the place, or a scan of it being claimed or recorded). A
/// request that finds the place busy so gives its connection back at once instead of holding it
/// while it waits.
pub(crate) async fn try_lock_source(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Result<bool, OneError> {
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("discovery:{workspace}:{kind}:{id}"))
        .fetch_one(&mut *tx)
        .await
        .map_err(pg)
}

/// [`try_lock_source`] for an adoption: with the place's lock, in the same statement, its mark
/// that an adoption holds it (a second advisory lock, which only an adoption takes, and only
/// with the place's). A scan refused at its claim reads the mark ([`being_adopted`]) to say
/// which holds the place.
pub(crate) async fn try_lock_source_to_adopt(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT CASE WHEN pg_try_advisory_xact_lock(hashtextextended($1, 0))
                     THEN pg_try_advisory_xact_lock(hashtextextended($2, 0))
                     ELSE false END",
    )
    .bind(format!("discovery:{workspace}:{kind}:{id}"))
    .bind(adopting_key(workspace, kind, id))
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)
}

/// Whether an adoption holds the place: its mark ([`try_lock_source_to_adopt`]) is held. Read
/// from the lock table, so nothing is locked or waited for.
pub(crate) async fn being_adopted(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "WITH k AS (SELECT hashtextextended($1, 0) AS k)
         SELECT EXISTS (
             SELECT 1 FROM pg_locks l CROSS JOIN k
              WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 1
                AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
                AND l.classid = ((k.k >> 32) & 4294967295)::oid
                AND l.objid = (k.k & 4294967295)::oid)",
    )
    .bind(adopting_key(workspace, kind, id))
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)
}

/// The key of the mark an adoption of the place holds.
fn adopting_key(workspace: WorkspaceId, kind: &str, id: &str) -> String {
    format!("discovery-adopting:{workspace}:{kind}:{id}")
}

// ── scans ──────────────────────────────────────────────────────────────────────────────────

pub(crate) const SCAN_COLUMNS: &str = "id, source_kind, source_id, requested_by, started_at, \
    finished_at, status, error_reason, error, probes, items, found, changed, gone, back, \
    first_scan, truncated, took_ms, unchanged";

/// What every surface shows of a scan.
pub(crate) fn scan_view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let reason: Option<String> = r.try_get("error_reason")?;
    let error = match reason {
        Some(reason) => {
            json!({ "reason": reason, "detail": r.try_get::<Option<String>, _>("error")? })
        }
        None => Value::Null,
    };
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "source_kind": r.try_get::<String, _>("source_kind")?,
        "source_id": r.try_get::<String, _>("source_id")?,
        "requested_by": r.try_get::<String, _>("requested_by")?,
        "started_at": ts(r.try_get("started_at")?),
        "finished_at": ts(r.try_get("finished_at")?),
        "status": r.try_get::<String, _>("status")?,
        "error": error,
        "probes": r.try_get::<Value, _>("probes")?,
        "items": r.try_get::<i32, _>("items")?,
        "found": r.try_get::<i32, _>("found")?,
        "changed": r.try_get::<i32, _>("changed")?,
        "gone": r.try_get::<i32, _>("gone")?,
        "back": r.try_get::<i32, _>("back")?,
        "first_scan": r.try_get::<bool, _>("first_scan")?,
        "truncated": r.try_get::<bool, _>("truncated")?,
        "took_ms": r.try_get::<Option<i64>, _>("took_ms")?,
        "unchanged": r.try_get::<bool, _>("unchanged")?,
    }))
}

/// The digest a scan of the place may send (spec 080 decision 13): the digest of the place's
/// last scan that stored items (`ok` or `partial`), when the stored items are exactly what that
/// scan carried: every item that is not gone was carried by it, and as many as it carried. `None`
/// (the place answers with its items) when the place has no such scan, when the scan was made
/// before digests were kept, or when anything kept an item that scan did not carry (a probe that
/// did not finish, an inventory that was cut short, an item missed once).
pub(crate) async fn known_digest(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar(
        "WITH last AS (
             SELECT id, digest, items FROM p_discovery.scans
              WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3
                AND status IN ('ok', 'partial')
              ORDER BY started_at DESC, id DESC
              LIMIT 1)
         SELECT last.digest FROM last
          WHERE last.digest IS NOT NULL
            AND last.items = (SELECT count(*) FROM p_discovery.items
                               WHERE workspace_id = $1 AND source_kind = $2
                                 AND source_id = $3 AND gone_at IS NULL)
            AND NOT EXISTS (SELECT 1 FROM p_discovery.items
                             WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3
                               AND gone_at IS NULL AND last_scan IS DISTINCT FROM last.id)",
    )
    .bind(workspace.to_string())
    .bind(kind)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map(Option::flatten)
    .map_err(pg)
}

/// The fields `discovery.scan.finished` carries (the topic's allow-list).
pub(crate) const SCAN_FIELDS: &[&str] = &[
    "id",
    "source_kind",
    "source_id",
    "status",
    "first_scan",
    "items",
    "found",
    "changed",
    "gone",
    "back",
    "events_omitted",
    "untold",
    "severity",
    "covers",
    "quiet",
    "error_reason",
    "finished_at",
    "workspace_id",
];

/// The `discovery.scan.finished` payload of a scan view of `workspace`. `untold` is how many
/// changes its item events did not tell one by one (found and changed ones in a crowd, or what
/// would tell past the outbox cap),
/// `severity` the worst of those: the scan's notice tells them, and is `quiet` when there are none.
/// `covers` names the item events of the kinds it counts (`changed` is `discovery.item.changed`),
/// so a rule or a preference that names one of them takes the scan's notice. Its team rides along,
/// so the notice finds the team.
pub(crate) fn scan_event(
    view: &Value,
    workspace: WorkspaceId,
    events_omitted: usize,
    untold: usize,
    severity: &str,
    covers: &[&str],
) -> Value {
    json!({
        "id": view["id"],
        "source_kind": view["source_kind"],
        "source_id": view["source_id"],
        "status": view["status"],
        "first_scan": view["first_scan"],
        "items": view["items"],
        "found": view["found"],
        "changed": view["changed"],
        "gone": view["gone"],
        "back": view["back"],
        "events_omitted": events_omitted,
        "untold": untold,
        "severity": severity,
        "covers": covers
            .iter()
            .map(|kind| format!("discovery.item.{kind}"))
            .collect::<Vec<_>>(),
        "quiet": untold == 0,
        "error_reason": view["error"]["reason"],
        "finished_at": view["finished_at"],
        "workspace_id": workspace.to_string(),
    })
}

/// One scan of `workspace`.
pub(crate) async fn scan(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Value, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SCAN_COLUMNS} FROM p_discovery.scans WHERE id = $1 AND workspace_id = $2"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    match row {
        Some(r) => scan_view(&r).map_err(pg),
        None => Err(OneError::not_found(format!("scan `{id}`"))),
    }
}

/// Filters of `discovery.scans.list`.
#[derive(Debug, Default)]
pub(crate) struct ScanFilter {
    pub(crate) source_kind: Option<String>,
    pub(crate) source_id: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) cursor: Option<String>,
    pub(crate) limit: i64,
}

/// A page of the workspace's scans, newest first, and the cursor of the next page.
pub(crate) async fn scans(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    filter: &ScanFilter,
) -> Result<(Vec<Value>, Option<String>), OneError> {
    let (after_at, after_id) = match &filter.cursor {
        None => (None, None),
        Some(cursor) => {
            let parts = decode_cursor(cursor, 2)?;
            let at =
                OffsetDateTime::parse(&parts[0], &time::format_description::well_known::Rfc3339)
                    .map_err(|_| crate::errors::invalid("the cursor is not one this list gave"))?;
            (Some(at), Some(parts[1].clone()))
        }
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SCAN_COLUMNS} FROM p_discovery.scans s
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR source_kind = $2)
            AND ($3::text IS NULL OR source_id = $3)
            AND ($4::text IS NULL OR status = $4)
            AND ($5::timestamptz IS NULL OR (s.started_at, s.id) < ($5, $6::text))
          ORDER BY started_at DESC, id DESC
          LIMIT $7"
    )))
    .bind(workspace.to_string())
    .bind(&filter.source_kind)
    .bind(&filter.source_id)
    .bind(&filter.status)
    .bind(after_at)
    .bind(after_id)
    .bind(filter.limit + 1)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    page(&rows, filter.limit, scan_view, |v| {
        Some(encode_cursor(&[
            v["started_at"].as_str()?,
            v["id"].as_str()?,
        ]))
    })
}

/// The newest scan of each place of `workspace`.
pub(crate) async fn last_scans(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT ON (source_kind, source_id) {SCAN_COLUMNS}
           FROM p_discovery.scans WHERE workspace_id = $1
          ORDER BY source_kind, source_id, started_at DESC, id DESC"
    )))
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(scan_view)
        .collect::<Result<_, _>>()
        .map_err(pg)
}

/// A page's cursor: the sort key of the last row it held, as hex of a JSON array, opaque to
/// callers. It names a position, not a row, so a page still follows when retention removed the
/// row the cursor was taken from.
pub(crate) fn encode_cursor(parts: &[&str]) -> String {
    use std::fmt::Write as _;
    let text = Value::from(parts.to_vec()).to_string();
    let mut hex = String::with_capacity(text.len() * 2);
    for byte in text.bytes() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The `n` parts of a cursor [`encode_cursor`] made.
pub(crate) fn decode_cursor(cursor: &str, n: usize) -> Result<Vec<String>, OneError> {
    let refuse = || crate::errors::invalid("the cursor is not one this list gave");
    if !cursor.len().is_multiple_of(2) {
        return Err(refuse());
    }
    let bytes = (0..cursor.len())
        .step_by(2)
        .map(|at| {
            cursor
                .get(at..at + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(refuse)?;
    let parts: Vec<String> = serde_json::from_slice(&bytes).map_err(|_| refuse())?;
    if parts.len() == n {
        Ok(parts)
    } else {
        Err(refuse())
    }
}

/// Splits `limit + 1` rows into a page and the next page's cursor (from the last row shown).
fn page(
    rows: &[sqlx::postgres::PgRow],
    limit: i64,
    view: impl Fn(&sqlx::postgres::PgRow) -> Result<Value, sqlx::Error>,
    cursor_of: fn(&Value) -> Option<String>,
) -> Result<(Vec<Value>, Option<String>), OneError> {
    let limit = usize::try_from(limit).unwrap_or(0);
    let more = rows.len() > limit;
    let views: Vec<Value> = rows
        .iter()
        .take(limit)
        .map(view)
        .collect::<Result<_, _>>()
        .map_err(pg)?;
    let next = if more {
        views.last().and_then(cursor_of)
    } else {
        None
    };
    Ok((views, next))
}

// ── items ──────────────────────────────────────────────────────────────────────────────────

/// The item columns, with whether (and through what) it is adopted now.
const ITEM_SELECT: &str = "SELECT i.id, i.source_kind, i.source_id, i.key, i.kind, i.name, i.state, \
    i.class, i.product, i.version, i.confidence, i.managed, i.attrs, i.links, i.notes, \
    i.fingerprint, i.probe, i.first_seen, i.last_seen, i.missed, i.gone_at, \
    (SELECT a.id FROM p_discovery.adoptions a \
      WHERE a.item_id = i.id AND a.released_at IS NULL) AS adoption, \
    (SELECT a.id FROM p_discovery.adoptions a \
      WHERE a.workspace_id = i.workspace_id AND a.source_kind = i.source_kind \
        AND a.source_id = i.source_id AND a.released_at IS NULL AND i.key = ANY(a.includes) \
      ORDER BY a.adopted_at LIMIT 1) AS adopted_with \
    FROM p_discovery.items i";

/// Why the item `kind:key` may never be adopted, by the predicate the plan and a server's agent
/// apply ([`admission::refusal`]): `{ reason, detail }`, the plan's code and words; `null` when it
/// may be. Every surface shows it, so none offers what the plan would refuse.
fn refusal_of(kind: &str, key: &str, managed: bool, class: Option<&str>) -> Value {
    admission::refusal(&Candidate::new(kind, key, managed, class)).map_or(
        Value::Null,
        |refusal| json!({ "reason": refusal.code(), "detail": refusal.why() }),
    )
}

/// What every surface shows of an item.
pub(crate) fn item_view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let class: Option<String> = r.try_get("class")?;
    let kind: String = r.try_get("kind")?;
    let key: String = r.try_get("key")?;
    let managed: bool = r.try_get("managed")?;
    let refusal = refusal_of(&kind, &key, managed, class.as_deref());
    let role = match class {
        Some(class) => json!({
            "class": class,
            "product": r.try_get::<Option<String>, _>("product")?,
            "version": r.try_get::<Option<String>, _>("version")?,
            "confidence": r.try_get::<Option<i16>, _>("confidence")?,
        }),
        None => Value::Null,
    };
    let adoption: Option<String> = r.try_get("adoption")?;
    let with: Option<String> = r.try_get("adopted_with")?;
    let adopted = match (&adoption, &with) {
        (Some(id), _) => json!({ "id": id, "via": Value::Null }),
        (None, Some(id)) => json!({ "id": id, "via": "includes" }),
        (None, None) => Value::Null,
    };
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "source_kind": r.try_get::<String, _>("source_kind")?,
        "source_id": r.try_get::<String, _>("source_id")?,
        "key": key,
        "kind": kind,
        "name": r.try_get::<String, _>("name")?,
        "state": r.try_get::<String, _>("state")?,
        "role": role,
        "managed": managed,
        "attrs": r.try_get::<Value, _>("attrs")?,
        "links": r.try_get::<Value, _>("links")?,
        "notes": r.try_get::<Value, _>("notes")?,
        "fingerprint": r.try_get::<String, _>("fingerprint")?,
        "probe": r.try_get::<String, _>("probe")?,
        "first_seen": ts(r.try_get("first_seen")?),
        "last_seen": ts(r.try_get("last_seen")?),
        "missed": r.try_get::<i16, _>("missed")?,
        "gone_at": ts(r.try_get("gone_at")?),
        "adopted": adoption.is_some() || with.is_some(),
        "adoption": adopted,
        "refusal": refusal,
    }))
}

/// One item of `workspace`.
pub(crate) async fn item(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Value, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{ITEM_SELECT} WHERE i.id = $1 AND i.workspace_id = $2"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    match row {
        Some(r) => item_view(&r).map_err(pg),
        None => Err(OneError::not_found(format!("item `{id}`"))),
    }
}

/// Filters of `discovery.items.list`.
#[derive(Debug, Default)]
pub(crate) struct ItemFilter {
    pub(crate) source_kind: Option<String>,
    pub(crate) source_id: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) class: Option<String>,
    pub(crate) state: Option<String>,
    pub(crate) adopted: Option<bool>,
    /// `Some(false)` (the default) hides gone items, `Some(true)` shows only them, `None` both.
    pub(crate) gone: Option<bool>,
    pub(crate) cursor: Option<String>,
    pub(crate) limit: i64,
}

/// A page of the workspace's items, by place and key, and the cursor of the next page.
pub(crate) async fn items(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    filter: &ItemFilter,
) -> Result<(Vec<Value>, Option<String>), OneError> {
    let after = match &filter.cursor {
        None => vec![None, None, None],
        Some(cursor) => decode_cursor(cursor, 3)?.into_iter().map(Some).collect(),
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT * FROM ({ITEM_SELECT}
          WHERE i.workspace_id = $1
            AND ($2::text IS NULL OR i.source_kind = $2)
            AND ($3::text IS NULL OR i.source_id = $3)
            AND ($4::text IS NULL OR i.kind = $4)
            AND ($5::text IS NULL OR i.class = $5)
            AND ($6::text IS NULL OR i.state = $6)
            AND ($7::bool IS NULL OR (i.gone_at IS NOT NULL) = $7)
            AND ($8::text IS NULL OR (i.source_kind, i.source_id, i.key) > ($8, $11::text, $12::text))
        ) v
        WHERE ($9::bool IS NULL OR (v.adoption IS NOT NULL OR v.adopted_with IS NOT NULL) = $9)
        ORDER BY v.source_kind, v.source_id, v.key
        LIMIT $10"
    )))
    .bind(workspace.to_string())
    .bind(&filter.source_kind)
    .bind(&filter.source_id)
    .bind(&filter.kind)
    .bind(&filter.class)
    .bind(&filter.state)
    .bind(filter.gone)
    .bind(&after[0])
    .bind(filter.adopted)
    .bind(filter.limit + 1)
    .bind(&after[1])
    .bind(&after[2])
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    page(&rows, filter.limit, item_view, |v| {
        Some(encode_cursor(&[
            v["source_kind"].as_str()?,
            v["source_id"].as_str()?,
            v["key"].as_str()?,
        ]))
    })
}

/// The newest events of an item, newest first.
pub(crate) async fn item_events(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    item: &str,
    limit: i64,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(
        "SELECT kind, changed, first_scan, scan_id, at FROM p_discovery.item_events
          WHERE item_id = $1 AND workspace_id = $2 ORDER BY at DESC, id DESC LIMIT $3",
    )
    .bind(item)
    .bind(workspace.to_string())
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(json!({
                "kind": r.try_get::<String, _>("kind")?,
                "changed": r.try_get::<Vec<String>, _>("changed")?,
                "first_scan": r.try_get::<bool, _>("first_scan")?,
                "scan": r.try_get::<Option<String>, _>("scan_id")?,
                "at": ts(r.try_get("at")?),
            }))
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(pg)
}

// ── adoptions ──────────────────────────────────────────────────────────────────────────────

/// The columns an adoption's view reads, in any statement that returns adoptions and names the
/// table `adoptions` (a `SELECT` of `p_discovery.adoptions` without another alias, an `INSERT` or
/// `UPDATE … RETURNING`): `place_offer` is what its place says it carries out in place now
/// (`p_discovery.place_offers`: its workspace is `adoptions.workspace_id`, since both tables have
/// that column; its place's columns are named apart from these).
pub(crate) const ADOPTION_COLUMNS: &str = "id, item_id, source_kind, source_id, item_key, resource, \
    name, project, environment, verbs, effect, includes, adopted_by, adopted_at, released_at, \
    released_by, place_refused, place_refused_at, \
    (SELECT jsonb_build_object('allows', o.allows, 'verbs', o.offered, 'unlogged', o.unlogged, \
       'unsigned', o.unsigned) \
       FROM p_discovery.place_offers o \
      WHERE o.workspace_id = adoptions.workspace_id AND o.place_kind = source_kind \
        AND o.place_id = source_id) AS place_offer";

/// An item's kind, from its key (`<kind>:<own name>`).
pub(crate) fn kind_of(key: &str) -> &str {
    key.split_once(':').map_or(key, |(kind, _)| kind)
}

/// The verbs an adoption answers to now, and each recorded verb its place does not carry out now
/// with why, in the source's words. An adoption records every verb its plan could offer; at a place
/// whose source takes its verbs from the place, only what the place last said it carries out is
/// offered (nothing, until it says), and a source whose verbs are its own narrows nothing.
pub(crate) fn offered(
    sources: &Sources,
    source_kind: &str,
    key: &str,
    recorded: Vec<String>,
    offer: Option<&InPlaceOffer>,
) -> (Vec<String>, Vec<Value>) {
    let Some(source) = sources
        .get(source_kind)
        .filter(|source| source.verbs_from_place())
    else {
        return (recorded, Vec::new());
    };
    let offer = offer.cloned().unwrap_or_default();
    let kind = kind_of(key);
    let mut now = Vec::with_capacity(recorded.len());
    let mut not = Vec::new();
    for name in recorded {
        match Verb::parse(&name) {
            Some(verb) if offer.offers(kind, verb) => now.push(name),
            Some(verb) => {
                let why = source.not_offered_by(kind, verb, &offer);
                not.push(json!({ "verb": name, "why": why }));
            }
            None => {
                let why = format!("this place does not carry out `{name}` now");
                not.push(json!({ "verb": name, "why": why }));
            }
        }
    }
    (now, not)
}

/// What every surface shows of an adoption: `verbs` is what it answers to now, `not_offered`
/// what its place does not carry out now and why, `place_refused` why its place would not take
/// it into its alias map, as the place said it.
pub(crate) fn adoption_view(
    r: &sqlx::postgres::PgRow,
    sources: &Sources,
) -> Result<Value, sqlx::Error> {
    let released: Option<OffsetDateTime> = r.try_get("released_at")?;
    let source_kind: String = r.try_get("source_kind")?;
    let key: String = r.try_get("item_key")?;
    let offer = r
        .try_get::<Option<Value>, _>("place_offer")?
        .and_then(|offer| serde_json::from_value::<InPlaceOffer>(offer).ok());
    let (verbs, not_offered) = offered(
        sources,
        &source_kind,
        &key,
        r.try_get::<Vec<String>, _>("verbs")?,
        offer.as_ref(),
    );
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "item": r.try_get::<String, _>("item_id")?,
        "source_kind": source_kind,
        "source_id": r.try_get::<String, _>("source_id")?,
        "key": key,
        "resource": r.try_get::<Option<String>, _>("resource")?,
        "name": r.try_get::<String, _>("name")?,
        "project": r.try_get::<Option<String>, _>("project")?,
        "environment": r.try_get::<Option<String>, _>("environment")?,
        "verbs": verbs,
        "not_offered": not_offered,
        "place_refused": r.try_get::<Option<String>, _>("place_refused")?,
        "place_refused_at": ts(r.try_get("place_refused_at")?),
        "effect": r.try_get::<String, _>("effect")?,
        "includes": r.try_get::<Vec<String>, _>("includes")?,
        "adopted_by": r.try_get::<String, _>("adopted_by")?,
        "adopted_at": ts(r.try_get("adopted_at")?),
        "active": released.is_none(),
        "released_at": ts(released),
        "released_by": r.try_get::<Option<String>, _>("released_by")?,
    }))
}

/// Every adoption of an item (active and released), newest first: its adoption history.
pub(crate) async fn adoptions_of(
    pool: &sqlx::PgPool,
    sources: &Sources,
    workspace: WorkspaceId,
    item: &str,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ADOPTION_COLUMNS} FROM p_discovery.adoptions
          WHERE item_id = $1 AND workspace_id = $2 ORDER BY adopted_at DESC, id DESC LIMIT 50"
    )))
    .bind(item)
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|row| adoption_view(row, sources))
        .collect::<Result<_, _>>()
        .map_err(pg)
}

/// Filters of `discovery.adoptions.list`.
#[derive(Debug, Default)]
pub(crate) struct AdoptionFilter {
    pub(crate) source_kind: Option<String>,
    pub(crate) source_id: Option<String>,
    /// The `adopted` resource an adoption made (spec 080: its resource page finds it so).
    pub(crate) resource: Option<String>,
    /// `true` (the default): only adoptions in force; `false`: only released ones.
    pub(crate) active: bool,
    pub(crate) cursor: Option<String>,
    pub(crate) limit: i64,
}

/// A page of the workspace's adoptions, newest first, and the cursor of the next page.
pub(crate) async fn adoptions(
    pool: &sqlx::PgPool,
    sources: &Sources,
    workspace: WorkspaceId,
    filter: &AdoptionFilter,
) -> Result<(Vec<Value>, Option<String>), OneError> {
    let (after_at, after_id) = match &filter.cursor {
        None => (None, None),
        Some(cursor) => {
            let parts = decode_cursor(cursor, 2)?;
            let at =
                OffsetDateTime::parse(&parts[0], &time::format_description::well_known::Rfc3339)
                    .map_err(|_| crate::errors::invalid("the cursor is not one this list gave"))?;
            (Some(at), Some(parts[1].clone()))
        }
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ADOPTION_COLUMNS} FROM p_discovery.adoptions
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR source_kind = $2)
            AND ($3::text IS NULL OR source_id = $3)
            AND (released_at IS NULL) = $4
            AND ($5::timestamptz IS NULL OR (adopted_at, id) < ($5, $6::text))
            AND ($8::text IS NULL OR resource = $8)
          ORDER BY adopted_at DESC, id DESC
          LIMIT $7"
    )))
    .bind(workspace.to_string())
    .bind(&filter.source_kind)
    .bind(&filter.source_id)
    .bind(filter.active)
    .bind(after_at)
    .bind(after_id)
    .bind(filter.limit + 1)
    .bind(&filter.resource)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    page(
        &rows,
        filter.limit,
        |row| adoption_view(row, sources),
        |v| {
            Some(encode_cursor(&[
                v["adopted_at"].as_str()?,
                v["id"].as_str()?,
            ]))
        },
    )
}

/// The fields `discovery.adopted` and `discovery.released` carry (the topic's allow-list).
pub(crate) const ADOPTION_FIELDS: &[&str] = &[
    "id",
    "item",
    "source_kind",
    "source_id",
    "key",
    "name",
    "verbs",
    "effect",
    "includes",
    "active",
    "workspace_id",
    "actor_id",
    "count",
    "what",
    "quiet",
];

/// At most this many characters of the first adoption's name go into `what`, so the count after
/// it survives a notice title's cut.
const WHAT_NAME_MAX: usize = 80;

/// The `discovery.adopted|released` payload of an adoption view of `workspace` (spec 080):
///
/// - its team rides along, so a notice of it finds the team;
/// - `actor_id` is who released it, else who adopted it, so once H17 routes personal rules, a
///   person's own rule can keep their own act out of their inbox (`actor_is_me`);
/// - it tells alone: `count` 1, `what` its name, not `quiet`. [`adoption_events`] makes the events
///   of one adopt call tell once per place.
pub(crate) fn adoption_event(view: &Value, workspace: WorkspaceId) -> Value {
    let mut out = serde_json::Map::new();
    for field in ADOPTION_FIELDS {
        out.insert(
            (*field).to_owned(),
            view.get(*field).cloned().unwrap_or(Value::Null),
        );
    }
    out.insert(
        "workspace_id".to_owned(),
        Value::String(workspace.to_string()),
    );
    let actor = view
        .get("released_by")
        .filter(|by| !by.is_null())
        .unwrap_or(&view["adopted_by"]);
    out.insert("actor_id".to_owned(), actor.clone());
    out.insert("count".to_owned(), json!(1));
    out.insert("what".to_owned(), view["name"].clone());
    out.insert("quiet".to_owned(), Value::Bool(false));
    Value::Object(out)
}

/// The `discovery.adopted` payloads of one adopt call's adoption views, in their order: per place,
/// the first tells, naming how many the call adopted there (`count`, and `what`: "shop and 2
/// more"), and the others are `quiet`. A call that adopts at two places tells twice, each linking
/// to its own place.
pub(crate) fn adoption_events(views: &[Value], workspace: WorkspaceId) -> Vec<Value> {
    let place = |v: &Value| (v["source_kind"].clone(), v["source_id"].clone());
    let mut told: Vec<(Value, Value)> = Vec::new();
    views
        .iter()
        .map(|view| {
            let here = place(view);
            let count = views.iter().filter(|v| place(v) == here).count();
            let first = !told.contains(&here);
            if first {
                told.push(here);
            }
            let mut event = adoption_event(view, workspace);
            let name: String = view["name"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(WHAT_NAME_MAX)
                .collect();
            let what = if count > 1 {
                format!("{name} and {} more", count - 1)
            } else {
                name
            };
            if let Some(map) = event.as_object_mut() {
                map.insert("count".to_owned(), json!(count));
                map.insert("what".to_owned(), Value::String(what));
                map.insert("quiet".to_owned(), Value::Bool(!first));
            }
            event
        })
        .collect()
}

/// The fields `discovery.acted` carries (the topic's allow-list): who acted is in the audit,
/// what the place answered is nowhere.
pub(crate) const ACTED_FIELDS: &[&str] =
    &["id", "key", "verb", "outcome", "source_kind", "source_id"];

/// The fields `discovery.place_answered` carries (the topic's allow-list): the place (`id` is the
/// place's id, as `source_id`), what its owner allows now, and the adoptions it newly refused or
/// took again (never its reasons, which the adoptions show to who may read them).
pub(crate) const PLACE_ANSWERED_FIELDS: &[&str] = &[
    "id",
    "source_kind",
    "source_id",
    "allows",
    "refused",
    "cleared",
];

// ── what places offer ──────────────────────────────────────────────────────────────────────

/// What the place `kind:id` of `workspace` last said it carries out in place; `None` when it never
/// said (a source whose verbs are its own, or a place not scanned since this was kept).
pub(crate) async fn place_offer(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Result<Option<InPlaceOffer>, OneError> {
    let mut all = place_offers(conn, workspace, &[(kind.to_owned(), id.to_owned())]).await?;
    Ok(all.remove(&(kind.to_owned(), id.to_owned())))
}

/// What each of `places` (`(source kind, place id)`) last said it carries out in place.
pub(crate) async fn place_offers(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    places: &[(String, String)],
) -> Result<HashMap<(String, String), InPlaceOffer>, OneError> {
    let (kinds, ids): (Vec<String>, Vec<String>) = places.iter().cloned().unzip();
    let rows = sqlx::query(
        "SELECT o.place_kind, o.place_id, o.allows, o.offered, o.unlogged, o.unsigned
           FROM p_discovery.place_offers o
           JOIN unnest($2::text[], $3::text[]) AS p(kind, id)
             ON o.place_kind = p.kind AND o.place_id = p.id
          WHERE o.workspace_id = $1",
    )
    .bind(workspace.to_string())
    .bind(&kinds)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in &rows {
        let offered: Value = r.try_get("offered").map_err(pg)?;
        let offer = InPlaceOffer {
            allows: r.try_get("allows").map_err(pg)?,
            verbs: serde_json::from_value(offered).unwrap_or_default(),
            unlogged: r.try_get("unlogged").map_err(pg)?,
            unsigned: r.try_get("unsigned").map_err(pg)?,
        }
        .bounded();
        out.insert(
            (
                r.try_get("place_kind").map_err(pg)?,
                r.try_get("place_id").map_err(pg)?,
            ),
            offer,
        );
    }
    Ok(out)
}

/// Keeps what the place `kind:id` says it carries out in place, in the caller's transaction;
/// `true` when it changed (or was said for the first time).
pub(crate) async fn keep_offer(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
    offer: &InPlaceOffer,
) -> Result<bool, OneError> {
    let offered = serde_json::to_value(&offer.verbs).map_err(OneError::internal)?;
    let changed = sqlx::query(
        "INSERT INTO p_discovery.place_offers
             (workspace_id, place_kind, place_id, allows, offered, unlogged, unsigned, said_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, now())
         ON CONFLICT (workspace_id, place_kind, place_id) DO UPDATE
            SET allows = EXCLUDED.allows, offered = EXCLUDED.offered,
                unlogged = EXCLUDED.unlogged, unsigned = EXCLUDED.unsigned, said_at = now()
          WHERE place_offers.allows IS DISTINCT FROM EXCLUDED.allows
             OR place_offers.offered IS DISTINCT FROM EXCLUDED.offered
             OR place_offers.unlogged IS DISTINCT FROM EXCLUDED.unlogged
             OR place_offers.unsigned IS DISTINCT FROM EXCLUDED.unsigned
         RETURNING 1",
    )
    .bind(workspace.to_string())
    .bind(kind)
    .bind(id)
    .bind(&offer.allows)
    .bind(&offered)
    .bind(offer.unlogged)
    .bind(offer.unsigned)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(changed.is_some())
}

/// Records that each probe the scan ran `ok` has looked at the place: its first look tells nobody,
/// and every look after it tells.
pub(crate) async fn keep_probes(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
    inventory: &Inventory,
) -> Result<(), OneError> {
    let ran: Vec<&str> = inventory
        .probes
        .iter()
        .filter(|r| r.status == ProbeStatus::Ok)
        .map(|r| r.id.as_str())
        .collect();
    if ran.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO p_discovery.place_probes (workspace_id, source_kind, source_id, probe)
         SELECT $1, $2, $3, probe FROM UNNEST($4::text[]) AS probe
         ON CONFLICT DO NOTHING",
    )
    .bind(workspace.to_string())
    .bind(kind)
    .bind(id)
    .bind(&ran)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// The fields `discovery.item.*` carry (the topic's allow-list): never an item's facts.
pub(crate) const ITEM_EVENT_FIELDS: &[&str] = &[
    "id",
    "key",
    "kind",
    "name",
    "state",
    "class",
    "source_kind",
    "source_id",
    "scan",
    "changed",
    "first_scan",
    "first_look",
    "quiet",
    "workspace_id",
];

/// The fields `discovery.item.noted` carries: an item event's, plus what it notes (the note's code
/// and level, its `days`, their stage and the stage before, whether it only stepped down, and this
/// plugin's sentence for it). Never an item's facts, never a value of the note but its days.
pub(crate) const NOTED_EVENT_FIELDS: &[&str] = &[
    "id",
    "key",
    "kind",
    "name",
    "state",
    "class",
    "source_kind",
    "source_id",
    "scan",
    "changed",
    "first_scan",
    "first_look",
    "quiet",
    "workspace_id",
    "code",
    "level",
    "days",
    "stage",
    "from_stage",
    "restaged",
    "said",
];

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ever_one_core::WorkspaceId;
    use serde_json::Value;

    use super::{
        adoption_event, adoption_events, decode_cursor, encode_cursor, kind_of, refusal_of,
        scan_event,
    };

    fn adoption(id: &str, name: &str, place: &str) -> Value {
        json!({ "id": id, "item": "dsi_1", "source_kind": "node", "source_id": place,
                "key": format!("container:{name}"), "name": name, "verbs": [], "effect": "none",
                "includes": [], "active": true, "adopted_by": "acc_adopter",
                "released_by": null, "project": "shop", "resource": "res_1" })
    }

    /// An adoption's event carries its team, so a notice of it finds
    /// the team, and who adopted or released it as its actor. Nothing else of the view rides
    /// along that the topic does not list.
    #[test]
    fn an_adoptions_event_carries_its_team_and_its_actor() {
        let ws = WorkspaceId::new();
        let adopted = adoption_event(&adoption("adp_1", "web", "srv_1"), ws);
        assert_eq!(adopted["workspace_id"], json!(ws.to_string()));
        assert_eq!(adopted["actor_id"], json!("acc_adopter"));
        assert_eq!(
            (&adopted["count"], &adopted["what"], &adopted["quiet"]),
            (&json!(1), &json!("web"), &json!(false))
        );
        assert!(adopted.get("project").is_none() && adopted.get("resource").is_none());
        let mut released = adoption("adp_1", "web", "srv_1");
        released["active"] = json!(false);
        released["released_by"] = json!("acc_releaser");
        assert_eq!(
            adoption_event(&released, ws)["actor_id"],
            json!("acc_releaser")
        );
    }

    /// One adopt call tells once per place, naming how many it
    /// adopted there; its other events are quiet.
    #[test]
    fn an_adopt_call_tells_once_per_place() {
        let ws = WorkspaceId::new();
        let views = [
            adoption("adp_1", "web", "srv_1"),
            adoption("adp_2", "cache", "srv_1"),
            adoption("adp_3", "db", "srv_2"),
            adoption("adp_4", "worker", "srv_1"),
        ];
        let told: Vec<(Value, Value, Value)> = adoption_events(&views, ws)
            .into_iter()
            .map(|e| (e["what"].clone(), e["count"].clone(), e["quiet"].clone()))
            .collect();
        assert_eq!(
            told,
            [
                (json!("web and 2 more"), json!(3), json!(false)),
                (json!("cache and 2 more"), json!(3), json!(true)),
                (json!("db"), json!(1), json!(false)),
                (json!("worker and 2 more"), json!(3), json!(true)),
            ]
        );
        let long = "n".repeat(300);
        let pair = [
            adoption("adp_5", &long, "srv_3"),
            adoption("adp_6", "x", "srv_3"),
        ];
        let what = adoption_events(&pair, ws)[0]["what"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(
            what.ends_with(" and 1 more") && what.chars().count() == 80 + 11,
            "{what}"
        );
    }

    /// A scan's event carries its team and is quiet exactly when it
    /// tells no change.
    #[test]
    fn a_scans_event_is_quiet_unless_it_tells_a_change() {
        let ws = WorkspaceId::new();
        let view = json!({ "id": "scn_1", "source_kind": "node", "source_id": "srv_1" });
        let none = scan_event(&view, ws, 0, 0, "info", &[]);
        assert_eq!(none["workspace_id"], json!(ws.to_string()));
        assert_eq!(none["quiet"], json!(true));
        assert_eq!(none["covers"], json!([]));
        let some = scan_event(&view, ws, 60, 260, "warning", &["changed", "gone"]);
        assert_eq!(
            some["covers"],
            json!(["discovery.item.changed", "discovery.item.gone"]),
            "the item events it stands for"
        );
        assert_eq!(
            (
                &some["quiet"],
                &some["untold"],
                &some["severity"],
                &some["events_omitted"]
            ),
            (&json!(false), &json!(260), &json!("warning"), &json!(60))
        );
    }

    /// An item says why the plan would refuse it, with the plan's
    /// own code and words, so a surface offers nothing the plan refuses.
    #[test]
    fn an_item_says_why_it_may_never_be_adopted_in_the_plans_words() {
        let protected = refusal_of("unit", "unit:sshd.service", false, None);
        assert_eq!(protected["reason"], "protected");
        assert_eq!(
            protected["detail"],
            ever_one_discovery_api::admission::PROTECTED
        );
        assert_eq!(
            refusal_of("container", "container:kube-proxy", false, Some("system")),
            json!({ "reason": "part_of_the_system", "detail": "it is a part of the system" })
        );
        assert_eq!(
            refusal_of("container", "container:web-1", true, None)["reason"],
            "managed_by_ever_one"
        );
        // Control: a person's service, and a container named like a host's service, may be.
        assert!(refusal_of("unit", "unit:shop.service", false, None).is_null());
        assert!(refusal_of("container", "container:sshd", false, None).is_null());
    }

    #[test]
    fn an_adoptions_kind_is_read_from_its_key() {
        assert_eq!(kind_of("unit:nginx.service"), "unit");
        assert_eq!(kind_of("k8s.workload:shop/web"), "k8s.workload");
        assert_eq!(kind_of("container:a:b"), "container");
        assert_eq!(kind_of("odd"), "odd");
    }

    #[test]
    fn a_cursor_reads_back_its_position_and_refuses_anything_else() {
        let parts = ["fixture", "box:1", "unit:a b\u{e9}"];
        let cursor = encode_cursor(&parts);
        assert!(cursor.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(decode_cursor(&cursor, 3).unwrap(), parts);
        for bad in ["", "zz", "abc", "\u{e9}\u{e9}", &encode_cursor(&["one"])] {
            assert!(decode_cursor(bad, 3).is_err(), "{bad}");
        }
    }
}
