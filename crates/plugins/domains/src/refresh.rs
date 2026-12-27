//! A route's names changed: its nodes are sent its scope again (spec 027 / H06 decision 16).
//!
//! A binding made or removed, a bound domain verified or no longer verified, or a bound domain
//! removed changes the hosts a resource's routes answer. Each queues a refresh of the resource
//! (`domains.edge-refresh`) in the same transaction; the job asks the targets that keep what they
//! sent ([`ever_one_edge_api::EdgeRefresh`]) to send it again. Nothing is rolled out. A node that
//! does not take it retries the job.

use ever_one_core::{JobSpec, OneError, WorkspaceId};
use ever_one_db::PgConnection;
use ever_one_edge_api::Renamed;
use serde_json::{Value, json};

use crate::ops::pg;

/// The job that sends one resource's scopes again.
pub(crate) const REFRESH_JOB: &str = "domains.edge-refresh";

/// Queues a refresh of `resource` in `environment`.
///
/// # Errors
/// The store's.
pub(crate) async fn queue(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    environment: &str,
    resource: &str,
) -> Result<(), OneError> {
    ever_one_db::enqueue_job(
        tx,
        &JobSpec::now(
            REFRESH_JOB,
            json!({
                "workspace": workspace.to_string(),
                "environment": environment,
                "resource": resource,
            }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// Queues a refresh of every resource the domain `domain_id` is bound to.
///
/// # Errors
/// The store's.
pub(crate) async fn queue_domain(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    domain_id: &str,
) -> Result<(), OneError> {
    let bound: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT environment_id, resource_id FROM p_domains.bindings
          WHERE workspace_id = $1 AND domain_id = $2",
    )
    .bind(workspace.to_string())
    .bind(domain_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for (environment, resource) in bound {
        queue(tx, workspace, &environment, &resource).await?;
    }
    Ok(())
}

/// Queues a refresh of every resource whose routes answer `host` in `workspace` (its bindings):
/// a certificate for it came or went.
///
/// # Errors
/// The store's.
/// Records that `resource` of `environment` has the certificates of `hosts` written into its
/// process files, replacing what was recorded for it.
///
/// # Errors
/// The store's.
pub(crate) async fn delivering(
    pool: &ever_one_db::PgPool,
    workspace: WorkspaceId,
    environment: &str,
    resource: &str,
    hosts: &[String],
) -> Result<(), OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    sqlx::query(
        "DELETE FROM p_domains.delivered
          WHERE workspace_id = $1 AND environment_id = $2 AND resource_id = $3
            AND NOT (host = ANY($4))",
    )
    .bind(workspace.to_string())
    .bind(environment)
    .bind(resource)
    .bind(hosts)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_domains.delivered (workspace_id, environment_id, resource_id, host)
         SELECT $1, $2, $3, h FROM unnest($4::text[]) AS h
         ON CONFLICT DO NOTHING",
    )
    .bind(workspace.to_string())
    .bind(environment)
    .bind(resource)
    .bind(hosts)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)
}

pub(crate) async fn queue_host(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    host: &str,
) -> Result<(), OneError> {
    let host = host.trim().to_ascii_lowercase();
    // A wildcard's certificate also serves the hosts one label below it (decision 13); the
    // pattern may match more (`_` in a label), the check below keeps only those.
    let below = host.strip_prefix("*.").map(|apex| format!("%.{apex}"));
    let bound: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT host, environment_id, resource_id FROM p_domains.bindings
          WHERE workspace_id = $1 AND (host = $2 OR ($3::text IS NOT NULL AND host LIKE $3))",
    )
    .bind(workspace.to_string())
    .bind(&host)
    .bind(below)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    // Workloads that have the certificate written into their process files too.
    let delivered: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT host, environment_id, resource_id FROM p_domains.delivered
          WHERE workspace_id = $1 AND (host = $2 OR ($3::text IS NOT NULL AND host LIKE $3))",
    )
    .bind(workspace.to_string())
    .bind(&host)
    .bind(host.strip_prefix("*.").map(|apex| format!("%.{apex}")))
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let mut queued = Vec::new();
    for (bound_host, environment, resource) in bound.into_iter().chain(delivered) {
        let covered = bound_host == host
            || crate::ops::wildcard_of(&bound_host).as_deref() == Some(host.as_str());
        if covered && !queued.contains(&(environment.clone(), resource.clone())) {
            queue(tx, workspace, &environment, &resource).await?;
            queued.push((environment, resource));
        }
    }
    Ok(())
}

/// Queues a refresh of every resource a node serves a host for one label below `zone`: the
/// installation's wildcard for the zone came (decision 10b), and platform nodes serve those
/// generated hosts with it. A node that is sent nothing new sends nothing.
///
/// # Errors
/// The store's.
pub(crate) async fn queue_zone(tx: &mut PgConnection, zone: &str) -> Result<(), OneError> {
    let zone = zone.trim().to_ascii_lowercase();
    let served: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT workspace_id, workload FROM p_domains.served_hosts
          WHERE length(host) > length($1) + 1
            AND right(host, length($1) + 1) = '.' || $1
            AND strpos(left(host, length(host) - length($1) - 1), '.') = 0",
    )
    .bind(&zone)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let mut queued: Vec<(WorkspaceId, String, String)> = Vec::new();
    for (workspace, workload) in served {
        // `<project>/<environment>/<resource>[@<instance>]` (`served.rs`).
        let mut parts = workload.splitn(3, '/');
        let (Ok(workspace), Some(_), Some(environment), Some(resource)) = (
            workspace.parse::<WorkspaceId>(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        let resource = resource.split_once('@').map_or(resource, |(r, _)| r);
        let key = (workspace, environment.to_owned(), resource.to_owned());
        if !queued.contains(&key) {
            queue(tx, workspace, environment, resource).await?;
            queued.push(key);
        }
    }
    Ok(())
}

/// The resource a queued refresh names.
pub(crate) fn renamed(payload: &Value) -> Option<Renamed> {
    Some(Renamed {
        workspace: payload["workspace"].as_str()?.parse().ok()?,
        environment: payload["environment"].as_str()?.to_owned(),
        resource: payload["resource"].as_str()?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use serde_json::json;

    use super::renamed;

    #[test]
    fn a_queued_refresh_names_its_resource() {
        let workspace = WorkspaceId::new();
        let r = renamed(&json!({
            "workspace": workspace.to_string(), "environment": "env_1", "resource": "res_1"
        }))
        .unwrap();
        assert_eq!(
            (r.workspace, r.environment.as_str(), r.resource.as_str()),
            (workspace, "env_1", "res_1")
        );
        assert!(renamed(&json!({ "environment": "env_1", "resource": "res_1" })).is_none());
        assert!(
            renamed(&json!({ "workspace": "nope", "environment": "e", "resource": "r" })).is_none()
        );
    }
}
