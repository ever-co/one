//! Adopting a server found in a connected account (spec 081 decision 7, plan §5.4).
//!
//! `accounts.adopt_server` takes a `cloud.server` the account holds, by its found item or by its
//! connection and native id, and makes it a node of the workspace. Its steps, in this code's
//! order:
//!
//! 1. a live link for the same machine answers `409 already_adopted`, naming it and, while it
//!    waits for its agent, how to finish it (a new token, or the SSH bootstrap). The machine is the
//!    same through every connection of this workspace to the same provider account (an account
//!    disconnected and connected again is one account); another workspace's links are its own and
//!    never read. Whether a machine is adopted, and which server it is, is read from the links
//!    table only: never from a label (anyone who may change a server's labels can set one) nor from
//!    a server's provider reference (a caller sets it). A live link whose server was removed (its
//!    node target is gone from the workspace, as `compute` says through the target directory) is
//!    `released` first, and the adoption goes on as a new one; when `compute` cannot say, the link
//!    stays and the answer (`compute_unavailable`) says to try again;
//! 2. the connection's wait (`not_before`, which a provider asked for) and its hourly budget (half
//!    the provider's rate, shared with scans): a refusal (`provider_unavailable`, `budget_spent`)
//!    makes no provider call and says when to try again;
//! 3. the provider describes the machine afresh: it must exist, and have a public address for the
//!    SSH path, its IPv4 address else its IPv6 one (or `ssh.host`);
//! 4. under a lock on the machine, held to the link's commit (two adopts of it, through one
//!    connection or two of the account, take turns), `compute.servers.create` makes a `byo` server
//!    that names the machine (`provider`, `provider_ref`, the account in its labels) with the
//!    request key `acc_…:adopt:<native id>`, so a retry makes no second server. `compute` refuses
//!    a machine that is already one of the workspace's servers the platform made (`cloud` or
//!    `managed`, the same provider and reference), naming it. The input is made from stable facts
//!    only (the connection, the machine's id, the provider, and the name the person gave or one
//!    made from the provider and the id, never the machine's name at its provider, which can change
//!    between two tries): every try of one adoption sends the same input, or `compute` would
//!    refuse the key. Being `byo`, removing it never calls the provider (A-H60-4);
//! 5. one transaction writes the link (`p_accounts.server_links`, `asl_…`), its event
//!    `accounts.server_adoption_started` and an audit row, and starts the program
//!    `accounts.adopt_watch`;
//! 6. `connect`: the answer carries the install command, once (never stored). A repeat (a try
//!    that stopped between the server and its link) answers a new token only while the server's
//!    agent has never linked (`compute.servers.token.rotate` with `unless_linked_before`, which
//!    `compute` judges under the server's row lock): an agent that linked once keeps its own token,
//!    and `next` says so instead. `ssh`: `compute.servers.ssh.set` (compute seals the key; this
//!    plugin keeps nothing of it; the expected host key, a jump host and `keep_key` pass through,
//!    and without a host key the answer's `warning` says the first one the machine presents is
//!    trusted) then `compute.servers.bootstrap`, whose program goes on the link (`bootstrapping`).
//!
//! **`accounts.adopt_watch`** (labels `wait`, `join`, `scan`, `expire`, `forget`): every 15
//! seconds `wait` asks the target directory whether the server's agent is linked; for `ssh` it
//! also reads how the bootstrap program ended. Linked → `join` (the link `joined`, its target,
//! event `accounts.server_adopted`, an audit row), then, once that is committed, `scan` (a scan of
//! the account, so the item carries `one_node`). A failed bootstrap, or 24 hours without a link →
//! `expire` (the link `expired`, event `accounts.server_adoption_expired`; the server stays for the
//! person to remove). After either, for `ssh`, `forget` has `compute` forget the uploaded key
//! (`compute.servers.ssh.forget_key`), unless the person asked to keep it (`ssh.keep_key`): once
//! the bootstrap program has ended, since its last step (`remove_key`, after the agent linked)
//! connects with that key; it looks again every 15 seconds. `compute` itself keeps the key while
//! any bootstrap of the server runs (one the link does not name too) and answers a conflict: the
//! watch asks again every 15 seconds until `until`, then ends with the key kept.
//!
//! **Release**: a live link whose server was removed is `released` (event
//! `accounts.server_released` and an audit row, in the transaction of the change) when `compute`
//! announces its target changed (`compute.targets_changed`, consumed by [`TargetsChanged`]), when a
//! scan reports the account (the item then names no server), or when the machine is adopted again.
//!
//! The link is seen through [`ever_one_deploy_api::workload_target::TargetDirectory::link`]: the
//! agent's link held by this process (a link held by another replica is not seen: links are not
//! routed between replicas; the deadline then expires the link and the server stays).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_account_api::kinds;
use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_plugin_api::ActionContext;
use ever_one_programs::{Flow, Program, Spec, StartOptions, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::errors::{self, Reason};
use crate::store::{self, Connection, pg, ts};
use crate::{Deps, connect, ids};

/// The program that follows an adopted server until its agent links.
pub(crate) const WATCH: &str = "accounts.adopt_watch";
/// How often `wait` looks.
const WAIT_EVERY: Duration = Duration::from_secs(15);
/// How long a link waits for its agent (the bootstrap's own hard deadline is the same).
const WAIT_AT_MOST: Duration = Duration::from_hours(24);
/// How long a provider may take to describe the machine.
const DESCRIBE_WITHIN: Duration = Duration::from_secs(20);
/// What a repeat answers in `next`, instead of a token, for a server whose agent has linked
/// before.
const LINKED_BEFORE: &str = "this server's agent has linked before with its own token, which \
     still works: no new token is issued (a new one would cut that agent off). Start the agent \
     again on the machine; if its token is lost, `compute.servers.token.rotate` with this server \
     issues a new one and stops the old";
/// What an SSH adoption without an expected host key answers in `warning`.
const FIRST_HOST_KEY: &str = "no `ssh.host_key` was given: the first host key the machine \
     presents is trusted, and pinned for later connections. Give its fingerprint (`SHA256:…`, as \
     `ssh-keygen -l` prints it on the machine) to have it checked instead";

// ── Links ────────────────────────────────────────────────────────────────────────────────────

/// One adopted server's link, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) id: String,
    pub(crate) connection_id: String,
    pub(crate) item_key: String,
    pub(crate) native_id: String,
    pub(crate) server_id: Option<String>,
    pub(crate) target_id: Option<String>,
    pub(crate) method: String,
    pub(crate) program_id: Option<String>,
    pub(crate) state: String,
    pub(crate) created_by: Option<String>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) joined_at: Option<OffsetDateTime>,
    pub(crate) released_at: Option<OffsetDateTime>,
}

const COLUMNS: &str = "id, connection_id, item_key, native_id, server_id, target_id, method, \
                       program_id, state, created_by, created_at, joined_at, released_at";

fn link_of(r: &sqlx::postgres::PgRow) -> Result<Link, sqlx::Error> {
    Ok(Link {
        id: r.try_get("id")?,
        connection_id: r.try_get("connection_id")?,
        item_key: r.try_get("item_key")?,
        native_id: r.try_get("native_id")?,
        server_id: r.try_get("server_id")?,
        target_id: r.try_get("target_id")?,
        method: r.try_get("method")?,
        program_id: r.try_get("program_id")?,
        state: r.try_get("state")?,
        created_by: r.try_get("created_by")?,
        created_at: r.try_get("created_at")?,
        joined_at: r.try_get("joined_at")?,
        released_at: r.try_get("released_at")?,
    })
}

impl Link {
    /// What every surface shows.
    pub(crate) fn view(&self) -> Value {
        json!({
            "id": self.id,
            "connection": self.connection_id,
            "item_key": self.item_key,
            "native_id": self.native_id,
            "server": self.server_id,
            "target": self.target_id,
            "method": self.method,
            "program": self.program_id,
            "state": self.state,
            "created_by": self.created_by,
            "created_at": ts(Some(self.created_at)),
            "joined_at": ts(self.joined_at),
            "released_at": ts(self.released_at),
        })
    }
}

/// The link `id` of `workspace`.
///
/// # Errors
/// Storage.
pub(crate) async fn link(
    conn: &mut sqlx::PgConnection,
    workspace: &str,
    id: &str,
) -> Result<Option<Link>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.server_links WHERE id = $1 AND workspace_id = $2"
    )))
    .bind(id)
    .bind(workspace)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .map(|r| link_of(&r))
    .transpose()
    .map_err(pg)
}

