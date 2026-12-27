//! Automatic DNS (spec 027 / H06 decisions 14, 14a): a workspace connects a DNS
//! provider for one zone, and One writes and removes only the records it manages there.
//!
//! **Opt-in, least scope.** Nothing is written without a connection; a connection is one zone and
//! a token that may edit it, sealed with the installation's key ring and handed to the provider
//! per call. The token never leaves One.
//!
//! **Only its own records.** Every record One writes is tagged `ever-managed=<id>`, where `id` is
//! a `p_domains.managed_records` row of this connection (`<connection>-<ulid>`); a record without
//! such a tag is foreign. `sync` reads the name before writing: a foreign record of the same type
//! (or a `CNAME` on either side) is never replaced until a person confirmed it
//! (`domains.dns-replace`, audited); the row waits in `conflict`, saying what stands in the way.
//! A record nothing wants any more is removed at the provider, then forgotten; the hourly sync also
//! removes records tagged with this connection's ids that no row knows (a crash between the
//! provider's write and the row), and rewrites managed records someone deleted by hand.
//!
//! **What is wanted:** each domain's verification record, while the domain exists, in the zone
//! that holds it; and the `A`/`AAAA` records of the workspace's hosts in the zone that a node
//! serves, at that node's public addresses (decision 12a); and the `TXT` of each DNS-01 challenge
//! One's orders wait on (decision 8), the installation's own in its zones.
//!
//! **The installation's zones** (decision 12a) connect through the plugin's
//! settings (`installation_dns`: provider, zone, the environment variable holding the token), not
//! through a workspace: their rows have no workspace and no sealed token, the id is derived from
//! the zone (the same zone keeps its records' tags across restarts and settings edits), and what
//! is wanted there is the `A`/`AAAA` of every host a node serves in the zone, whichever workspace
//! it belongs to — the generated hosts. No team sees those rows or confirms their conflicts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ever_one_core::{JobSpec, OneError, Principal, WorkspaceId};
use ever_one_db::PgConnection;
use ever_one_dns_api::zone::{DnsWriter, Record, Token, ZoneAccess};
use ever_one_dns_api::{DnsError, RecordType, normalize};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use sqlx::PgPool;

use crate::Deps;
use crate::ops::{Actor, pg};

/// The sync job: one connection (`{"connection": id}`) or every connection (`{}`, hourly).
pub(crate) const SYNC_JOB: &str = "domains.dns-sync";

/// Seconds a written record lives in caches.
const TTL: u32 = 300;

/// The most connections one workspace may hold.
const MAX_CONNECTIONS: i64 = 20;

/// The associated data a connection's token is sealed under (`sealed_columns`).
pub(crate) fn aad(workspace: &str, id: &str) -> String {
    format!("domains:dns-provider:{workspace}:{id}")
}

/// One of the installation's own zones, from the plugin's settings (`installation_dns`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallationZone {
    /// The `dns` writer (`fake`, and the DNS provider plugins).
    pub(crate) provider: String,
    /// The zone's apex (`ever.app`, or a parent of the generated hosts' zone).
    pub(crate) zone: String,
    /// The environment variable holding a token that may edit the zone (never the token itself).
    pub(crate) token_env: String,
}

impl InstallationZone {
    /// The zone lowercased and checked, the variable's name present.
    ///
    /// # Errors
    /// Why the zone or the variable's name cannot be used.
    pub(crate) fn checked(mut self) -> Result<Self, String> {
        self.zone = ever_one_dns_api::check_claimable_name(&self.zone, &[])?;
        if self.provider.trim().is_empty() || self.token_env.trim().is_empty() {
            return Err(format!(
                "installation_dns {}: provider and token_env are required",
                self.zone
            ));
        }
        Ok(self)
    }

    /// The connection's id: derived from the zone, so it never changes for the zone.
    pub(crate) fn id(&self) -> String {
        installation_id(&self.zone)
    }
}

/// The id of the installation's connection for `zone`: `dnp_i` and 24 hex of the zone's SHA-256
/// (fixed length: no id is a prefix of another's, which the stray sweep relies on).
fn installation_id(zone: &str) -> String {
    let digest = sha2::Sha256::digest(zone.as_bytes());
    format!("dnp_i{}", &hex::encode(digest)[..24])
}

