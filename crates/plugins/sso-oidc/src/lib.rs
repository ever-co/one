//! `sso-oidc` — Enterprise single sign-on per workspace (rule R24, spec 011).
//!
//! A team connects its own OpenID Connect identity provider. What that `IdP` may do is bounded by
//! the spec's invariants:
//!
//! - **I1.** An SSO identity is `(config_id, sub)`; a config's issuer and client never change, and
//!   per-team configs never enter the installation-wide sign-in providers.
//! - **I2/I3.** An assertion never joins an existing account by itself: existing members link from
//!   their own session; JIT creates only new accounts for unowned addresses in a verified domain.
//! - **I4/I5.** A session the `IdP` creates is bound to the team (`WorkspaceSession`); an account-wide
//!   session satisfies the team only through a proof naming its method, which expires.
//! - **I7.** Deleting the config, unlinking an identity or removing a member revokes what depended
//!   on it in the same transaction.
//! - **I8/I9.** Every call to the `IdP` goes through the public-only client; the client secret is
//!   sealed and write-only.
//!
//! `one_workspaces.sso_provider` stays the single source of truth for enforcement: `sso:<config>`
//! means this team's `IdP`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod config;
mod domains;
mod flow;
mod gate;
mod mail;
mod resolve;
mod revoke;

use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::routing::{delete, get, post, put};
use ever_one_core::{AccountId, Event, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, OutboxWriter, PgConnection, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, CoreAccess, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration,
    Schedule,
};
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

/// Configuring a team's identity provider, its domains and its requirement.
pub(crate) const MANAGE: &str = "sso-oidc:manage";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("sso-oidc"),
    name: "Single sign-on",
    version: "0.1.0",
    description: "A team's own OpenID Connect identity provider: verified domains, sessions bound to the team, step-up proofs (R24).",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::HttpOutbound,
    ],
    permissions: &[MANAGE],
    // A team's issuer is its own: the public-only client guards every call (D11).
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_029_200_000,
        name: "sso_oidc",
        sql: include_str!("../migrations/20261029200000_sso_oidc.sql"),
    },
    Migration {
        version: 20_261_116_100_000,
        name: "groups_claim",
        sql: include_str!("../migrations/20261116100000_groups_claim.sql"),
    },
    Migration {
        version: 20_261_124_110_000,
        name: "gate_flows",
        sql: include_str!("../migrations/20261124110000_gate_flows.sql"),
    },
];

/// The re-check job: pending and verified domains, and each config's discovery document.
pub(crate) const RECHECK_JOB: &str = "sso-oidc.recheck";
/// The prune job: expired flows, and bindings to deleted accounts (R9).
pub(crate) const PRUNE_JOB: &str = "sso-oidc.prune";

/// Operator configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Settings {
    /// Allow an `IdP` on a private network (an on-premises Keycloak): the operator's escape (D11).
    pub(crate) allow_private: bool,
    /// The time limit of one call to an `IdP`.
    pub(crate) timeout_ms: u64,
    /// Zones whose names no team may verify (the platform's own), besides the public URL's host.
    pub(crate) reserved_zones: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            allow_private: false,
            timeout_ms: 10_000,
            reserved_zones: vec!["ever.app".into(), "ever.sh".into(), "ever.co".into()],
        }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) public_url: PublicUrl,
    /// The installation answers on a loopback URL (development, tests).
    pub(crate) loopback: bool,
    pub(crate) settings: Arc<Settings>,
    /// The public-only client every `IdP` call goes through.
    pub(crate) http: reqwest::Client,
    pub(crate) gates: ever_one_billing_api::BillingGates,
    pub(crate) dns: ever_one_dns_api::Resolvers,
    /// The gated routes by host (spec 027 / H06: the `oidc` gate's round trip).
    pub(crate) edge_gates: ever_one_edge_api::EdgeGates,
    /// The gate's one-time codes (`domains`).
    pub(crate) edge_names: ever_one_edge_api::EdgeNames,
    /// Where an `oidc` gate's client secret lives (the route's configuration).
    pub(crate) config: ever_one_secrets_api::config::ConfigResolver,
}

