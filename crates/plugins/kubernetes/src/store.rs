//! `p_kubernetes.clusters`: how Ever One reaches each attached cluster and what it found there.
//! The credential column is sealed; nothing in this module returns it except
//! [`Cluster::credential`], which opens it for one connection.

use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::Deps;

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// The associated data a cluster's credential is sealed under: one row, one purpose.
pub(crate) fn credential_aad(target: &str) -> String {
    format!("kubernetes:cluster:{target}")
}

/// One attached cluster, as stored.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_field_names,
    reason = "the fields are the table's columns, `cluster_issuer` among them"
)]
pub(crate) struct Cluster {
    pub(crate) target_id: String,
    pub(crate) workspace_id: Option<String>,
    pub(crate) name: String,
    pub(crate) mode: String,
    pub(crate) api_server: Option<String>,
    pub(crate) api_host: Option<String>,
    pub(crate) api_port: Option<i32>,
    pub(crate) api_ip: Option<String>,
    pub(crate) tls_server_name: Option<String>,
    pub(crate) ca_pem: Option<String>,
    pub(crate) credential_kind: Option<String>,
    credential_sealed: Option<String>,
    pub(crate) namespace_scope: String,
    pub(crate) precreated_namespaces: Vec<String>,
    /// The route controller's namespaces (decision 12's `NetworkPolicy` admits them).
    pub(crate) ingress_namespaces: Vec<String>,
    pub(crate) route_api: Option<String>,
    pub(crate) gateway_ref: Option<String>,
    pub(crate) ingress_class: Option<String>,
    pub(crate) cluster_issuer: Option<String>,
    pub(crate) tls_mode: String,
    /// Address ranges workloads may reach besides the internet (CIDRs).
    pub(crate) egress_allow: Vec<String>,
    /// Where workloads run (decision 24).
    pub(crate) node_selector: std::collections::BTreeMap<String, String>,
    /// The taints workloads tolerate.
    pub(crate) tolerations: Vec<Value>,
    pub(crate) quota_enabled: bool,
    pub(crate) limit_range_enabled: bool,
    pub(crate) builds_enabled: bool,
    pub(crate) facts: Value,
    pub(crate) validation: Option<Value>,
    pub(crate) state: String,
    pub(crate) misses: i32,
    pub(crate) discovered_at: Option<OffsetDateTime>,
    pub(crate) validated_at: Option<OffsetDateTime>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) updated_at: OffsetDateTime,
}

const COLUMNS: &str = "target_id, workspace_id, name, mode, api_server, api_host, api_port, api_ip, \
    tls_server_name, ca_pem, credential_kind, credential_sealed, namespace_scope, \
    precreated_namespaces, ingress_namespaces, route_api, gateway_ref, ingress_class, cluster_issuer, \
    tls_mode, egress_allow, node_selector, tolerations, quota_enabled, \
    limit_range_enabled, builds_enabled, facts, validation, state, misses, discovered_at, \
    validated_at, created_at, updated_at";