/// Records the installation's zones as connections (new ones, a changed provider), and queues a
/// sync of each when `queue` (at start; the hourly pass syncs them anyway). A zone dropped from
/// the settings keeps its row, which no longer opens: its records stay at the provider until the
/// zone is configured again (same id, same tags) or an operator removes them.
///
/// # Errors
/// The store's.
pub(crate) async fn ensure_installation(
    pool: &PgPool,
    zones: &[InstallationZone],
    queue: bool,
) -> Result<(), OneError> {
    if zones.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await.map_err(pg)?;
    for z in zones {
        let id = z.id();
        sqlx::query(
            "INSERT INTO p_domains.dns_providers (id, workspace_id, provider, zone, token_sealed)
             VALUES ($1, NULL, $2, $3, NULL)
             ON CONFLICT (id) DO UPDATE SET provider = excluded.provider
              WHERE p_domains.dns_providers.provider <> excluded.provider",
        )
        .bind(&id)
        .bind(&z.provider)
        .bind(&z.zone)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        if queue {
            nudge(&mut tx, &id).await?;
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// A connected zone, as people see it (never the token).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Connection {
    /// `dnp_…`.
    pub(crate) id: String,
    /// The provider (`fake`, …).
    pub(crate) provider: String,
    /// The zone's apex.
    pub(crate) zone: String,
    /// `connected` or `failing`.
    pub(crate) status: String,
    /// Why it is failing.
    pub(crate) last_error: Option<String>,
    /// When it was last synced (RFC 3339).
    pub(crate) synced_at: Option<String>,
}

/// A record One manages, as people see it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Managed {
    /// The row id (also the ownership tag's value).
    pub(crate) id: String,
    /// The full name.
    pub(crate) name: String,
    /// `A`, `AAAA`, `CNAME` or `TXT`.
    #[serde(rename = "type")]
    pub(crate) kind: String,
    /// The value.
    pub(crate) value: String,
    /// What wants it.
    pub(crate) purpose: String,
    /// `pending`, `written`, `conflict` or `failed`.
    pub(crate) state: String,
    /// What stands in the way (a conflict).
    pub(crate) foreign_value: Option<String>,
    /// Whether a person confirmed replacing it.
    pub(crate) replace_confirmed: bool,
    /// The provider's last error.
    pub(crate) last_error: Option<String>,
}

/// What one sync did.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub(crate) struct Synced {
    /// Records written (new or rewritten).
    pub(crate) written: usize,
    /// Records removed at the provider.
    pub(crate) removed: usize,
    /// Records waiting on a confirmation.
    pub(crate) conflicts: usize,
    /// Records the provider refused.
    pub(crate) failed: usize,
}

fn denied(e: DnsError) -> OneError {
    match e {
        DnsError::Denied(why) => {
            OneError::invalid(format!("the DNS provider refused the token: {why}"))
        }
        DnsError::Invalid(why) => OneError::invalid(why),
        DnsError::Unavailable(why) => OneError::Upstream {
            service: "dns-provider".into(),
            message: why,
        },
    }
}

fn sealer(deps: &Deps) -> Result<&ever_one_crypto::Sealer, OneError> {
    deps.sealer.as_deref().ok_or_else(|| {
        OneError::NotConfigured("connecting DNS needs the installation's key ring".into())
    })
}

fn writer(deps: &Deps, provider: &str) -> Result<Arc<dyn DnsWriter>, OneError> {
    deps.writers
        .get(provider)
        .ok_or_else(|| OneError::invalid(format!("no DNS provider `{provider}` here")))
}