impl Deps {
    /// Private `IdP` addresses are allowed: by the operator, or on a loopback installation.
    pub(crate) fn allow_private(&self) -> bool {
        self.settings.allow_private || self.loopback
    }

    /// Whether cookies are marked `Secure`.
    pub(crate) fn secure(&self) -> bool {
        self.public_url.0.starts_with("https://")
    }

    /// The zones no team may claim an address domain under.
    pub(crate) fn reserved(&self) -> Vec<String> {
        let mut zones = self.settings.reserved_zones.clone();
        if let Some(host) = url::Url::parse(&self.public_url.0)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
        {
            zones.push(host);
        }
        zones
    }

    /// This config's own callback (one per config defeats mix-up, RFC 9700 §4.4.2.2).
    pub(crate) fn redirect_uri(&self, config: &str) -> String {
        self.public_url
            .join(&format!("/v1/sso-oidc/callback/{config}"))
    }
}

pub(crate) fn db(e: DbError) -> ApiError {
    ApiError::from(OneError::from(e))
}

pub(crate) fn pg(e: sqlx::Error) -> ApiError {
    db(DbError::sql(e))
}

/// A `{team}` path segment: a workspace id, or `current` (the session's active team).
pub(crate) async fn team_of(
    deps: &Deps,
    principal: &Principal,
    raw: &str,
) -> ApiResult<WorkspaceId> {
    if raw == "current" {
        return Ok(ever_one_tenancy::active_workspace(&deps.pool, principal).await?);
    }
    WorkspaceId::from_str(raw).map_err(|_| ApiError::not_found("workspace"))
}

/// Publishes on the team's topic (re-checked by open streams for `team.sso_changed`).
pub(crate) async fn publish(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    data: Value,
) -> ApiResult<()> {
    OutboxWriter::append(
        conn,
        &PendingEvent::new(format!("team:{workspace}"), kind, data),
    )
    .await
    .map_err(db)?;
    Ok(())
}

/// Records an audit entry in the change's own transaction.
pub(crate) async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: Option<String>,
    data: Value,
) -> ApiResult<()> {
    let mut entry = ever_one_audit::Entry::new(principal, action)
        .in_workspace(workspace)
        .data(data);
    if let Some(target) = target {
        entry = entry.target(target);
    }
    ever_one_audit::record(conn, &entry).await.map_err(db)?;
    Ok(())
}

// ── consumers and jobs ───────────────────────────────────────────────────────

/// A member removed from (or leaving) a team keeps their binding, marked removed: the `IdP` cannot
/// bring them back until they are invited again (R8). Joining again (an accepted invitation)
/// clears the mark.
struct Members(Deps);

#[async_trait]
impl EventConsumer for Members {
    fn name(&self) -> &'static str {
        "sso-oidc.members"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            "member.removed" | "member.joined" | "team.deleted"
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        if event.event_type == "team.deleted" {
            let Some(workspace) = event.topic.strip_prefix("team:") else {
                return Ok(());
            };
            return team_deleted(&self.0, workspace).await;
        }
        let (Some(workspace), Some(account)) = (
            event.topic.strip_prefix("team:"),
            event.data.get("account_id").and_then(Value::as_str),
        ) else {
            return Ok(());
        };
        // Whether they are a member now, not what this event says: two membership events of one
        // team can arrive inverted (`ever_one_plugin_api::consumers`).
        let (Ok(team), Ok(person)) = (
            workspace.parse::<WorkspaceId>(),
            account.parse::<AccountId>(),
        ) else {
            return Ok(());
        };
        let member = self.0.tenancy.permissions_of(team, person).await?.is_some();
        let sql = if member {
            "UPDATE p_sso_oidc.identities SET removed_at = NULL
              WHERE workspace_id = $1 AND account_id = $2 AND removed_at IS NOT NULL"
        } else {
            "UPDATE p_sso_oidc.identities SET removed_at = now()
              WHERE workspace_id = $1 AND account_id = $2 AND removed_at IS NULL"
        };
        sqlx::query(sql)
            .bind(workspace)
            .bind(account)
            .execute(&self.0.pool)
            .await
            .map_err(|e| OneError::from(DbError::sql(e)))?;
        Ok(())
    }
}

