//! `flags-db` — feature flags kept in Postgres (spec 005 §2.3).
//!
//! A flag is on for a context when its master switch is on **and** the account or workspace is
//! allow-listed, or the context falls in the rollout percentage (a stable hash of the flag key and
//! the account, else the workspace). `GET /v1/flags` returns the caller's evaluated set; staff with
//! `admin:flags` manage flags at `/v1/flags/admin` (an elevated session, through the `staff` slot).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use ever_one_core::{OneError, Principal};
use ever_one_db::{DbError, PgPool};
use ever_one_flags_api::{FlagContext, FlagProvider, Flags};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, SignedIn};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginId, PluginManifest,
    PluginResult, Registrar, Registration,
};
use ever_one_staff_api::Staff;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("flags"),
    name: "Feature flags",
    version: "0.1.0",
    description: "Feature flags in Postgres: switch, allow-lists, percentage rollouts.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_024_200_000,
    name: "flags",
    sql: include_str!("../migrations/20261024200000_flags.sql"),
}];

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    staff: Staff,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// One flag's rule.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    enabled: bool,
    rollout: i32,
    accounts: Vec<String>,
    workspaces: Vec<String>,
}

/// The bucket (0–99) a subject falls in for a flag: stable across processes and deploys.
#[must_use]
pub fn bucket(key: &str, subject: &str) -> u8 {
    let digest = Sha256::digest(format!("{key}\u{0}{subject}").as_bytes());
    let n = u16::from_be_bytes([digest[0], digest[1]]);
    u8::try_from(n % 100).unwrap_or(0)
}

fn on(key: &str, rule: &Rule, ctx: &FlagContext) -> bool {
    if !rule.enabled {
        return false;
    }
    let account = ctx.account.map(|a| a.to_string());
    let workspace = ctx.workspace.map(|w| w.to_string());
    if account.as_ref().is_some_and(|a| rule.accounts.contains(a))
        || workspace
            .as_ref()
            .is_some_and(|w| rule.workspaces.contains(w))
    {
        return true;
    }
    let subject = account.or(workspace);
    match subject {
        Some(s) => i32::from(bucket(key, &s)) < rule.rollout,
        None => rule.rollout >= 100,
    }
}

struct Db(Deps);

#[async_trait]
impl FlagProvider for Db {
    fn id(&self) -> &'static str {
        "db"
    }

    async fn evaluate_all(&self, ctx: &FlagContext) -> Result<BTreeMap<String, bool>, OneError> {
        let rows =
            sqlx::query("SELECT key, enabled, rollout, accounts, workspaces FROM p_flags.flags")
                .fetch_all(&self.0.pool)
                .await
                .map_err(pg)?;
        let mut out = BTreeMap::new();
        for r in rows {
            let key: String = r.try_get("key").map_err(pg)?;
            let rule = Rule {
                enabled: r.try_get("enabled").map_err(pg)?,
                rollout: r.try_get("rollout").map_err(pg)?,
                accounts: r.try_get("accounts").map_err(pg)?,
                workspaces: r.try_get("workspaces").map_err(pg)?,
            };
            let value = on(&key, &rule, ctx);
            out.insert(key, value);
        }
        Ok(out)
    }
}

// ── routes ──────────────────────────────────────────────────────────────────

/// The flags that are on for the caller (all providers), for the shell and pages. Flags that are
/// off are left out, so the names of unreleased features never reach a browser; a missing key
/// reads as off.
async fn mine(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    axum::Extension(flags): axum::Extension<Flags>,
) -> ApiResult<Json<BTreeMap<String, bool>>> {
    let workspace = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal)
        .await
        .ok();
    let ctx = FlagContext {
        account: Some(signed_in.account),
        workspace,
        plan: None,
    };
    let mut on = flags.all(&ctx).await;
    on.retain(|_, enabled| *enabled);
    Ok(Json(on))
}

async fn staff(deps: &Deps, principal: &Principal) -> ApiResult<()> {
    deps.staff.require(principal, "admin:flags").await?;
    Ok(())
}