async fn audit(
    tx: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(principal, action)
            .in_workspace(workspace)
            .target(target.to_owned())
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// Queues a sync of `connection`.
async fn nudge(tx: &mut PgConnection, connection: &str) -> Result<(), OneError> {
    ever_one_db::enqueue_job(
        tx,
        &JobSpec::now(SYNC_JOB, json!({ "connection": connection })),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// Queues a sync of every connection of `workspace`, and of the installation's, whose zone holds
/// `name` (a domain was added or removed, a host came or went on a node).
pub(crate) async fn nudge_for(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    name: &str,
) -> Result<(), OneError> {
    let name = normalize(name);
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM p_domains.dns_providers
          WHERE (workspace_id = $1 OR workspace_id IS NULL)
            AND ($2 = zone OR right($2, length(zone) + 1) = '.' || zone)",
    )
    .bind(workspace.to_string())
    .bind(&name)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for id in ids {
        nudge(tx, &id).await?;
    }
    Ok(())
}

/// Queues a sync of each of the installation's connections whose zone holds `name` (the challenge
/// of one of its wildcards came or went).
pub(crate) async fn nudge_installation(tx: &mut PgConnection, name: &str) -> Result<(), OneError> {
    let name = normalize(name);
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM p_domains.dns_providers
          WHERE workspace_id IS NULL
            AND ($1 = zone OR right($1, length(zone) + 1) = '.' || zone)",
    )
    .bind(&name)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for id in ids {
        nudge(tx, &id).await?;
    }
    Ok(())
}

/// Serialises everything that writes through one connection (its syncs, its disconnect) with a
/// transaction-scoped advisory lock: a sync the job queue runs and one a person asked for never
/// interleave, and a disconnect never races a write it would not see.
async fn lock(tx: &mut PgConnection, connection: &str) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("domains:dns-sync:{connection}"))
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    Ok(())
}

fn connection(r: &sqlx::postgres::PgRow) -> Result<Connection, OneError> {
    use sqlx::Row;
    let synced: Option<time::OffsetDateTime> = r.try_get("synced_at").map_err(pg)?;
    Ok(Connection {
        id: r.try_get("id").map_err(pg)?,
        provider: r.try_get("provider").map_err(pg)?,
        zone: r.try_get("zone").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        last_error: r.try_get("last_error").map_err(pg)?,
        synced_at: synced.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        }),
    })
}

const CONNECTION: &str = "id, provider, zone, status, last_error, synced_at";

/// Connects `provider` for `zone` with `token` (checked with the provider first).
///
/// # Errors
/// `Invalid` for an unknown provider, a name that cannot be a zone, or a token the provider
/// refuses; `Conflict` when the zone is already connected here; `NotConfigured` without the key
/// ring; `Upstream` when the provider did not answer.
pub(crate) async fn connect(
    deps: &Deps,
    actor: &Actor,
    provider: &str,
    zone: &str,
    token: &str,
) -> Result<Connection, OneError> {
    let ring = sealer(deps)?;
    let writer = writer(deps, provider)?;
    let zone = crate::ops::check_name(zone, &deps.reserved)?;
    if token.trim().is_empty() {
        return Err(OneError::invalid("a DNS provider token is required"));
    }
    let access = ZoneAccess {
        zone: zone.clone(),
        token: Token::new(token.trim()),
    };
    writer.check(&access).await.map_err(denied)?;
    let workspace = actor.workspace.to_string();
    let id = format!("dnp_{}", ulid::Ulid::new().to_string().to_lowercase());
    let sealed = ring
        .seal_str(access.token.expose(), &aad(&workspace, &id))
        .map_err(OneError::internal)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let held: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_domains.dns_providers WHERE workspace_id = $1")
            .bind(&workspace)
            .fetch_one(&mut *tx)
            .await
            .map_err(pg)?;
    if held >= MAX_CONNECTIONS {
        return Err(OneError::invalid(format!(
            "a team connects at most {MAX_CONNECTIONS} zones"
        )));
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_domains.dns_providers (id, workspace_id, provider, zone, token_sealed, created_by)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (workspace_id, zone) DO NOTHING
         RETURNING {CONNECTION}"
    )))
    .bind(&id)
    .bind(&workspace)
    .bind(writer.id())
    .bind(&zone)
    .bind(&sealed)
    .bind(actor.account.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::conflict(format!("{zone} is already connected")))?;
    let made = connection(&row)?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "dns.connected",
        &format!("dns-provider:{id}"),
        json!({ "provider": made.provider, "zone": made.zone }),
    )
    .await?;
    nudge(&mut tx, &id).await?;
    tx.commit().await.map_err(pg)?;
    Ok(made)
}

/// The workspace's connections.
///
/// # Errors
/// The store's.
pub(crate) async fn connections(
    pool: &PgPool,
    workspace: WorkspaceId,
) -> Result<Vec<Connection>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CONNECTION} FROM p_domains.dns_providers WHERE workspace_id = $1 ORDER BY zone"
    )))
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(pg)?
    .iter()
    .map(connection)
    .collect()
}