/// The live links (not expired, not released) of a machine, oldest first: through
/// `connection`, or through any other connection of `workspace` to the same provider account
/// (an account connected twice holds its machine once). Another workspace's
/// links are its own: never read here.
async fn live(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    connection: &Connection,
    native_id: &str,
) -> Result<Vec<Link>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.server_links
          WHERE workspace_id = $1 AND native_id = $2 AND state NOT IN ('expired', 'released')
            AND (connection_id = $3 OR connection_id IN (
                 SELECT c.id FROM p_accounts.connections c
                  WHERE c.workspace_id = $1 AND c.provider = $4
                    AND c.external_id <> '' AND c.external_id = $5))
          ORDER BY created_at, id"
    )))
    .bind(workspace.to_string())
    .bind(native_id)
    .bind(&connection.id)
    .bind(&connection.provider)
    .bind(&connection.external_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(link_of)
        .collect::<Result<Vec<_>, _>>()
        .map_err(pg)
}

/// Locks the machine for the caller's transaction: two adopts of it, through one connection or
/// two of the same account, take turns from the live-link check to the link's commit.
async fn lock_machine(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    connection: &Connection,
    native_id: &str,
) -> Result<(), OneError> {
    let account = if connection.external_id.is_empty() {
        &connection.id
    } else {
        &connection.external_id
    };
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "accounts:adopt:{workspace}:{}:{account}:{native_id}",
            connection.provider
        ))
        .execute(&mut *tx)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// Whether the server of `link` is gone: its node target no longer exists in `workspace`, as
/// `compute` holds it (read through the target directory, the contract between the two; a
/// server's target is removed with it). An error is never "gone": the caller keeps the link and
/// says to try again (`compute_unavailable`).
async fn gone(deps: &Deps, workspace: WorkspaceId, link: &Link) -> Result<bool, OneError> {
    let (Some(directory), Some(target)) = (&deps.targets, &link.target_id) else {
        return Ok(false);
    };
    if !directory.is_installed() {
        return Ok(false);
    }
    match directory.resolve(target).await {
        Ok(Some(row)) => Ok(row.workspace != Some(workspace)),
        Ok(None) => Ok(true),
        Err(e) => {
            tracing::warn!(link = %link.id, error = %e,
                "accounts: whether an adopted server still exists could not be read");
            Err(errors::refuse(
                Reason::ComputeUnavailable,
                "whether the adopted server still exists could not be read from `compute`: try again",
            ))
        }
    }
}

/// Releases the live link `id` of `workspace` in the caller's transaction: `released`, its event
/// `accounts.server_released` and an audit row. Answers whether this
/// call released it (a link already expired or released is left as it is).
async fn release(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<bool, OneError> {
    let row = sqlx::query(
        "UPDATE p_accounts.server_links l SET state = 'released', released_at = now()
           FROM p_accounts.connections c
          WHERE l.id = $1 AND l.workspace_id = $2 AND c.id = l.connection_id
            AND l.state NOT IN ('expired', 'released')
         RETURNING c.provider, l.native_id, l.server_id",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(false);
    };
    let provider: String = row.try_get("provider").map_err(pg)?;
    let native_id: String = row.try_get("native_id").map_err(pg)?;
    let server: Option<String> = row.try_get("server_id").map_err(pg)?;
    announce(
        tx,
        workspace,
        "accounts.server_released",
        id,
        &provider,
        &native_id,
        "released",
    )
    .await?;
    store::audit(
        tx,
        &Principal::System,
        workspace,
        "accounts.adoption_released",
        id,
        json!({ "server": server, "why": "the server was removed" }),
    )
    .await?;
    Ok(true)
}

/// Whether `link` is still live: one whose server is gone is released here (its own
/// transaction) and answers `false`.
///
/// # Errors
/// `compute_unavailable` when `compute` cannot say; storage.
async fn settle(deps: &Deps, workspace: WorkspaceId, link: &Link) -> Result<bool, OneError> {
    if !gone(deps, workspace, link).await? {
        return Ok(true);
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    release(&mut tx, workspace, &link.id).await?;
    tx.commit().await.map_err(pg)?;
    Ok(false)
}

/// The consumer of `compute`'s target announcements
/// ([`ever_one_deploy_api::workload_target::TARGETS_CHANGED`]): a live link whose server was
/// removed is released at once. An error (`compute` unable to say) leaves the event to retry.
pub(crate) struct TargetsChanged(pub(crate) Deps);

#[async_trait]
impl ever_one_plugin_api::EventConsumer for TargetsChanged {
    fn name(&self) -> &'static str {
        "accounts.targets_changed"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == ever_one_deploy_api::workload_target::TARGETS_CHANGED
    }

    async fn handle(&self, event: &ever_one_core::Event) -> Result<(), OneError> {
        let Some(workspace) = event
            .topic
            .split(':')
            .nth(1)
            .and_then(|ws| ws.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let Some(target) = event.data.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        let deps = &self.0;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM p_accounts.server_links
              WHERE workspace_id = $1 AND target_id = $2 AND state NOT IN ('expired', 'released')"
        )))
        .bind(workspace.to_string())
        .bind(target)
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
        for row in &rows {
            let link = link_of(row).map_err(pg)?;
            settle(deps, workspace, &link).await?;
        }
        Ok(())
    }
}

/// The workspace's links, newest first, `limit` of them after `cursor` (a link's id).
///
/// # Errors
/// Storage.
pub(crate) async fn links(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    connection: Option<&str>,
    state: Option<&str>,
    cursor: Option<&str>,
    limit: i64,
) -> Result<(Vec<Link>, Option<String>), OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.server_links
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR connection_id = $2)
            AND ($3::text IS NULL OR state = $3)
            AND ($4::text IS NULL OR id < $4)
          ORDER BY id DESC LIMIT $5"
    )))
    .bind(workspace.to_string())
    .bind(connection)
    .bind(state)
    .bind(cursor)
    .bind(limit + 1)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut links = rows
        .iter()
        .map(link_of)
        .collect::<Result<Vec<_>, _>>()
        .map_err(pg)?;
    let next = if links.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
        links.pop();
        links.last().map(|l| l.id.clone())
    } else {
        None
    };
    Ok((links, next))
}

/// The joined servers of `connection`: item key → server id (what a scan's items carry as
/// `one_node`). A joined link whose server was removed is released here and names nothing; when
/// `compute` cannot say, the link stays as it is.
///
/// # Errors
/// Storage.
pub(crate) async fn joined(
    deps: &Deps,
    connection: &Connection,
) -> Result<std::collections::BTreeMap<String, String>, OneError> {
    let workspace = connection.workspace()?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.server_links
          WHERE connection_id = $1 AND state = 'joined' AND server_id IS NOT NULL"
    )))
    .bind(&connection.id)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut out = std::collections::BTreeMap::new();
    for row in &rows {
        let link = link_of(row).map_err(pg)?;
        let live = settle(deps, workspace, &link).await.unwrap_or_else(|e| {
            tracing::warn!(link = %link.id, error = %e,
                "accounts: an adopted server's link stays until compute can say it is gone");
            true
        });
        if live && let Some(server) = link.server_id {
            out.insert(link.item_key, server);
        }
    }
    Ok(out)
}

/// Appends a link's event in the caller's transaction (the topic's fields: `id`, `provider`,
/// `name`, `state`, `at`).
async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    link: &str,
    provider: &str,
    name: &str,
    state: &str,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            store::topic(workspace),
            kind,
            json!({ "id": link, "provider": provider, "name": name, "state": state,
                    "at": ts(Some(OffsetDateTime::now_utc())) }),
        ),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

// ── accounts.adopt_server ────────────────────────────────────────────────────────────────────

/// The steps of an adoption, each one's effects written before the next starts: where a test
/// stops one as if the process died there (the `testing` feature's `crate::crash`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The provider described the machine (nothing is written yet).
    Described,
    /// `compute` made the server.
    Created,
    /// The link, its event and audit row, and the watch are committed.
    Linked,
    /// SSH path: `compute.servers.ssh.set` answered (the bootstrap is not started).
    SshSet,
}

impl Step {
    /// The step's name, as a test arms it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Described => "described",
            Self::Created => "created",
            Self::Linked => "linked",
            Self::SshSet => "ssh_set",
        }
    }
}

/// The adoptions a test stops: (connection, step name), each used once.
#[cfg(feature = "testing")]
static ARMED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// The next adoption of a machine of `connection` stops after the step named `step`.
#[cfg(feature = "testing")]
pub(crate) fn arm(connection: &str, step: &str) {
    ARMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((connection.to_owned(), step.to_owned()));
}

/// Whether the adoption stops after `step` here (only ever in tests; disarms it).
fn stopped(connection: &str, step: Step) -> bool {
    #[cfg(feature = "testing")]
    {
        let mut armed = ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = armed
            .iter()
            .position(|(c, s)| c == connection && s == step.name());
        at.map(|i| armed.remove(i)).is_some()
    }
    #[cfg(not(feature = "testing"))]
    {
        let _ = (connection, step);
        false
    }
}

/// The error of an adoption a test stopped.
fn crashed(step: Step) -> OneError {
    OneError::internal(format!(
        "the adoption stopped after `{}` (a test's crash)",
        step.name()
    ))
}

