//! What the node target last sent each node of a workload's edge scope (spec 027 / H06 decision
//! 16): `p_target_node.edge_scopes`.
//!
//! A node cannot be asked for a scope back, and what runs is what was sent, not the resource's
//! current spec; so the target keeps what it sent, and a binding change sends it again with the
//! routes' hosts as they are now. Nothing holds a lock across a call to a node. Instead:
//!
//! - a rollout's scope is recorded only over an older one ([`Scopes::record`]); when a refresh
//!   recorded a newer one meanwhile, the rollout sends its own again with a newer generation;
//! - a refresh records only over the state it read ([`Scopes::replace`]); when a rollout recorded
//!   in between, the refresh starts over from the rollout's.
//!
//! **No key is ever kept.** A state may carry the certificates One holds, keys included
//! ([`EdgeState::certificates`], decision 10a); they are dropped before a state is stored
//! ([`kept`]), and whoever sends a stored state again attaches them anew.

use std::collections::BTreeMap;

use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::Subject;
use ever_one_edge_api::{EdgeState, Renamed};
use serde_json::Value;
use sqlx::{PgPool, Row};

mod routes;
pub(crate) use routes::Receipt;

/// The routes' declared hosts, by route name.
pub type Declared = BTreeMap<String, Vec<String>>;

/// A scope as it was sent.
#[derive(Debug, Clone)]
pub struct Sent {
    /// The workload.
    pub subject: Subject,
    /// Each route's declared hosts.
    pub declared: Declared,
    /// The state sent.
    pub state: EdgeState,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

fn json<T: serde::Serialize>(v: &T) -> Result<Value, OneError> {
    serde_json::to_value(v).map_err(|e| OneError::Internal(format!("edge scopes: {e}")))
}

fn generation(state: &EdgeState) -> i64 {
    i64::try_from(state.generation).unwrap_or(i64::MAX)
}

/// `state` as it is stored: without the certificates it carries (their keys stay sealed in
/// `domains`), but for the ones written into process files, which keep their id, hosts and
/// files and nothing else (decision 10c: a refresh delivers them again).
#[must_use]
pub fn kept(state: &EdgeState) -> EdgeState {
    EdgeState {
        certificates: state
            .certificates
            .iter()
            .filter(|c| !c.deliver_to.is_empty())
            .map(|c| ever_one_edge_api::CertificateBundle {
                id: c.id.clone(),
                hosts: c.hosts.clone(),
                chain_pem: String::new(),
                key_pem: String::new(),
                deliver_to: c.deliver_to.clone(),
            })
            .collect(),
        ..state.clone()
    }
}

/// The store.
#[derive(Debug, Clone)]
pub struct Scopes {
    pub(crate) pool: PgPool,
}

impl Scopes {
    /// The store in `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Records the scope a rollout sent to `target`, over an older one only: `false` when a newer
    /// one is recorded (a refresh sent after this rollout computed its state).
    ///
    /// # Errors
    /// The store's.
    pub async fn record(
        &self,
        target: &str,
        scope: &str,
        subject: &Subject,
        declared: &Declared,
        state: &EdgeState,
    ) -> Result<bool, OneError> {
        self.record_routes(target, scope, subject, declared, state, None)
            .await
    }

    pub(crate) async fn record_routes(
        &self,
        target: &str,
        scope: &str,
        subject: &Subject,
        declared: &Declared,
        state: &EdgeState,
        receipt: Option<&Receipt>,
    ) -> Result<bool, OneError> {
        let done = sqlx::query(
            "INSERT INTO p_target_node.edge_scopes
                (target_id, scope, workspace_id, environment, resource, subject, declared, state,
                 generation, route_receipt)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (target_id, scope) DO UPDATE SET
                workspace_id = excluded.workspace_id, environment = excluded.environment,
                resource = excluded.resource, subject = excluded.subject,
                declared = excluded.declared, state = excluded.state,
                route_receipt = excluded.route_receipt,
                generation = excluded.generation, updated_at = now()
             WHERE p_target_node.edge_scopes.generation < excluded.generation",
        )
        .bind(target)
        .bind(scope)
        .bind(subject.workspace.to_string())
        .bind(&subject.environment)
        .bind(&subject.resource)
        .bind(json(subject)?)
        .bind(json(declared)?)
        .bind(json(&kept(state))?)
        .bind(generation(state))
        .bind(receipt.map(json).transpose()?)
        .execute(&self.pool)
        .await
        .map_err(pg)?;
        Ok(done.rows_affected() == 1)
    }