/// A connection's provider, zone access and workspace (`None`: one of the installation's zones).
struct Opened {
    workspace: Option<String>,
    writer: Arc<dyn DnsWriter>,
    access: ZoneAccess,
}

/// The token of the installation's `zone`, from the variable its settings name.
fn installation_token(deps: &Deps, id: &str, zone: &str) -> Result<String, OneError> {
    let configured = deps
        .installation_dns
        .iter()
        .find(|z| z.id() == id)
        .ok_or_else(|| {
            OneError::NotConfigured(format!(
                "{zone} is no longer among the installation's DNS zones (installation_dns)"
            ))
        })?;
    ever_one_plugin_api::env::operator_named(&crate::MANIFEST, &configured.token_env)
        .ok()
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| {
            OneError::NotConfigured(format!(
                "{} (the token for {zone}) is not set",
                configured.token_env
            ))
        })
}

async fn open(deps: &Deps, workspace: Option<WorkspaceId>, id: &str) -> Result<Opened, OneError> {
    let row: Option<(Option<String>, String, String, Option<String>)> = sqlx::query_as(
        "SELECT workspace_id, provider, zone, token_sealed FROM p_domains.dns_providers
          WHERE id = $1 AND ($2::text IS NULL OR workspace_id = $2)",
    )
    .bind(id)
    .bind(workspace.map(|w| w.to_string()))
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let (workspace, provider, zone, sealed) =
        row.ok_or_else(|| OneError::not_found("unknown-dns-provider"))?;
    let token = match (&workspace, sealed) {
        (Some(w), Some(sealed)) => sealer(deps)?
            .open_str(&sealed, &aad(w, id))
            .map_err(|_| OneError::internal("a DNS token does not open with this key ring"))?,
        _ => installation_token(deps, id, &zone)?,
    };
    Ok(Opened {
        workspace,
        writer: writer(deps, &provider)?,
        access: ZoneAccess {
            zone,
            token: Token::new(token),
        },
    })
}

