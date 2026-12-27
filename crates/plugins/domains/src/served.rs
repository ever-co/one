//! Which node serves which host, at which public addresses (spec 027 / H06 decision 12a):
//! recorded when One sends a workload's edge scope, read by automatic DNS for the `A`/`AAAA`
//! records of a connected zone's hosts.

use std::collections::BTreeSet;

use ever_one_core::OneError;
use ever_one_edge_api::Serving;
use sqlx::PgPool;

use crate::ops::pg;

/// The workload's key in `p_domains.served_hosts`: `<project>/<environment>/<resource>[@<instance>]`.
fn workload(serving: &Serving) -> String {
    let w = &serving.workload;
    match &w.instance {
        Some(i) => format!("{}/{}/{}@{i}", w.project, w.environment, w.resource),
        None => format!("{}/{}/{}", w.project, w.environment, w.resource),
    }
}

/// Replaces what `serving.target` serves of the workload, then queues a DNS sync of each of the
/// workspace's connections, and of the installation's, whose zone holds a host that came or went.
///
/// # Errors
/// The store's.
pub(crate) async fn record(pool: &PgPool, serving: &Serving) -> Result<(), OneError> {
    let workspace = serving.workload.workspace;
    let key = workload(serving);
    let mut tx = pool.begin().await.map_err(pg)?;
    let before: Vec<Row> = sqlx::query_as(
        "DELETE FROM p_domains.served_hosts
          WHERE target_id = $1 AND workspace_id = $2 AND workload = $3
          RETURNING host, v4, v6, relay",
    )
    .bind(&serving.target)
    .bind(workspace.to_string())
    .bind(&key)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let mut now = BTreeSet::new();
    for (route, hosts) in &serving.routes {
        for host in hosts {
            let host = host.trim().to_ascii_lowercase();
            sqlx::query(
                "INSERT INTO p_domains.served_hosts
                     (target_id, workspace_id, workload, route, host, v4, v6, relay)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT DO NOTHING",
            )
            .bind(&serving.target)
            .bind(workspace.to_string())
            .bind(&key)
            .bind(route)
            .bind(&host)
            .bind(&serving.v4)
            .bind(&serving.v6)
            .bind(&serving.relay)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
            now.insert(host);
        }
    }
    // A host whose records change: one that came, one that went, or one whose addresses (or
    // relay) moved.
    let mut changed: BTreeSet<String> = now.clone();
    for (host, v4, v6, relay) in before {
        if !now.contains(&host) || v4 != serving.v4 || v6 != serving.v6 || relay != serving.relay {
            changed.insert(host);
        } else {
            changed.remove(&host);
        }
    }
    for host in &changed {
        crate::dns::nudge_for(&mut tx, workspace, host).await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// A served host's row: the host, the node's public addresses, and the relay's name when the node
/// serves through One's relay.
pub(crate) type Row = (String, Vec<String>, Vec<String>, Option<String>);

/// Where the workspace's hosts in `zone` are served, by host: the public addresses automatic DNS
/// writes as `A` and `AAAA` records, or the relay's name it writes as a `CNAME`. Every
/// workspace's, for one of the installation's zones (`workspace` `None`). A served wildcard gets
/// its own (`*.<apex>`).
///
/// # Errors
/// The store's.
pub(crate) async fn in_zone(
    pool: &PgPool,
    workspace: Option<&str>,
    zone: &str,
) -> Result<Vec<Row>, OneError> {
    sqlx::query_as(
        "SELECT host, v4, v6, relay FROM p_domains.served_hosts
          WHERE ($1::text IS NULL OR workspace_id = $1)
            AND (host = $2 OR right(host, length($2) + 1) = '.' || $2)
          ORDER BY host",
    )
    .bind(workspace)
    .bind(zone)
    .fetch_all(pool)
    .await
    .map_err(pg)
}