/// How One reaches the machine for the SSH path. No `Debug`: it holds a private key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ssh {
    user: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    host: Option<String>,
    private_key: String,
    /// The host key the machine must present (`SHA256:…`); without one the first key it presents
    /// is trusted, and pinned.
    #[serde(default)]
    host_key: Option<String>,
    /// One jump host, reached first with the same key (`compute` checks its shape).
    #[serde(default)]
    jump: Option<Value>,
    /// Keep the uploaded key in `compute` after the adoption joins or expires (by default the
    /// watch has it forgotten then).
    #[serde(default)]
    keep_key: bool,
}

/// The action's input. No `Debug`: it may hold a private key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AdoptInput {
    #[serde(default)]
    item: Option<String>,
    #[serde(default)]
    connection: Option<String>,
    #[serde(default)]
    native_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    method: String,
    #[serde(default)]
    ssh: Option<Ssh>,
}

/// A name a server may have (`compute`'s rule: 1–63 of `a-z0-9-`, not starting or ending with
/// `-`), made from `name` (`server-<id>` when nothing of it is left).
pub(crate) fn server_name(name: &str, native_id: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(63).collect();
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() {
        let id: String = native_id
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .take(50)
            .collect();
        format!("server-{id}").trim_end_matches('-').to_owned()
    } else {
        out
    }
}

/// The server's name when the person gives none: from stable facts only, the provider and the
/// machine's id there (`digitalocean-4242`). Not the machine's name at its provider: it can
/// change between two tries of one adoption, and `compute` would refuse the request key then.
pub(crate) fn default_name(provider: &str, native_id: &str) -> String {
    server_name(&format!("{provider}-{native_id}"), native_id)
}

/// What an adoption sends `compute.servers.create`: the same on every try of one adoption, being
/// made from stable facts only (the connection, its provider, the machine's id, and the name the
/// person gave or [`default_name`]).
pub(crate) fn create_input(
    connection: &str,
    provider: &str,
    native_id: &str,
    name: Option<&str>,
) -> Value {
    let mut labels = serde_json::Map::new();
    labels.insert("one.ever.co/account".into(), json!(connection));
    if label_value(native_id) {
        labels.insert("one.ever.co/provider-ref".into(), json!(native_id));
    }
    json!({
        "name": name.map_or_else(|| default_name(provider, native_id), str::to_owned),
        "kind": "byo",
        "provider": provider,
        "provider_ref": native_id,
        "labels": labels,
        "request_key": format!("{connection}:adopt:{native_id}"),
    })
}

/// The address the SSH path reaches a machine at when `ssh.host` is not given: its `ipv4`, else
/// its `ipv6`, the public addresses the account contract's `cloud.server` facts name, as the
/// console fills in the host. Never `private_ipv4`: it is not reachable from
/// here. A blank fact is none.
fn public_address(facts: &std::collections::BTreeMap<String, Value>) -> Option<String> {
    ["ipv4", "ipv6"].into_iter().find_map(|fact| {
        facts
            .get(fact)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|address| !address.is_empty())
            .map(str::to_owned)
    })
}

/// A label value `compute` takes (up to 63 of `A-Za-z0-9._-`, starting and ending with a letter
/// or digit); the native id goes on the server's `provider_ref` either way.
fn label_value(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 63
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.ends_with(|c: char| c.is_ascii_alphanumeric())
}

/// The connection and native id an input names: a found item (`dsi_…`) through discovery, as the
/// person, or the two given.
async fn named(
    deps: &Deps,
    cx: &ActionContext,
    input: &AdoptInput,
) -> Result<(Connection, String), OneError> {
    let (connection, native_id) = match (&input.item, &input.connection, &input.native_id) {
        (Some(item), None, None) => {
            let found = ever_one_plugin_api::actions::invoke(
                &deps.actions,
                &deps.tenancy,
                cx,
                "discovery.items.get",
                json!({ "item": item }),
            )
            .await?;
            let source = found["source_id"].as_str().unwrap_or_default();
            let key = found["key"].as_str().unwrap_or_default();
            let native = key
                .strip_prefix(kinds::SERVER)
                .and_then(|rest| rest.strip_prefix(':'));
            match native {
                Some(native) if ids::valid(source, ids::CONNECTION) => {
                    (source.to_owned(), native.to_owned())
                }
                _ => {
                    return Err(errors::refuse(
                        Reason::NotAdoptable,
                        "only a server found in a connected account is adopted here",
                    ));
                }
            }
        }
        (None, Some(connection), Some(native)) => (connection.clone(), native.clone()),
        _ => {
            return Err(errors::invalid(
                "name the server by `item`, or by `connection` and `native_id`",
            ));
        }
    };
    let connection = connect::found(deps, cx.workspace, &connection).await?;
    match connection.state.as_str() {
        "disconnected" => Err(errors::refuse(
            Reason::Disconnected,
            "the connection was disconnected",
        )),
        "revoked" => Err(errors::refuse(
            Reason::Revoked,
            "the provider refused this connection's credential: verify it again, or connect the account again",
        )),
        _ => Ok((connection, native_id)),
    }
}

