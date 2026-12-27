//! `teams` — workspaces as teams: `/v1/teams/*`.
//!
//! Every route that acts on one team takes `{team}` — a workspace id, or `current` for the
//! session's active workspace (what the CLI and the assistant use). Every check goes through the
//! one [`TenancyAuthorizer`]: a non-member gets 404, a member without the permission 403.
//!
//! - list / create / switch / rename / delete / transfer ownership
//! - members: list, change role, remove (or leave)
//! - invitations: invite by email (role ≠ owner), revoke, resend; preview + accept by token
//! - custom roles over the permission catalog; enterprise SSO requirement; the audit log
//!
//! Every change is audited and published on `team:<id>` (members with `teams:read`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod actions;
mod audit;
mod bindings;
mod check;
mod exports;
mod federation;
mod groups;
mod mail;
mod service_accounts;
mod support;

use std::str::FromStr as _;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use ever_one_core::{AccountId, Authorizer, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, PublicUrl, SignedIn, TopicAccess, TopicRule,
};
use ever_one_identity_provider_api::IdentityProviders;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_tenancy::custom_roles::{self, CustomRole};
use ever_one_tenancy::roles::{self, BASE_ROLES, OWNER_ONLY};
use ever_one_tenancy::{Access, TenancyAuthorizer, invitations, workspaces};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("teams"),
    name: "Teams",
    version: "0.1.0",
    description: "Teams, members, invitations, roles, SSO and the audit log.",
    capabilities: &[
        Capability::PluginRoute,
        Capability::Page,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::RealtimeTopic,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    // A team's scheduled audit export (spec 044 / H23 decision 24).
    storage: &["audit/"],
};

const MIGRATIONS: &[ever_one_plugin_api::Migration] = &[
    ever_one_plugin_api::Migration {
        version: 20_261_122_120_000,
        name: "audit_exports",
        sql: include_str!("../migrations/20261122120000_audit_exports.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_123_100_000,
        name: "audit_exports_bucket",
        sql: include_str!("../migrations/20261123100000_audit_exports_bucket.sql"),
    },
];

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    providers: IdentityProviders,
    public_url: PublicUrl,
    /// Whether `public_url` names this machine (`federation::loopback`), decided once at `init`.
    loopback: bool,
    /// Billing's say on plan features (SSO is Enterprise; open without a billing plugin).
    gates: ever_one_billing_api::BillingGates,
    /// Seals queued mail (it carries links that sign people in).
    sealer: std::sync::Arc<ever_one_crypto::Sealer>,
    /// CI issuers' published keys (keyless federation, spec 044 / H23 decision 16).
    keys: std::sync::Arc<federation::KeyCache>,
    /// Where a role binding's object sits (its project and environment), from the resources
    /// plugin.
    catalog: ever_one_resources_api::slots::ResourceCatalog,
    /// Who is elevated staff (support grants, spec 044 / H23 decision 25); the admin plugin fills
    /// it, and without it nobody is.
    staff: ever_one_staff_api::Staff,
    /// Where scheduled audit exports go (spec 044 / H23 decision 24).
    storages: ever_one_storage_api::Storages,
}

/// The plugin.
#[derive(Default)]
pub struct TeamsPlugin {
    deps: OnceLock<Deps>,
}

impl TeamsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for TeamsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Workspaces, members, roles and invitations; member lists; the team audit log (spec 010);
    /// service accounts' deploy tokens (spec 044 / H23 decision 14).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::Teams,
            ever_one_plugin_api::CoreAccess::Directory,
            ever_one_plugin_api::CoreAccess::AuditRead,
            ever_one_plugin_api::CoreAccess::ApiKeys,
        ]
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        if let Some(previews) = r.get::<ever_one_mail_api::MailPreviews>() {
            previews.register(
                "teams.invitation",
                Arc::new(|| {
                    mail::invitation(
                        "grace@example.com",
                        "Acme",
                        "Ada Lovelace",
                        "member",
                        "http://localhost:8970/invite/preview",
                    )
                }),
            );
        }
        let public_url = r
            .get::<PublicUrl>()
            .unwrap_or_else(|| PublicUrl("http://localhost:8970".into()));
        let loopback = federation::loopback(&public_url);
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            providers: r.get::<IdentityProviders>().unwrap_or_default(),
            keys: std::sync::Arc::new(federation::KeyCache::new(loopback)),
            loopback,
            public_url,
            catalog: r
                .get::<ever_one_resources_api::slots::ResourceCatalog>()
                .unwrap_or_default(),
            staff: r.get::<ever_one_staff_api::Staff>().unwrap_or_default(),
            storages: r
                .get::<ever_one_storage_api::Storages>()
                .unwrap_or_default(),
            gates: r
                .get::<ever_one_billing_api::BillingGates>()
                .unwrap_or_default(),
            sealer: r.require::<std::sync::Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
        });
        Ok(())
    }

    fn actions(&self) -> Vec<std::sync::Arc<dyn ever_one_plugin_api::Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    /// A team's own bucket secret, sealed.
    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[exports::SECRET_COLUMN]
    }

    /// `p_teams`: the scheduled audit exports (spec 044 / H23 decision 24).
    fn migrations(&self) -> Option<ever_one_plugin_api::MigrationSet> {
        Some(ever_one_plugin_api::MigrationSet {
            schema: "p_teams",
            migrations: MIGRATIONS,
        })
    }

    fn job_handlers(&self) -> Vec<Arc<dyn ever_one_plugin_api::JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![Arc::new(exports::ExportJob {
                    pool: d.pool.clone(),
                    places: exports::Places::of(d),
                })
                    as Arc<dyn ever_one_plugin_api::JobHandler>]
            })
            .unwrap_or_default()
    }

    /// The audit export writes what is due every hour (a day once it has ended, after 02:00 UTC).
    fn schedules(&self) -> Vec<ever_one_plugin_api::Schedule> {
        vec![ever_one_plugin_api::Schedule {
            kind: exports::JOB,
            every: std::time::Duration::from_hours(1),
            payload: serde_json::json!({}),
        }]
    }

    /// `access.…`: the service account, token, trust rule and binding actions (spec 044 / H23
    /// decision 27) are the team's, under the core tokens `access:read` and `access:manage`;
    /// `audit.…`: the audit log's actions (decision 27), under the core token `audit:read`.
    fn token_prefixes(&self) -> &'static [&'static str] {
        &["access", "audit"]
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/teams/new")?,
            registrar.page("/settings/team")?,
            registrar.page("/invite/:token")?,
            registrar.topic("team:")?,
        ])
    }
}

