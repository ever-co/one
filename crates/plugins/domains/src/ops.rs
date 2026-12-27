//! Domain operations — one implementation behind the routes, the actions and the re-check job.

use ever_one_core::{AccountId, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgConnection};
use ever_one_dns_api::{DnsError, RecordType, normalize};
use ever_one_project_registry_api::{ConfigFile, ConfigWrite, ProjectRef};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::Deps;

/// The most domains one team may hold.
pub(crate) const MAX_PER_WORKSPACE: i64 = 100;

/// Who is acting, and where.
pub(crate) struct Actor {
    pub(crate) principal: Principal,
    pub(crate) account: AccountId,
    pub(crate) workspace: WorkspaceId,
}

/// A project a domain is attached to.
#[derive(Debug, Clone, Serialize)]
pub struct Attached {
    /// Project id.
    pub project_id: String,
    /// Whether the registry entry (`deploy.domains[]`) carries it yet.
    pub committed: bool,
}

/// A domain as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Domain {
    /// Id.
    pub id: String,
    /// The name (lowercase).
    pub name: String,
    /// `pending`, `verifying`, `verified`, `failed`.
    pub status: String,
    /// The challenge.
    pub challenge: Challenge,
    /// First verified.
    #[serde(with = "time::serde::rfc3339::option")]
    pub verified_at: Option<OffsetDateTime>,
    /// Last looked up.
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_checked_at: Option<OffsetDateTime>,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Attached projects.
    pub attached: Vec<Attached>,
    /// Where the name pointed at the last check: `state` `served`, `proxied` (with the
    /// proxy and the offer of the upstream-terminated mode), `elsewhere` or `none`; absent until
    /// checked, and for a wildcard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointing: Option<Value>,
    /// How its hosts are served.
    pub tls: DomainTls,
    /// Its hosts answer `Strict-Transport-Security`.
    pub hsts: bool,
    /// Its `www`/apex setting: `none`, `to-www` or `to-apex`.
    pub redirect: String,
}

/// How a domain's hosts are served (decision 11).
#[derive(Debug, Clone, Serialize)]
pub struct DomainTls {
    /// `acme` (ACME on the node, or a certificate One holds) or `upstream-terminated`.
    pub mode: String,
    /// For `upstream-terminated`: the ranges HTTP on 80 is served to (CIDRs).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trusted: Vec<String>,
}

/// The record that proves control.
#[derive(Debug, Clone, Serialize)]
pub struct Challenge {
    /// `dns-txt` or `dns-cname`.
    pub method: String,
    /// `_ever-challenge.<name>`.
    pub record_name: String,
    /// `ever-verify=<32 hex>` or `<32 hex>.dcv.ever.internal`.
    pub record_value: String,
}

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// R82: a name a team may claim, by the contract's shared rule (`check_claimable_name`, which
/// single sign-on domains use too).
pub(crate) fn check_name(raw: &str, reserved: &[String]) -> Result<String, OneError> {
    ever_one_dns_api::check_claimable_name(raw, reserved)
        .map_err(|why| OneError::invalid(format!("invalid-name: {why}")))
}

/// A name a team may add to its pool (decision 13): a claimable name ([`check_name`]) or a
/// wildcard of one, `*.<name>`, whose verification record is the apex's.
pub(crate) fn check_pool_name(raw: &str, reserved: &[String]) -> Result<String, OneError> {
    let raw = raw.trim();
    let Some(apex) = raw.strip_prefix("*.") else {
        return check_name(raw, reserved);
    };
    if apex.contains('*') {
        return Err(OneError::invalid(
            "invalid-name: a wildcard is one leading `*.` label",
        ));
    }
    Ok(format!("*.{}", check_name(apex, reserved)?))
}

/// The name a pool domain's verification record sits under: the apex of a wildcard (decision 13),
/// the name itself otherwise.
pub(crate) fn apex(name: &str) -> &str {
    name.strip_prefix("*.").unwrap_or(name)
}

/// The wildcard that covers `host` (one label down), when it has a parent of two labels or more.
pub(crate) fn wildcard_of(host: &str) -> Option<String> {
    if host.starts_with("*.") {
        return None;
    }
    let (_, rest) = host.split_once('.')?;
    rest.contains('.').then(|| format!("*.{rest}"))
}