/// `accounts.adopt_server` (plan §5.4; the steps of the module's note, in their order).
///
/// # Errors
/// Invalid input, the connection or the machine not found, a live link already
/// (`already_adopted`, naming it), the connection's wait or budget (`provider_unavailable`,
/// `budget_spent`), `compute` unable to say whether an adopted server still exists
/// (`compute_unavailable`), the provider or `compute` refusing.
#[allow(
    clippy::too_many_lines,
    reason = "the adoption's six steps, one after another"
)]
pub(crate) async fn adopt(
    deps: &Deps,
    cx: &ActionContext,
    input: AdoptInput,
) -> Result<Value, OneError> {
    let ssh = match (input.method.as_str(), &input.ssh) {
        ("connect", None) => None,
        ("ssh", Some(ssh)) => Some(ssh),
        ("connect", Some(_)) => {
            return Err(errors::invalid("`ssh` goes with `method: ssh`"));
        }
        ("ssh", None) => {
            return Err(errors::invalid(
                "`method: ssh` needs `ssh` (user, key, and host or the machine's address)",
            ));
        }
        _ => return Err(errors::invalid("`method` is `connect` or `ssh`")),
    };
    let starter = deps
        .starter
        .clone()
        .ok_or_else(|| OneError::NotConfigured("programs are not running here".into()))?;
    let (connection, native_id) = named(deps, cx, &input).await?;
    let provider = deps.providers.get(&connection.provider).ok_or_else(|| {
        errors::refuse(
            Reason::ProviderUnavailable,
            &format!("the `{}` provider is not installed", connection.provider),
        )
    })?;
    // 1 first, so a second adopt makes no provider call: a live link answers 409 with itself,
    // unless its server was removed (then it is released, and this adoption is a new one).
    let found = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        live(&mut conn, cx.workspace, &connection, &native_id).await?
    };
    for existing in found {
        if settle(deps, cx.workspace, &existing).await? {
            return Err(already(&existing));
        }
    }
    // 2. The connection's wait and its hourly budget, before the provider is called.
    keep_to_budget(deps, &connection, provider.as_ref()).await?;
    // 3. The machine, described afresh (its call was spent from the budget).
    let credential = connect::open(deps, &connection).await?;
    let described = provider
        .describe(
            &connect::cx(cx.workspace, &connection.id, &credential, DESCRIBE_WITHIN),
            kinds::SERVER,
            &native_id,
            false,
        )
        .await
        // A provider's message is cleaned of the credential's values while it is still here.
        .map_err(|e| {
            let clean = credential.redact(&e.to_string());
            (e, clean)
        });
    drop(credential);
    let object = match described {
        Ok(d) => d.object,
        Err((ever_one_account_api::AccountError::NotFound, _)) => {
            return Err(OneError::not_found(format!(
                "server `{native_id}` in connection `{}`",
                connection.id
            )));
        }
        Err((e, clean)) => return Err(errors::from_provider(&e, &clean)),
    };
    if stopped(&connection.id, Step::Described) {
        return Err(crashed(Step::Described));
    }
    let address = public_address(&object.facts);
    let host = match ssh {
        Some(ssh) => match ssh.host.clone().or(address) {
            Some(host) => Some(host),
            None => {
                return Err(errors::refuse(
                    Reason::NotAdoptable,
                    "the server has no public address: give `ssh.host`, or adopt it with `method: connect`",
                ));
            }
        },
        None => None,
    };
    // 4. Under the machine's lock to the link's commit: the server, once per machine whatever
    // happens next (the same input on every try).
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    lock_machine(&mut tx, cx.workspace, &connection, &native_id).await?;
    if let Some(existing) = live(&mut tx, cx.workspace, &connection, &native_id)
        .await?
        .into_iter()
        .next()
    {
        // Another adopt of the machine, through this connection or another of the account,
        // linked it meanwhile.
        return Err(already(&existing));
    }
    let wanted = create_input(
        &connection.id,
        &connection.provider,
        &native_id,
        input.name.as_deref(),
    );
    let name = wanted["name"].as_str().unwrap_or_default().to_owned();
    let created = ever_one_plugin_api::actions::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "compute.servers.create",
        wanted,
    )
    .await?;
    let server = created["id"].as_str().unwrap_or_default().to_owned();
    let target = created["target"].as_str().unwrap_or_default().to_owned();
    if server.is_empty() || target.is_empty() {
        return Err(OneError::internal("compute answered no server"));
    }
    if stopped(&connection.id, Step::Created) {
        return Err(crashed(Step::Created));
    }
    // 5. The link, its event and audit row, and the program, together.
    let id = ids::server_link();
    let method = if ssh.is_some() { "ssh" } else { "connect" };
    let state = WatchState {
        link: id.clone(),
        connection: connection.id.clone(),
        provider: connection.provider.clone(),
        name: name.clone(),
        server: server.clone(),
        target: target.clone(),
        method: method.to_owned(),
        keep_key: ssh.is_some_and(|s| s.keep_key),
        until: (OffsetDateTime::now_utc() + WAIT_AT_MOST).unix_timestamp(),
    };
    let inserted = sqlx::query(
        "INSERT INTO p_accounts.server_links
             (id, workspace_id, connection_id, item_key, native_id, server_id, target_id, method,
              created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(cx.workspace.to_string())
    .bind(&connection.id)
    .bind(ever_one_discovery_api::inventory::key_of(
        kinds::SERVER,
        &native_id,
    ))
    .bind(&native_id)
    .bind(&server)
    .bind(&target)
    .bind(method)
    .bind(cx.principal.account().map(|a| a.to_string()))
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if inserted == 0 {
        // Another adopt of the same machine won the race: its link is the answer.
        drop(tx);
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        return match live(&mut conn, cx.workspace, &connection, &native_id)
            .await?
            .into_iter()
            .next()
        {
            Some(existing) => Err(already(&existing)),
            None => Err(OneError::conflict("the server is being adopted: try again")),
        };
    }
    let program = starter
        .start::<AdoptWatch>(
            &mut tx,
            Some(&id),
            &state,
            StartOptions {
                workspace: Some(cx.workspace),
                created_by: cx.principal.account().map(|a| a.to_string()),
                on_conflict: None,
            },
        )
        .await?
        .id;
    announce(
        &mut tx,
        cx.workspace,
        "accounts.server_adoption_started",
        &id,
        &connection.provider,
        &name,
        "waiting_link",
    )
    .await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "accounts.adopt_server",
        &id,
        json!({ "connection": connection.id, "native_id": native_id, "server": server,
                "method": method, "watch": program.to_string() }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    if stopped(&connection.id, Step::Linked) {
        return Err(crashed(Step::Linked));
    }
    // 6. The install command once, or the SSH bootstrap.
    let repeated = created["repeated"] == json!(true);
    let mut next = Value::Null;
    let (token, install) = match (ssh, host) {
        (Some(ssh), Some(host)) => {
            if let Err(e) = set_ssh(deps, cx, &server, ssh, &host).await {
                expire_now(deps, cx, &id, &connection.provider, &name).await;
                return Err(e);
            }
            if stopped(&connection.id, Step::SshSet) {
                return Err(crashed(Step::SshSet));
            }
            if let Err(e) = bootstrap(deps, cx, &id, &server).await {
                expire_now(deps, cx, &id, &connection.provider, &name).await;
                return Err(e);
            }
            (Value::Null, Value::Null)
        }
        // A repeat answers no token (the first answer was lost when a try stopped between the
        // server and its link): a new one only while the server's agent has never linked, which
        // `compute` judges under the server's row lock. An agent that linked once keeps its own
        // token, which a rotate would cut off.
        _ if repeated => {
            let issued = ever_one_plugin_api::actions::invoke(
                &deps.actions,
                &deps.tenancy,
                cx,
                "compute.servers.token.rotate",
                json!({ "server": server, "unless_linked_before": true }),
            )
            .await?;
            if issued["rotated"] == json!(true) {
                (issued["token"].clone(), issued["install"].clone())
            } else {
                next = json!(LINKED_BEFORE);
                (Value::Null, Value::Null)
            }
        }
        // The server's token and its install command, shown once (`compute` keeps a hash only).
        _ => (created["token"].clone(), created["install"].clone()),
    };
    let warning = ssh.filter(|s| s.host_key.is_none()).map(|_| FIRST_HOST_KEY);
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let view = link(&mut conn, &cx.workspace.to_string(), &id)
        .await?
        .map_or(Value::Null, |l| l.view());
    Ok(
        json!({ "adoption": view, "server": server, "target": target,
               "token": token, "install": install, "repeated": created["repeated"],
               "next": next, "warning": warning }),
    )
}

/// The connection's wait and its hourly budget, kept before a provider call as scans keep them: a
/// wait a provider asked for (`not_before`) answers `provider_unavailable`, a spent budget
/// `budget_spent`, each saying when to try again, and neither calls the provider. The call is spent
/// from the budget here. An import's `describe` keeps it too.
pub(crate) async fn keep_to_budget(
    deps: &Deps,
    connection: &Connection,
    provider: &dyn ever_one_account_api::AccountProvider,
) -> Result<(), OneError> {
    let now = OffsetDateTime::now_utc();
    if let Some(until) = connection.not_before
        && until > now
    {
        return Err(errors::refuse(
            Reason::ProviderUnavailable,
            &format!(
                "the provider asked this connection to wait: try again after {}",
                ts(Some(until)).unwrap_or_default()
            ),
        ));
    }
    if !store::spend(
        &deps.pool,
        &connection.id,
        store::read_cost(provider),
        store::hourly_limit(provider),
    )
    .await?
    {
        let seconds = now.unix_timestamp();
        let hour_ends =
            OffsetDateTime::from_unix_timestamp(seconds - seconds.rem_euclid(3600) + 3600).ok();
        return Err(errors::refuse(
            Reason::BudgetSpent,
            &format!(
                "half of the provider's hourly rate is spent for this connection: try again after {}",
                ts(hour_ends).unwrap_or_else(|| "the hour ends".to_owned())
            ),
        ));
    }
    Ok(())
}

/// The refusal of a second adopt of a machine: `already_adopted`, naming the live link and, while
/// it waits for its agent, how to finish it (a try that stopped after the link never showed its
/// install command, or never started its bootstrap).
fn already(existing: &Link) -> OneError {
    let server = existing.server_id.as_deref().unwrap_or_default();
    let finish = match (existing.method.as_str(), existing.state.as_str()) {
        ("connect", "waiting_link") => format!(
            ". If its install command was lost, `compute.servers.token.rotate` with `server` \
             `{server}` and `unless_linked_before: true` issues a new token while its agent has \
             never linked"
        ),
        ("ssh", "waiting_link") => format!(
            ". If its bootstrap did not start, `compute.servers.ssh.set` then \
             `compute.servers.bootstrap` with `server` `{server}` start it"
        ),
        _ => String::new(),
    };
    errors::refuse(
        Reason::AlreadyAdopted,
        &format!(
            "this server is adopted already ({}, {}): {}{finish}",
            existing.method, existing.state, existing.id
        ),
    )
}

/// The SSH path's first half: where and how One connects, the host key the machine must present
/// and a jump host when given (`compute` seals the key; this plugin keeps nothing of it).
async fn set_ssh(
    deps: &Deps,
    cx: &ActionContext,
    server: &str,
    ssh: &Ssh,
    host: &str,
) -> Result<(), OneError> {
    let mut input = json!({ "server": server, "host": host, "port": ssh.port.unwrap_or(22),
                            "user": ssh.user, "private_key": ssh.private_key,
                            "keep_key": ssh.keep_key });
    if let Some(map) = input.as_object_mut() {
        if let Some(host_key) = &ssh.host_key {
            map.insert("host_key".into(), json!(host_key));
        }
        if let Some(jump) = &ssh.jump {
            map.insert("jump".into(), jump.clone());
        }
    }
    ever_one_plugin_api::actions::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "compute.servers.ssh.set",
        input,
    )
    .await
    .map(|_| ())
}

/// The SSH path's second half: the bootstrap, whose program goes on the link.
async fn bootstrap(
    deps: &Deps,
    cx: &ActionContext,
    link: &str,
    server: &str,
) -> Result<(), OneError> {
    let started = ever_one_plugin_api::actions::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "compute.servers.bootstrap",
        json!({ "server": server }),
    )
    .await?;
    let program = started["program"].as_str().unwrap_or_default();
    sqlx::query(
        "UPDATE p_accounts.server_links SET program_id = $2, state = 'bootstrapping'
          WHERE id = $1 AND state = 'waiting_link'",
    )
    .bind(link)
    .bind(program)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A link whose SSH path failed at once: `expired` with its event and audit row, so the person
/// may adopt the machine again (the request key gives back the same server).
async fn expire_now(deps: &Deps, cx: &ActionContext, link: &str, provider: &str, name: &str) {
    let result: Result<(), OneError> = async {
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let changed = sqlx::query(
            "UPDATE p_accounts.server_links SET state = 'expired', released_at = now()
              WHERE id = $1 AND state IN ('waiting_link', 'bootstrapping')",
        )
        .bind(link)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected();
        if changed == 1 {
            announce(
                &mut tx,
                cx.workspace,
                "accounts.server_adoption_expired",
                link,
                provider,
                name,
                "expired",
            )
            .await?;
            store::audit(
                &mut tx,
                &cx.principal,
                cx.workspace,
                "accounts.adoption_expired",
                link,
                // The error itself goes back to the person, not into the audit trail: it may
                // quote what `compute` was given.
                json!({ "why": "the SSH bootstrap could not start" }),
            )
            .await?;
        }
        tx.commit().await.map_err(pg)
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(link, error = %e, "accounts: a failed adoption's link stays until its watch expires it");
    }
}

// ── accounts.adopt_watch ─────────────────────────────────────────────────────────────────────

/// What the watch remembers: references only.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WatchState {
    pub(crate) link: String,
    pub(crate) connection: String,
    pub(crate) provider: String,
    pub(crate) name: String,
    pub(crate) server: String,
    pub(crate) target: String,
    pub(crate) method: String,
    /// For `ssh`: the person asked `compute` to keep the uploaded key after the link joined or
    /// expired (by default `forget` has it forgotten then).
    #[serde(default)]
    pub(crate) keep_key: bool,
    /// When `wait` gives up (unix seconds).
    pub(crate) until: i64,
}

