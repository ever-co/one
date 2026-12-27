//! The certificate store (spec 027 / H06 decision 10a; A-H06-12): the certificates a
//! node's edge obtained by ACME, kept in `p_domains.certificates` with the chain in clear and the
//! key sealed with the installation's key ring, so another node serving the host (a replaced one,
//! a reinstalled one, another replica's) serves them again without a new order.
//!
//! One row per workspace, host and source; a certificate replaces the kept one only when it
//! lasts longer. The node target decides which node may hand or take a host's certificate (the
//! host must be answered by a resource placed on it); this module checks the certificate itself
//! (it parses, names the host, has not expired).
//!
//! **Uploaded certificates** (decision 9) are a workspace's own for a verified domain:
//! the chain is checked (it parses, names the host, has not expired) and so is the key (it is the
//! certificate's), then kept like the others under the source `uploaded`. A host with one is
//! served with it on every node (`Tls::Certificate`, sent in `edge.apply`), not by ACME; warnings
//! go out 30, 14 and 7 days before it ends, and when it ends. One uploaded for a wildcard
//! (`*.<apex>`, decision 13) serves the wildcard and every host one label below it that has none
//! of its own.
//!
//! **The installation's wildcards** (decision 10b) belong to no workspace: One issues
//! `*.<zone>` for each generated zone its own DNS holds (source `installation-wildcard`, trust
//! scope `installation`), and only platform nodes (targets without a workspace) are sent it, for
//! the generated hosts they serve; a team's own node never gets its key (A-H06-13).

use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_edge_api::{CertificateBundle, HostOwner, IssuedCertificate, KeptCertificate};
use serde::Serialize;
use sqlx::PgPool;

use crate::ops::pg;

/// Obtained by a node's edge (HTTP-01 or TLS-ALPN-01: the node does not say which).
pub(crate) const NODE_ACME: &str = "node-acme";

/// Uploaded by the workspace (decision 9).
pub(crate) const UPLOADED: &str = "uploaded";

/// Put by a plugin for the host of a resource it manages, for that resource's
/// process files only.
pub(crate) const PLUGIN: &str = "plugin";

/// Issued by One by DNS-01 (decision 8).
pub(crate) const ONE_DNS01: &str = "one-dns01";

/// Issued by One for one of the installation's generated zones (decision 10b).
pub(crate) const INSTALLATION_WILDCARD: &str = "installation-wildcard";

/// The sources One serves on the nodes itself, the team's first (an uploaded certificate wins).
const SERVED_BY_ONE: [&str; 2] = [UPLOADED, ONE_DNS01];

/// What stands for the workspace in the associated data of the installation's certificates.
const INSTALLATION: &str = "installation";

/// The associated data a kept key is sealed under (`sealed_columns`).
pub(crate) fn aad(workspace: &str, host: &str, source: &str) -> String {
    format!("domains:certificate:{workspace}:{host}:{source}")
}

/// Whether the certificate name `name` (a DNS SAN, possibly `*.`) covers `host`.
fn covers(name: &str, host: &str) -> bool {
    let name = name.to_ascii_lowercase();
    match name.strip_prefix("*.") {
        Some(base) => host.split_once('.').is_some_and(|(_, rest)| rest == base),
        None => name == host,
    }
}

/// The first certificate of `chain_pem`, checked for `host`: when it ends (Unix seconds) and its
/// issuer's common name.
///
/// # Errors
/// `Invalid` when it does not parse, does not name `host`, or has expired.
pub(crate) fn inspect(chain_pem: &str, host: &str) -> Result<(i64, Option<String>), OneError> {
    let (_, block) = x509_parser::pem::parse_x509_pem(chain_pem.as_bytes())
        .map_err(|_| OneError::invalid("the chain is not a PEM certificate"))?;
    let cert = block
        .parse_x509()
        .map_err(|_| OneError::invalid("the chain's first certificate does not parse"))?;
    let named = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .is_some_and(|san| {
            san.value.general_names.iter().any(|n| match n {
                x509_parser::extensions::GeneralName::DNSName(d) => covers(d, host),
                _ => false,
            })
        });
    if !named {
        return Err(OneError::invalid(format!(
            "the certificate does not name {host}"
        )));
    }
    let not_after = cert.validity().not_after.timestamp();
    if not_after <= time::OffsetDateTime::now_utc().unix_timestamp() {
        return Err(OneError::invalid("the certificate has expired"));
    }
    let issuer = cert
        .issuer()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .map(str::to_owned);
    Ok((not_after, issuer))
}

