//! `p_accounts`: connections and their per-hour call budgets, and the views every surface shows.
//!
//! Every query names the workspace: another workspace's connection is not found (404), so
//! existence never leaks across teams. No row and no view holds a credential value: a connection
//! names its backend and its field names only.

use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter};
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

/// The topic every event of a workspace's connected accounts is published on.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("accounts:{workspace}")
}

/// The fields every `accounts.*` event carries (the topic's allow-list).
pub(crate) const EVENT_FIELDS: &[&str] = &["id", "provider", "name", "state", "at"];

/// The event types.
#[cfg(test)]
pub(crate) const EVENTS: &[&str] = &[
    "accounts.connected",
    "accounts.verified",
    "accounts.degraded",
    "accounts.revoked",
    "accounts.disconnected",
    "accounts.erase_failing",
    "accounts.server_adoption_started",
    "accounts.server_adopted",
    "accounts.server_adoption_expired",
    "accounts.server_released",
    "accounts.import_planned",
    "accounts.import_started",
    "accounts.import_applied",
    "accounts.import_failed",
    "accounts.import_discarded",
];

/// Appends one event in the caller's transaction.
pub(crate) async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    connection: &Connection,
) -> Result<(), OneError> {
    let payload = json!({
        "id": connection.id,
        "provider": connection.provider,
        "name": connection.name,
        "state": connection.state,
        "at": ts(Some(OffsetDateTime::now_utc())),
    });
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(topic(workspace), kind, payload),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

/// Appends a `notify.requested` event (the notifications plugin's seam) in the caller's
/// transaction.
pub(crate) async fn notify(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    account: &str,
    title: &str,
    body: &str,
    href: &str,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            topic(workspace),
            "notify.requested",
            json!({ "account_ids": [account], "title": title, "body": body, "href": href,
                    "kind": "accounts.revoked" }),
        ),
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

/// After how many failed erases (one a daily `accounts.prune` pass) a connection shows
/// `credential.erase_failing` and one `accounts.erase_failing` event goes out: three days in a
/// row is past a restart, a deploy or a backend's maintenance window, so the backend needs a
/// person, and a credential is not left in it for more than a few days unnoticed.
pub(crate) const ERASE_FAILING_AFTER: i32 = 3;

/// One connection as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Connection {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) provider: String,
    pub(crate) family: String,
    pub(crate) name: String,
    pub(crate) method: String,
    pub(crate) credential_backend: String,
    pub(crate) credential_fields: Vec<String>,
    pub(crate) credential_erased_at: Option<OffsetDateTime>,
    pub(crate) external_id: String,
    pub(crate) external_name: String,
    pub(crate) kinds_readable: Vec<String>,
    pub(crate) kinds_missing: Vec<String>,
    pub(crate) state: String,
    pub(crate) last_error: Option<String>,
    pub(crate) verified_at: Option<OffsetDateTime>,
    pub(crate) scan_period_minutes: i32,
    pub(crate) not_before: Option<OffsetDateTime>,
    pub(crate) created_by: Option<String>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) updated_at: OffsetDateTime,
    pub(crate) disconnected_by: Option<String>,
    pub(crate) disconnected_at: Option<OffsetDateTime>,
    /// How many times `accounts.prune` failed to erase the credential.
    pub(crate) erase_failures: i32,
}

/// The columns [`Connection::from_row`] reads.
pub(crate) const COLUMNS: &str = "id, workspace_id, provider, family, name, method, \
    credential_backend, credential_fields, credential_erased_at, external_id, external_name, \
    kinds_readable, kinds_missing, state, last_error, verified_at, scan_period_minutes, \
    not_before, created_by, created_at, updated_at, disconnected_by, disconnected_at, \
    erase_failures";