/// A deleted team's identity provider signs no one in again: the config goes, with every session,
/// proof and key it gave (I7), and its domains stop being claimed.
async fn team_deleted(deps: &Deps, workspace: &str) -> Result<(), OneError> {
    let sql = |e: sqlx::Error| OneError::from(DbError::sql(e));
    let mut tx = deps.pool.begin().await.map_err(sql)?;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM p_sso_oidc.configs WHERE workspace_id = $1 FOR UPDATE")
            .bind(workspace)
            .fetch_all(&mut *tx)
            .await
            .map_err(sql)?;
    for id in &ids {
        revoke::method(&mut tx, &config::method(id), None)
            .await
            .map_err(|e| OneError::internal(format!("{e:?}")))?;
    }
    sqlx::query("DELETE FROM p_sso_oidc.configs WHERE workspace_id = $1")
        .bind(workspace)
        .execute(&mut *tx)
        .await
        .map_err(sql)?;
    sqlx::query("DELETE FROM p_sso_oidc.domains WHERE workspace_id = $1")
        .bind(workspace)
        .execute(&mut *tx)
        .await
        .map_err(sql)?;
    tx.commit().await.map_err(sql)
}

struct Recheck(Deps);

#[async_trait]
impl JobHandler for Recheck {
    fn kind(&self) -> &'static str {
        RECHECK_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        if let Err(e) = domains::recheck_due(&self.0).await {
            return JobOutcome::from(e);
        }
        match config::refresh_due(&self.0).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

struct Prune(Deps);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let pruned = async {
            sqlx::query(
                "DELETE FROM p_sso_oidc.flows WHERE expires_at < now() - interval '1 hour'",
            )
            .execute(&self.0.pool)
            .await?;
            // R9: a binding to a deleted account goes.
            sqlx::query(
                "DELETE FROM p_sso_oidc.identities i
                  WHERE EXISTS (SELECT 1 FROM one_accounts a
                                 WHERE a.id = i.account_id AND a.deleted_at IS NOT NULL)",
            )
            .execute(&self.0.pool)
            .await?;
            Ok::<(), sqlx::Error>(())
        }
        .await;
        match pruned {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::from(OneError::from(DbError::sql(e))),
        }
    }
}

// ── wiring ───────────────────────────────────────────────────────────────────

/// The plugin.
#[derive(Default)]
pub struct SsoOidcPlugin {
    deps: OnceLock<Deps>,
}