/// The resources `host` answers for: its generated host's, and those of the routes it is bound
/// to (a host's paths may be bound to several).
///
/// # Errors
/// The store's.
pub(crate) async fn owners_of(pool: &PgPool, host: &str) -> Result<Vec<HostOwner>, OneError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT workspace_id, environment_id, resource_id FROM p_domains.generated_hosts
          WHERE host = $1
         UNION
         SELECT workspace_id, environment_id, resource_id FROM p_domains.bindings
          WHERE host = $1
         ORDER BY 1, 2, 3",
    )
    .bind(host.trim().to_ascii_lowercase())
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .filter_map(|(workspace, environment, resource)| {
            Some(HostOwner {
                workspace: workspace.parse::<WorkspaceId>().ok()?,
                environment,
                resource,
            })
        })
        .collect())
}

/// Keeps `certificate` for `owner`'s workspace; `false` when the kept one lasts as long or
/// longer.
///
/// # Errors
/// `NotConfigured` without the installation's key ring; `Invalid` for a certificate that does
/// not parse, does not name its host or has expired; the store's.
pub(crate) async fn keep(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    owner: &HostOwner,
    certificate: &IssuedCertificate,
) -> Result<bool, OneError> {
    let sealer = sealer.ok_or_else(|| {
        OneError::NotConfigured("keeping certificates needs the installation's key ring".into())
    })?;
    let host = certificate.host.trim().to_ascii_lowercase();
    if !certificate.key_pem.contains("PRIVATE KEY-----") {
        return Err(OneError::invalid("the key is not a PEM private key"));
    }
    let (not_after, issuer) = inspect(&certificate.chain_pem, &host)?;
    let workspace = owner.workspace.to_string();
    let key_sealed = sealer
        .seal_str(&certificate.key_pem, &aad(&workspace, &host, NODE_ACME))
        .map_err(OneError::internal)?;
    let id = format!("crt_{}", ulid::Ulid::new().to_string().to_lowercase());
    let kept: Option<String> = sqlx::query_scalar(
        "INSERT INTO p_domains.certificates
             (id, workspace_id, host, source, not_after, issuer, chain_pem, key_sealed)
         VALUES ($1, $2, $3, $4, to_timestamp($5::bigint), $6, $7, $8)
         ON CONFLICT (workspace_id, host, source) DO UPDATE
            SET not_after = excluded.not_after, issuer = excluded.issuer,
                chain_pem = excluded.chain_pem, key_sealed = excluded.key_sealed,
                status = 'issued', updated_at = now()
          WHERE p_domains.certificates.not_after < excluded.not_after
         RETURNING id",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(&host)
    .bind(NODE_ACME)
    .bind(not_after)
    .bind(issuer)
    .bind(&certificate.chain_pem)
    .bind(&key_sealed)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(kept.is_some())
}

/// The certificate kept for `host` in `owner`'s workspace that has not expired, its key opened.
///
/// # Errors
/// `Internal` for a key that does not open with this key ring; the store's.
pub(crate) async fn kept(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    owner: &HostOwner,
    host: &str,
) -> Result<Option<KeptCertificate>, OneError> {
    let Some(sealer) = sealer else {
        return Ok(None);
    };
    let host = host.trim().to_ascii_lowercase();
    let workspace = owner.workspace.to_string();
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT chain_pem, key_sealed, EXTRACT(EPOCH FROM not_after)::BIGINT
           FROM p_domains.certificates
          WHERE workspace_id = $1 AND host = $2 AND source = $3 AND not_after > now()",
    )
    .bind(&workspace)
    .bind(&host)
    .bind(NODE_ACME)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    let Some((chain_pem, key_sealed, not_after)) = row else {
        return Ok(None);
    };
    let key_pem = sealer
        .open_str(&key_sealed, &aad(&workspace, &host, NODE_ACME))
        .map_err(|_| {
            OneError::internal("a kept certificate's key does not open with this key ring")
        })?;
    Ok(Some(KeptCertificate {
        certificate: IssuedCertificate {
            host,
            chain_pem,
            key_pem,
        },
        not_after,
    }))
}

