//! Certificates One issues by DNS-01 (spec 027 / H06 decision 8, Q-H06-7).
//!
//! A bound wildcard (decision 13) cannot get a certificate from a node's HTTP-01 or TLS-ALPN-01,
//! so One orders it from the installation's ACME directory and answers the DNS-01 challenge
//! through the zone the workspace connected: the DNS token never leaves One. The challenge's
//! `TXT _acme-challenge.<apex>` is one of the records `domains.dns-sync` writes (purpose `acme`,
//! tagged like the others) and goes when the order ends. The certificate is kept like an
//! uploaded one (source `one-dns01`, key sealed) and served on every node answering the host
//! (`Tls::Certificate`); an uploaded one for the same host wins. It is renewed after two-thirds
//! of its lifetime. A failed attempt waits 10 minutes before the next.
//!
//! **The installation's wildcards** (decision 10b): for each generated zone (the
//! production and the non-production one) that one of the installation's own DNS zones holds
//! (`installation_dns`), One issues `*.<zone>` the same way, through that connection. Its order
//! and certificate belong to no workspace (`installation-wildcard`); it is renewed 30 days before
//! it ends, and only platform nodes are sent it, for the generated hosts they serve.
//!
//! `domains.certificates-issue` runs every minute: it opens orders for the hosts that need one
//! and moves each due order on by one step (order → record written and seen → challenge ready →
//! finalised and kept), so no run waits long.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_dns_api::RecordType;
use http_body_util::BodyExt;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType,
    Identifier, NewAccount, NewOrder, Order, OrderStatus, RetryPolicy,
};
use serde_json::json;

use ever_one_db::PgConnection;

use crate::Deps;
use crate::kept::{self, INSTALLATION_WILDCARD, ONE_DNS01};
use crate::ops::{apex, audit_and_publish, pg};

/// The job that opens and moves on One's DNS-01 orders.
pub(crate) const ISSUE_JOB: &str = "domains.certificates-issue";

/// The records' purpose in `p_domains.managed_records`.
pub(crate) const PURPOSE: &str = "acme";

/// How many times an order looks for its challenge record before it fails (about 10 minutes).
const LOOKS: i32 = 40;

/// The most orders one run moves on.
const PER_RUN: i64 = 10;

/// How many days before it ends the installation's wildcard is renewed (decision 10b).
const INSTALLATION_AHEAD_DAYS: i32 = 30;

/// An order in flight; one of the installation's wildcards has no workspace.
#[derive(Debug, sqlx::FromRow)]
struct Due {
    id: String,
    workspace_id: Option<String>,
    host: String,
    order_url: Option<String>,
    challenge_name: Option<String>,
    challenge_value: Option<String>,
    looks: i32,
}

/// What a step did.
enum Step {
    /// Look again after this many seconds.
    Later(i32),
    /// The certificate is kept; the order is over.
    Issued,
}

/// Opens an order for each host that needs one and moves the due ones on. How many certificates
/// were issued.
///
/// # Errors
/// The store's; an order's own failure is recorded on it instead.
pub(crate) async fn run(deps: &Deps) -> Result<usize, OneError> {
    prune(deps).await?;
    plan(deps).await?;
    // Leased: a run that dies leaves its orders to the next one after two minutes.
    let due: Vec<Due> = sqlx::query_as(
        "UPDATE p_domains.acme_orders SET next_at = now() + interval '2 minutes', updated_at = now()
          WHERE id IN (SELECT id FROM p_domains.acme_orders WHERE next_at <= now()
                        ORDER BY next_at LIMIT $1 FOR UPDATE SKIP LOCKED)
         RETURNING id, workspace_id, host, order_url, challenge_name, challenge_value, looks",
    )
    .bind(PER_RUN)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut issued = 0;
    for order in due {
        match step(deps, &order).await {
            Ok(Step::Issued) => issued += 1,
            Ok(Step::Later(seconds)) => {
                sqlx::query(
                    "UPDATE p_domains.acme_orders
                        SET next_at = now() + $2 * interval '1 second', updated_at = now()
                      WHERE id = $1",
                )
                .bind(&order.id)
                .bind(seconds)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
            }
            Err(e) => fail(deps, &order, &e.to_string()).await?,
        }
    }
    Ok(issued)
}