async fn list(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Vec<Value>>> {
    staff(&deps, &signed_in.principal).await?;
    let rows = sqlx::query(
        "SELECT key, description, enabled, rollout, accounts, workspaces, updated_at
           FROM p_flags.flags ORDER BY key",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    Ok(Json(
        rows.iter()
            .map(|r| {
                json!({
                    "key": r.try_get::<String, _>("key").unwrap_or_default(),
                    "description": r.try_get::<String, _>("description").unwrap_or_default(),
                    "enabled": r.try_get::<bool, _>("enabled").unwrap_or(false),
                    "rollout": r.try_get::<i32, _>("rollout").unwrap_or(0),
                    "accounts": r.try_get::<Vec<String>, _>("accounts").unwrap_or_default(),
                    "workspaces": r.try_get::<Vec<String>, _>("workspaces").unwrap_or_default(),
                })
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Upsert {
    #[serde(default)]
    description: String,
    enabled: bool,
    #[serde(default)]
    rollout: i32,
    #[serde(default)]
    accounts: Vec<String>,
    #[serde(default)]
    workspaces: Vec<String>,
}

/// `[a-z0-9_.-]{1,64}`.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.' || b == b'-'
        })
}

async fn upsert(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(key): Path<String>,
    Json(body): Json<Upsert>,
) -> ApiResult<StatusCode> {
    staff(&deps, &signed_in.principal).await?;
    if !valid_key(&key) {
        return Err(ApiError::invalid("a flag key is 1–64 of a-z 0-9 _ . -"));
    }
    if !(0..=100).contains(&body.rollout)
        || body.accounts.len() > 500
        || body.workspaces.len() > 500
    {
        return Err(ApiError::invalid(
            "rollout is 0–100; allow-lists hold up to 500 ids each",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    sqlx::query(
        "INSERT INTO p_flags.flags (key, description, enabled, rollout, accounts, workspaces)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (key) DO UPDATE SET description = EXCLUDED.description,
             enabled = EXCLUDED.enabled, rollout = EXCLUDED.rollout,
             accounts = EXCLUDED.accounts, workspaces = EXCLUDED.workspaces, updated_at = now()",
    )
    .bind(&key)
    .bind(body.description.chars().take(200).collect::<String>())
    .bind(body.enabled)
    .bind(body.rollout)
    .bind(&body.accounts)
    .bind(&body.workspaces)
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "flags.set")
            .target(format!("flag:{key}"))
            .data(json!({ "enabled": body.enabled, "rollout": body.rollout,
                          "accounts": body.accounts.len(), "workspaces": body.workspaces.len() })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    staff(&deps, &signed_in.principal).await?;
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    sqlx::query("DELETE FROM p_flags.flags WHERE key = $1")
        .bind(&key)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "flags.removed")
            .target(format!("flag:{key}")),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}

/// The plugin.
#[derive(Default)]
pub struct FlagsDbPlugin {
    deps: OnceLock<(Deps, Flags)>,
}

impl FlagsDbPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FlagsDbPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_flags",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            staff: r.get::<Staff>().unwrap_or_default(),
        };
        let flags = r.require::<Flags>(MANIFEST.id)?;
        flags.register(Arc::new(Db(deps.clone())));
        let _ = self.deps.set((deps, flags));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for FlagsDbPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some((deps, flags)) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(mine))
            .route("/admin", get(list))
            .route("/admin/{key}", put(upsert).delete(remove))
            .layer(axum::Extension(flags))
            .with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::{AccountId, WorkspaceId};
    use ever_one_flags_api::FlagContext;

    use super::{Rule, bucket, on, valid_key};

    #[test]
    fn rules_switch_list_and_roll_out() {
        let account = AccountId::new();
        let ctx = FlagContext {
            account: Some(account),
            workspace: Some(WorkspaceId::new()),
            plan: None,
        };
        let mut rule = Rule {
            enabled: true,
            rollout: 0,
            accounts: vec![],
            workspaces: vec![],
        };
        assert!(!on("beta", &rule, &ctx));
        rule.accounts.push(account.to_string());
        assert!(on("beta", &rule, &ctx));
        rule.enabled = false;
        assert!(!on("beta", &rule, &ctx), "the switch wins");
        rule.enabled = true;
        rule.accounts.clear();
        rule.rollout = 100;
        assert!(on("beta", &rule, &ctx));
        assert_eq!(bucket("beta", "x"), bucket("beta", "x"), "stable");
        let inside = (0..1000)
            .filter(|i| bucket("beta", &i.to_string()) < 30)
            .count();
        assert!((200..400).contains(&inside), "about 30 %: {inside}");
        assert!(valid_key("new-console.v2"));
        assert!(!valid_key("New Console"));
    }
}
