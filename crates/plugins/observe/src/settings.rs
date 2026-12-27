//! A workspace's observability settings (spec 037 / H16 decision 21): for now how its
//! `request` records keep the client's address (`anonymised` unless set, `full`, `off`).
//! `GET /v1/observe/settings` needs `observe:read`, `PUT` needs `observe:manage` and is audited
//! (`observe.settings_changed`, the mode before and after). The plugin
//! answers the [`ClientAddresses`] slot from `p_observe.settings`, each workspace's mode cached
//! for [`CACHED_FOR`] (a change on another replica reaches its records within that).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::State;
use axum::{Json, Router, routing::get};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_logs_api::address::{ClientAddress, ClientAddressModes};
use ever_one_tenancy::Access;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;

use crate::Deps;

/// How long a workspace's mode is answered from memory.
pub const CACHED_FOR: Duration = Duration::from_secs(30);

/// The modes, from the plugin's table.
#[derive(Debug)]
pub struct PgModes {
    pool: PgPool,
    cache: Mutex<HashMap<WorkspaceId, (ClientAddress, Instant)>>,
}

impl PgModes {
    /// The modes over the plugin's pool.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// `workspace`'s mode as stored.
    async fn stored(&self, workspace: WorkspaceId) -> Result<ClientAddress, sqlx::Error> {
        let mode: Option<String> = sqlx::query_scalar(
            "SELECT client_address FROM p_observe.settings WHERE workspace_id = $1",
        )
        .bind(workspace.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(mode
            .as_deref()
            .and_then(ClientAddress::parse)
            .unwrap_or_default())
    }

    /// Sets the mode of `access`'s workspace with its audit entry, in one transaction, and
    /// answers it from now on in this process.
    async fn set(&self, access: &Access, mode: ClientAddress) -> Result<(), OneError> {
        let sql = |e: sqlx::Error| OneError::from(ever_one_db::DbError::sql(e));
        let workspace = access.workspace;
        let mut tx = self.pool.begin().await.map_err(sql)?;
        let before: Option<String> = sqlx::query_scalar(
            "SELECT client_address FROM p_observe.settings WHERE workspace_id = $1 FOR UPDATE",
        )
        .bind(workspace.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(sql)?;
        let before = before
            .as_deref()
            .and_then(ClientAddress::parse)
            .unwrap_or_default();
        sqlx::query(
            "INSERT INTO p_observe.settings (workspace_id, client_address, updated_by)
             VALUES ($1, $2, $3)
             ON CONFLICT (workspace_id) DO UPDATE
               SET client_address = EXCLUDED.client_address, updated_by = EXCLUDED.updated_by,
                   updated_at = now()",
        )
        .bind(workspace.to_string())
        .bind(mode.as_str())
        .bind(access.account.to_string())
        .execute(&mut *tx)
        .await
        .map_err(sql)?;
        ever_one_audit::record(
            &mut tx,
            &ever_one_audit::Entry::new(&access.principal, "observe.settings_changed")
                .in_workspace(workspace)
                .target(format!("workspace:{workspace}"))
                .data(json!({ "client_address": { "from": before, "to": mode } })),
        )
        .await
        .map_err(OneError::from)?;
        tx.commit().await.map_err(sql)?;
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(workspace, (mode, Instant::now()));
        Ok(())
    }
}

#[async_trait]
impl ClientAddressModes for PgModes {
    async fn mode(&self, workspace: WorkspaceId) -> ClientAddress {
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&workspace)
            .copied();
        if let Some((mode, at)) = cached
            && at.elapsed() < CACHED_FOR
        {
            return mode;
        }
        match self.stored(workspace).await {
            Ok(mode) => {
                let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
                if cache.len() > 10_000 {
                    cache.retain(|_, (_, at)| at.elapsed() < CACHED_FOR);
                }
                cache.insert(workspace, (mode, Instant::now()));
                mode
            }
            // Unreadable: the default, the safer mode, and asked again next time.
            Err(e) => {
                tracing::warn!(error = %e, "observe: a workspace's client address mode could not be read");
                ClientAddress::default()
            }
        }
    }
}

/// The route, under `/v1/observe`.
pub(crate) fn routes() -> Router<Deps> {
    Router::new().route("/settings", get(read).put(write))
}

/// The settings as the API shows and takes them.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    client_address: ClientAddress,
}

async fn read(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Settings>> {
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, &p, "observe:read").await?;
    Ok(Json(Settings {
        client_address: deps.modes.mode(access.workspace).await,
    }))
}

async fn write(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Settings>,
) -> ApiResult<Json<Settings>> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "observe:manage").await?;
    deps.modes.set(&access, body.client_address).await?;
    Ok(Json(body))
}