/// Whether workspace `$w` needs One to issue for host `$h` (SQL over a row's columns): a bound,
/// verified wildcard in a zone it connected, with no live certificate the team uploaded and none
/// from One that is not yet two-thirds through its lifetime.
macro_rules! needed {
    ($w:literal, $h:literal) => {
        concat!(
            "left(", $h, ", 2) = '*.'
             AND EXISTS (SELECT 1 FROM p_domains.bindings b
                           JOIN p_domains.domains d ON d.id = b.domain_id AND d.status = 'verified'
                          WHERE b.workspace_id = ", $w, " AND b.host = ", $h, ")
             AND EXISTS (SELECT 1 FROM p_domains.dns_providers p
                          WHERE p.workspace_id = ", $w, "
                            AND (substr(", $h, ", 3) = p.zone
                                 OR right(substr(", $h, ", 3), length(p.zone) + 1) = '.' || p.zone))
             AND NOT EXISTS (SELECT 1 FROM p_domains.certificates c
                              WHERE c.workspace_id = ", $w, " AND c.host = ", $h, "
                                AND ((c.source = 'uploaded' AND c.not_after > now())
                                  OR (c.source = 'one-dns01'
                                      AND now() < c.updated_at + (c.not_after - c.updated_at) * 2 / 3)))"
        )
    };
}

/// The installation's wildcards (decision 10b): `*.<zone>` for each generated zone that one
/// of the installation's own DNS zones holds.
fn installation_hosts(deps: &Deps) -> Vec<String> {
    let mut out = Vec::new();
    for zone in [&deps.edge.zones.prod, &deps.edge.zones.nonprod] {
        let zone = zone.trim().trim_end_matches('.').to_ascii_lowercase();
        let held = deps
            .installation_dns
            .iter()
            .any(|z| zone == z.zone || zone.ends_with(&format!(".{}", z.zone)));
        let host = format!("*.{zone}");
        if held && !zone.is_empty() && !out.contains(&host) {
            out.push(host);
        }
    }
    out
}

/// Whether the installation needs One to issue for host `$h` (SQL), one of `$1`: no certificate
/// of its own for it that lasts more than [`INSTALLATION_AHEAD_DAYS`] more days.
macro_rules! installation_needed {
    ($h:literal) => {
        concat!(
            $h,
            " = ANY($1)
             AND NOT EXISTS (SELECT 1 FROM p_domains.certificates c
                              WHERE c.workspace_id IS NULL AND c.host = ",
            $h,
            "
                                AND c.not_after > now() + make_interval(days => $2))"
        )
    };
}