impl Connection {
    pub(crate) fn from_row(r: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            workspace_id: r.try_get("workspace_id")?,
            provider: r.try_get("provider")?,
            family: r.try_get("family")?,
            name: r.try_get("name")?,
            method: r.try_get("method")?,
            credential_backend: r.try_get("credential_backend")?,
            credential_fields: r.try_get("credential_fields")?,
            credential_erased_at: r.try_get("credential_erased_at")?,
            external_id: r.try_get("external_id")?,
            external_name: r.try_get("external_name")?,
            kinds_readable: r.try_get("kinds_readable")?,
            kinds_missing: r.try_get("kinds_missing")?,
            state: r.try_get("state")?,
            last_error: r.try_get("last_error")?,
            verified_at: r.try_get("verified_at")?,
            scan_period_minutes: r.try_get("scan_period_minutes")?,
            not_before: r.try_get("not_before")?,
            created_by: r.try_get("created_by")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
            disconnected_by: r.try_get("disconnected_by")?,
            disconnected_at: r.try_get("disconnected_at")?,
            erase_failures: r.try_get("erase_failures")?,
        })
    }

    /// The workspace, parsed.
    pub(crate) fn workspace(&self) -> Result<WorkspaceId, OneError> {
        self.workspace_id
            .parse()
            .map_err(|_| OneError::internal("a connection's workspace is not an id"))
    }

    /// Whether it can be scanned now: `ok` or `degraded`, and no wait asked for.
    pub(crate) fn online(&self, now: OffsetDateTime) -> bool {
        matches!(self.state.as_str(), "ok" | "degraded") && self.not_before.is_none_or(|t| t <= now)
    }

    /// Whether `accounts.prune` failed to erase the credential [`ERASE_FAILING_AFTER`] times or
    /// more and it is still not erased: an admin must look.
    pub(crate) fn erase_failing(&self) -> bool {
        self.erase_failures >= ERASE_FAILING_AFTER && self.credential_erased_at.is_none()
    }

    /// What every surface shows: never a credential value (there is none here to show).
    pub(crate) fn view(&self) -> Value {
        json!({
            "id": self.id,
            "provider": self.provider,
            "source_kind": ever_one_account_api::source_kind_of(&self.provider),
            "family": self.family,
            "name": self.name,
            "method": self.method,
            "credential": {
                "backend": self.credential_backend,
                "fields": self.credential_fields,
                "erased_at": ts(self.credential_erased_at),
                "erase_failures": self.erase_failures,
                "erase_failing": self.erase_failing(),
            },
            "external_id": self.external_id,
            "external_name": self.external_name,
            "kinds_readable": self.kinds_readable,
            "kinds_missing": self.kinds_missing,
            "state": self.state,
            "last_error": self.last_error,
            "verified_at": ts(self.verified_at),
            "scan_period_minutes": self.scan_period_minutes,
            "not_before": ts(self.not_before),
            "created_by": self.created_by,
            "created_at": ts(Some(self.created_at)),
            "updated_at": ts(Some(self.updated_at)),
            "disconnected_by": self.disconnected_by,
            "disconnected_at": ts(self.disconnected_at),
        })
    }
}

/// The connection `id` of `workspace` (any state).
pub(crate) async fn connection(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Connection>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.connections WHERE workspace_id = $1 AND id = $2"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.as_ref()
        .map(Connection::from_row)
        .transpose()
        .map_err(pg)
}

/// [`connection`] under a share lock, for the rest of `tx`: a disconnect or a revocation (each an
/// `UPDATE` of the row) waits for `tx` to end, and one that committed first is what this reads.
pub(crate) async fn connection_shared(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Connection>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.connections WHERE workspace_id = $1 AND id = $2 \
         FOR SHARE"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    row.as_ref()
        .map(Connection::from_row)
        .transpose()
        .map_err(pg)
}

/// A filter of [`connections`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Filter {
    pub(crate) provider: Option<String>,
    pub(crate) state: Option<String>,
    /// Disconnected connections too.
    pub(crate) all: bool,
    pub(crate) cursor: Option<String>,
    pub(crate) limit: i64,
}