/// The job that drops kept certificates no host needs (decision 16).
pub(crate) const SWEEP_JOB: &str = "domains.certificates-sweep";

/// How long a certificate of a host nothing answers any more is kept, in case it comes back.
pub(crate) const ORPHAN_DAYS: i32 = 30;

/// Drops the certificates nodes obtained that no host needs: expired over a week ago, or not
/// kept again for [`ORPHAN_DAYS`] while no route answers their host in their workspace (no
/// generated host, no binding) and no node serves it. How many went.
///
/// # Errors
/// The store's.
pub(crate) async fn sweep(pool: &PgPool) -> Result<u64, OneError> {
    let done = sqlx::query(
        "DELETE FROM p_domains.certificates c
          WHERE c.source = 'node-acme'
            AND (c.not_after < now() - interval '7 days'
                 OR (c.updated_at < now() - make_interval(days => $1)
                     AND NOT EXISTS (SELECT 1 FROM p_domains.generated_hosts g
                                      WHERE g.workspace_id = c.workspace_id AND g.host = c.host)
                     AND NOT EXISTS (SELECT 1 FROM p_domains.bindings b
                                      WHERE b.workspace_id = c.workspace_id AND b.host = c.host)
                     AND NOT EXISTS (SELECT 1 FROM p_domains.served_hosts s
                                      WHERE s.workspace_id = c.workspace_id AND s.host = c.host)))",
    )
    .bind(ORPHAN_DAYS)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected())
}

/// Checks that `key_pem` is the private key of the first certificate of `chain_pem`.
///
/// # Errors
/// `Invalid` for a key that does not parse (PKCS#8 and SEC1 PEM are read) or is another
/// certificate's.
pub(crate) fn key_matches(chain_pem: &str, key_pem: &str) -> Result<(), OneError> {
    let (_, block) = x509_parser::pem::parse_x509_pem(chain_pem.as_bytes())
        .map_err(|_| OneError::invalid("the chain is not a PEM certificate"))?;
    let cert = block
        .parse_x509()
        .map_err(|_| OneError::invalid("the chain's first certificate does not parse"))?;
    let key = rcgen::KeyPair::from_pem(key_pem).map_err(|_| {
        OneError::invalid("the key is not a PEM private key this platform reads (PKCS#8 or EC)")
    })?;
    if cert.public_key().subject_public_key.data.as_ref() != key.public_key_raw() {
        return Err(OneError::invalid(
            "the key is not the certificate's: upload the key it was issued for",
        ));
    }
    Ok(())
}

/// A kept certificate as the workspace sees it (never its key).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub(crate) struct Listed {
    /// `crt_…`.
    pub id: String,
    /// The host it is for.
    pub host: String,
    /// `node-acme` or `uploaded`.
    pub source: String,
    /// When it ends.
    #[serde(with = "time::serde::rfc3339")]
    pub not_after: time::OffsetDateTime,
    /// Its issuer's common name.
    pub issuer: Option<String>,
}

/// Keeps a certificate the workspace uploaded for `host`, replacing the one uploaded before.
///
/// # Errors
/// `NotConfigured` without the key ring; `Invalid` for a chain that does not parse, does not
/// name `host` or has expired, or a key that is not its; the store's.
pub(crate) async fn upload(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    workspace: WorkspaceId,
    host: &str,
    chain_pem: &str,
    key_pem: &str,
) -> Result<Listed, OneError> {
    key_matches(chain_pem, key_pem)?;
    store(
        pool,
        sealer,
        Some(workspace),
        host,
        chain_pem,
        key_pem,
        UPLOADED,
    )
    .await
}