/// Whether the watch has `compute` forget the uploaded key once the link joined or expired.
fn forgets(state: &WatchState) -> bool {
    state.method == "ssh" && !state.keep_key
}

/// How a bootstrap program ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    Succeeded,
    Failed(String),
}

/// What the watch asks of the rest of the platform.
#[async_trait]
pub(crate) trait Watch: Send + Sync {
    /// Whether the agent of `target` is linked now.
    async fn linked(&self, target: &str) -> Result<bool, OneError>;
    /// How the program `id` ended; `None` while it runs.
    async fn ended(&self, id: &str) -> Result<Option<Ended>, OneError>;
    /// Asks discovery to scan the account, so its item carries `one_node`: best effort (a
    /// refusal, such as discovery's on-demand window, leaves it to the next scheduled scan).
    async fn scan(&self, workspace: WorkspaceId, provider: &str, connection: &str);
    /// Has `compute` forget the uploaded SSH key of `server` (`compute.servers.ssh.forget_key`,
    /// as the platform). A server removed meanwhile has no key left to forget.
    async fn forget_key(&self, workspace: WorkspaceId, server: &str) -> Result<(), OneError>;
}

/// The watch of a running plugin.
pub(crate) struct Live(pub(crate) Arc<OnceLock<Deps>>);

impl Live {
    fn deps(&self) -> Result<&Deps, OneError> {
        self.0
            .get()
            .ok_or_else(|| OneError::NotConfigured("the accounts plugin is not started".into()))
    }
}

impl Live {
    /// Whether the agent of `target` is linked now (to this process: see the module's note).
    async fn linked_in(deps: &Deps, target: &str) -> Result<bool, OneError> {
        match &deps.targets {
            Some(directory) => Ok(directory
                .link(target)
                .await?
                .is_some_and(|link| link.connected())),
            None => Ok(false),
        }
    }
}

#[async_trait]
impl Watch for Live {
    async fn linked(&self, target: &str) -> Result<bool, OneError> {
        Self::linked_in(self.deps()?, target).await
    }

    async fn ended(&self, id: &str) -> Result<Option<Ended>, OneError> {
        let deps = self.deps()?;
        let Some(starter) = &deps.starter else {
            return Ok(None);
        };
        let id = ever_one_programs::ProgramId::parse(id)?;
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        let Some(view) = starter.get(&mut conn, &id).await? else {
            return Ok(Some(Ended::Failed("the bootstrap program is gone".into())));
        };
        if !view.status.is_final() {
            return Ok(None);
        }
        Ok(Some(
            if view.status == ever_one_programs::Status::Succeeded {
                Ended::Succeeded
            } else {
                Ended::Failed(
                    view.last_error
                        .unwrap_or_else(|| format!("the bootstrap ended {}", view.status.as_str())),
                )
            },
        ))
    }

    async fn scan(&self, workspace: WorkspaceId, provider: &str, connection: &str) {
        let Ok(deps) = self.deps() else {
            return;
        };
        let Some(action) = deps.actions.get("discovery.scan") else {
            return;
        };
        // The platform's own read of the workspace's account, as a scheduled scan is.
        let cx = ActionContext {
            principal: Principal::System,
            workspace,
        };
        let input = json!({ "source_kind": ever_one_account_api::source_kind_of(provider),
                            "source_id": connection });
        if let Err(e) = action.run(&cx, input).await {
            tracing::info!(connection, error = %e,
                "accounts: the scan after an adoption waits for the next scheduled one");
        }
    }