/// A page of the workspace's connections, newest first, and the next page's cursor. A pending
/// one is not listed, nor a disconnected one without `all`, unless its credential could not be
/// erased [`ERASE_FAILING_AFTER`] times (`credential.erase_failing`: an admin must see it).
pub(crate) async fn connections(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    filter: &Filter,
) -> Result<(Vec<Connection>, Option<String>), OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.connections
          WHERE workspace_id = $1
            AND ((state <> 'pending'
                  AND ($4 OR state <> 'disconnected' OR $3::text = 'disconnected'))
                 OR (erase_failures >= $7 AND credential_erased_at IS NULL))
            AND ($2::text IS NULL OR provider = $2)
            AND ($3::text IS NULL OR state = $3)
            AND ($5::text IS NULL OR id < $5)
          ORDER BY id DESC
          LIMIT $6"
    )))
    .bind(workspace.to_string())
    .bind(&filter.provider)
    .bind(&filter.state)
    .bind(filter.all)
    .bind(&filter.cursor)
    .bind(filter.limit + 1)
    .bind(ERASE_FAILING_AFTER)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut out = rows
        .iter()
        .map(Connection::from_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(pg)?;
    let next = if out.len() > usize::try_from(filter.limit).unwrap_or(usize::MAX) {
        out.pop();
        out.last().map(|c| c.id.clone())
    } else {
        None
    };
    Ok((out, next))
}

/// The connections of `provider` that `workspace` has and that are places to scan (neither
/// pending nor disconnected).
pub(crate) async fn places(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    provider: &str,
) -> Result<Vec<Connection>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.connections
          WHERE workspace_id = $1 AND provider = $2
            AND state NOT IN ('pending', 'disconnected')
          ORDER BY id"
    )))
    .bind(workspace.to_string())
    .bind(provider)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(Connection::from_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(pg)
}

/// Requests spent by one check or page, including any membership lookup.
pub(crate) fn read_cost(provider: &dyn ever_one_account_api::AccountProvider) -> i32 {
    i32::try_from(provider.read_cost().max(1)).unwrap_or(i32::MAX)
}

pub(crate) fn inventory_read_cost(
    provider: &dyn ever_one_account_api::AccountProvider,
    kind: &str,
    page: Option<&str>,
) -> i32 {
    i32::try_from(provider.inventory_read_cost(kind, page).max(1)).unwrap_or(i32::MAX)
}

/// The calls a connection may make in an hour on its own (scans and the nightly verification):
/// half the provider's hourly rate, at least one.
pub(crate) fn hourly_limit(provider: &dyn ever_one_account_api::AccountProvider) -> i32 {
    i32::try_from(provider.rate_budget().per_hour / 2)
        .unwrap_or(i32::MAX)
        .max(1)
}

/// Spends `calls` of the connection's budget for the current hour, if the hour's total stays at
/// or under `limit`; answers whether it did.
pub(crate) async fn spend(
    pool: &sqlx::PgPool,
    connection: &str,
    calls: i32,
    limit: i32,
) -> Result<bool, OneError> {
    let spent: Option<i32> = sqlx::query_scalar(
        "INSERT INTO p_accounts.budgets (connection_id, hour, calls)
         SELECT $1, date_trunc('hour', now()), $2 WHERE $2 <= $3
         ON CONFLICT (connection_id, hour) DO UPDATE SET calls = budgets.calls + EXCLUDED.calls
          WHERE budgets.calls + EXCLUDED.calls <= $3
         RETURNING calls",
    )
    .bind(connection)
    .bind(calls)
    .bind(limit)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(spent.is_some())
}

/// Adds `calls` to the connection's count for the current hour, whatever the budget (calls a
/// provider already made).
pub(crate) async fn count(
    pool: &sqlx::PgPool,
    connection: &str,
    calls: i32,
) -> Result<(), OneError> {
    if calls <= 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO p_accounts.budgets (connection_id, hour, calls)
         VALUES ($1, date_trunc('hour', now()), $2)
         ON CONFLICT (connection_id, hour) DO UPDATE SET calls = budgets.calls + EXCLUDED.calls",
    )
    .bind(connection)
    .bind(calls)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// The calls counted for the connection in the current hour.
pub(crate) async fn spent(pool: &sqlx::PgPool, connection: &str) -> Result<i32, OneError> {
    let calls: Option<i32> = sqlx::query_scalar(
        "SELECT calls FROM p_accounts.budgets
          WHERE connection_id = $1 AND hour = date_trunc('hour', now())",
    )
    .bind(connection)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(calls.unwrap_or(0))
}