/// Keeps `chain_pem` and its key for `host` under `source` (uploaded, or issued by One),
/// replacing the one kept before under that source. Without a workspace, it is one of the
/// installation's wildcards (`source` [`INSTALLATION_WILDCARD`]).
///
/// # Errors
/// `NotConfigured` without the key ring; `Invalid` for a chain that does not name `host` or has
/// expired; the store's.
pub(crate) async fn store(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    workspace: Option<WorkspaceId>,
    host: &str,
    chain_pem: &str,
    key_pem: &str,
    source: &str,
) -> Result<Listed, OneError> {
    let sealer = sealer.ok_or_else(|| {
        OneError::NotConfigured("keeping certificates needs the installation's key ring".into())
    })?;
    let host = host.trim().to_ascii_lowercase();
    let (not_after, issuer) = inspect(chain_pem, &host)?;
    let workspace = workspace.map(|w| w.to_string());
    let key_sealed = sealer
        .seal_str(
            key_pem,
            &aad(workspace.as_deref().unwrap_or(INSTALLATION), &host, source),
        )
        .map_err(OneError::internal)?;
    let id = format!("crt_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query_as::<_, Listed>(
        "INSERT INTO p_domains.certificates
             (id, workspace_id, host, source, not_after, issuer, chain_pem, key_sealed,
              trust_scope)
         VALUES ($1, $2, $3, $4, to_timestamp($5::bigint), $6, $7, $8,
                 CASE WHEN $2::text IS NULL THEN 'installation' ELSE 'workspace' END)
         ON CONFLICT (workspace_id, host, source) DO UPDATE
            SET id = excluded.id, not_after = excluded.not_after, issuer = excluded.issuer,
                chain_pem = excluded.chain_pem, key_sealed = excluded.key_sealed,
                status = 'issued', warned_days = NULL, updated_at = now()
         RETURNING id, host, source, not_after, issuer",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(&host)
    .bind(source)
    .bind(not_after)
    .bind(issuer)
    .bind(chain_pem)
    .bind(&key_sealed)
    .fetch_one(pool)
    .await
    .map_err(pg)
}

/// Keeps the certificate `plugin` puts for `host` of `resource`, replacing the one
/// it put before (for that resource or another); `None` when another plugin holds the host.
///
/// # Errors
/// `NotConfigured` without the key ring; `Invalid` for a chain that does not parse, does not
/// name `host` or has expired, or a key that is not its; the store's.
pub(crate) async fn put_by_plugin(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    put: &ever_one_edge_api::PluginCertificate,
) -> Result<Option<Listed>, OneError> {
    let sealer = sealer.ok_or_else(|| {
        OneError::NotConfigured("keeping certificates needs the installation's key ring".into())
    })?;
    key_matches(&put.chain_pem, &put.key_pem)?;
    let host = put.host.trim().to_ascii_lowercase();
    let (not_after, issuer) = inspect(&put.chain_pem, &host)?;
    let workspace = put.workspace.to_string();
    let key_sealed = sealer
        .seal_str(&put.key_pem, &aad(&workspace, &host, PLUGIN))
        .map_err(OneError::internal)?;
    let id = format!("crt_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query_as::<_, Listed>(
        "INSERT INTO p_domains.certificates
             (id, workspace_id, host, source, not_after, issuer, chain_pem, key_sealed,
              trust_scope, plugin, resource_id)
         VALUES ($1, $2, $3, $4, to_timestamp($5::bigint), $6, $7, $8, 'workspace', $9, $10)
         ON CONFLICT (workspace_id, host, source) DO UPDATE
            SET id = excluded.id, not_after = excluded.not_after, issuer = excluded.issuer,
                chain_pem = excluded.chain_pem, key_sealed = excluded.key_sealed,
                resource_id = excluded.resource_id, status = 'issued', updated_at = now()
          WHERE p_domains.certificates.plugin = excluded.plugin
         RETURNING id, host, source, not_after, issuer",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(&host)
    .bind(PLUGIN)
    .bind(not_after)
    .bind(issuer)
    .bind(&put.chain_pem)
    .bind(&key_sealed)
    .bind(&put.plugin)
    .bind(&put.resource)
    .fetch_optional(pool)
    .await
    .map_err(pg)
}

/// Removes the certificate `plugin` put for `host`, returning the resource it was for; `None`
/// when it put none.
///
/// # Errors
/// The store's.
pub(crate) async fn withdraw_by_plugin(
    pool: &PgPool,
    workspace: WorkspaceId,
    plugin: &str,
    host: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar(
        "DELETE FROM p_domains.certificates
          WHERE workspace_id = $1 AND host = $2 AND source = $3 AND plugin = $4
         RETURNING resource_id",
    )
    .bind(workspace.to_string())
    .bind(host.trim().to_ascii_lowercase())
    .bind(PLUGIN)
    .bind(plugin)
    .fetch_optional(pool)
    .await
    .map_err(pg)
}

/// Removes the certificate the workspace uploaded for `host`; `false` when there was none.
///
/// # Errors
/// The store's.
pub(crate) async fn remove_uploaded(
    pool: &PgPool,
    workspace: WorkspaceId,
    host: &str,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "DELETE FROM p_domains.certificates WHERE workspace_id = $1 AND host = $2 AND source = $3",
    )
    .bind(workspace.to_string())
    .bind(host.trim().to_ascii_lowercase())
    .bind(UPLOADED)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// The workspace's kept certificates (uploaded and obtained by its nodes), by host; never a key.
///
/// # Errors
/// The store's.
pub(crate) async fn list(pool: &PgPool, workspace: WorkspaceId) -> Result<Vec<Listed>, OneError> {
    sqlx::query_as::<_, Listed>(
        "SELECT id, host, source, not_after, issuer FROM p_domains.certificates
          WHERE workspace_id = $1 ORDER BY host, source",
    )
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(pg)
}

/// The certificates One serves for `hosts` of `workspace` that have not expired, keys opened, as
/// the edge takes them: the ones the workspace uploaded or One issued for it and, for a platform
/// node only (`platform`), the installation's wildcards (decision 10b, A-H06-13).
///
/// # Errors
/// `Internal` for a key that does not open with this key ring; the store's.
pub(crate) async fn provided(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    workspace: WorkspaceId,
    hosts: &[String],
    platform: bool,
) -> Result<Vec<CertificateBundle>, OneError> {
    kept_for(pool, sealer, workspace, None, hosts, platform).await
}

/// The certificates written into `resource`'s process files for `hosts` (decision 10c): the one
/// a plugin put for that resource first, else as [`provided`].
///
/// # Errors
/// The store's; a key that does not open.
pub(crate) async fn for_files(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    workspace: WorkspaceId,
    resource: &str,
    hosts: &[String],
    platform: bool,
) -> Result<Vec<CertificateBundle>, OneError> {
    kept_for(pool, sealer, workspace, Some(resource), hosts, platform).await
}

/// [`provided`], and with `resource` the certificates a plugin put for it, ahead of the others.
async fn kept_for(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    workspace: WorkspaceId,
    resource: Option<&str>,
    hosts: &[String],
    platform: bool,
) -> Result<Vec<CertificateBundle>, OneError> {
    let Some(sealer) = sealer else {
        return Ok(Vec::new());
    };
    let workspace = workspace.to_string();
    let mut names = hosts.to_vec();
    names.extend(hosts.iter().filter_map(|h| crate::ops::wildcard_of(h)));
    let rows: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT id, coalesce(workspace_id, $5), host, chain_pem, key_sealed, source
           FROM p_domains.certificates
          WHERE host = ANY($2) AND not_after > now()
            AND ((workspace_id = $1
                  AND (source = ANY($3) OR (source = $7 AND resource_id = $8)))
                 OR ($4 AND workspace_id IS NULL AND source = $6))
          ORDER BY host, workspace_id IS NULL, source = $7 DESC, source = 'uploaded' DESC",
    )
    .bind(&workspace)
    .bind(&names)
    .bind(SERVED_BY_ONE)
    .bind(platform)
    .bind(INSTALLATION)
    .bind(INSTALLATION_WILDCARD)
    .bind(PLUGIN)
    .bind(resource)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let kept: Vec<String> = rows.iter().map(|r| r.2.clone()).collect();
    rows.into_iter()
        .zip(assign(&kept, hosts))
        .filter(|(_, served)| !served.is_empty())
        .map(
            |((id, owner, host, chain_pem, key_sealed, source), served)| {
                let key_pem = sealer
                    .open_str(&key_sealed, &aad(&owner, &host, &source))
                    .map_err(|_| {
                        OneError::internal(
                            "a kept certificate's key does not open with this key ring",
                        )
                    })?;
                Ok(CertificateBundle {
                    id,
                    hosts: served,
                    chain_pem,
                    key_pem,
                    deliver_to: Vec::new(),
                })
            },
        )
        .collect()
}

/// Which of the `kept` certificates' hosts serves each of `hosts`: its own, else the wildcard one
/// label above it (decision 13). One list per kept certificate, in order.
fn assign(kept: &[String], hosts: &[String]) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new(); kept.len()];
    for h in hosts {
        let own = kept.iter().position(|k| k == h);
        let wildcard =
            || crate::ops::wildcard_of(h).and_then(|w| kept.iter().position(|k| *k == w));
        if let Some(i) = own.or_else(wildcard) {
            out[i].push(h.clone());
        }
    }
    out
}