/// What the workspace holds for a route host (decision 5): a verified domain of that name, or a
/// verified wildcard one label above it.
pub(crate) enum Held {
    /// The verified domain (`id`) that covers the host.
    Verified(String),
    /// A domain of that name, or a wildcard above it, the workspace has not verified.
    Unverified,
    /// Nothing.
    Missing,
}

/// The verified pool domain that lets `host` answer a route of the workspace: the domain itself,
/// or a verified wildcard one label above it.
///
/// # Errors
/// The store's.
pub(crate) async fn held(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    host: &str,
) -> Result<Held, OneError> {
    let mut names = vec![host.to_owned()];
    names.extend(wildcard_of(host));
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, name, status FROM p_domains.domains WHERE workspace_id = $1 AND name = ANY($2)",
    )
    .bind(workspace.to_string())
    .bind(&names)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let verified = |n: &str| {
        rows.iter()
            .find(|(_, name, status)| name == n && status == "verified")
            .map(|(id, _, _)| id.clone())
    };
    Ok(match names.iter().find_map(|n| verified(n)) {
        Some(id) => Held::Verified(id),
        None if !rows.is_empty() => Held::Unverified,
        None => Held::Missing,
    })
}

fn random_hex() -> String {
    let bytes: [u8; 16] = rand::random();
    hex::encode(bytes)
}

fn challenge_for(name: &str, method: &str) -> Challenge {
    let token = random_hex();
    Challenge {
        method: method.to_owned(),
        record_name: format!("_ever-challenge.{}", apex(name)),
        record_value: if method == "dns-cname" {
            format!("{token}.dcv.ever.internal")
        } else {
            format!("ever-verify={token}")
        },
    }
}

const COLUMNS: &str = "id, name, status, method, record_name, record_value, verified_at, last_checked_at, created_at, pointing, tls_mode, trusted, hsts, redirect";

async fn attachments(conn: &mut PgConnection, domain: &str) -> Result<Vec<Attached>, OneError> {
    let rows = sqlx::query(
        "SELECT project_id, committed FROM p_domains.attachments WHERE domain_id = $1 ORDER BY created_at",
    )
    .bind(domain)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(Attached {
                project_id: r.try_get("project_id").map_err(pg)?,
                committed: r.try_get("committed").map_err(pg)?,
            })
        })
        .collect()
}

fn row(r: &sqlx::postgres::PgRow) -> Result<Domain, OneError> {
    Ok(Domain {
        id: r.try_get("id").map_err(pg)?,
        name: r.try_get("name").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        challenge: Challenge {
            method: r.try_get("method").map_err(pg)?,
            record_name: r.try_get("record_name").map_err(pg)?,
            record_value: r.try_get("record_value").map_err(pg)?,
        },
        verified_at: r.try_get("verified_at").map_err(pg)?,
        last_checked_at: r.try_get("last_checked_at").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        attached: Vec::new(),
        pointing: r.try_get("pointing").map_err(pg)?,
        tls: DomainTls {
            mode: r.try_get("tls_mode").map_err(pg)?,
            trusted: r.try_get("trusted").map_err(pg)?,
        },
        hsts: r.try_get("hsts").map_err(pg)?,
        redirect: r.try_get("redirect").map_err(pg)?,
    })
}

pub(crate) async fn list(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Vec<Domain>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_domains.domains WHERE workspace_id = $1 ORDER BY name"
    )))
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let mut d = row(r)?;
        d.attached = attachments(conn, &d.id).await?;
        out.push(d);
    }
    Ok(out)
}

pub(crate) async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    name: &str,
) -> Result<Domain, OneError> {
    let name = normalize(name);
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_domains.domains WHERE workspace_id = $1 AND name = $2"
    )))
    .bind(workspace.to_string())
    .bind(&name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("unknown-domain"))?;
    let mut d = row(&r)?;
    d.attached = attachments(conn, &d.id).await?;
    Ok(d)
}