fn cluster(r: &sqlx::postgres::PgRow) -> Result<Cluster, sqlx::Error> {
    let names = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let namespaces: Value = r.try_get("precreated_namespaces")?;
    let ingress_namespaces: Value = r.try_get("ingress_namespaces")?;
    let egress_allow: Value = r.try_get("egress_allow")?;
    let node_selector: Value = r.try_get("node_selector")?;
    let tolerations: Value = r.try_get("tolerations")?;
    Ok(Cluster {
        target_id: r.try_get("target_id")?,
        workspace_id: r.try_get("workspace_id")?,
        name: r.try_get("name")?,
        mode: r.try_get("mode")?,
        api_server: r.try_get("api_server")?,
        api_host: r.try_get("api_host")?,
        api_port: r.try_get("api_port")?,
        api_ip: r.try_get("api_ip")?,
        tls_server_name: r.try_get("tls_server_name")?,
        ca_pem: r.try_get("ca_pem")?,
        credential_kind: r.try_get("credential_kind")?,
        credential_sealed: r.try_get("credential_sealed")?,
        namespace_scope: r.try_get("namespace_scope")?,
        precreated_namespaces: names(&namespaces),
        ingress_namespaces: names(&ingress_namespaces),
        route_api: r.try_get("route_api")?,
        gateway_ref: r.try_get("gateway_ref")?,
        ingress_class: r.try_get("ingress_class")?,
        cluster_issuer: r.try_get("cluster_issuer")?,
        tls_mode: r.try_get("tls_mode")?,
        egress_allow: names(&egress_allow),
        node_selector: node_selector
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                    .collect()
            })
            .unwrap_or_default(),
        tolerations: tolerations.as_array().cloned().unwrap_or_default(),
        quota_enabled: r.try_get("quota_enabled")?,
        limit_range_enabled: r.try_get("limit_range_enabled")?,
        builds_enabled: r.try_get("builds_enabled")?,
        facts: r.try_get("facts")?,
        validation: r.try_get("validation")?,
        state: r.try_get("state")?,
        misses: r.try_get("misses")?,
        discovered_at: r.try_get("discovered_at")?,
        validated_at: r.try_get("validated_at")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

impl Cluster {
    /// The credential in the clear, for one connection. `None` without one (in-cluster mode).
    pub(crate) fn credential(&self, deps: &Deps) -> Result<Option<String>, OneError> {
        match &self.credential_sealed {
            None => Ok(None),
            Some(sealed) => deps
                .sealer
                .open_str(sealed, &credential_aad(&self.target_id))
                .map(Some)
                .map_err(|_| {
                    OneError::conflict(
                        "needs-reconnect: the cluster's credential no longer opens; replace it with `kubernetes.update`",
                    )
                }),
        }
    }

    /// The facts discovery wrote, read leniently.
    pub(crate) fn facts(&self) -> Option<crate::discover::Facts> {
        serde_json::from_value(self.facts.clone()).ok()
    }

    /// What every surface may show: never the credential, never the CA's text (only whether
    /// there is one).
    pub(crate) fn view(&self) -> Value {
        let facts = self.facts();
        json!({
            "id": self.target_id,
            "target_id": self.target_id,
            "name": self.name,
            "mode": self.mode,
            "state": self.state,
            "api_server": self.api_server,
            "api_address": self.api_ip,
            "custom_ca": self.ca_pem.is_some(),
            "credential": self.credential_kind,
            "namespace_scope": self.namespace_scope,
            "namespaces": self.precreated_namespaces,
            "ingress_namespaces": self.ingress_namespaces,
            "route_api": self.route_api,
            "gateway_ref": self.gateway_ref,
            "ingress_class": self.ingress_class,
            "cluster_issuer": self.cluster_issuer,
            "tls_mode": self.tls_mode,
            "egress_allow": self.egress_allow,
            "node_selector": self.node_selector,
            "tolerations": self.tolerations,
            "quota_enabled": self.quota_enabled,
            "limit_range_enabled": self.limit_range_enabled,
            "builds_enabled": self.builds_enabled,
            "version": facts.as_ref().map(|f| f.version.clone()),
            "nodes_ready": facts.as_ref().map(crate::discover::Facts::nodes_ready),
            "facts": self.facts,
            "validation": self.validation,
            "discovered_at": ts(self.discovered_at),
            "validated_at": ts(self.validated_at),
            "created_at": ts(Some(self.created_at)),
            "updated_at": ts(Some(self.updated_at)),
        })
    }

    /// The fields the `kubernetes` topic carries (spec 028 §5).
    pub(crate) fn event(&self, health: &str) -> Value {
        let facts = self.facts();
        json!({
            "id": self.target_id,
            "target_id": self.target_id,
            "name": self.name,
            "mode": self.mode,
            "health": health,
            "version": facts.as_ref().map(|f| f.version.clone()),
            "nodes_ready": facts.as_ref().map(crate::discover::Facts::nodes_ready),
            "link_mode": self.mode,
            "updated_at": ts(Some(self.updated_at)),
        })
    }
}

pub(crate) fn ts(t: Option<OffsetDateTime>) -> Option<String> {
    t.and_then(|t| {
        t.format(&time::format_description::well_known::Rfc3339)
            .ok()
    })
}

/// What an attach writes.
pub(crate) struct NewCluster<'a> {
    pub(crate) target_id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) name: &'a str,
    pub(crate) access: &'a crate::connection::Pinned,
    pub(crate) credential_kind: &'a str,
    pub(crate) credential_sealed: &'a str,
    pub(crate) namespace_scope: &'a str,
    pub(crate) namespaces: &'a [String],
    pub(crate) created_by: Option<String>,
}

pub(crate) async fn insert(
    tx: &mut sqlx::PgConnection,
    new: &NewCluster<'_>,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_kubernetes.clusters
             (target_id, workspace_id, name, mode, api_server, api_host, api_port, api_ip,
              tls_server_name, ca_pem, credential_kind, credential_sealed, namespace_scope,
              precreated_namespaces, created_by)
         VALUES ($1, $2, $3, 'token', $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(new.target_id)
    .bind(new.workspace.to_string())
    .bind(new.name)
    .bind(&new.access.server)
    .bind(&new.access.host)
    .bind(i32::from(new.access.port))
    .bind(new.access.ip.to_string())
    .bind(&new.access.tls_server_name)
    .bind(&new.access.ca_pem)
    .bind(new.credential_kind)
    .bind(new.credential_sealed)
    .bind(new.namespace_scope)
    .bind(json!(new.namespaces))
    .bind(&new.created_by)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            OneError::conflict("already-attached: this target already has a cluster")
        }
        _ => pg(e),
    })
}