/// Opens an order for each host that needs one.
async fn plan(deps: &Deps) -> Result<(), OneError> {
    sqlx::query(concat!(
        "INSERT INTO p_domains.acme_orders (id, workspace_id, host)
         SELECT DISTINCT 'ord_' || md5(x.workspace_id || ' ' || x.host), x.workspace_id, x.host
           FROM p_domains.bindings x
          WHERE ",
        needed!("x.workspace_id", "x.host"),
        " ON CONFLICT (workspace_id, host) DO NOTHING"
    ))
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    sqlx::query(concat!(
        "INSERT INTO p_domains.acme_orders (id, workspace_id, host)
         SELECT 'ord_i' || md5(x.host), NULL, x.host FROM unnest($1::text[]) AS x(host)
          WHERE ",
        installation_needed!("x.host"),
        " ON CONFLICT (workspace_id, host) DO NOTHING"
    ))
    .bind(installation_hosts(deps))
    .bind(INSTALLATION_AHEAD_DAYS)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Drops the orders whose host no longer needs one (unbound, no longer verified, its zone
/// disconnected, or the team uploaded a certificate meanwhile; for the installation, a zone no
/// longer in its settings); their records go with them.
async fn prune(deps: &Deps) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let mut gone: Vec<(Option<String>, Option<String>)> = sqlx::query_as(concat!(
        "DELETE FROM p_domains.acme_orders o WHERE o.workspace_id IS NOT NULL AND NOT (",
        needed!("o.workspace_id", "o.host"),
        ") RETURNING workspace_id, challenge_name"
    ))
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    gone.extend(
        sqlx::query_as::<_, (Option<String>, Option<String>)>(concat!(
            "DELETE FROM p_domains.acme_orders o WHERE o.workspace_id IS NULL AND NOT (",
            installation_needed!("o.host"),
            ") RETURNING workspace_id, challenge_name"
        ))
        .bind(installation_hosts(deps))
        .bind(INSTALLATION_AHEAD_DAYS)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?,
    );
    for (workspace, name) in gone {
        if let Some(name) = name {
            nudge(&mut tx, workspace.as_deref(), &name).await?;
        }
    }
    tx.commit().await.map_err(pg)
}

/// Queues a sync of the connections whose zone holds an order's challenge `name`: the
/// workspace's, or the installation's for one of its wildcards.
async fn nudge(tx: &mut PgConnection, workspace: Option<&str>, name: &str) -> Result<(), OneError> {
    match workspace {
        Some(w) => match w.parse::<WorkspaceId>() {
            Ok(w) => crate::dns::nudge_for(tx, w, name).await,
            Err(_) => Ok(()),
        },
        None => crate::dns::nudge_installation(tx, name).await,
    }
}

/// Where One's order for `host` stands: `None` without one, else the last attempt's failure, if
/// any (`domains.routes` says why a wildcard is not served yet).
///
/// # Errors
/// The store's.
pub(crate) async fn progress(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    host: &str,
) -> Result<Option<Option<String>>, OneError> {
    sqlx::query_scalar(
        "SELECT last_error FROM p_domains.acme_orders WHERE workspace_id = $1 AND host = $2",
    )
    .bind(workspace.to_string())
    .bind(host)
    .fetch_optional(pool)
    .await
    .map_err(pg)
}

async fn step(deps: &Deps, due: &Due) -> Result<Step, OneError> {
    let account = account(deps).await?;
    let (Some(url), Some(name), Some(value)) = (
        due.order_url.as_deref(),
        due.challenge_name.as_deref(),
        due.challenge_value.as_deref(),
    ) else {
        return open(deps, &account, due).await;
    };
    // The record must be out there before the CA looks (decision 8: honest checks); none is
    // wanted when the CA already holds the name's authorizations valid.
    if !value.is_empty() && !seen(deps, name, value).await {
        if due.looks + 1 >= LOOKS {
            return Err(OneError::Upstream {
                service: "dns".into(),
                message: format!("the challenge record {name} did not appear in DNS"),
            });
        }
        sqlx::query("UPDATE p_domains.acme_orders SET looks = looks + 1 WHERE id = $1")
            .bind(&due.id)
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
        return Ok(Step::Later(15));
    }
    let mut order = account.order(url.to_owned()).await.map_err(acme)?;
    if order.state().status == OrderStatus::Pending {
        let mut authorizations = order.authorizations();
        while let Some(authorization) = authorizations.next().await {
            let mut authorization = authorization.map_err(acme)?;
            if authorization.status != AuthorizationStatus::Pending {
                continue;
            }
            let mut challenge = authorization
                .challenge(ChallengeType::Dns01)
                .ok_or_else(|| OneError::invalid("the CA offers no DNS-01 challenge"))?;
            challenge.set_ready().await.map_err(acme)?;
        }
    }
    let retries = RetryPolicy::new()
        .initial_delay(Duration::from_millis(250))
        .timeout(Duration::from_secs(30));
    match order.poll_ready(&retries).await.map_err(acme)? {
        OrderStatus::Ready => {}
        status => {
            return Err(OneError::invalid(format!(
                "the CA left the order {status:?}"
            )));
        }
    }
    finish(deps, due, &mut order, &retries).await?;
    Ok(Step::Issued)
}

/// Opens the order and records its challenge; `domains.dns-sync` writes the record.
async fn open(deps: &Deps, account: &Account, due: &Due) -> Result<Step, OneError> {
    let identifiers = [Identifier::Dns(due.host.clone())];
    let mut order = account
        .new_order(&NewOrder::new(&identifiers))
        .await
        .map_err(acme)?;
    let url = order.url().to_owned();
    let mut value = None;
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization.map_err(acme)?;
        if authorization.status != AuthorizationStatus::Pending {
            continue;
        }
        let challenge = authorization
            .challenge(ChallengeType::Dns01)
            .ok_or_else(|| OneError::invalid("the CA offers no DNS-01 challenge"))?;
        value = Some(challenge.key_authorization().dns_value());
    }
    // Every authorization already valid (a recent order for the same name): the record is not
    // needed; the next step finds the order ready.
    let name = format!("_acme-challenge.{}", apex(&due.host));
    let value = value.unwrap_or_default();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "UPDATE p_domains.acme_orders
            SET order_url = $2, challenge_name = $3, challenge_value = $4, looks = 0,
                last_error = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(&due.id)
    .bind(&url)
    .bind(&name)
    .bind(&value)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    nudge(&mut tx, due.workspace_id.as_deref(), &name).await?;
    tx.commit().await.map_err(pg)?;
    Ok(Step::Later(5))
}