pub(crate) async fn audit_and_publish(
    tx: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    domain: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(principal, action)
            .in_workspace(workspace)
            .target(format!("domain:{domain}"))
            .data(data.clone()),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        tx,
        &PendingEvent::new(format!("domains:{workspace}"), action, data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

pub(crate) async fn add(
    deps: &Deps,
    actor: &Actor,
    raw: &str,
    method: Option<&str>,
) -> Result<Domain, OneError> {
    let name = check_pool_name(raw, &deps.reserved)?;
    let method @ ("dns-txt" | "dns-cname") = method.unwrap_or("dns-txt") else {
        return Err(OneError::invalid("method is dns-txt or dns-cname"));
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let count: i64 =
        sqlx::query("SELECT count(*) AS n FROM p_domains.domains WHERE workspace_id = $1")
            .bind(actor.workspace.to_string())
            .fetch_one(&mut *tx)
            .await
            .map_err(pg)?
            .try_get("n")
            .map_err(pg)?;
    if count >= MAX_PER_WORKSPACE {
        return Err(OneError::TooMany(format!(
            "a team can hold {MAX_PER_WORKSPACE} domains"
        )));
    }
    let c = challenge_for(&name, method);
    let id = ulid::Ulid::new().to_string().to_lowercase();
    sqlx::query(
        "INSERT INTO p_domains.domains
            (id, workspace_id, name, status, method, record_name, record_value, created_by)
         VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7)",
    )
    .bind(&id)
    .bind(actor.workspace.to_string())
    .bind(&name)
    .bind(&c.method)
    .bind(&c.record_name)
    .bind(&c.record_value)
    .bind(actor.account.to_string())
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        if e.as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            OneError::Conflict("domain-exists: this team already added that domain".into())
        } else {
            pg(e)
        }
    })?;
    audit_and_publish(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "domain.added",
        &name,
        json!({ "name": name, "method": c.method }),
    )
    .await?;
    let d = get(&mut tx, actor.workspace, &name).await?;
    // A connected zone that holds it gets its verification record (spec 027 / H06 decision 14).
    crate::dns::nudge_for(&mut tx, actor.workspace, &d.challenge.record_name).await?;
    tx.commit().await.map_err(pg)?;
    Ok(d)
}

/// What a verification found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    Match,
    NoMatch,
}

async fn look(deps: &Deps, d: &Domain) -> Result<Found, OneError> {
    let resolver = deps
        .resolvers
        .current()
        .ok_or_else(|| OneError::NotConfigured("no DNS resolver is configured".into()))?;
    let kind = if d.challenge.method == "dns-cname" {
        RecordType::Cname
    } else {
        RecordType::Txt
    };
    let records = resolver
        .lookup(&d.challenge.record_name, kind)
        .await
        .map_err(|e| match e {
            DnsError::Unavailable(why) => OneError::Upstream {
                service: "dns".into(),
                message: format!("verification-unavailable: {why}"),
            },
            DnsError::Invalid(why) => OneError::invalid(why),
            DnsError::Denied(why) => OneError::Upstream {
                service: "dns".into(),
                message: why,
            },
        })?;
    let wanted = d.challenge.record_value.trim();
    let matched = records.iter().any(|r| match kind {
        RecordType::Cname => normalize(r) == normalize(wanted),
        _ => r.trim() == wanted,
    });
    Ok(if matched {
        Found::Match
    } else {
        Found::NoMatch
    })
}

/// Where a domain's name points, or `None` for a wildcard (its apex's own records say
/// nothing of the hosts below) or when DNS could not answer (the last check's stays).
async fn point(deps: &Deps, workspace: WorkspaceId, d: &Domain) -> Option<Value> {
    if d.name.starts_with("*.") {
        return None;
    }
    let resolver = deps.resolvers.current()?;
    let mut addresses: Vec<std::net::IpAddr> = Vec::new();
    for kind in [RecordType::A, RecordType::Aaaa] {
        match resolver.lookup(&d.name, kind).await {
            Ok(found) => addresses.extend(
                found
                    .iter()
                    .filter_map(|a| a.trim().parse::<std::net::IpAddr>().ok()),
            ),
            Err(e) => {
                tracing::debug!(domain = %d.name, error = %e, "domains: the address check did not answer");
                return None;
            }
        }
    }
    let served: Vec<(Vec<String>, Vec<String>)> = match sqlx::query_as(
        "SELECT v4, v6 FROM p_domains.served_hosts WHERE workspace_id = $1 AND host = $2",
    )
    .bind(workspace.to_string())
    .bind(&d.name)
    .fetch_all(&deps.pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(domain = %d.name, error = %e, "domains: the serving nodes were not read");
            return None;
        }
    };
    let mut nodes: Vec<std::net::IpAddr> = served
        .iter()
        .flat_map(|(v4, v6)| v4.iter().chain(v6))
        .filter_map(|a| a.parse().ok())
        .collect();
    nodes.sort_unstable();
    nodes.dedup();
    Some(crate::proxies::pointing(&addresses, &nodes, &deps.proxies))
}