/// One cluster of `workspace` (detached ones excluded).
pub(crate) async fn get(
    pool: &PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Cluster, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_kubernetes.clusters
          WHERE target_id = $1 AND workspace_id = $2 AND detached_at IS NULL"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    match row {
        Some(r) => cluster(&r).map_err(pg),
        None => Err(OneError::not_found(format!("cluster `{id}`"))),
    }
}

/// One cluster by target id, whoever owns it (programs and jobs, which run for the platform).
pub(crate) async fn by_target(pool: &PgPool, id: &str) -> Result<Option<Cluster>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_kubernetes.clusters
          WHERE target_id = $1 AND detached_at IS NULL"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.map(|r| cluster(&r)).transpose().map_err(pg)
}

/// [`by_target`] on the caller's connection (inside its transaction).
pub(crate) async fn by_target_in(
    conn: &mut sqlx::PgConnection,
    id: &str,
) -> Result<Option<Cluster>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_kubernetes.clusters
          WHERE target_id = $1 AND detached_at IS NULL"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| cluster(&r)).transpose().map_err(pg)
}

/// The workspace's clusters, newest first.
pub(crate) async fn list(pool: &PgPool, workspace: WorkspaceId) -> Result<Vec<Cluster>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_kubernetes.clusters
          WHERE workspace_id = $1 AND detached_at IS NULL
          ORDER BY created_at DESC LIMIT 500"
    )))
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(cluster)
        .collect::<Result<_, _>>()
        .map_err(pg)
}

/// Every active cluster, for the discovery sweep.
pub(crate) async fn active(pool: &PgPool) -> Result<Vec<Cluster>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_kubernetes.clusters
          WHERE state = 'active' AND detached_at IS NULL
          ORDER BY coalesce(discovered_at, created_at) LIMIT 1000"
    )))
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(cluster)
        .collect::<Result<_, _>>()
        .map_err(pg)
}

/// The topic every change of a workspace's clusters is published on.
pub(crate) fn topic(workspace: &str) -> String {
    format!("kubernetes:{workspace}")
}

/// Appends `kubernetes.cluster_changed` in the caller's transaction.
pub(crate) async fn announce(
    tx: &mut sqlx::PgConnection,
    cluster: &Cluster,
    health: &str,
) -> Result<(), OneError> {
    let Some(ws) = &cluster.workspace_id else {
        return Ok(());
    };
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            topic(ws),
            "kubernetes.cluster_changed",
            cluster.event(health),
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
    workspace: Option<WorkspaceId>,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    let mut entry = ever_one_audit::Entry::new(principal, action)
        .target(target.to_owned())
        .data(data);
    if let Some(ws) = workspace {
        entry = entry.in_workspace(ws);
    }
    ever_one_audit::record(tx, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

/// Writes a validation report.
pub(crate) async fn set_validation(
    tx: &mut sqlx::PgConnection,
    target: &str,
    report: &Value,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_kubernetes.clusters
            SET validation = $2, validated_at = now(), updated_at = now()
          WHERE target_id = $1",
    )
    .bind(target)
    .bind(report)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Writes a successful discovery.
pub(crate) async fn set_facts(
    tx: &mut sqlx::PgConnection,
    target: &str,
    facts: &Value,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_kubernetes.clusters
            SET facts = $2, discovered_at = now(), misses = 0, updated_at = now()
          WHERE target_id = $1",
    )
    .bind(target)
    .bind(facts)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Counts a failed discovery; answers the misses in a row.
pub(crate) async fn missed(pool: &PgPool, target: &str) -> Result<i32, OneError> {
    sqlx::query_scalar(
        "UPDATE p_kubernetes.clusters SET misses = misses + 1, updated_at = now()
          WHERE target_id = $1 RETURNING misses",
    )
    .bind(target)
    .fetch_one(pool)
    .await
    .map_err(pg)
}

/// Marks a cluster active.
/// Marks a cluster detached: it leaves every list and lookup, and its name is free again.
pub(crate) async fn mark_detached(
    tx: &mut sqlx::PgConnection,
    target: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_kubernetes.clusters
            SET state = 'detached', detached_at = now(), updated_at = now()
          WHERE target_id = $1 AND detached_at IS NULL",
    )
    .bind(target)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}

pub(crate) async fn activate(tx: &mut sqlx::PgConnection, target: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_kubernetes.clusters SET state = 'active', updated_at = now()
          WHERE target_id = $1 AND state = 'attaching'",
    )
    .bind(target)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}