impl HttpSurface for TeamsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(list).post(create))
            .route("/switch", post(switch))
            .route("/token-exchange", post(federation::exchange))
            .route("/invitations/{token}", get(preview))
            .route("/invitations/{token}/accept", post(accept))
            .route("/{team}", get(show).patch(rename).delete(remove_team))
            .route("/{team}/transfer", post(transfer))
            .route("/{team}/members", get(members))
            .route(
                "/{team}/members/{account}",
                put(change_role).delete(remove_member),
            )
            .route("/{team}/invitations", get(pending).post(invite))
            .route("/{team}/invitations/{id}", delete(revoke))
            .route("/{team}/invitations/{id}/resend", post(resend))
            .route("/{team}/roles", get(list_roles))
            .route("/{team}/roles/{name}", put(put_role).delete(delete_role))
            .route("/{team}/sso", put(set_sso))
            .route("/{team}/second-factor", put(set_second_factor))
            .route("/{team}/audit", get(audit::list))
            .route("/{team}/audit/export", get(audit::export))
            .route(
                "/{team}/audit/exports",
                get(exports::list).post(exports::create),
            )
            .route(
                "/{team}/audit/exports/{id}",
                post(exports::run)
                    .get(exports::verify_route)
                    .patch(exports::rotate)
                    .delete(exports::remove),
            )
            .route(
                "/{team}/bindings",
                get(bindings::list).post(bindings::create),
            )
            .route("/{team}/bindings/{id}", delete(bindings::remove))
            .route("/{team}/access/check", post(check::check))
            .route("/{team}/groups", get(groups::list).post(groups::create))
            .route(
                "/{team}/support-grants",
                get(support::list).post(support::request),
            )
            .route("/{team}/support-grants/{id}", post(support::op))
            .route(
                "/{team}/groups/{group}",
                get(groups::show)
                    .patch(groups::update)
                    .delete(groups::remove),
            )
            .route(
                "/{team}/groups/{group}/members",
                get(groups::members).post(groups::add_member),
            )
            .route(
                "/{team}/groups/{group}/members/{account}",
                delete(groups::remove_member),
            )
            .route(
                "/{team}/service-accounts",
                get(service_accounts::list).post(service_accounts::create),
            )
            .route(
                "/{team}/service-accounts/{account}",
                delete(service_accounts::remove),
            )
            .route(
                "/{team}/service-accounts/{account}/tokens",
                get(service_accounts::tokens).post(service_accounts::issue),
            )
            .route(
                "/{team}/service-accounts/{account}/tokens/{token}",
                delete(service_accounts::revoke).post(service_accounts::token_op),
            )
            .route(
                "/{team}/service-accounts/{account}/federation",
                get(federation::list).post(federation::create),
            )
            .route(
                "/{team}/service-accounts/{account}/federation/{rule}",
                delete(federation::remove),
            )
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "team:",
            access: TopicAccess::Workspace {
                permission: "teams:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("team.renamed", &["name"]),
            ("team.sso_changed", &["provider"]),
            ("team.second_factor_changed", &["required"]),
            ("team.transferred", &["owner"]),
            ("member.joined", &["account_id", "role"]),
            ("member.role_changed", &["account_id", "role"]),
            ("member.removed", &["account_id"]),
            ("invitation.created", &["id", "role"]),
            ("invitation.revoked", &["id"]),
            ("role.changed", &["name"]),
            ("role.deleted", &["name"]),
            (
                "access.changed",
                &["binding_id", "group_id", "account_id", "change"],
            ),
            ("service_account.created", &["id", "name"]),
            ("service_account.deleted", &["id", "name"]),
            (
                "service_account.token_changed",
                &["account_id", "token_id", "change"],
            ),
            (
                "service_account.federation_changed",
                &["account_id", "rule_id", "change"],
            ),
            ("support.requested", &["grant_id", "status"]),
        ]
    }
}

// ── helpers ─────────────────────────────────────────────────────────────────

fn db(e: DbError) -> ApiError {
    ApiError::from(OneError::from(e))
}

fn pg(e: sqlx::Error) -> ApiError {
    db(DbError::sql(e))
}

async fn team_id(deps: &Deps, principal: &Principal, raw: &str) -> ApiResult<WorkspaceId> {
    if raw == "current" {
        return Ok(ever_one_tenancy::active_workspace(&deps.pool, principal).await?);
    }
    WorkspaceId::from_str(raw).map_err(|_| ApiError::not_found("workspace"))
}