/// Verifies a domain: `verifying` while it looks, then `verified` on a real match, `failed` on
/// none, and unchanged (with `verification-unavailable`) when DNS could not answer. Idempotent.
/// It also records where the name points, which never changes `status`.
pub(crate) async fn verify(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    name: &str,
) -> Result<Domain, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let d = get(&mut conn, workspace, name).await?;
    drop(conn);
    let previous = d.status.clone();
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verifying', updated_at = now() WHERE id = $1",
    )
    .bind(&d.id)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    let found = match look(deps, &d).await {
        Ok(found) => found,
        Err(e) => {
            // DNS did not answer: nothing changes but the time we tried (R82).
            let _ = sqlx::query(
                "UPDATE p_domains.domains SET status = $2, last_checked_at = now(), updated_at = now() WHERE id = $1",
            )
            .bind(&d.id)
            .bind(&previous)
            .execute(&deps.pool)
            .await;
            return Err(e);
        }
    };
    let pointing = point(deps, workspace, &d).await;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (status, action) = match found {
        Found::Match => ("verified", "domain.verified"),
        Found::NoMatch => ("failed", "domain.failed"),
    };
    let updated = sqlx::query(
        "UPDATE p_domains.domains
            SET status = $2,
                verified_at = CASE WHEN $2 = 'verified' THEN COALESCE(verified_at, now()) ELSE NULL END,
                pointing = COALESCE($3, pointing),
                last_checked_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(&d.id)
    .bind(status)
    .bind(&pointing)
    .execute(&mut *tx)
    .await;
    if let Err(e) = updated {
        if e.as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            drop(tx);
            let _ = sqlx::query(
                "UPDATE p_domains.domains SET status = $2, last_checked_at = now() WHERE id = $1",
            )
            .bind(&d.id)
            .bind(&previous)
            .execute(&deps.pool)
            .await;
            return Err(OneError::Conflict(
                "verified-elsewhere: another team has verified this name; it must be removed there first"
                    .into(),
            ));
        }
        return Err(pg(e));
    }
    // A bound domain that became verified, or stopped being, changes what its routes answer.
    if (status == "verified") != (previous == "verified") {
        crate::refresh::queue_domain(&mut tx, workspace, &d.id).await?;
    }
    if status == previous {
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("domains:{workspace}"),
                "domain.checked",
                json!({ "name": d.name, "status": status }),
            ),
        )
        .await
        .map_err(OneError::from)?;
    } else {
        audit_and_publish(
            &mut tx,
            principal,
            workspace,
            action,
            &d.name,
            json!({ "name": d.name, "status": status, "previous": previous }),
        )
        .await?;
    }
    let out = get(&mut tx, workspace, &d.name).await?;
    tx.commit().await.map_err(pg)?;
    Ok(out)
}

/// Sets how a domain's hosts are served (decision 11): `acme`, or `upstream-terminated`
/// behind a proxy trusted by its `trusted` ranges. Without `trusted` the mode takes the ranges of
/// the proxy the last check found in front of the name. The bound routes are sent again.
///
/// # Errors
/// `Invalid` for an unknown mode, a range that is not a CIDR, or upstream-terminated with no
/// ranges given and no proxy found; `NotFound` for a domain the workspace does not hold.
pub(crate) async fn set_tls(
    deps: &Deps,
    actor: &Actor,
    name: &str,
    mode: &str,
    trusted: Option<Vec<String>>,
) -> Result<Domain, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let d = get(&mut tx, actor.workspace, name).await?;
    let trusted = match (mode, trusted) {
        ("acme", None) => Vec::new(),
        ("acme", Some(_)) => {
            return Err(OneError::invalid(
                "`trusted` goes with mode `upstream-terminated` only",
            ));
        }
        ("upstream-terminated", Some(given)) => {
            let given: Vec<String> = given.iter().map(|r| r.trim().to_owned()).collect();
            if given.is_empty() {
                return Err(OneError::invalid("`trusted` names no range"));
            }
            if let Some(bad) = given.iter().find(|r| crate::proxies::cidr(r).is_none()) {
                return Err(OneError::invalid(format!("`{bad}` is not a CIDR")));
            }
            given
        }
        ("upstream-terminated", None) => {
            let found = d
                .pointing
                .as_ref()
                .filter(|p| p["state"] == "proxied")
                .and_then(|p| p["proxy"].as_str());
            let Some(proxy) = found.and_then(|n| deps.proxies.iter().find(|p| p.name == n)) else {
                return Err(OneError::invalid(
                    "no proxy was found in front of this domain at its last check: verify it again, or name the `trusted` ranges",
                ));
            };
            proxy.ranges.clone()
        }
        (other, _) => {
            return Err(OneError::invalid(format!(
                "unknown TLS mode `{other}` (acme, upstream-terminated)"
            )));
        }
    };
    if d.tls.mode == mode && d.tls.trusted == trusted {
        return Ok(d);
    }
    sqlx::query(
        "UPDATE p_domains.domains SET tls_mode = $2, trusted = $3, updated_at = now() WHERE id = $1",
    )
    .bind(&d.id)
    .bind(mode)
    .bind(&trusted)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    crate::refresh::queue_domain(&mut tx, actor.workspace, &d.id).await?;
    audit_and_publish(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "domain.tls_changed",
        &d.name,
        json!({ "name": d.name, "mode": mode, "previous": d.tls.mode, "trusted": trusted }),
    )
    .await?;
    let out = get(&mut tx, actor.workspace, &d.name).await?;
    tx.commit().await.map_err(pg)?;
    Ok(out)
}