    /// Replaces the state a refresh read (`read`, its generation) with `state`: `false` when the
    /// row changed since (a rollout recorded in between) or is gone.
    ///
    /// # Errors
    /// The store's.
    pub async fn replace(
        &self,
        target: &str,
        scope: &str,
        read: u64,
        state: &EdgeState,
    ) -> Result<bool, OneError> {
        self.replace_routes(target, scope, read, state, None).await
    }

    pub(crate) async fn replace_routes(
        &self,
        target: &str,
        scope: &str,
        read: u64,
        state: &EdgeState,
        receipt: Option<&Receipt>,
    ) -> Result<bool, OneError> {
        let done = sqlx::query(
            "UPDATE p_target_node.edge_scopes
                SET state = $4, generation = $5, route_receipt = $6, updated_at = now()
              WHERE target_id = $1 AND scope = $2 AND generation = $3 AND generation < $5",
        )
        .bind(target)
        .bind(scope)
        .bind(i64::try_from(read).unwrap_or(i64::MAX))
        .bind(json(&kept(state))?)
        .bind(generation(state))
        .bind(receipt.map(json).transpose()?)
        .execute(&self.pool)
        .await
        .map_err(pg)?;
        Ok(done.rows_affected() == 1)
    }

    /// Forgets the scope of a destroyed workload (its empty scope was sent), and gives back its
    /// node ports.
    ///
    /// # Errors
    /// The store's.
    pub async fn forget(&self, target: &str, scope: &str) -> Result<(), OneError> {
        for sql in [
            "DELETE FROM p_target_node.edge_scopes WHERE target_id = $1 AND scope = $2",
            "DELETE FROM p_target_node.node_ports WHERE target_id = $1 AND scope = $2",
        ] {
            sqlx::query(sql)
                .bind(target)
                .bind(scope)
                .execute(&self.pool)
                .await
                .map_err(pg)?;
        }
        Ok(())
    }

    /// The scope sent to `target`, if one is recorded.
    ///
    /// # Errors
    /// The store's, or a row that does not read back.
    pub async fn sent(&self, target: &str, scope: &str) -> Result<Option<Sent>, OneError> {
        Ok(self.recorded(target, scope).await?.map(|(sent, _)| sent))
    }

    pub(crate) async fn recorded(
        &self,
        target: &str,
        scope: &str,
    ) -> Result<Option<(Sent, Option<Receipt>)>, OneError> {
        let row = sqlx::query(
            "SELECT subject, declared, state, generation, route_receipt FROM p_target_node.edge_scopes
              WHERE target_id = $1 AND scope = $2",
        )
        .bind(target)
        .bind(scope)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let read = |column: &str| -> Result<Value, OneError> { row.try_get(column).map_err(pg) };
        let parse = |e: serde_json::Error| OneError::Internal(format!("edge scopes: {e}"));
        let sent = Sent {
            subject: serde_json::from_value(read("subject")?).map_err(parse)?,
            declared: serde_json::from_value(read("declared")?).map_err(parse)?,
            state: serde_json::from_value(read("state")?).map_err(parse)?,
        };
        let stored: i64 = row.try_get("generation").map_err(pg)?;
        let receipt: Option<Value> = row.try_get("route_receipt").map_err(pg)?;
        let receipt = receipt
            .map(|v| serde_json::from_value::<Receipt>(v).map_err(parse))
            .transpose()?
            .filter(|r| stored == generation(&sent.state) && r.generation == sent.state.generation);
        Ok(Some((sent, receipt)))
    }