/// Finalises a ready order, keeps the certificate and ends the order (its record goes).
async fn finish(
    deps: &Deps,
    due: &Due,
    order: &mut Order,
    retries: &RetryPolicy,
) -> Result<(), OneError> {
    let key = rcgen::KeyPair::generate().map_err(OneError::internal)?;
    let csr = rcgen::CertificateParams::new(vec![due.host.clone()])
        .map_err(OneError::internal)?
        .serialize_request(&key)
        .map_err(OneError::internal)?;
    order.finalize_csr(csr.der()).await.map_err(acme)?;
    let chain = order.poll_certificate(retries).await.map_err(acme)?;
    let workspace = match due.workspace_id.as_deref() {
        Some(w) => Some(
            w.parse::<WorkspaceId>()
                .map_err(|_| OneError::internal("an order names an unknown workspace"))?,
        ),
        None => None,
    };
    let source = if workspace.is_some() {
        ONE_DNS01
    } else {
        INSTALLATION_WILDCARD
    };
    let kept = kept::store(
        &deps.pool,
        deps.sealer.as_deref(),
        workspace,
        &due.host,
        &chain,
        &key.serialize_pem(),
        source,
    )
    .await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query("DELETE FROM p_domains.acme_orders WHERE id = $1")
        .bind(&due.id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    if let Some(name) = &due.challenge_name {
        nudge(&mut tx, due.workspace_id.as_deref(), name).await?;
    }
    if let Some(workspace) = workspace {
        audit_and_publish(
            &mut tx,
            &Principal::System,
            workspace,
            "certificate.issued",
            &due.host,
            json!({
                "host": due.host,
                "not_after": kept.not_after.unix_timestamp(),
                "issuer": kept.issuer,
            }),
        )
        .await?;
        crate::refresh::queue_host(&mut tx, workspace, &due.host).await?;
    } else {
        // No team owns it: the platform nodes serving the zone's generated hosts are sent it.
        tracing::info!(
            host = %due.host,
            not_after = kept.not_after.unix_timestamp(),
            "the installation's wildcard certificate is kept"
        );
        crate::refresh::queue_zone(&mut tx, apex(&due.host)).await?;
    }
    tx.commit().await.map_err(pg)
}

/// Records a failed attempt: the order starts over in 10 minutes and its record goes meanwhile.
async fn fail(deps: &Deps, due: &Due, why: &str) -> Result<(), OneError> {
    tracing::warn!(host = %due.host, error = %why, "a DNS-01 order failed");
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "UPDATE p_domains.acme_orders
            SET order_url = NULL, challenge_value = NULL, looks = 0, last_error = $2,
                next_at = now() + interval '10 minutes', updated_at = now()
          WHERE id = $1",
    )
    .bind(&due.id)
    .bind(why)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    if let Some(name) = &due.challenge_name {
        nudge(&mut tx, due.workspace_id.as_deref(), name).await?;
    }
    tx.commit().await.map_err(pg)
}

/// Whether `name` answers `value` (TXT) through the installation's resolver.
async fn seen(deps: &Deps, name: &str, value: &str) -> bool {
    let Some(resolver) = deps.resolvers.current() else {
        return false;
    };
    resolver
        .lookup(name, RecordType::Txt)
        .await
        .is_ok_and(|records| records.iter().any(|r| r.trim() == value))
}