/// Disconnects a zone: removes the records One wrote there (those the provider still takes), then
/// forgets the connection. Returns how many written records could not be removed.
///
/// # Errors
/// `NotFound` for a connection of another workspace or none; the store's.
pub(crate) async fn disconnect(deps: &Deps, actor: &Actor, id: &str) -> Result<usize, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    lock(&mut tx, id).await?;
    let opened = open(deps, Some(actor.workspace), id).await?;
    let written: Vec<String> = sqlx::query_scalar(
        "SELECT provider_ref FROM p_domains.managed_records
          WHERE dns_provider_id = $1 AND provider_ref IS NOT NULL",
    )
    .bind(id)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut left = 0;
    for reference in &written {
        if opened
            .writer
            .delete_record(&opened.access, reference)
            .await
            .is_err()
        {
            left += 1;
        }
    }
    sqlx::query("DELETE FROM p_domains.dns_providers WHERE id = $1 AND workspace_id = $2")
        .bind(id)
        .bind(actor.workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "dns.disconnected",
        &format!("dns-provider:{id}"),
        json!({ "zone": opened.access.zone, "records_left": left }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(left)
}

/// The records One manages through a connection of `workspace`.
///
/// # Errors
/// `NotFound` for a connection of another workspace or none; the store's.
pub(crate) async fn records(
    pool: &PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Vec<Managed>, OneError> {
    let known: Option<String> = sqlx::query_scalar(
        "SELECT id FROM p_domains.dns_providers WHERE id = $1 AND workspace_id = $2",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    if known.is_none() {
        return Err(OneError::not_found("unknown-dns-provider"));
    }
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, name, type, value, purpose, state, foreign_value, replace_confirmed_by,
                last_error
           FROM p_domains.managed_records
          WHERE dns_provider_id = $1 AND wanted
          ORDER BY name, type, value",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .map(
            |(id, name, kind, value, purpose, state, foreign_value, confirmed, last_error)| {
                Managed {
                    id,
                    name,
                    kind,
                    value,
                    purpose,
                    state,
                    foreign_value,
                    replace_confirmed: confirmed.is_some(),
                    last_error,
                }
            },
        )
        .collect())
}

/// Confirms replacing what stands in the way of a record in `conflict` (decision 14a): audited,
/// then the next sync removes the foreign record and writes One's.
///
/// # Errors
/// `NotFound` for a record of another workspace or none; `Invalid` for one not in conflict.
pub(crate) async fn confirm_replace(
    deps: &Deps,
    actor: &Actor,
    record: &str,
) -> Result<Managed, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row: Option<(String, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT dns_provider_id, name, type, value, state, foreign_value
           FROM p_domains.managed_records
          WHERE id = $1 AND workspace_id = $2 AND wanted
          FOR UPDATE",
    )
    .bind(record)
    .bind(actor.workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let (connection, name, kind, value, state, foreign_value) =
        row.ok_or_else(|| OneError::not_found("unknown-dns-record"))?;
    if state != "conflict" {
        return Err(OneError::invalid(
            "only a record waiting on a conflict can be confirmed",
        ));
    }
    sqlx::query(
        "UPDATE p_domains.managed_records
            SET replace_confirmed_by = $2, replace_confirmed_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(record)
    .bind(actor.account.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "dns.replace-confirmed",
        &format!("dns-record:{record}"),
        json!({ "name": name, "type": kind, "value": value, "replaces": foreign_value }),
    )
    .await?;
    nudge(&mut tx, &connection).await?;
    tx.commit().await.map_err(pg)?;
    records(&deps.pool, actor.workspace, &connection)
        .await?
        .into_iter()
        .find(|m| m.id == record)
        .ok_or_else(|| OneError::not_found("unknown-dns-record"))
}

/// A record wanted in a zone: its name, type and value.
type Wanted = (String, String, String);

/// What a served host's records point at.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Points {
    /// A public address (`A` or `AAAA`).
    V4(String),
    /// See [`Points::V4`].
    V6(String),
    /// The relay's name (`CNAME`).
    Relay(String),
}

fn record_of(host: String, points: Points) -> Wanted {
    match points {
        Points::V4(ip) => (host, "A".to_owned(), ip),
        Points::V6(ip) => (host, "AAAA".to_owned(), ip),
        Points::Relay(name) => (host, "CNAME".to_owned(), normalize(&name)),
    }
}

/// What each served host points at (decision 12a with 17): the public addresses of the nodes
/// serving it; for a host only nodes without public ingress serve, the relay's name, once (a
/// `CNAME` stands alone at its name, so a host a public node serves too keeps its addresses).
fn addresses(rows: Vec<crate::served::Row>) -> Vec<(String, Points)> {
    let mut by_host: BTreeMap<String, Vec<Points>> = BTreeMap::new();
    for (host, v4, v6, relay) in rows {
        let points = by_host.entry(normalize(&host)).or_default();
        points.extend(v4.into_iter().map(Points::V4));
        points.extend(v6.into_iter().map(Points::V6));
        points.extend(relay.into_iter().map(Points::Relay));
    }
    let mut out = Vec::new();
    for (host, mut points) in by_host {
        points.sort();
        points.dedup();
        let addressed = points.iter().any(|p| !matches!(p, Points::Relay(_)));
        let mut relayed = false;
        for p in points {
            match p {
                Points::Relay(_) if addressed || relayed => {}
                Points::Relay(name) => {
                    relayed = true;
                    out.push((host.clone(), Points::Relay(name)));
                }
                p => out.push((host.clone(), p)),
            }
        }
    }
    out
}

/// What the workspace wants in `zone`, and why: each domain's verification record that lies in
/// it, and the `A`/`AAAA` records of its hosts there that a node serves (decision 12a: at the
/// serving nodes' public addresses; `AAAA` only for an IPv6-only node). For one of the
/// installation's zones (`workspace` `None`): the served hosts of every workspace there.
async fn wanted(
    pool: &PgPool,
    workspace: Option<&str>,
    zone: &str,
) -> Result<BTreeMap<Wanted, &'static str>, OneError> {
    let rows: Vec<(String, String, String)> = match workspace {
        Some(workspace) => sqlx::query_as(
            "SELECT record_name, method, record_value FROM p_domains.domains
              WHERE workspace_id = $1
                AND (record_name = $2 OR right(record_name, length($2) + 1) = '.' || $2)",
        )
        .bind(workspace)
        .bind(zone)
        .fetch_all(pool)
        .await
        .map_err(pg)?,
        None => Vec::new(),
    };
    let mut out: BTreeMap<Wanted, &'static str> = rows
        .into_iter()
        .map(|(name, method, value)| {
            let kind = if method == "dns-cname" {
                "CNAME"
            } else {
                "TXT"
            };
            ((normalize(&name), kind.to_owned(), value), "verification")
        })
        .collect();
    // One's DNS-01 challenges in flight (decision 8): the workspace's, or the installation's
    // for its wildcards in one of its zones.
    let challenges: Vec<(String, String)> = sqlx::query_as(
        "SELECT challenge_name, challenge_value FROM p_domains.acme_orders
          WHERE workspace_id IS NOT DISTINCT FROM $1 AND challenge_value <> ''
            AND (challenge_name = $2 OR right(challenge_name, length($2) + 1) = '.' || $2)",
    )
    .bind(workspace)
    .bind(zone)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    for (name, value) in challenges {
        out.insert(
            (normalize(&name), "TXT".to_owned(), value),
            crate::acme::PURPOSE,
        );
    }
    for (host, record) in addresses(crate::served::in_zone(pool, workspace, zone).await?) {
        out.insert(record_of(host, record), "address");
    }
    Ok(out)
}