/// Turns HSTS on or off for a domain's hosts; the nodes serving them follow.
///
/// # Errors
/// `NotFound` for a domain the workspace does not have; the store's.
pub(crate) async fn set_hsts(
    deps: &Deps,
    actor: &Actor,
    name: &str,
    on: bool,
) -> Result<Domain, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let d = get(&mut tx, actor.workspace, name).await?;
    if d.hsts == on {
        return Ok(d);
    }
    sqlx::query("UPDATE p_domains.domains SET hsts = $2, updated_at = now() WHERE id = $1")
        .bind(&d.id)
        .bind(on)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    crate::refresh::queue_domain(&mut tx, actor.workspace, &d.id).await?;
    audit_and_publish(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "domain.hsts_changed",
        &d.name,
        json!({ "name": d.name, "hsts": on }),
    )
    .await?;
    let out = get(&mut tx, actor.workspace, &d.name).await?;
    tx.commit().await.map_err(pg)?;
    Ok(out)
}

/// Where a domain's `www`/apex setting `mode` sends its name on to, or why it cannot: a
/// wildcard has no single name to send, `to-www` needs a name without `www.`, and `to-apex` a
/// `www.` name below an apex.
fn redirect_target(name: &str, mode: &str) -> Result<Option<String>, OneError> {
    match mode {
        "none" => Ok(None),
        _ if name.starts_with("*.") => Err(OneError::invalid(
            "a wildcard domain has no www/apex setting: set it on the name itself",
        )),
        "to-www" if name.starts_with("www.") => Err(OneError::invalid(format!(
            "{name} already starts with www.: set to-apex on it, or to-www on its apex"
        ))),
        "to-www" => Ok(Some(format!("www.{name}"))),
        "to-apex" => match name.strip_prefix("www.") {
            Some(apex) if apex.contains('.') => Ok(Some(apex.to_owned())),
            _ => Err(OneError::invalid(format!(
                "{name} is not a www. name: set to-www on it, or to-apex on www.{name}"
            ))),
        },
        _ => Err(OneError::invalid("mode is none, to-www or to-apex")),
    }
}

/// Sets a domain's `www`/apex setting; the nodes serving its name follow.
///
/// # Errors
/// Not found; an invalid mode for the name; the store's.
pub(crate) async fn set_redirect(
    deps: &Deps,
    actor: &Actor,
    name: &str,
    mode: &str,
) -> Result<Domain, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let d = get(&mut tx, actor.workspace, name).await?;
    redirect_target(&d.name, mode)?;
    if d.redirect == mode {
        return Ok(d);
    }
    sqlx::query("UPDATE p_domains.domains SET redirect = $2, updated_at = now() WHERE id = $1")
        .bind(&d.id)
        .bind(mode)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    crate::refresh::queue_domain(&mut tx, actor.workspace, &d.id).await?;
    audit_and_publish(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "domain.redirect_changed",
        &d.name,
        json!({ "name": d.name, "redirect": mode }),
    )
    .await?;
    let out = get(&mut tx, actor.workspace, &d.name).await?;
    tx.commit().await.map_err(pg)?;
    Ok(out)
}