/// Whether the workspace holds a live certificate One serves for exactly `host`, uploaded or
/// issued by One (a bound wildcard is served only then, decision 13).
///
/// # Errors
/// The store's.
pub(crate) async fn holds(
    pool: &PgPool,
    workspace: WorkspaceId,
    host: &str,
) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_domains.certificates
          WHERE workspace_id = $1 AND host = $2 AND source = ANY($3) AND not_after > now())",
    )
    .bind(workspace.to_string())
    .bind(host)
    .bind(SERVED_BY_ONE)
    .fetch_one(pool)
    .await
    .map_err(pg)
}

/// An uploaded certificate a warning goes out for.
#[derive(Debug, Clone)]
pub(crate) struct Expiring {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The host.
    pub host: String,
    /// The threshold crossed: 30, 14 or 7 days, or 0 once it ended.
    pub days: i32,
    /// Whole days left (0 once it ended).
    pub left: i64,
}

/// The job that warns about uploaded certificates that end soon (decision 9, H17 events).
pub(crate) const EXPIRY_JOB: &str = "domains.certificates-expiry";

/// Marks each uploaded certificate that crossed a warning threshold (30, 14 or 7 days left, or its
/// end) since its last warning, and returns them: one warning per threshold, the nearest crossed.
///
/// # Errors
/// The store's.
pub(crate) async fn expiring(tx: &mut sqlx::PgConnection) -> Result<Vec<Expiring>, OneError> {
    let rows: Vec<(String, String, i32, i64)> = sqlx::query_as(
        "WITH due AS (
             SELECT id,
                    CASE WHEN not_after <= now() THEN 0
                         WHEN not_after <= now() + interval '7 days' THEN 7
                         WHEN not_after <= now() + interval '14 days' THEN 14
                         ELSE 30 END AS days
               FROM p_domains.certificates
              WHERE source = $1 AND not_after <= now() + interval '30 days'
         )
         UPDATE p_domains.certificates c SET warned_days = due.days
           FROM due
          WHERE c.id = due.id AND (c.warned_days IS NULL OR c.warned_days > due.days)
         RETURNING c.workspace_id, c.host, due.days,
                   GREATEST(0, EXTRACT(EPOCH FROM (c.not_after - now()))::BIGINT / 86400)",
    )
    .bind(UPLOADED)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .filter_map(|(workspace, host, days, left)| {
            Some(Expiring {
                workspace: workspace.parse().ok()?,
                host,
                days,
                left,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{assign, covers, inspect};

    /// Decision 13: a host is served with its own certificate, else its wildcard's; others get
    /// none.
    #[test]
    fn a_wildcard_certificate_serves_the_hosts_below_it() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let kept = s(&["*.m.shop.test", "a.m.shop.test"]);
        let hosts = s(&[
            "a.m.shop.test",
            "b.m.shop.test",
            "*.m.shop.test",
            "x.b.m.shop.test",
            "one-web.ever.app",
        ]);
        assert_eq!(
            assign(&kept, &hosts),
            vec![
                s(&["b.m.shop.test", "*.m.shop.test"]),
                s(&["a.m.shop.test"])
            ]
        );
    }

    fn chain(names: &[&str]) -> String {
        let key = rcgen::KeyPair::generate().unwrap();
        rcgen::CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>())
            .unwrap()
            .self_signed(&key)
            .unwrap()
            .pem()
    }

    #[test]
    fn a_certificate_is_kept_only_for_a_host_it_names() {
        assert!(covers("shop.test", "shop.test"));
        assert!(covers("*.shop.test", "web.shop.test"));
        assert!(!covers("*.shop.test", "a.web.shop.test"));
        assert!(!covers("*.shop.test", "shop.test"));

        let (not_after, _) = inspect(&chain(&["web.shop.test"]), "web.shop.test").unwrap();
        assert!(not_after > time::OffsetDateTime::now_utc().unix_timestamp());
        assert!(inspect(&chain(&["*.shop.test"]), "web.shop.test").is_ok());
        let other = inspect(&chain(&["other.test"]), "web.shop.test").unwrap_err();
        assert!(other.to_string().contains("does not name"), "{other}");
        assert!(inspect("not a certificate", "web.shop.test").is_err());
    }
}