    async fn forget_key(&self, workspace: WorkspaceId, server: &str) -> Result<(), OneError> {
        let deps = self.deps()?;
        let Some(action) = deps.actions.get("compute.servers.ssh.forget_key") else {
            return Ok(());
        };
        // The platform's own step for the workspace's adoption, as the scan is.
        let cx = ActionContext {
            principal: Principal::System,
            workspace,
        };
        match action.run(&cx, json!({ "server": server })).await {
            Ok(_) | Err(OneError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// The program `accounts.adopt_watch`.
pub(crate) struct AdoptWatch(pub(crate) Arc<dyn Watch>);

#[async_trait]
impl Program for AdoptWatch {
    const KIND: &'static str = WATCH;
    type State = WatchState;

    fn spec(&self) -> Spec {
        Spec {
            start: "wait",
            // A backstop past `wait`'s own deadline.
            hard_deadline: Some(WAIT_AT_MOST + Duration::from_hours(1)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut WatchState) -> StepResult {
        let workspace = cx
            .workspace()
            .ok_or_else(|| StepError::permanent("an adoption's watch has a workspace"))?;
        let label = cx.label().to_owned();
        if label == "scan" {
            // After `join` committed, so the scan sees the link joined.
            self.0
                .scan(workspace, &state.provider, &state.connection)
                .await;
            if forgets(state) {
                return Ok(Flow::next("forget"));
            }
            return Flow::done(&json!({ "link": state.link, "state": "joined" }));
        }
        let ws = workspace.to_string();
        if label == "forget" {
            // After `join` or `expire` committed: the uploaded key is
            // forgotten whatever the link's state now, but only once `compute`'s bootstrap has
            // ended: an agent links before the bootstrap's last step,
            // `remove_key`, which opens SSH with this key to strip the spent token from the
            // host. Past `until` the watch stops waiting for the bootstrap the link names.
            let row = link(cx.tx().await?, &ws, &state.link)
                .await
                .map_err(StepError::transient)?;
            let before_until = cx.now().unix_timestamp() < state.until;
            if let Some(program) = row.as_ref().and_then(|l| l.program_id.as_deref())
                && before_until
                && self
                    .0
                    .ended(program)
                    .await
                    .map_err(StepError::transient)?
                    .is_none()
            {
                return Ok(Flow::sleep(cx.now(), WAIT_EVERY));
            }
            let ended = row.map_or_else(|| "gone".to_owned(), |l| l.state);
            match self.0.forget_key(workspace, &state.server).await {
                Ok(()) => {}
                // `compute` keeps the key while any bootstrap or key rotation of the server runs,
                // a bootstrap the link does not name too: started after a stop between starting
                // and recording it, by hand, or again after a failure. Asked again every 15
                // seconds, which spends none of the step's retries; past `until` the key is left
                // for the person to forget, and an audit row tells them.
                Err(OneError::Conflict(_)) if before_until => {
                    return Ok(Flow::sleep(cx.now(), WAIT_EVERY));
                }
                Err(OneError::Conflict(why)) => {
                    tracing::warn!(link = %state.link, server = %state.server, why = %why,
                        "accounts: an adopted server's uploaded key is kept: a bootstrap or key rotation of it still runs past the adoption's deadline; forget it with compute.servers.ssh.forget_key once that ends");
                    cx.audit(
                        "accounts.adoption_key_kept",
                        json!({ "server": state.server,
                                "why": "a bootstrap or key rotation of the server still ran at the adoption's deadline",
                                "next": "forget the key with compute.servers.ssh.forget_key once it has ended" }),
                    )
                    .await?;
                    return Flow::done(
                        &json!({ "link": state.link, "state": ended, "key": "kept" }),
                    );
                }
                Err(e) => return Err(StepError::transient(e)),
            }
            return Flow::done(&json!({ "link": state.link, "state": ended }));
        }
        let row = link(cx.tx().await?, &ws, &state.link)
            .await
            .map_err(StepError::transient)?;
        let Some(row) = row else {
            return Flow::done(&json!({ "link": state.link, "state": "gone" }));
        };
        // A link that left the watched states (joined, expired or released elsewhere) ends it.
        if !matches!(row.state.as_str(), "waiting_link" | "bootstrapping") {
            return Flow::done(&json!({ "link": row.id, "state": row.state }));
        }
        match label.as_str() {
            "wait" => {
                if self
                    .0
                    .linked(&state.target)
                    .await
                    .map_err(StepError::transient)?
                {
                    return Ok(Flow::next("join"));
                }
                if let Some(program) = &row.program_id
                    && let Some(Ended::Failed(_)) =
                        self.0.ended(program).await.map_err(StepError::transient)?
                {
                    return Ok(Flow::next("expire"));
                }
                if cx.now().unix_timestamp() >= state.until {
                    return Ok(Flow::next("expire"));
                }
                Ok(Flow::sleep(cx.now(), WAIT_EVERY))
            }
            "join" => join(cx, workspace, state).await,
            "expire" => {
                // How the bootstrap ended is the bootstrap program's to show: the audit row names
                // the program, never copies its error.
                let failed = match &row.program_id {
                    Some(program) => {
                        matches!(self.0.ended(program).await, Ok(Some(Ended::Failed(_))))
                    }
                    None => false,
                };
                expire(cx, workspace, state, failed, row.program_id.as_deref()).await
            }
            other => Err(StepError::permanent(format!("unknown label `{other}`"))),
        }
    }
}

/// `join`: the link `joined` with its target, its event and an audit row; the scan follows once
/// this is committed.
async fn join(cx: &mut StepCx<'_>, workspace: WorkspaceId, state: &WatchState) -> StepResult {
    let tx = cx.tx().await?;
    sqlx::query(
        "UPDATE p_accounts.server_links
            SET state = 'joined', target_id = $2, joined_at = now()
          WHERE id = $1 AND state IN ('waiting_link', 'bootstrapping')",
    )
    .bind(&state.link)
    .bind(&state.target)
    .execute(&mut *tx)
    .await
    .map_err(|e| StepError::transient(pg(e)))?;
    announce(
        tx,
        workspace,
        "accounts.server_adopted",
        &state.link,
        &state.provider,
        &state.name,
        "joined",
    )
    .await
    .map_err(StepError::transient)?;
    cx.audit(
        "accounts.adoption_joined",
        json!({ "server": state.server, "target": state.target }),
    )
    .await?;
    Ok(Flow::next("scan"))
}

/// `expire`: the link `expired`, its event and an audit row saying why (the bootstrap failed, or
/// no agent linked in time). The server stays for the person to remove.
async fn expire(
    cx: &mut StepCx<'_>,
    workspace: WorkspaceId,
    state: &WatchState,
    bootstrap_failed: bool,
    bootstrap: Option<&str>,
) -> StepResult {
    let tx = cx.tx().await?;
    sqlx::query(
        "UPDATE p_accounts.server_links SET state = 'expired', released_at = now()
          WHERE id = $1 AND state IN ('waiting_link', 'bootstrapping')",
    )
    .bind(&state.link)
    .execute(&mut *tx)
    .await
    .map_err(|e| StepError::transient(pg(e)))?;
    announce(
        tx,
        workspace,
        "accounts.server_adoption_expired",
        &state.link,
        &state.provider,
        &state.name,
        "expired",
    )
    .await
    .map_err(StepError::transient)?;
    let why = if bootstrap_failed {
        "the bootstrap failed"
    } else {
        "no agent linked within 24 hours"
    };
    cx.audit(
        "accounts.adoption_expired",
        json!({ "server": state.server, "why": why, "bootstrap": bootstrap }),
    )
    .await?;
    if forgets(state) {
        return Ok(Flow::next("forget"));
    }
    Flow::done(&json!({ "link": state.link, "state": "expired" }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use ever_one_core::{Clock, OneError, WorkspaceId};
    use ever_one_programs::harness::ProgramHarness;
    use ever_one_programs::{Point, ProgramId, StartOptions, Status};

    use super::{AdoptWatch, Ended, WAIT_EVERY, Watch, WatchState};

    /// What the watch sees: whether the agent is linked, how the bootstrap ended (failed, or
    /// succeeded: neither while it runs), and how many scans and forgotten keys it asked for;
    /// and how often `compute` keeps the key (a bootstrap of the server runs), or always.
    #[derive(Default)]
    struct Seen {
        linked: AtomicBool,
        failed: Mutex<Option<String>>,
        succeeded: AtomicBool,
        scans: AtomicUsize,
        forgotten: AtomicUsize,
        kept: AtomicUsize,
        kept_always: AtomicBool,
    }

    #[async_trait]
    impl Watch for Seen {
        async fn linked(&self, _target: &str) -> Result<bool, OneError> {
            Ok(self.linked.load(Ordering::SeqCst))
        }
        async fn ended(&self, _id: &str) -> Result<Option<Ended>, OneError> {
            Ok(match self.failed.lock().unwrap().clone() {
                Some(why) => Some(Ended::Failed(why)),
                None => self
                    .succeeded
                    .load(Ordering::SeqCst)
                    .then_some(Ended::Succeeded),
            })
        }
        async fn scan(&self, _workspace: WorkspaceId, _provider: &str, _connection: &str) {
            self.scans.fetch_add(1, Ordering::SeqCst);
        }
        async fn forget_key(&self, _workspace: WorkspaceId, _server: &str) -> Result<(), OneError> {
            let keeps = self.kept_always.load(Ordering::SeqCst)
                || self
                    .kept
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok();
            if keeps {
                // What `compute.servers.ssh.forget_key` answers while a bootstrap of the server
                // runs.
                return Err(OneError::Conflict(
                    "server srv_x's bootstrap (prg_y) is running".into(),
                ));
            }
            self.forgotten.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// The engine on its own database with this plugin's tables, and the watch over `seen`.
    async fn harness(seen: Arc<Seen>) -> Option<ProgramHarness> {
        let h = ProgramHarness::new().await.unwrap()?;
        ever_one_db::apply(
            h.pool(),
            &ever_one_plugin_api::MigrationSet {
                schema: "p_accounts",
                migrations: crate::MIGRATIONS,
            },
        )
        .await
        .unwrap();
        h.register(AdoptWatch(seen)).unwrap();
        Some(h)
    }

    /// A link as `adopt` writes it (`method`, waiting for its agent), and the watch's state,
    /// waiting until `until` (unix seconds).
    async fn link(h: &ProgramHarness, ws: WorkspaceId, method: &str, until: i64) -> WatchState {
        let id = super::ids::server_link();
        sqlx::query(
            "INSERT INTO p_accounts.server_links
                 (id, workspace_id, connection_id, item_key, native_id, server_id, target_id,
                  method, program_id, state)
             VALUES ($1, $2, 'acc_01J0000000000000000000000A', 'cloud.server:' || $1, $1,
                     'srv_01J0000000000000000000000B', 'tgt_01J0000000000000000000000B', $3,
                     $4, $5)",
        )
        // Each link is its own machine (its id as the native id): one live link per machine.
        .bind(&id)
        .bind(ws.to_string())
        .bind(method)
        .bind((method == "ssh").then_some("prg_01J0000000000000000000000C"))
        .bind(if method == "ssh" { "bootstrapping" } else { "waiting_link" })
        .execute(h.pool())
        .await
        .unwrap();
        WatchState {
            link: id,
            connection: "acc_01J0000000000000000000000A".into(),
            provider: "fake".into(),
            name: "web-1".into(),
            server: "srv_01J0000000000000000000000B".into(),
            target: "tgt_01J0000000000000000000000B".into(),
            method: method.into(),
            keep_key: false,
            until,
        }
    }

    async fn start(h: &ProgramHarness, ws: WorkspaceId, state: &WatchState) -> ProgramId {
        h.start_with::<AdoptWatch>(
            Some(&state.link),
            state,
            StartOptions {
                workspace: Some(ws),
                ..StartOptions::default()
            },
        )
        .await
        .unwrap()
        .id
    }

    /// The link's state, and how many of each of its events and audit rows there are.
    async fn outcome(h: &ProgramHarness, link: &str) -> (String, i64, i64, i64, i64) {
        let state: String =
            sqlx::query_scalar("SELECT state FROM p_accounts.server_links WHERE id = $1")
                .bind(link)
                .fetch_one(h.pool())
                .await
                .unwrap();
        let count = |sql: &'static str, what: &'static str| {
            let pool = h.pool().clone();
            let link = link.to_owned();
            async move {
                sqlx::query_scalar::<_, i64>(sql)
                    .bind(what)
                    .bind(link)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let events = "SELECT count(*) FROM one_outbox WHERE event_type = $1 AND data->>'id' = $2";
        let audits = "SELECT count(*) FROM one_audit WHERE action = $1 AND target = $2";
        (
            state,
            count(events, "accounts.server_adopted").await,
            count(events, "accounts.server_adoption_expired").await,
            count(audits, "accounts.adoption_joined").await,
            count(audits, "accounts.adoption_expired").await,
        )
    }

    /// Plan §5.4: a crash at every label and point of a joining watch ends with the one
    /// link `joined`, one event and one audit row (the step's writes commit once), and a scan
    /// asked for after `join` committed.
    #[tokio::test]
    async fn a_crash_at_every_label_and_point_ends_with_one_joined_link() {
        let seen = Arc::new(Seen::default());
        let Some(mut h) = harness(seen.clone()).await else {
            return;
        };
        let ws = WorkspaceId::new();
        for label in ["wait", "join", "scan"] {
            for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
                seen.linked.store(true, Ordering::SeqCst);
                let until = h.clock().now().unix_timestamp() + 3600;
                let state = link(&h, ws, "connect", until).await;
                let program = start(&h, ws, &state).await;
                h.crash_at(label, point);
                h.run_until_idle().await.unwrap();
                h = h.restart();
                h.run_until_idle().await.unwrap();
                assert_eq!(
                    h.status(&program).await.unwrap(),
                    Status::Succeeded,
                    "{label} {point:?}"
                );
                assert_eq!(
                    outcome(&h, &state.link).await,
                    ("joined".to_owned(), 1, 0, 1, 0),
                    "{label} {point:?}"
                );
                let links: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM p_accounts.server_links WHERE native_id = $1",
                )
                .bind(&state.link)
                .fetch_one(h.pool())
                .await
                .unwrap();
                assert_eq!(links, 1, "one link: {label} {point:?}");
            }
        }
        assert!(
            seen.scans.load(Ordering::SeqCst) >= 9,
            "each joined link asked for a scan"
        );
    }

    /// The same for an expiring watch: no agent before the deadline, or a failed bootstrap. The
    /// audit row says why without copying the bootstrap's error (it is the bootstrap program's to
    /// show).
    #[tokio::test]
    async fn a_crash_at_every_label_and_point_ends_with_one_expired_link() {
        let seen = Arc::new(Seen::default());
        let Some(mut h) = harness(seen.clone()).await else {
            return;
        };
        let ws = WorkspaceId::new();
        for (method, label) in [
            ("connect", "wait"),
            ("connect", "expire"),
            ("ssh", "expire"),
        ] {
            for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
                let until = if method == "connect" {
                    // The deadline has passed.
                    h.clock().now().unix_timestamp() - 1
                } else {
                    *seen.failed.lock().unwrap() = Some("the host said no".into());
                    h.clock().now().unix_timestamp() + 3600
                };
                let state = link(&h, ws, method, until).await;
                let program = start(&h, ws, &state).await;
                h.crash_at(label, point);
                h.run_until_idle().await.unwrap();
                h = h.restart();
                h.run_until_idle().await.unwrap();
                *seen.failed.lock().unwrap() = None;
                assert_eq!(
                    h.status(&program).await.unwrap(),
                    Status::Succeeded,
                    "{method} {label} {point:?}"
                );
                assert_eq!(
                    outcome(&h, &state.link).await,
                    ("expired".to_owned(), 0, 1, 0, 1),
                    "{method} {label} {point:?}"
                );
            }
        }
        assert_eq!(
            seen.scans.load(Ordering::SeqCst),
            0,
            "an expired link asks for no scan"
        );
        let copied: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM one_audit WHERE data::text LIKE '%host said no%'",
        )
        .fetch_one(h.pool())
        .await
        .unwrap();
        assert_eq!(copied, 0, "no audit row copies the bootstrap's error");
        let failed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM one_audit
              WHERE action = 'accounts.adoption_expired' AND data->>'why' = 'the bootstrap failed'",
        )
        .fetch_one(h.pool())
        .await
        .unwrap();
        assert_eq!(
            failed, 3,
            "control: the ssh link's rows say the bootstrap failed"
        );
    }

    /// `wait` looks again every 15 seconds and joins once the agent links (control: before, the
    /// link stays waiting); a link that left the watched states ends the watch with no write.
    #[tokio::test]
    async fn the_watch_waits_for_the_agent_and_stops_for_a_link_changed_elsewhere() {
        let seen = Arc::new(Seen::default());
        let Some(h) = harness(seen.clone()).await else {
            return;
        };
        let ws = WorkspaceId::new();
        let until = h.clock().now().unix_timestamp() + 3600;
        let state = link(&h, ws, "connect", until).await;
        let program = start(&h, ws, &state).await;
        h.run_until_idle().await.unwrap();
        assert_eq!(h.status(&program).await.unwrap(), Status::Waiting);
        assert_eq!(
            outcome(&h, &state.link).await,
            ("waiting_link".to_owned(), 0, 0, 0, 0)
        );
        seen.linked.store(true, Ordering::SeqCst);
        h.run_until_idle().await.unwrap();
        assert_eq!(
            outcome(&h, &state.link).await.0,
            "waiting_link",
            "not before 15 seconds"
        );
        h.advance(WAIT_EVERY);
        h.run_until_idle().await.unwrap();
        assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        assert_eq!(
            outcome(&h, &state.link).await,
            ("joined".to_owned(), 1, 0, 1, 0)
        );

        // Released elsewhere (by hand here): the watch ends and writes nothing.
        seen.linked.store(false, Ordering::SeqCst);
        let other = link(&h, ws, "connect", until).await;
        let watch = start(&h, ws, &other).await;
        sqlx::query("UPDATE p_accounts.server_links SET state = 'released' WHERE id = $1")
            .bind(&other.link)
            .execute(h.pool())
            .await
            .unwrap();
        h.run_until_idle().await.unwrap();
        assert_eq!(h.status(&watch).await.unwrap(), Status::Succeeded);
        assert_eq!(
            outcome(&h, &other.link).await,
            ("released".to_owned(), 0, 0, 0, 0)
        );
    }

    /// Without `ssh.host`, the SSH path reaches the machine at its public address
    /// as the console fills it in: its `ipv4`, else its `ipv6`; a blank fact is none. Control:
    /// `private_ipv4` alone, unreachable from here, is no address.
    #[test]
    fn the_ssh_path_reaches_a_machine_at_its_ipv4_else_its_ipv6() {
        let facts =
            |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, serde_json::Value> {
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), serde_json::Value::from(*v)))
                    .collect()
            };
        assert_eq!(
            super::public_address(&facts(&[("ipv4", "203.0.113.7"), ("ipv6", "2001:db8::7")])),
            Some("203.0.113.7".to_owned())
        );
        assert_eq!(
            super::public_address(&facts(&[("ipv6", "2001:db8::7")])),
            Some("2001:db8::7".to_owned())
        );
        assert_eq!(
            super::public_address(&facts(&[("ipv4", " "), ("ipv6", "2001:db8::7")])),
            Some("2001:db8::7".to_owned())
        );
        assert_eq!(
            super::public_address(&facts(&[("private_ipv4", "10.0.0.7")])),
            None,
            "control: a private address is not reachable from here"
        );
    }

    /// A machine's name at its provider becomes a name `compute` takes (1–63 of `a-z0-9-`, no
    /// `-` at either end); one with nothing usable is named after its id.
    #[test]
    fn a_provider_name_becomes_a_server_name() {
        assert_eq!(super::server_name("Web 1_Prod", "101"), "web-1-prod");
        assert_eq!(super::server_name("--db--", "101"), "db");
        assert_eq!(super::server_name("ünïcode", "i-0abc"), "n-code");
        assert_eq!(super::server_name("***", "i-0ABC/x"), "server-i0abcx");
        assert_eq!(super::server_name(&"a".repeat(80), "1").len(), 63);
        assert!(super::label_value("i-0abc"));
        assert!(
            !super::label_value("a/b"),
            "control: a slash is no label value"
        );
    }

    /// What an adoption sends `compute.servers.create` is
    /// made from stable facts only (the connection, its provider, the machine's id, the name the
    /// person gave), so every try of one adoption sends the same input and `compute` never
    /// refuses a retry's request key for another input. Not the machine's name at its provider,
    /// which can change between two tries; nothing else (no time, no random part).
    #[test]
    fn an_adoptions_input_to_compute_is_made_from_stable_facts_only() {
        let connection = "acc_01J0000000000000000000000A";
        let first = super::create_input(connection, "fake", "101", None);
        assert_eq!(
            first,
            super::create_input(connection, "fake", "101", None),
            "the same on every try"
        );
        assert_eq!(
            first,
            serde_json::json!({
                "name": "fake-101",
                "kind": "byo",
                "provider": "fake",
                "provider_ref": "101",
                "labels": {
                    "one.ever.co/account": connection,
                    "one.ever.co/provider-ref": "101",
                },
                "request_key": "acc_01J0000000000000000000000A:adopt:101",
            })
        );
        assert_eq!(
            super::create_input(connection, "fake", "101", Some("web"))["name"],
            "web",
            "a name the person gave is kept"
        );
        assert_eq!(
            super::create_input(connection, "fake", "101", Some("web"))["request_key"],
            first["request_key"],
            "the key is the connection and the machine, whatever the name"
        );
        assert_eq!(
            super::default_name("DigitalOcean", "4242"),
            "digitalocean-4242"
        );
        let odd = super::create_input(connection, "aws", "i-0abc/x", None);
        assert_eq!(odd["provider_ref"], "i-0abc/x");
        assert_eq!(
            odd["labels"].get("one.ever.co/provider-ref"),
            None,
            "an id that is no label value is on `provider_ref` only"
        );
    }

    /// Once an SSH link joined, or expired, `forget` has `compute` forget the
    /// uploaded key, once each; a key the person asked to keep is kept, and a `connect` link has
    /// none to forget.
    #[tokio::test]
    async fn the_watch_forgets_an_ssh_key_once_the_link_ends_unless_asked_to_keep_it() {
        let seen = Arc::new(Seen::default());
        let Some(h) = harness(seen.clone()).await else {
            return;
        };
        let ws = WorkspaceId::new();
        let until = h.clock().now().unix_timestamp() + 3600;
        seen.linked.store(true, Ordering::SeqCst);
        // Its bootstrap ended (`remove_key` done): see the next test for one still running.
        seen.succeeded.store(true, Ordering::SeqCst);
        let joined = link(&h, ws, "ssh", until).await;
        let program = start(&h, ws, &joined).await;
        h.run_until_idle().await.unwrap();
        assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        assert_eq!(outcome(&h, &joined.link).await.0, "joined");
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            1,
            "joined: forgotten"
        );

        // Its bootstrap failed: expired, and the key forgotten too.
        seen.linked.store(false, Ordering::SeqCst);
        *seen.failed.lock().unwrap() = Some("the host said no".into());
        let expired = link(&h, ws, "ssh", until).await;
        let program = start(&h, ws, &expired).await;
        h.run_until_idle().await.unwrap();
        *seen.failed.lock().unwrap() = None;
        assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        assert_eq!(outcome(&h, &expired.link).await.0, "expired");
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            2,
            "expired: forgotten"
        );

        // Control: kept as asked, and a `connect` link.
        seen.linked.store(true, Ordering::SeqCst);
        let mut kept = link(&h, ws, "ssh", until).await;
        kept.keep_key = true;
        let program = start(&h, ws, &kept).await;
        let connect = link(&h, ws, "connect", until).await;
        let other = start(&h, ws, &connect).await;
        h.run_until_idle().await.unwrap();
        assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        assert_eq!(h.status(&other).await.unwrap(), Status::Succeeded);
        assert_eq!(outcome(&h, &kept.link).await.0, "joined");
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            2,
            "a kept key, and no key: nothing forgotten"
        );
    }

    /// `compute`'s SSH bootstrap still runs after the agent links (it
    /// polls the enrolment, then `remove_key` opens SSH with the uploaded key to strip the spent
    /// token from the host). A watch that joins first waits for the bootstrap to end before it has
    /// the key forgotten, looking again every 15 seconds; once it ended, the key is forgotten
    /// once (control). Past `until` the watch stops waiting for it and asks `compute`, which keeps
    /// the key while a bootstrap runs (the next test).
    #[tokio::test]
    async fn forget_waits_for_the_ssh_bootstrap_to_end() {
        let seen = Arc::new(Seen::default());
        let Some(h) = harness(seen.clone()).await else {
            return;
        };
        let ws = WorkspaceId::new();
        let until = h.clock().now().unix_timestamp() + 3600;
        seen.linked.store(true, Ordering::SeqCst);
        let state = link(&h, ws, "ssh", until).await;
        let program = start(&h, ws, &state).await;
        h.run_until_idle().await.unwrap();
        assert_eq!(
            outcome(&h, &state.link).await.0,
            "joined",
            "the agent linked while its bootstrap runs"
        );
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            0,
            "not forgotten while `remove_key` may still need it"
        );
        assert_eq!(h.status(&program).await.unwrap(), Status::Waiting);
        h.advance(WAIT_EVERY);
        h.run_until_idle().await.unwrap();
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            0,
            "still running: still kept"
        );
        seen.succeeded.store(true, Ordering::SeqCst);
        h.advance(WAIT_EVERY);
        h.run_until_idle().await.unwrap();
        assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            1,
            "control: the bootstrap ended, the key is forgotten"
        );
        assert_eq!(
            outcome(&h, &state.link).await,
            ("joined".to_owned(), 1, 0, 1, 0)
        );

        // A bootstrap that never ends: `compute` is asked once `until` has passed.
        seen.succeeded.store(false, Ordering::SeqCst);
        let soon = h.clock().now().unix_timestamp() + 20;
        let stuck = link(&h, ws, "ssh", soon).await;
        let program = start(&h, ws, &stuck).await;
        h.run_until_idle().await.unwrap();
        h.advance(WAIT_EVERY);
        h.run_until_idle().await.unwrap();
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            1,
            "before `until`: kept"
        );
        h.advance(WAIT_EVERY);
        h.run_until_idle().await.unwrap();
        assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            2,
            "past `until`: asked (this `compute` lets it go)"
        );
    }

    /// `compute` keeps the uploaded key while a bootstrap of the server runs
    /// that the link does not name (a stop between starting and recording it, an adoption
    /// finished by hand, a bootstrap run again after a failure), and answers `409`. The watch asks
    /// again every 15 seconds, more often than a step's retries would allow, and the program never
    /// fails for it; once `compute` lets it go, the key is forgotten once (control). Past `until`
    /// the watch ends with the key kept, never failed.
    #[tokio::test]
    async fn forget_asks_again_while_compute_keeps_the_key_for_a_bootstrap() {
        let seen = Arc::new(Seen::default());
        let Some(h) = harness(seen.clone()).await else {
            return;
        };
        let ws = WorkspaceId::new();
        let until = h.clock().now().unix_timestamp() + 3600;
        seen.linked.store(true, Ordering::SeqCst);
        // The bootstrap the link names ended; another one runs.
        seen.succeeded.store(true, Ordering::SeqCst);
        let refusals = 2 * usize::try_from(ever_one_programs::DEFAULT_MAX_ATTEMPTS).unwrap();
        seen.kept.store(refusals, Ordering::SeqCst);
        let state = link(&h, ws, "ssh", until).await;
        let program = start(&h, ws, &state).await;
        h.run_until_idle().await.unwrap();
        for _ in 0..refusals {
            assert_eq!(seen.forgotten.load(Ordering::SeqCst), 0, "kept meanwhile");
            assert_eq!(
                h.status(&program).await.unwrap(),
                Status::Waiting,
                "{:?}",
                h.get(&program).await.unwrap().last_error
            );
            h.advance(WAIT_EVERY);
            h.run_until_idle().await.unwrap();
        }
        assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        assert_eq!(
            seen.forgotten.load(Ordering::SeqCst),
            1,
            "control: once `compute` lets it go, the key is forgotten"
        );
        assert_eq!(
            outcome(&h, &state.link).await,
            ("joined".to_owned(), 1, 0, 1, 0)
        );

        // `compute` keeps it past `until`: the watch ends, the key kept.
        seen.kept_always.store(true, Ordering::SeqCst);
        let soon = h.clock().now().unix_timestamp() + 20;
        let stuck = link(&h, ws, "ssh", soon).await;
        let program = start(&h, ws, &stuck).await;
        h.run_until_idle().await.unwrap();
        for _ in 0..3 {
            h.advance(WAIT_EVERY);
            h.run_until_idle().await.unwrap();
        }
        let ended = h.get(&program).await.unwrap();
        assert_eq!(ended.status, Status::Succeeded, "{:?}", ended.last_error);
        assert_eq!(ended.outcome.unwrap()["key"], "kept");
        assert_eq!(seen.forgotten.load(Ordering::SeqCst), 1, "never forgotten");
        // An audit row tells the person, not only a log line (control:
        // the key forgotten above has none).
        let kept = |link: String| {
            let pool = h.pool().clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM one_audit
                      WHERE action = 'accounts.adoption_key_kept' AND target = $1",
                )
                .bind(link)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(kept(stuck.link.clone()).await, 1);
        assert_eq!(kept(state.link.clone()).await, 0, "control");
    }
}