/// What the verified domains of `workspace` ask of each of `hosts`: HSTS, by name or
/// through its wildcard (a domain of the exact name wins over the wildcard), and the host a
/// domain of the exact name sends it on to. Hosts asked nothing are left out.
///
/// # Errors
/// The store's.
pub(crate) async fn host_settings(
    pool: &ever_one_db::PgPool,
    workspace: WorkspaceId,
    hosts: &[String],
) -> Result<Vec<(String, bool, Option<String>)>, OneError> {
    if hosts.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, bool, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (h.host) h.host, d.name, d.hsts, d.redirect
           FROM unnest($2::text[]) AS h(host)
           JOIN p_domains.domains d
             ON d.workspace_id = $1 AND d.status = 'verified'
            AND (d.name = h.host OR d.name = '*.' || substr(h.host, strpos(h.host, '.') + 1))
          ORDER BY h.host, d.name = h.host DESC",
    )
    .bind(workspace.to_string())
    .bind(hosts)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .map(|(host, name, hsts, mode)| {
            // A mode the store holds was checked when it was set; one that no longer fits
            // (it cannot, the name never changes) sends nothing on.
            let to = (name == host)
                .then(|| redirect_target(&name, &mode).ok().flatten())
                .flatten();
            (host, hsts, to)
        })
        .filter(|(_, hsts, to)| *hsts || to.is_some())
        .collect())
}

/// The hosts among `hosts` served behind a trusted proxy: those of a verified
/// upstream-terminated domain of `workspace`, by name or through its wildcard (a domain of the
/// exact name wins over the wildcard), each with the ranges it trusts.
///
/// # Errors
/// The store's.
pub(crate) async fn terminated(
    pool: &ever_one_db::PgPool,
    workspace: WorkspaceId,
    hosts: &[String],
) -> Result<Vec<(String, Vec<String>)>, OneError> {
    if hosts.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, Vec<String>)> = sqlx::query_as(
        "SELECT DISTINCT ON (h.host) h.host, d.tls_mode, d.trusted
           FROM unnest($2::text[]) AS h(host)
           JOIN p_domains.domains d
             ON d.workspace_id = $1 AND d.status = 'verified'
            AND (d.name = h.host OR d.name = '*.' || substr(h.host, strpos(h.host, '.') + 1))
          ORDER BY h.host, d.name = h.host DESC",
    )
    .bind(workspace.to_string())
    .bind(hosts)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .filter(|(_, mode, _)| mode == "upstream-terminated")
        .map(|(host, _, trusted)| (host, trusted))
        .collect())
}

/// The result of attaching or detaching: per project, what happened to the registry mirror.
#[derive(Debug, Serialize)]
pub struct Mirrored {
    /// The project slug.
    pub project: String,
    /// The Git write.
    pub git: ConfigWrite,
}