    /// The scope `scope` as it was sent to each target holding it: `(target, sent)` (the
    /// `platform` gate's asks).
    ///
    /// # Errors
    /// The store's, or a row that does not read back.
    pub async fn with_scope(&self, scope: &str) -> Result<Vec<(String, Sent)>, OneError> {
        let rows = sqlx::query(
            "SELECT target_id, subject, declared, state FROM p_target_node.edge_scopes
              WHERE scope = $1",
        )
        .bind(scope)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        let parse = |e: serde_json::Error| OneError::Internal(format!("edge scopes: {e}"));
        rows.iter()
            .map(|row| {
                let read =
                    |column: &str| -> Result<Value, OneError> { row.try_get(column).map_err(pg) };
                let target: String = row.try_get("target_id").map_err(pg)?;
                Ok((
                    target,
                    Sent {
                        subject: serde_json::from_value(read("subject")?).map_err(parse)?,
                        declared: serde_json::from_value(read("declared")?).map_err(parse)?,
                        state: serde_json::from_value(read("state")?).map_err(parse)?,
                    },
                ))
            })
            .collect()
    }

    /// The targets sent a route with the `platform` gate that answers `host`.
    ///
    /// # Errors
    /// The store's.
    pub async fn gating(&self, host: &str) -> Result<Vec<String>, OneError> {
        sqlx::query_scalar(
            "SELECT DISTINCT s.target_id FROM p_target_node.edge_scopes s,
                    jsonb_array_elements(s.state->'http_routes') r
              WHERE r->'hosts' ? $1 AND r->'auth'->>'kind' IN ('platform', 'oidc')",
        )
        .bind(host)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)
    }

    /// The scopes holding a gated route that answers `host`, as they were sent.
    ///
    /// # Errors
    /// The store's, or a row that does not read back.
    pub async fn gating_scopes(&self, host: &str) -> Result<Vec<(String, Sent)>, OneError> {
        let rows = sqlx::query(
            "SELECT s.target_id, s.subject, s.declared, s.state
               FROM p_target_node.edge_scopes s
              WHERE EXISTS (SELECT 1 FROM jsonb_array_elements(s.state->'http_routes') r
                             WHERE r->'hosts' ? $1
                               AND r->'auth'->>'kind' IN ('platform', 'oidc'))
              ORDER BY s.updated_at DESC",
        )
        .bind(host)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        let parse = |e: serde_json::Error| OneError::Internal(format!("edge scopes: {e}"));
        rows.iter()
            .map(|row| {
                let read =
                    |column: &str| -> Result<Value, OneError> { row.try_get(column).map_err(pg) };
                let target: String = row.try_get("target_id").map_err(pg)?;
                Ok((
                    target,
                    Sent {
                        subject: serde_json::from_value(read("subject")?).map_err(parse)?,
                        declared: serde_json::from_value(read("declared")?).map_err(parse)?,
                        state: serde_json::from_value(read("state")?).map_err(parse)?,
                    },
                ))
            })
            .collect()
    }

    /// The scopes of `renamed` (every target, every instance): `(target, scope)`.
    ///
    /// # Errors
    /// The store's.
    pub async fn of(&self, renamed: &Renamed) -> Result<Vec<(String, String)>, OneError> {
        sqlx::query_as(
            "SELECT target_id, scope FROM p_target_node.edge_scopes
              WHERE workspace_id = $1 AND environment = $2 AND resource = $3
              ORDER BY target_id, scope",
        )
        .bind(renamed.workspace.to_string())
        .bind(&renamed.environment)
        .bind(&renamed.resource)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)
    }
}

/// The node target's refresher behind the [`ever_one_edge_api::EdgeRefresh`] slot.
#[derive(Debug, Clone)]
pub struct Refresher {
    /// The adapter that sends.
    pub adapter: crate::adapter::NodeTarget,
    /// What it sent.
    pub scopes: Scopes,
}

#[async_trait::async_trait]
impl ever_one_edge_api::ScopeRefresher for Refresher {
    async fn refresh(&self, renamed: &Renamed) -> Result<u32, OneError> {
        let mut sent = 0;
        let mut first = None;
        for (target, scope) in self.scopes.of(renamed).await? {
            match self.adapter.refresh_scope(&target, &scope).await {
                Ok(true) => sent += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(%target, %scope, error = %e, "edge: a scope was not sent again");
                    first.get_or_insert(e);
                }
            }
        }
        first.map_or(Ok(sent), Err)
    }
}