/// A managed record's row, as the sync reads it.
#[derive(Debug)]
struct Row {
    id: String,
    name: String,
    kind: String,
    value: String,
    wanted: bool,
    state: String,
    provider_ref: Option<String>,
    confirmed: bool,
}

async fn rows(pool: &PgPool, connection: &str) -> Result<Vec<Row>, OneError> {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        String,
        bool,
        String,
        Option<String>,
        bool,
    )> = sqlx::query_as(
        "SELECT id, name, type, value, wanted, state, provider_ref,
                    replace_confirmed_by IS NOT NULL
               FROM p_domains.managed_records WHERE dns_provider_id = $1",
    )
    .bind(connection)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .map(
            |(id, name, kind, value, wanted, state, provider_ref, confirmed)| Row {
                id,
                name,
                kind,
                value,
                wanted,
                state,
                provider_ref,
                confirmed,
            },
        )
        .collect())
}

async fn mark(
    pool: &PgPool,
    id: &str,
    state: &str,
    provider_ref: Option<&str>,
    foreign_value: Option<&str>,
    last_error: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_domains.managed_records
            SET state = $2, provider_ref = COALESCE($3, provider_ref), foreign_value = $4,
                last_error = $5, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(state)
    .bind(provider_ref)
    .bind(foreign_value)
    .bind(last_error)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Brings a connection's zone to what is wanted (see the module's docs).
///
/// # Errors
/// `NotFound` for an unknown connection; the provider's (`Upstream`, `Invalid`) when it refuses
/// the token or does not answer — the connection is marked `failing` with the reason.
pub(crate) async fn sync(deps: &Deps, connection: &str) -> Result<Synced, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    lock(&mut tx, connection).await?;
    let opened = open(deps, None, connection).await?;
    let outcome = sync_opened(deps, connection, &opened).await;
    let (status, error) = match &outcome {
        Ok(_) => ("connected", None),
        Err(e) => ("failing", Some(e.to_string())),
    };
    if let (None, Some(error)) = (&opened.workspace, &error) {
        // No team watches the installation's zones: the operator reads it here.
        tracing::warn!(zone = %opened.access.zone, error = %error, "installation DNS zone failing");
    }
    sqlx::query(
        "UPDATE p_domains.dns_providers
            SET status = $2, last_error = $3,
                synced_at = CASE WHEN $3 IS NULL THEN now() ELSE synced_at END
          WHERE id = $1",
    )
    .bind(connection)
    .bind(status)
    .bind(error)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    outcome.map_err(denied)
}

#[allow(clippy::needless_pass_by_value, reason = "the shape `map_err` takes")]
fn store(e: OneError) -> DnsError {
    DnsError::Unavailable(e.to_string())
}