/// R105: `deploy.domains[]` in the project's registry entry, with legacy `deploy.domain` folded
/// in (and kept).
async fn mirror(
    deps: &Deps,
    actor: &Actor,
    project: &ProjectRef,
    add: Option<&str>,
    remove: Option<&str>,
) -> ConfigWrite {
    let current = deps
        .projects
        .read_config(
            actor.workspace,
            Some(project),
            ConfigFile::ProjectEntry,
            actor.account,
        )
        .await
        .ok()
        .flatten();
    let deploy = current.as_ref().and_then(|c| c.get("deploy"));
    let mut list: Vec<String> = deploy
        .and_then(|d| d.get("domains"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if let Some(legacy) = deploy.and_then(|d| d.get("domain")).and_then(Value::as_str)
        && !list.iter().any(|d| d == legacy)
        && Some(legacy) != remove
    {
        list.insert(0, legacy.to_owned());
    }
    if let Some(a) = add
        && !list.iter().any(|d| d == a)
    {
        list.push(a.to_owned());
    }
    if let Some(r) = remove {
        list.retain(|d| d != r);
    }
    let patch = json!({ "deploy": { "domains": list } });
    match deps
        .projects
        .patch_config(
            actor.workspace,
            Some(project),
            ConfigFile::ProjectEntry,
            actor.account,
            &patch,
        )
        .await
    {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(error = %e, project = %project.slug, "domains: registry mirror failed");
            ConfigWrite::Deferred {
                reason: "git-error".into(),
            }
        }
    }
}

pub(crate) async fn attach(
    deps: &Deps,
    actor: &Actor,
    name: &str,
    slugs: &[String],
) -> Result<Vec<Mirrored>, OneError> {
    if slugs.is_empty() || slugs.len() > 50 {
        return Err(OneError::invalid("attach to between 1 and 50 projects"));
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let d = get(&mut conn, actor.workspace, name).await?;
    drop(conn);
    if d.status != "verified" {
        return Err(OneError::invalid(
            "not-verified: verify the domain before attaching it",
        ));
    }
    // A project's `deploy.domains[]` names hosts; a wildcard answers routes it is bound to.
    if d.name.starts_with("*.") {
        return Err(OneError::invalid(
            "a wildcard is bound to a resource route (`domains.bind`), not attached to projects",
        ));
    }
    // All or nothing: every project resolves before anything is written.
    let mut projects = Vec::with_capacity(slugs.len());
    for slug in slugs {
        projects.push(deps.projects.resolve(actor.workspace, slug).await?);
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    for p in &projects {
        let inserted = sqlx::query(
            "INSERT INTO p_domains.attachments (domain_id, project_id, workspace_id)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(&d.id)
        .bind(&p.id)
        .bind(actor.workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected();
        if inserted > 0 {
            audit_and_publish(
                &mut tx,
                &actor.principal,
                actor.workspace,
                "domain.attached",
                &d.name,
                json!({ "name": d.name, "project_id": p.id, "project": p.slug }),
            )
            .await?;
        }
    }
    tx.commit().await.map_err(pg)?;
    let mut out = Vec::with_capacity(projects.len());
    for p in &projects {
        let git = mirror(deps, actor, p, Some(&d.name), None).await;
        let committed = matches!(git, ConfigWrite::Committed { .. } | ConfigWrite::Unchanged);
        let _ = sqlx::query(
            "UPDATE p_domains.attachments SET committed = $3 WHERE domain_id = $1 AND project_id = $2",
        )
        .bind(&d.id)
        .bind(&p.id)
        .bind(committed)
        .execute(&deps.pool)
        .await;
        out.push(Mirrored {
            project: p.slug.clone(),
            git,
        });
    }
    Ok(out)
}

pub(crate) async fn detach(
    deps: &Deps,
    actor: &Actor,
    name: &str,
    slugs: &[String],
) -> Result<Vec<Mirrored>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let d = get(&mut conn, actor.workspace, name).await?;
    drop(conn);
    let mut projects = Vec::with_capacity(slugs.len());
    for slug in slugs {
        projects.push(deps.projects.resolve(actor.workspace, slug).await?);
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    for p in &projects {
        let removed = sqlx::query(
            "DELETE FROM p_domains.attachments WHERE domain_id = $1 AND project_id = $2",
        )
        .bind(&d.id)
        .bind(&p.id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected();
        if removed > 0 {
            let data = json!({ "name": d.name, "project_id": p.id, "project": p.slug });
            ever_one_audit::record(
                &mut tx,
                &ever_one_audit::Entry::new(&actor.principal, "domain.detached")
                    .in_workspace(actor.workspace)
                    .target(format!("domain:{}", d.name))
                    .data(data.clone())
                    // R133: the request that reverses it.
                    .undo(json!({
                        "method": "POST",
                        "path": format!("/v1/domains/{}/attach", d.name),
                        "body": { "projects": [p.slug] },
                    })),
            )
            .await
            .map_err(OneError::from)?;
            OutboxWriter::append(
                &mut tx,
                &PendingEvent::new(
                    format!("domains:{}", actor.workspace),
                    "domain.detached",
                    data,
                ),
            )
            .await
            .map_err(OneError::from)?;
        }
    }
    tx.commit().await.map_err(pg)?;
    let mut out = Vec::with_capacity(projects.len());
    for p in &projects {
        out.push(Mirrored {
            project: p.slug.clone(),
            git: mirror(deps, actor, p, None, Some(&d.name)).await,
        });
    }
    Ok(out)
}

pub(crate) async fn remove(deps: &Deps, actor: &Actor, name: &str) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let d = get(&mut tx, actor.workspace, name).await?;
    if !d.attached.is_empty() {
        return Err(OneError::Conflict(
            "still-attached: detach the domain from its projects first".into(),
        ));
    }
    // Its bindings go with it: their routes stop answering it.
    crate::refresh::queue_domain(&mut tx, actor.workspace, &d.id).await?;
    sqlx::query("DELETE FROM p_domains.domains WHERE id = $1")
        .bind(&d.id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    audit_and_publish(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "domain.removed",
        &d.name,
        json!({ "name": d.name }),
    )
    .await?;
    crate::dns::nudge_for(&mut tx, actor.workspace, &d.challenge.record_name).await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// The domains a re-check pass looks at: pending ones for 72 hours (every 5 minutes), verified
/// ones daily (C-REVOKE).
pub(crate) async fn due(deps: &Deps) -> Result<Vec<(WorkspaceId, String)>, OneError> {
    let rows = sqlx::query(
        "SELECT workspace_id, name FROM p_domains.domains
          WHERE (status IN ('pending', 'failed', 'verifying')
                 AND created_at > now() - interval '72 hours'
                 AND COALESCE(last_checked_at, created_at) < now() - interval '5 minutes')
             OR (status = 'verified'
                 AND COALESCE(last_checked_at, verified_at, created_at) < now() - interval '24 hours')
          ORDER BY last_checked_at NULLS FIRST LIMIT 200",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .filter_map(|r| {
            let ws: String = r.try_get("workspace_id").ok()?;
            let name: String = r.try_get("name").ok()?;
            Some(Ok((ws.parse().ok()?, name)))
        })
        .collect()
}

/// Spec 044 / H23: what of `all` the principal reads with `domains:read`. A domain is the
/// workspace's: all of them with the role (or a binding on the workspace), otherwise those attached
/// to a project a role binding reaches. Writing one (add, verify, attach, detach, remove) stays the
/// role's.
///
/// # Errors
/// Storage failures; the project directory's.
pub(crate) async fn visible(
    deps: &Deps,
    principal: &ever_one_core::Principal,
    workspace: WorkspaceId,
    all: Vec<Domain>,
) -> Result<Vec<Domain>, OneError> {
    let filter = deps
        .tenancy
        .visible(principal, workspace, "domains:read")
        .await?;
    if matches!(filter, ever_one_tenancy::ScopeFilter::All) {
        return Ok(all);
    }
    let projects: std::collections::HashMap<String, ever_one_core::AccessScope> = deps
        .projects
        .list(workspace)
        .await?
        .into_iter()
        .map(|p| (p.id.clone(), p.access_scope()))
        .collect();
    Ok(all
        .into_iter()
        .filter(|d| {
            d.attached.iter().any(|a| {
                projects
                    .get(&a.project_id)
                    .is_some_and(|scope| filter.matches(scope))
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{apex, challenge_for, check_name, check_pool_name, wildcard_of};

    #[test]
    fn names_are_checked_like_zero() {
        let reserved = vec!["ever.sh".to_owned()];
        assert_eq!(
            check_name("Careers.Acme.COM.", &reserved).unwrap(),
            "careers.acme.com"
        );
        assert!(check_name("*.acme.com", &reserved).is_err());
        assert!(check_name("1.2.3.4", &reserved).is_err());
        assert!(check_name("co.uk", &reserved).is_err());
        assert!(check_name("github.io", &reserved).is_err());
        assert!(check_name("acme", &reserved).is_err());
        assert!(check_name("site.ever.sh", &reserved).is_err());
        assert!(check_name("acme.co.uk", &reserved).is_ok());
    }

    /// Decision 13: a wildcard of a claimable name is a pool name; its record is the apex's.
    #[test]
    fn a_wildcard_is_verified_at_its_apex() {
        let reserved = vec!["ever.sh".to_owned()];
        assert_eq!(
            check_pool_name("*.M.Acme.com.", &reserved).unwrap(),
            "*.m.acme.com"
        );
        assert_eq!(
            check_pool_name("shop.acme.com", &reserved).unwrap(),
            "shop.acme.com"
        );
        for bad in [
            "*.co.uk",
            "*.github.io",
            "*.*.acme.com",
            "a.*.acme.com",
            "*.ever.sh",
            "*.com",
        ] {
            assert!(check_pool_name(bad, &reserved).is_err(), "{bad}");
        }
        // Zones and single sign-on domains stay plain names.
        assert!(check_name("*.acme.com", &reserved).is_err());
        assert_eq!(apex("*.m.acme.com"), "m.acme.com");
        assert_eq!(
            challenge_for("*.m.acme.com", "dns-txt").record_name,
            "_ever-challenge.m.acme.com"
        );
        assert_eq!(
            wildcard_of("t1.m.acme.com").as_deref(),
            Some("*.m.acme.com")
        );
        assert_eq!(wildcard_of("acme.com"), None);
        assert_eq!(wildcard_of("*.m.acme.com"), None);
    }
}