impl SsoOidcPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for SsoOidcPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[
            // Accounts, emails, sessions, proofs, rate limits and personal workspaces (sign-in).
            CoreAccess::Identity,
            // Memberships, invitations and the workspace's requirement.
            CoreAccess::Teams,
            // Revoking the keys a config issued under.
            CoreAccess::ApiKeys,
            // Member names in the identities list.
            CoreAccess::Directory,
            CoreAccess::RateLimits,
        ]
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[ever_one_plugin_api::SealedColumn {
            table: "p_sso_oidc.configs",
            column: "client_secret_sealed",
            key: &["id"],
            aad: "sso-oidc:{workspace_id}:{id}",
            seals_plain: false,
        }]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_sso_oidc",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let s = settings(cx.config())?;
        let public_url = r
            .get::<PublicUrl>()
            .unwrap_or_else(|| PublicUrl("http://localhost:8970".into()));
        let loopback = on_loopback(&public_url);
        let http = ever_one_outbound::public::client(
            s.allow_private || loopback,
            Duration::from_millis(s.timeout_ms.clamp(100, 60_000)),
        )
        .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            public_url,
            loopback,
            settings: Arc::new(s),
            http,
            gates: r
                .get::<ever_one_billing_api::BillingGates>()
                .unwrap_or_default(),
            dns: r.get::<ever_one_dns_api::Resolvers>().unwrap_or_default(),
            edge_gates: r.get::<ever_one_edge_api::EdgeGates>().unwrap_or_default(),
            edge_names: r.get::<ever_one_edge_api::EdgeNames>().unwrap_or_default(),
            config: r
                .get::<ever_one_secrets_api::config::ConfigResolver>()
                .unwrap_or_default(),
        });
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/settings/sso")?,
            registrar.page("/sign-in/sso")?,
            registrar.page("/sso/connect")?,
        ])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Members(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(Recheck(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(Prune(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![
            Schedule {
                kind: RECHECK_JOB,
                every: Duration::from_secs(300),
                payload: json!({}),
            },
            Schedule {
                kind: PRUNE_JOB,
                every: Duration::from_secs(3_600),
                payload: json!({}),
            },
        ]
    }
}

impl HttpSurface for SsoOidcPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route(
                "/teams/{team}",
                get(config::show)
                    .post(config::create)
                    .patch(config::update)
                    .delete(config::remove),
            )
            .route("/teams/{team}/refresh", post(config::refresh))
            .route("/teams/{team}/enforcement", put(config::enforcement))
            .route(
                "/teams/{team}/domains",
                get(domains::list).post(domains::add),
            )
            .route("/teams/{team}/domains/{id}", delete(domains::remove))
            .route("/teams/{team}/domains/{id}/verify", post(domains::verify))
            .route("/teams/{team}/identities", get(config::identities))
            .route("/teams/{team}/identities/{account}", delete(config::unlink))
            .route("/required", get(config::required))
            .route("/mine", get(config::mine))
            .route("/mine/{config}", delete(config::unlink_mine))
            .route("/start", get(flow::start))
            .route("/callback/{config}", get(flow::callback))
            // The `oidc` gate's round trip (spec 027 / H06 decision 4a).
            .route("/gate/start", get(gate::start))
            .route("/gate/callback", get(gate::callback))
            .with_state(deps)
    }

    // Events go on the team's topic, which `teams` owns (and `team.sso_changed` with it).
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("sso.config_changed", &["status"]),
            ("sso.domain_changed", &["name", "status"]),
        ]
    }
}

/// The value of one row's column, for small lookups.
pub(crate) fn text(row: &sqlx::postgres::PgRow, column: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(column).ok().flatten()
}

/// Whether the installation answers on loopback, by its own rule of "this machine"
/// (`PublicUrl::is_loopback`): a user name in front of the host is not loopback, so
/// `http://localhost:80@evil.example.com` is not.
fn on_loopback(public_url: &PublicUrl) -> bool {
    public_url.is_loopback()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_manifest_is_valid() {
        assert_eq!(super::MANIFEST.id.as_str(), "sso-oidc");
        assert_eq!(super::MANIFEST.permissions, ["sso-oidc:manage"]);
        let s = super::settings(&serde_json::Value::Null).unwrap();
        assert!(!s.allow_private);
        assert!(super::settings(&serde_json::json!({ "nope": 1 })).is_err());
    }

    #[test]
    fn the_method_is_sso_and_a_ulid() {
        let id = super::config::new_id();
        assert_eq!(id.len(), 26);
        assert_eq!(super::config::method(&id), format!("sso:{id}"));
        assert!(super::config::config_of_method(&format!("sso:{id}")).is_some());
        assert!(super::config::config_of_method("github").is_none());
    }

    /// The installation's own rule of "this machine" (`PublicUrl::is_loopback`)
    /// decides whether issuers on private addresses are reached. A user name in front of the host
    /// is not loopback (`http://localhost:80@evil.example.com` is `evil.example.com`); any `127/8`
    /// address and a `.localhost` name are.
    #[test]
    fn only_a_loopback_installation_is_on_loopback() {
        for (public_url, loopback) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost", false),
            ("http://localhost.evil.example.com", false),
            ("https://one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let url = ever_one_http_api::PublicUrl(public_url.into());
            assert_eq!(super::on_loopback(&url), loopback, "{public_url}");
        }
    }
}