/// Records what is wanted now: a row for each wanted record (new ones `pending`), and every other
/// row of the connection no longer wanted.
async fn want(deps: &Deps, connection: &str, opened: &Opened) -> Result<(), DnsError> {
    let wanted = wanted(&deps.pool, opened.workspace.as_deref(), &opened.access.zone)
        .await
        .map_err(store)?;
    for ((name, kind, value), purpose) in &wanted {
        sqlx::query(
            "INSERT INTO p_domains.managed_records
                 (id, dns_provider_id, workspace_id, name, type, value, ttl, purpose)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (dns_provider_id, name, type, value) DO UPDATE
                SET wanted = true, purpose = excluded.purpose, updated_at = now()
              WHERE NOT p_domains.managed_records.wanted",
        )
        .bind(format!(
            "{connection}-{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ))
        .bind(connection)
        .bind(&opened.workspace)
        .bind(name)
        .bind(kind)
        .bind(value)
        .bind(i32::try_from(TTL).unwrap_or(300))
        .bind(*purpose)
        .execute(&deps.pool)
        .await
        .map_err(|e| store(pg(e)))?;
    }
    for row in rows(&deps.pool, connection).await.map_err(store)? {
        if !row.wanted
            || wanted.contains_key(&(row.name.clone(), row.kind.clone(), row.value.clone()))
        {
            continue;
        }
        sqlx::query("UPDATE p_domains.managed_records SET wanted = false WHERE id = $1")
            .bind(&row.id)
            .execute(&deps.pool)
            .await
            .map_err(|e| store(pg(e)))?;
    }
    Ok(())
}

async fn sync_opened(deps: &Deps, connection: &str, opened: &Opened) -> Result<Synced, DnsError> {
    let (writer, access) = (&opened.writer, &opened.access);
    want(deps, connection, opened).await?;
    let rows = rows(&deps.pool, connection).await.map_err(store)?;
    // What the zone holds under this connection's tags (one read for the whole zone).
    let held = writer.list_managed(access).await?;
    let ours: BTreeSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    let mut done = Synced::default();
    // Present means the tagged record itself, at its name with its value: a provider may report
    // a tag whose record is gone (a companion left by a crash), which must not count.
    let tagged: BTreeSet<(&str, &str, &str)> = held
        .iter()
        .filter_map(|r| Some((r.managed.as_deref()?, r.name.as_str(), r.value.as_str())))
        .collect();

    for row in &rows {
        if !row.wanted {
            if let Some(reference) = &row.provider_ref {
                writer.delete_record(access, reference).await?;
                done.removed += 1;
            }
            sqlx::query("DELETE FROM p_domains.managed_records WHERE id = $1 AND NOT wanted")
                .bind(&row.id)
                .execute(&deps.pool)
                .await
                .map_err(|e| store(pg(e)))?;
            continue;
        }
        let Some(kind) = RecordType::parse(&row.kind) else {
            continue;
        };
        if row.state == "written"
            && tagged.contains(&(row.id.as_str(), row.name.as_str(), row.value.as_str()))
        {
            continue;
        }
        // Read the name: is anything foreign in the way?
        let at = writer.records(access, &row.name).await?;
        let blocking: Vec<_> = at
            .iter()
            .filter(|r| {
                r.blocks(kind)
                    && !r.managed.as_deref().is_some_and(|m| ours.contains(m))
                    && !(r.kind == Some(kind) && r.value == row.value && r.managed.is_none())
            })
            .collect();
        // The same value already there without a tag is someone's own copy: it is foreign too,
        // but it answers what is wanted, so nothing is written and nothing waits.
        if at
            .iter()
            .any(|r| r.kind == Some(kind) && r.value == row.value && r.managed.is_none())
            && blocking.is_empty()
        {
            mark(&deps.pool, &row.id, "written", None, None, None)
                .await
                .map_err(store)?;
            continue;
        }
        if !blocking.is_empty() {
            let foreign = blocking
                .iter()
                .map(|r| format!("{} {}", r.kind_name, r.value))
                .collect::<Vec<_>>()
                .join(", ");
            if !row.confirmed {
                mark(&deps.pool, &row.id, "conflict", None, Some(&foreign), None)
                    .await
                    .map_err(store)?;
                done.conflicts += 1;
                continue;
            }
            for r in &blocking {
                writer.delete_record(access, &r.reference).await?;
            }
        }
        let record = Record {
            name: row.name.clone(),
            kind,
            value: row.value.clone(),
            ttl: TTL,
        };
        match writer.upsert_record(access, &record, &row.id).await {
            Ok(reference) => {
                mark(&deps.pool, &row.id, "written", Some(&reference), None, None)
                    .await
                    .map_err(store)?;
                done.written += 1;
            }
            Err(DnsError::Invalid(why)) => {
                mark(&deps.pool, &row.id, "failed", None, None, Some(&why))
                    .await
                    .map_err(store)?;
                done.failed += 1;
            }
            Err(e) => return Err(e),
        }
    }

    done.removed += strays(opened, connection, &held, &ours).await?;
    Ok(done)
}

/// Removes the records tagged with this connection's ids that no row knows: left by a crash
/// between the provider's write and the row, or by a row already forgotten (decision 18).
async fn strays(
    opened: &Opened,
    connection: &str,
    held: &[ever_one_dns_api::ZoneRecord],
    ours: &BTreeSet<&str>,
) -> Result<usize, DnsError> {
    let prefix = format!("{connection}-");
    let mut removed = 0;
    for r in held {
        let Some(id) = r.managed.as_deref() else {
            continue;
        };
        if id.starts_with(&prefix) && !ours.contains(id) {
            opened
                .writer
                .delete_record(&opened.access, &r.reference)
                .await?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// The connections to sync: one, or every one (the hourly pass).
///
/// # Errors
/// The store's.
pub(crate) async fn all(pool: &PgPool) -> Result<Vec<String>, OneError> {
    sqlx::query_scalar("SELECT id FROM p_domains.dns_providers ORDER BY id")
        .fetch_all(pool)
        .await
        .map_err(pg)
}

#[cfg(test)]
mod tests {
    use super::{InstallationZone, Points, addresses, installation_id};

    fn row(host: &str, v4: &[&str], relay: Option<&str>) -> crate::served::Row {
        (
            host.into(),
            v4.iter().map(|a| (*a).to_owned()).collect(),
            Vec::new(),
            relay.map(str::to_owned),
        )
    }

    /// Decision 12a with 17: a host only nodes without public ingress serve points at
    /// the relay, once; a host a public node serves too keeps its addresses alone, as a `CNAME`
    /// stands alone at its name.
    #[test]
    fn a_relayed_host_points_at_the_relay_and_an_addressed_one_keeps_its_addresses() {
        let out = addresses(vec![
            row("One-Home.Ever.App.", &[], Some("one-relay.ever.co")),
            row("one-home.ever.app", &[], Some("one-relay.ever.co")),
            row("one-both.ever.app", &["203.0.113.7"], None),
            row("one-both.ever.app", &[], Some("one-relay.ever.co")),
            row("one-public.ever.app", &["203.0.113.8", "203.0.113.9"], None),
        ]);
        assert_eq!(
            out,
            [
                (
                    "one-both.ever.app".to_owned(),
                    Points::V4("203.0.113.7".into())
                ),
                (
                    "one-home.ever.app".to_owned(),
                    Points::Relay("one-relay.ever.co".into())
                ),
                (
                    "one-public.ever.app".to_owned(),
                    Points::V4("203.0.113.8".into())
                ),
                (
                    "one-public.ever.app".to_owned(),
                    Points::V4("203.0.113.9".into())
                ),
            ]
        );
    }

    fn zone(name: &str, token_env: &str) -> InstallationZone {
        InstallationZone {
            provider: "fake".into(),
            zone: name.into(),
            token_env: token_env.into(),
        }
    }

    #[test]
    fn an_installation_zone_is_checked_and_its_id_never_changes() {
        let z = zone("Ever.App", "ONE_DNS_TOKEN").checked().unwrap();
        assert_eq!(z.zone, "ever.app");
        assert_eq!(z.id(), installation_id("ever.app"));
        assert_eq!(
            z.id().len(),
            "dnp_i".len() + 24,
            "fixed length: no id prefixes another"
        );
        assert_ne!(z.id(), installation_id("example.net"));
        assert!(zone("*.ever.app", "ONE_DNS_TOKEN").checked().is_err());
        assert!(zone("ever.app", " ").checked().is_err());
    }
}