/// One's account at the installation's directory: kept sealed, created on first use. Two workers
/// creating it at once both go on with the one kept first (an order belongs to its account).
async fn account(deps: &Deps) -> Result<Account, OneError> {
    let sealer = deps.sealer.as_deref().ok_or_else(|| {
        OneError::NotConfigured("issuing certificates needs the installation's key ring".into())
    })?;
    let directory = deps.edge.acme_directory.clone();
    let aad = format!("domains:acme-account:{directory}");
    if let Some(kept) = kept_account(deps, sealer, &directory, &aad).await? {
        return Ok(kept);
    }
    let http = Http::new(&directory)?;
    let contact = deps.edge.acme_email.as_ref().map(|e| format!("mailto:{e}"));
    let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
    let (account, credentials) = Account::builder_with_http(Box::new(http))
        .create(
            &NewAccount {
                contact: &contacts,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            directory.clone(),
            None,
        )
        .await
        .map_err(acme)?;
    let json = serde_json::to_string(&credentials).map_err(OneError::internal)?;
    let kept_sealed = sealer.seal_str(&json, &aad).map_err(OneError::internal)?;
    let stored = sqlx::query(
        "INSERT INTO p_domains.acme_accounts (directory, credentials_sealed) VALUES ($1, $2)
         ON CONFLICT (directory) DO NOTHING",
    )
    .bind(&directory)
    .bind(&kept_sealed)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    if stored.rows_affected() == 1 {
        return Ok(account);
    }
    kept_account(deps, sealer, &directory, &aad)
        .await?
        .ok_or_else(|| OneError::internal("the ACME account was not kept"))
}

/// The account kept for `directory`, if any.
async fn kept_account(
    deps: &Deps,
    sealer: &ever_one_crypto::Sealer,
    directory: &str,
    aad: &str,
) -> Result<Option<Account>, OneError> {
    let kept: Option<String> = sqlx::query_scalar(
        "SELECT credentials_sealed FROM p_domains.acme_accounts WHERE directory = $1",
    )
    .bind(directory)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let Some(credentials_sealed) = kept else {
        return Ok(None);
    };
    let json = sealer
        .open_str(&credentials_sealed, aad)
        .map_err(|_| OneError::internal("the ACME account does not open with this key ring"))?;
    let credentials: AccountCredentials =
        serde_json::from_str(&json).map_err(OneError::internal)?;
    Account::builder_with_http(Box::new(Http::new(directory)?))
        .from_credentials(credentials)
        .await
        .map(Some)
        .map_err(acme)
}

fn acme(e: instant_acme::Error) -> OneError {
    match e {
        instant_acme::Error::Api(problem) => OneError::Upstream {
            service: "acme".into(),
            message: problem.to_string(),
        },
        other => OneError::Upstream {
            service: "acme".into(),
            message: other.to_string(),
        },
    }
}

/// The ACME client's HTTP: the platform's client, HTTPS to any directory and plain HTTP only to a
/// directory on this machine (a self-hoster's own CA in front of it, or a test's).
struct Http {
    client: reqwest::Client,
    loopback: bool,
}

impl Http {
    fn new(directory: &str) -> Result<Self, OneError> {
        let url = reqwest::Url::parse(directory)
            .map_err(|_| OneError::NotConfigured(format!("the ACME directory {directory}")))?;
        let loopback = url.scheme() == "http"
            && matches!(
                url.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
            );
        if url.scheme() != "https" && !loopback {
            return Err(OneError::NotConfigured(
                "the ACME directory is reached over HTTPS".into(),
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(OneError::internal)?;
        Ok(Self { client, loopback })
    }
}

type Answer = Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>>;

impl instant_acme::HttpClient for Http {
    fn request(&self, req: http::Request<BodyWrapper<bytes::Bytes>>) -> Answer {
        let client = self.client.clone();
        let loopback = self.loopback;
        Box::pin(async move {
            let other = |e: Box<dyn std::error::Error + Send + Sync>| instant_acme::Error::Other(e);
            let (parts, body) = req.into_parts();
            if parts.uri.scheme_str() != Some("https") && !loopback {
                return Err(instant_acme::Error::Str(
                    "the ACME directory is reached over HTTPS",
                ));
            }
            let body = match body.collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(never) => match never {},
            };
            let response = client
                .request(parts.method, parts.uri.to_string())
                .headers(parts.headers)
                .body(body)
                .send()
                .await
                .map_err(|e| other(Box::new(e)))?;
            let mut answer = http::Response::builder().status(response.status());
            for (name, value) in response.headers() {
                answer = answer.header(name, value);
            }
            let bytes = response.bytes().await.map_err(|e| other(Box::new(e)))?;
            let (parts, ()) = answer
                .body(())
                .map_err(|e| other(Box::new(e)))?
                .into_parts();
            Ok(BytesResponse {
                parts,
                body: Box::new(bytes),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Http;

    /// Plain HTTP reaches only a directory on this machine.
    #[test]
    fn plain_http_is_for_a_local_directory_only() {
        assert!(Http::new("https://acme-v02.api.letsencrypt.org/directory").is_ok());
        assert!(Http::new("http://127.0.0.1:14000/dir").is_ok());
        assert!(Http::new("http://localhost:14000/dir").is_ok());
        assert!(Http::new("http://acme.example.com/dir").is_err());
        assert!(Http::new("not a url").is_err());
    }
}