async fn require(
    deps: &Deps,
    principal: &Principal,
    raw: &str,
    permission: &str,
) -> ApiResult<Access> {
    let workspace = team_id(deps, principal, raw).await?;
    Ok(Access::require_in(
        &deps.tenancy as &dyn Authorizer,
        principal,
        workspace,
        permission,
    )
    .await?)
}

async fn publish(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    payload: serde_json::Value,
) -> ApiResult<()> {
    OutboxWriter::append(
        tx,
        &PendingEvent::new(format!("team:{workspace}"), kind, payload),
    )
    .await
    .map_err(db)?;
    Ok(())
}

async fn audit_entry(
    tx: &mut PgConnection,
    access: &Access,
    action: &str,
    target: Option<String>,
    data: serde_json::Value,
) -> ApiResult<()> {
    audit_undoable(tx, access, action, target, data, None).await
}

/// [`audit_entry`] for a reversible change: `undo` is the request that reverses it (R133).
async fn audit_undoable(
    tx: &mut PgConnection,
    access: &Access,
    action: &str,
    target: Option<String>,
    data: serde_json::Value,
    undo: Option<serde_json::Value>,
) -> ApiResult<()> {
    let mut entry = ever_one_audit::Entry::new(&access.principal, action)
        .in_workspace(access.workspace)
        .data(data);
    if let Some(target) = target {
        entry = entry.target(target);
    }
    if let Some(undo) = undo {
        entry = entry.undo(undo);
    }
    ever_one_audit::record(tx, &entry).await.map_err(db)?;
    Ok(())
}

/// A service account's membership stays `guest` until the account is deleted (spec 044 / H23
/// decision 13): its rights come from role bindings only.
async fn refuse_service_account(conn: &mut PgConnection, account: AccountId) -> ApiResult<()> {
    if ever_one_auth::service_accounts::name_of(conn, account)
        .await
        .map_err(db)?
        .is_some()
    {
        return Err(ApiError::conflict(
            "a service account stays a guest: give it role bindings, or delete it",
        ));
    }
    Ok(())
}

/// A role a member may be given: a base role or one of this workspace's custom roles.
async fn role_exists(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    role: &str,
) -> ApiResult<bool> {
    if roles::is_base(role) {
        return Ok(true);
    }
    Ok(custom_roles::permissions(conn, workspace, role)
        .await
        .map_err(db)?
        .is_some())
}

/// What a role grants in a workspace: a base role's catalog grants, or a custom role's tokens.
async fn grants_of_role(
    deps: &Deps,
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    role: &str,
) -> ApiResult<std::collections::BTreeSet<String>> {
    let catalog = deps.tenancy.catalog();
    if roles::is_base(role) {
        return Ok(catalog.grants_of(role));
    }
    Ok(custom_roles::permissions(conn, workspace, role)
        .await
        .map_err(db)?
        .unwrap_or_default()
        .into_iter()
        .filter(|t| catalog.contains(t))
        .collect())
}

/// What the actor may hand out: their role's grants, narrowed by an API key's scopes.
async fn actor_grants(
    deps: &Deps,
    conn: &mut PgConnection,
    access: &Access,
) -> ApiResult<std::collections::BTreeSet<String>> {
    let mut mine = deps
        .tenancy
        .permissions_of(access.workspace, access.account)
        .await?
        .unwrap_or_default();
    if let Principal::ApiKey { key, .. } = &access.principal {
        let scopes = ever_one_auth::api_keys::scopes(conn, key)
            .await
            .map_err(db)?;
        if !scopes.is_empty() {
            mine.retain(|p| scopes.iter().any(|s| s == p));
        }
    }
    Ok(mine)
}

/// No escalation through invitations, role changes or custom roles: a role may only be handed out
/// (or a member at that role managed) by someone who already holds everything it grants.
async fn ensure_can_grant(
    deps: &Deps,
    conn: &mut PgConnection,
    access: &Access,
    role: &str,
) -> ApiResult<()> {
    let mine = actor_grants(deps, conn, access).await?;
    let theirs = grants_of_role(deps, conn, access.workspace, role).await?;
    if let Some(extra) = theirs.iter().find(|p| !mine.contains(*p)) {
        return Err(ApiError::forbidden(format!(
            "you cannot grant `{role}`: it includes `{extra}`, which you do not hold"
        )));
    }
    Ok(())
}

/// How many invitations one account may send per day, and how many may be pending per team.
const INVITES_PER_DAY: i32 = 100;
const PENDING_PER_TEAM: i64 = 200;

/// The checks every invitation passes, whether it comes from the route or an action: a team (not
/// a personal workspace), a real role the inviter may grant (never `owner`), not already a member,
/// and within the anti-abuse limits.
pub(crate) async fn check_invite(
    deps: &Deps,
    tx: &mut PgConnection,
    access: &Access,
    email: &str,
    role: &str,
) -> ApiResult<()> {
    if role == "owner" {
        return Err(ApiError::invalid(
            "invite as admin, then transfer ownership",
        ));
    }
    let w = workspaces::get_for(tx, access.workspace, access.account)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("workspace"))?;
    if w.personal {
        return Err(ApiError::invalid(
            "a personal workspace has one member; create a team to invite people",
        ));
    }
    if !role_exists(tx, access.workspace, role).await? {
        return Err(ApiError::invalid(format!("no role named `{role}`")));
    }
    ensure_can_grant(deps, tx, access, role).await?;
    let already: bool = sqlx::query(
        "SELECT EXISTS (SELECT 1 FROM one_memberships m JOIN one_emails e ON e.account_id = m.account_id
         WHERE m.workspace_id = $1 AND e.email = $2) AS hit",
    )
    .bind(access.workspace.to_string())
    .bind(email)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?
    .try_get("hit")
    .map_err(pg)?;
    if already {
        return Err(ApiError::conflict(format!("{email} is already a member")));
    }
    let pending: i64 = sqlx::query(
        "SELECT count(*) AS n FROM one_invitations
         WHERE workspace_id = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(access.workspace.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?
    .try_get("n")
    .map_err(pg)?;
    if pending >= PENDING_PER_TEAM {
        return Err(ApiError::too_many(
            "this team has too many pending invitations; revoke some first",
        ));
    }
    let allowed = ever_one_auth::rate::hit(
        tx,
        &format!("invite:account:{}", access.account),
        86_400,
        INVITES_PER_DAY,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(db)?;
    if !allowed {
        return Err(ApiError::too_many(
            "too many invitations today; try again tomorrow",
        ));
    }
    Ok(())
}

// ── list / create / switch ──────────────────────────────────────────────────

#[derive(Serialize)]
struct TeamView {
    id: String,
    name: String,
    slug: String,
    role: String,
    personal: bool,
    sso_provider: Option<String>,
    /// Whether members must hold a second factor (spec 044 decision 26a).
    require_second_factor: bool,
    active: bool,
}

async fn list(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Vec<TeamView>>> {
    let active = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal)
        .await
        .ok();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let mut all = workspaces::list_for(&mut conn, signed_in.account)
        .await
        .map_err(db)?;
    // A key, or a team's SSO session, sees its one team only (spec 011 I4).
    if let Some(bound) = signed_in.principal.bound_workspace() {
        all.retain(|w| w.id == bound);
    }
    Ok(Json(
        all.into_iter()
            .map(|w| TeamView {
                active: Some(w.id) == active,
                id: w.id.to_string(),
                name: w.name,
                slug: w.slug,
                role: w.role,
                personal: w.personal,
                sso_provider: w.sso_provider,
                require_second_factor: w.require_second_factor,
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct CreateTeam {
    name: String,
}

#[derive(Serialize)]
struct Created {
    id: String,
}

fn valid_team_name(name: &str) -> ApiResult<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::invalid("a team name is 1–64 characters"));
    }
    Ok(name)
}

async fn create(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<CreateTeam>,
) -> ApiResult<(StatusCode, Json<Created>)> {
    if matches!(signed_in.principal, Principal::ApiKey { .. }) {
        return Err(ApiError::forbidden("API keys cannot create teams"));
    }
    if signed_in.principal.bound_workspace().is_some() {
        return Err(ApiError::forbidden(
            "a team's single sign-on reaches that team only: create teams from your full account",
        ));
    }
    let name = valid_team_name(&body.name)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let id = workspaces::create(&mut tx, signed_in.account, name, false)
        .await
        .map_err(db)?;
    if let Principal::Account { session, .. } = signed_in.principal {
        ever_one_auth::sessions::set_workspace(&mut tx, session, id)
            .await
            .map_err(db)?;
    }
    let access = Access {
        principal: signed_in.principal.clone(),
        account: signed_in.account,
        workspace: id,
        scope: None,
    };
    audit_entry(
        &mut tx,
        &access,
        "team.created",
        None,
        serde_json::json!({ "name": name }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok((StatusCode::CREATED, Json(Created { id: id.to_string() })))
}

#[derive(Deserialize)]
struct Switch {
    workspace_id: String,
}

async fn switch(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<Switch>,
) -> ApiResult<StatusCode> {
    let Principal::Account { session, .. } = signed_in.principal else {
        return Err(ApiError::invalid(
            "only a browser session has an active team; an API key is bound to one",
        ));
    };
    let workspace =
        WorkspaceId::from_str(&body.workspace_id).map_err(|_| ApiError::not_found("workspace"))?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    if let Err(refused) =
        Access::require_in(&deps.tenancy, &signed_in.principal, workspace, "teams:read").await
    {
        // Staff under a live support grant work in the team without a membership (spec 044 /
        // H23 decision 25).
        let staff = match signed_in.principal.account() {
            Some(account) => ever_one_tenancy::support::active(&mut conn, workspace, account)
                .await
                .map_err(pg)?,
            None => None,
        };
        if staff.is_none() {
            return Err(refused.into());
        }
    }
    ever_one_auth::sessions::set_workspace(&mut conn, session, workspace)
        .await
        .map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── one team ────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct TeamDetail {
    #[serde(flatten)]
    team: TeamView,
    permissions: Vec<String>,
    members: usize,
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<TeamDetail>> {
    let access = require(&deps, &principal, &team, "teams:read").await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let w = workspaces::get_for(&mut conn, access.workspace, access.account)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("workspace"))?;
    let members = workspaces::members(&mut conn, access.workspace)
        .await
        .map_err(db)?
        .len();
    drop(conn);
    let permissions = deps
        .tenancy
        .permissions_of(access.workspace, access.account)
        .await?
        .unwrap_or_default()
        .into_iter()
        .collect();
    let active = ever_one_tenancy::active_workspace(&deps.pool, &principal)
        .await
        .ok();
    Ok(Json(TeamDetail {
        team: TeamView {
            active: Some(w.id) == active,
            id: w.id.to_string(),
            name: w.name,
            slug: w.slug,
            role: w.role,
            personal: w.personal,
            sso_provider: w.sso_provider,
            require_second_factor: w.require_second_factor,
        },
        permissions,
        members,
    }))
}

#[derive(Deserialize)]
struct Rename {
    name: String,
}

async fn rename(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Rename>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:manage").await?;
    let name = valid_team_name(&body.name)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    workspaces::rename(&mut tx, access.workspace, name)
        .await
        .map_err(db)?;
    audit_entry(
        &mut tx,
        &access,
        "team.renamed",
        None,
        serde_json::json!({ "name": name }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "team.renamed",
        serde_json::json!({ "name": name }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_team(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:delete").await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let w = workspaces::get_for(&mut tx, access.workspace, access.account)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("workspace"))?;
    if w.personal {
        return Err(ApiError::invalid(
            "a personal workspace is deleted with its account, not on its own",
        ));
    }
    workspaces::delete(&mut tx, access.workspace)
        .await
        .map_err(db)?;
    audit_entry(
        &mut tx,
        &access,
        "team.deleted",
        None,
        serde_json::json!({ "name": w.name }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "team.deleted",
        serde_json::json!({}),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Transfer {
    account_id: String,
}

async fn transfer(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Transfer>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:transfer").await?;
    let target =
        AccountId::from_str(&body.account_id).map_err(|_| ApiError::not_found("member"))?;
    if target == access.account {
        return Err(ApiError::invalid("you already own this team"));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let w = workspaces::get_for(&mut tx, access.workspace, access.account)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("workspace"))?;
    if w.personal {
        return Err(ApiError::invalid(
            "a personal workspace cannot change hands",
        ));
    }
    if workspaces::role_of(&mut tx, access.workspace, target)
        .await
        .map_err(db)?
        .is_none()
    {
        return Err(ApiError::not_found("member"));
    }
    workspaces::upsert_member(&mut tx, access.workspace, target, "owner")
        .await
        .map_err(db)?;
    workspaces::upsert_member(&mut tx, access.workspace, access.account, "admin")
        .await
        .map_err(db)?;
    sqlx::query("UPDATE one_workspaces SET owner_account_id = $2 WHERE id = $1")
        .bind(access.workspace.to_string())
        .bind(target.to_string())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    audit_entry(
        &mut tx,
        &access,
        "team.transferred",
        Some(format!("account:{target}")),
        serde_json::json!({ "from": access.account.to_string() }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "team.transferred",
        serde_json::json!({ "owner": target.to_string() }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── members ─────────────────────────────────────────────────────────────────

async fn members(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<workspaces::Member>>> {
    let access = require(&deps, &principal, &team, "teams:read").await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    Ok(Json(
        workspaces::members(&mut conn, access.workspace)
            .await
            .map_err(db)?,
    ))
}

#[derive(Deserialize)]
struct ChangeRole {
    role: String,
}

async fn change_role(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
    Json(body): Json<ChangeRole>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:manage").await?;
    let target = AccountId::from_str(&account).map_err(|_| ApiError::not_found("member"))?;
    if target == access.account {
        return Err(ApiError::forbidden("you cannot change your own role"));
    }
    let role = body.role.trim();
    if role == "owner" {
        return Err(ApiError::invalid(
            "ownership moves with a transfer, not a role change",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    refuse_service_account(&mut tx, target).await?;
    if !role_exists(&mut tx, access.workspace, role).await? {
        return Err(ApiError::invalid(format!("no role named `{role}`")));
    }
    let current = workspaces::role_of(&mut tx, access.workspace, target)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("member"))?;
    if current == "owner" {
        return Err(ApiError::forbidden(
            "an owner's role changes only by transferring ownership",
        ));
    }
    ensure_can_grant(&deps, &mut tx, &access, role).await?;
    ensure_can_grant(&deps, &mut tx, &access, &current).await?;
    workspaces::upsert_member(&mut tx, access.workspace, target, role)
        .await
        .map_err(db)?;
    audit_undoable(
        &mut tx,
        &access,
        "member.role_changed",
        Some(format!("account:{target}")),
        serde_json::json!({ "from": current, "to": role }),
        Some(serde_json::json!({
            "method": "PUT",
            "path": format!("/v1/teams/{}/members/{target}", access.workspace),
            "body": { "role": current },
        })),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "member.role_changed",
        serde_json::json!({ "account_id": target.to_string(), "role": role }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_member(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let target = AccountId::from_str(&account).map_err(|_| ApiError::not_found("member"))?;
    let leaving = principal.account() == Some(target);
    // Leaving needs only membership; removing someone else needs `teams:manage`.
    let access = require(
        &deps,
        &principal,
        &team,
        if leaving {
            "teams:read"
        } else {
            "teams:manage"
        },
    )
    .await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    refuse_service_account(&mut tx, target).await?;
    let w = workspaces::get_for(&mut tx, access.workspace, access.account)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("workspace"))?;
    if w.personal {
        return Err(ApiError::invalid("nobody leaves a personal workspace"));
    }
    let role = workspaces::role_of(&mut tx, access.workspace, target)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("member"))?;
    if role == "owner" {
        return Err(ApiError::forbidden(
            "transfer ownership before the owner leaves",
        ));
    }
    if !leaving {
        ensure_can_grant(&deps, &mut tx, &access, &role).await?;
    }
    workspaces::remove_member(&mut tx, access.workspace, target)
        .await
        .map_err(db)?;
    // Their role bindings and group places in the team go with the membership (spec 044 / H23):
    // coming back later starts from the role they are given then.
    ever_one_tenancy::bindings::forget_account(&mut tx, access.workspace, &target.to_string())
        .await
        .map_err(pg)?;
    // Their sessions bound to this team end with the membership (spec 011 I7), and their open
    // streams hear it at once.
    for (account, session) in
        ever_one_auth::sessions::revoke_scoped(&mut tx, access.workspace, target)
            .await
            .map_err(db)?
    {
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("user:{account}"),
                "session.revoked",
                serde_json::json!({ "session_id": session.to_string() }),
            ),
        )
        .await
        .map_err(db)?;
    }
    audit_entry(
        &mut tx,
        &access,
        if leaving {
            "member.left"
        } else {
            "member.removed"
        },
        Some(format!("account:{target}")),
        serde_json::json!({ "role": role }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "member.removed",
        serde_json::json!({ "account_id": target.to_string() }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── invitations ─────────────────────────────────────────────────────────────

async fn pending(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<invitations::Pending>>> {
    // The list names every invitee's address: only those who may invite see it, as only admins
    // see the audit log, which names them too (security walkthrough S4).
    let access = require(&deps, &principal, &team, "teams:invite").await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    Ok(Json(
        invitations::pending(&mut conn, access.workspace)
            .await
            .map_err(db)?,
    ))
}

#[derive(Deserialize)]
struct Invite {
    email: String,
    #[serde(default = "default_role")]
    role: String,
}

fn default_role() -> String {
    "member".into()
}

async fn send_invitation(
    deps: &Deps,
    tx: &mut PgConnection,
    access: &Access,
    email: &str,
    role: &str,
) -> ApiResult<String> {
    let now = OffsetDateTime::now_utc();
    let (id, token) = invitations::create(tx, access.workspace, email, role, access.account, now)
        .await
        .map_err(db)?;
    let team = workspaces::get_for(tx, access.workspace, access.account)
        .await
        .map_err(db)?
        .map(|w| w.name)
        .unwrap_or_default();
    let inviter = ever_one_auth::accounts::get(tx, access.account)
        .await
        .map_err(db)?
        .map(|a| if a.name.is_empty() { a.email } else { a.name })
        .unwrap_or_default();
    let link = deps.public_url.join(&format!("/invite/{token}"));
    let message = mail::invitation(email, &team, &inviter, role, &link);
    let job = message.sealed_job(&deps.sealer)?;
    ever_one_db::enqueue_job(tx, &job).await.map_err(db)?;
    audit_entry(
        tx,
        access,
        "invitation.created",
        Some(format!("invitation:{id}")),
        serde_json::json!({ "email": email, "role": role }),
    )
    .await?;
    publish(
        tx,
        access.workspace,
        "invitation.created",
        serde_json::json!({ "id": id, "role": role }),
    )
    .await?;
    Ok(id)
}

async fn invite(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Invite>,
) -> ApiResult<(StatusCode, Json<Created>)> {
    let access = require(&deps, &principal, &team, "teams:invite").await?;
    let email = ever_one_auth::normalise_email(&body.email)
        .ok_or_else(|| ApiError::invalid("enter a valid email address"))?;
    let role = body.role.trim();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    check_invite(&deps, &mut tx, &access, &email, role).await?;
    let id = send_invitation(&deps, &mut tx, &access, &email, role).await?;
    tx.commit().await.map_err(pg)?;
    Ok((StatusCode::CREATED, Json(Created { id })))
}

async fn revoke(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:invite").await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !invitations::revoke(&mut tx, access.workspace, &id)
        .await
        .map_err(db)?
    {
        return Err(ApiError::not_found("invitation"));
    }
    audit_entry(
        &mut tx,
        &access,
        "invitation.revoked",
        Some(format!("invitation:{id}")),
        serde_json::json!({}),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "invitation.revoked",
        serde_json::json!({ "id": id }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Resend = revoke the old token and send a fresh one (tokens are never stored raw, so the old
/// link cannot be re-sent).
async fn resend(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id)): Path<(String, String)>,
) -> ApiResult<Json<Created>> {
    let access = require(&deps, &principal, &team, "teams:invite").await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (email, role) = invitations::get(&mut tx, access.workspace, &id)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("invitation"))?;
    ensure_can_grant(&deps, &mut tx, &access, &role).await?;
    invitations::revoke(&mut tx, access.workspace, &id)
        .await
        .map_err(db)?;
    let id = send_invitation(&deps, &mut tx, &access, &email, &role).await?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(Created { id }))
}

async fn preview(
    State(deps): State<Deps>,
    Path(token): Path<String>,
) -> ApiResult<Json<invitations::Preview>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    invitations::preview(&mut conn, &token)
        .await
        .map_err(db)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("this invitation is invalid, expired or already used"))
}

async fn accept(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(token): Path<String>,
) -> ApiResult<Json<Created>> {
    let Principal::Account { session, .. } = signed_in.principal else {
        return Err(ApiError::forbidden(
            "accept invitations in the browser, not with an API key",
        ));
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let invitation = invitations::preview(&mut tx, &token)
        .await
        .map_err(db)?
        .ok_or_else(|| {
            ApiError::not_found("this invitation is invalid, expired or already used")
        })?;
    let owns_email: bool = sqlx::query(
        "SELECT EXISTS (SELECT 1 FROM one_emails WHERE account_id = $1 AND email = $2) AS hit",
    )
    .bind(signed_in.account.to_string())
    .bind(&invitation.email)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?
    .try_get("hit")
    .map_err(pg)?;
    if !owns_email {
        return Err(ApiError::forbidden(format!(
            "this invitation is for {} — sign in with that address to accept it",
            invitation.email
        )));
    }
    let workspace = WorkspaceId::from_str(&invitation.workspace_id)
        .map_err(|_| ApiError::not_found("workspace"))?;
    if !invitations::mark_accepted(&mut tx, &invitation.id)
        .await
        .map_err(db)?
    {
        return Err(ApiError::conflict("this invitation was already used"));
    }
    let existing = workspaces::role_of(&mut tx, workspace, signed_in.account)
        .await
        .map_err(db)?;
    if existing.is_none() {
        workspaces::upsert_member(&mut tx, workspace, signed_in.account, &invitation.role)
            .await
            .map_err(db)?;
    }
    ever_one_auth::sessions::set_workspace(&mut tx, session, workspace)
        .await
        .map_err(db)?;
    let access = Access {
        principal: signed_in.principal.clone(),
        account: signed_in.account,
        workspace,
        scope: None,
    };
    audit_entry(
        &mut tx,
        &access,
        "member.joined",
        Some(format!("account:{}", signed_in.account)),
        serde_json::json!({ "role": invitation.role, "invitation": invitation.id }),
    )
    .await?;
    publish(
        &mut tx,
        workspace,
        "member.joined",
        serde_json::json!({ "account_id": signed_in.account.to_string(), "role": invitation.role }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(Created {
        id: workspace.to_string(),
    }))
}

// ── roles ───────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct RoleView {
    name: String,
    label: Option<String>,
    base: bool,
    permissions: Vec<String>,
}

#[derive(Serialize)]
struct RolesView {
    roles: Vec<RoleView>,
    /// Every permission token a custom role may hold.
    catalog: Vec<String>,
}

async fn list_roles(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<RolesView>> {
    let access = require(&deps, &principal, &team, "teams:read").await?;
    let catalog = deps.tenancy.catalog();
    let mut out: Vec<RoleView> = BASE_ROLES
        .iter()
        .map(|r| RoleView {
            name: (*r).to_owned(),
            label: None,
            base: true,
            permissions: catalog.grants_of(r).into_iter().collect(),
        })
        .collect();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    out.extend(
        custom_roles::list(&mut conn, access.workspace)
            .await
            .map_err(db)?
            .into_iter()
            .map(|r| RoleView {
                name: r.name,
                label: r.label,
                base: false,
                permissions: r.permissions,
            }),
    );
    Ok(Json(RolesView {
        roles: out,
        catalog: catalog
            .all()
            .filter(|t| !OWNER_ONLY.contains(t))
            .map(str::to_owned)
            .collect(),
    }))
}

#[derive(Deserialize)]
struct PutRole {
    label: Option<String>,
    permissions: Vec<String>,
}

async fn put_role(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, name)): Path<(String, String)>,
    Json(body): Json<PutRole>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:manage").await?;
    if roles::is_base(&name) || !roles::valid_custom_name(&name) {
        return Err(ApiError::invalid(
            "a custom role name is lower-case letters, digits and dashes, and not a base role",
        ));
    }
    let catalog = deps.tenancy.catalog();
    let mut permissions: Vec<String> = body.permissions;
    permissions.sort();
    permissions.dedup();
    if let Some(bad) = permissions
        .iter()
        .find(|p| !catalog.contains(p) || OWNER_ONLY.contains(&p.as_str()))
    {
        return Err(ApiError::invalid(format!(
            "`{bad}` is not a grantable permission"
        )));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let own = workspaces::role_of(&mut tx, access.workspace, access.account)
        .await
        .map_err(db)?;
    if own.as_deref() == Some(name.as_str()) {
        return Err(ApiError::forbidden("you cannot edit the role you hold"));
    }
    let mine = actor_grants(&deps, &mut tx, &access).await?;
    if let Some(extra) = permissions.iter().find(|p| !mine.contains(*p)) {
        return Err(ApiError::forbidden(format!(
            "you cannot grant `{extra}`: you do not hold it"
        )));
    }
    custom_roles::upsert(
        &mut tx,
        access.workspace,
        &CustomRole {
            name: name.clone(),
            label: body.label.filter(|l| !l.trim().is_empty()),
            permissions: permissions.clone(),
        },
    )
    .await
    .map_err(db)?;
    audit_entry(
        &mut tx,
        &access,
        "role.changed",
        Some(format!("role:{name}")),
        serde_json::json!({ "permissions": permissions }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "role.changed",
        serde_json::json!({ "name": name }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_role(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:manage").await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let in_use: i64 = sqlx::query(
        "SELECT count(*) AS n FROM one_memberships WHERE workspace_id = $1 AND role = $2",
    )
    .bind(access.workspace.to_string())
    .bind(&name)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?
    .try_get("n")
    .map_err(pg)?;
    if in_use > 0 {
        return Err(ApiError::conflict(format!(
            "{in_use} member(s) still hold `{name}` — give them another role first"
        )));
    }
    if !custom_roles::delete(&mut tx, access.workspace, &name)
        .await
        .map_err(db)?
    {
        return Err(ApiError::not_found("role"));
    }
    audit_entry(
        &mut tx,
        &access,
        "role.deleted",
        Some(format!("role:{name}")),
        serde_json::json!({}),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "role.deleted",
        serde_json::json!({ "name": name }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── SSO ─────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Sso {
    provider: Option<String>,
}

/// Requires (or clears) an installation-wide sign-in provider for a team (R24). A team's own
/// identity provider (`sso:<config>`) is set on the single sign-on page instead (spec 011).
#[allow(
    clippy::too_many_lines,
    reason = "one rule set: the owner's way out, the team-SSO boundary, the gate and the lockout guard"
)]
async fn set_sso(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Sso>,
) -> ApiResult<StatusCode> {
    let provider = body.provider.filter(|p| !p.trim().is_empty());
    let workspace = team_id(&deps, &principal, &team).await?;
    // The normal check first. When it fails (the provider is down, say), the owner may still
    // clear the requirement from any browser session (spec 011 D8), and every admin hears of it.
    let (access, lifting_as_owner) = match require(&deps, &principal, &team, "teams:manage").await {
        Ok(access) => (access, false),
        Err(refused) => {
            if provider.is_none()
                && deps
                    .tenancy
                    .may_lift_sign_in_requirement(&principal, workspace)
                    .await?
            {
                let access = Access {
                    principal: principal.clone(),
                    account: principal.account().ok_or_else(ApiError::unauthenticated)?,
                    workspace,
                    scope: None,
                };
                (access, true)
            } else {
                return Err(refused);
            }
        }
    };
    let current = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        workspaces::sso_required(&mut conn, access.workspace)
            .await
            .map_err(db)?
    };
    // A team's own identity provider is lifted on its single sign-on page, which revokes and
    // tells the admins what it should (spec 011 D8).
    if provider.is_none() && current.as_deref().is_some_and(|c| c.starts_with("sso:")) {
        return Err(ApiError::invalid(
            "this team requires its own identity provider: turn that off on its single sign-on page",
        ));
    }
    if let Some(provider) = provider.as_deref() {
        if provider.starts_with("sso:") {
            return Err(ApiError::invalid(
                "a team's own identity provider is set on its single sign-on page",
            ));
        }
        if current.as_deref().is_some_and(|c| c.starts_with("sso:")) {
            return Err(ApiError::invalid(
                "this team requires its own identity provider: turn that off on its single sign-on page first",
            ));
        }
        // Only a person in a browser turns a requirement on: a key could lock everyone out.
        if !principal.is_browser() {
            return Err(ApiError::forbidden(
                "require a sign-in method from the browser, signed in with it",
            ));
        }
        // R24, R120: requiring SSO is an Enterprise feature (turning it off never is).
        deps.gates
            .check(access.workspace, ever_one_billing_api::GatedWork::Sso)
            .await
            .map_err(ApiError::from)?;
        if deps.providers.get(provider).is_none() {
            return Err(ApiError::invalid(format!(
                "`{provider}` is not a configured sign-in provider"
            )));
        }
        // Never lock the person making the change out of their own team: their session must
        // already satisfy the method (signed in with it, or linked it since: spec 011 D6).
        if let Some(session) = principal.session()
            && !deps.tenancy.session_satisfies(session, provider).await?
        {
            return Err(ApiError::invalid(format!(
                "sign in with `{provider}` first — requiring it now would lock you out"
            )));
        }
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    workspaces::set_sso(&mut tx, access.workspace, provider.as_deref())
        .await
        .map_err(db)?;
    audit_entry(
        &mut tx,
        &access,
        "team.sso_changed",
        None,
        if lifting_as_owner {
            serde_json::json!({ "provider": provider, "via": "owner-without-sso" })
        } else {
            serde_json::json!({ "provider": provider })
        },
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "team.sso_changed",
        serde_json::json!({ "provider": provider }),
    )
    .await?;
    if lifting_as_owner && current.is_some() {
        // Spec 011 D8, loudly: every owner and admin is told.
        let name = workspaces::get_for(&mut tx, access.workspace, access.account)
            .await
            .map_err(db)?
            .map(|w| w.name)
            .unwrap_or_default();
        let admins: Vec<String> = sqlx::query_scalar(
            "SELECT e.email FROM one_memberships m
               JOIN one_emails e ON e.account_id = m.account_id AND e.is_primary
              WHERE m.workspace_id = $1 AND m.role IN ('owner', 'admin')",
        )
        .bind(access.workspace.to_string())
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
        for to in admins {
            let job = mail::requirement_lifted(&to, &name).sealed_job(&deps.sealer)?;
            ever_one_db::enqueue_job(&mut tx, &job).await.map_err(db)?;
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── Second factor ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecondFactor {
    required: bool,
}

/// `PUT /v1/teams/{team}/second-factor`: an owner requires (or stops requiring) a second factor
/// of the team's members (spec 044 decision 26a, Q-H23-11, default off). A member without one
/// then reaches only its enrolment; service accounts are exempt.
async fn set_second_factor(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<SecondFactor>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "teams:manage").await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if workspaces::role_of(&mut tx, access.workspace, access.account)
        .await
        .map_err(db)?
        .as_deref()
        != Some("owner")
    {
        return Err(ApiError::forbidden(
            "only the team's owners decide whether it requires a second factor",
        ));
    }
    // Never lock the person making the change out of their own team.
    if body.required && !deps.tenancy.has_second_factor(access.account).await? {
        return Err(ApiError::invalid(
            "add a passkey or an authenticator app to your account first: requiring a second \
             factor now would lock you out",
        ));
    }
    workspaces::set_second_factor(&mut tx, access.workspace, body.required)
        .await
        .map_err(db)?;
    let data = serde_json::json!({ "required": body.required });
    audit_entry(
        &mut tx,
        &access,
        "team.second_factor_changed",
        None,
        data.clone(),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "team.second_factor_changed",
        data,
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::valid_team_name;

    #[test]
    fn team_names_are_trimmed_and_bounded() {
        assert_eq!(valid_team_name("  Acme ").unwrap(), "Acme");
        assert!(valid_team_name("   ").is_err());
        assert!(valid_team_name(&"x".repeat(65)).is_err());
    }
}
