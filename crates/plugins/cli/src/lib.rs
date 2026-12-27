//! `cli` — the `0` CLI against Ever One (rule R108).
//!
//! - **`0 login`** is the OAuth 2.0 device authorization grant (RFC 8628), exactly as the CLI
//!   speaks it: `POST /oauth/device/code` (`client_id=ever-cli`, `scope=project:read
//!   project:deploy`) → a user code the person approves at `/device` in a browser session →
//!   `POST /oauth/token` (`grant_type=urn:ietf:params:oauth:grant-type:device_code`) answers
//!   `authorization_pending`, `slow_down`, `access_denied` or `expired_token` until approved.
//!   The token is an API key bound to the approving team, narrowed to the scopes' permissions,
//!   issued at the exchange (so no raw key is ever stored), and audited. The approver may untick
//!   requested scopes: the key gets the ones left. `github:token` (`ever-auth:use`) lets `0` and
//!   `0 ui` fetch the person's own GitHub token from `ever-auth` (spec 009); no key gets that
//!   token without it, and an approver whose role lacks `ever-auth:use` cannot grant it.
//! - **Hosted settings** (`GET /api/projects/settings?project=&env=`, Zero's
//!   `httpHostedSettings`): the link and the env references a project's `ever.yml` declares;
//!   `resolve=1` returns values (R81 export, `secrets:manage`).
//! - Every other verb (`deploy`, `promote`, `rollback`, `logs`, `domains`, `secret`) is the
//!   platform's own `/v1` API with that key.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use ever_one_core::{OneError, Principal};
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, ClientIp, CurrentPrincipal, HttpSurface, PublicUrl, SignedIn,
};
use ever_one_plugin_api::{
    Capability, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_project_registry_api::{ConfigFile, ProjectDirectory};
use ever_one_secrets_api::SecretsDirectory;
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("cli"),
    name: "CLI access",
    version: "0.1.0",
    description: "The 0 CLI against Ever One: device-grant login and hosted settings.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::SecretsRead,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_180_000,
        name: "device_codes",
        sql: include_str!("../migrations/20261021180000_device_codes.sql"),
    },
    Migration {
        version: 20_261_021_230_000,
        name: "device_code_networks",
        sql: include_str!("../migrations/20261021230000_device_code_networks.sql"),
    },
    Migration {
        version: 20_261_022_100_000,
        name: "device_code_requesters",
        sql: include_str!("../migrations/20261022100000_device_code_requesters.sql"),
    },
    Migration {
        version: 20_261_022_100_100,
        name: "deny_approved_codes",
        sql: include_str!("../migrations/20261022100100_deny_approved_codes.sql"),
    },
    Migration {
        version: 20_261_029_000_000,
        name: "device_code_method",
        sql: include_str!("../migrations/20261029000000_device_code_method.sql"),
    },
    Migration {
        version: 20_261_030_000_000,
        name: "device_code_session",
        sql: include_str!("../migrations/20261030000000_device_code_session.sql"),
    },
];

/// The only client.
const CLIENT_ID: &str = "ever-cli";
/// How long a device code lives.
const LIFETIME: Duration = Duration::from_mins(15);
/// The polling interval the CLI is told.
const INTERVAL_SECS: i64 = 5;
/// How long an expired code is kept, so a CLI still polling is told `expired_token` (RFC 8628
/// §3.5), not that the code is unknown.
const EXPIRED_KEPT: Duration = Duration::from_mins(15);
/// The grant type.
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const PRUNE_JOB: &str = "cli.prune";

/// What each requested scope allows (the key is narrowed to exactly these permissions).
fn permissions_of(scope: &str) -> &'static [&'static str] {
    match scope {
        "project:read" => &[
            "projects:read",
            "deployments:read",
            "logs:read",
            "domains:read",
            "secrets:read",
            "compute:read",
            "tasks:read",
        ],
        "project:deploy" => &[
            "deployments:create",
            "deployments:write",
            "domains:write",
            "secrets:write",
        ],
        // `0 env pull --resolve`: values, for those whose role may export them (R81).
        "project:secrets" => &["secrets:manage"],
        // `0` / `0 ui` act on GitHub as the person: their own token from `ever-auth` (spec 009).
        "github:token" => &["ever-auth:use"],
        _ => &[],
    }
}

/// The known scopes of a request, deduplicated; unknown ones are dropped.
fn requested_scopes(scope: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = scope
        .unwrap_or("project:read")
        .split_whitespace()
        .filter(|s| !permissions_of(s).is_empty())
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    if out.is_empty() {
        out.push("project:read".into());
    }
    out
}

/// `XXXX-XXXX` from an alphabet without look-alikes (RFC 8628 §6.1).
fn user_code() -> String {
    const ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";
    let bytes: [u8; 8] = rand::random();
    let chars: String = bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]))
        .collect();
    format!("{}-{}", &chars[..4], &chars[4..])
}

fn normalize_code(code: &str) -> String {
    let c: String = code
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if c.len() == 8 {
        format!("{}-{}", &c[..4], &c[4..])
    } else {
        c
    }
}

/// What device codes are limited by (security walkthrough S2). A caller is an IPv4 address or an
/// IPv6 /64 ([`ClientIp::rate_key`]); a network is an IPv4 /24 or an IPv6 /48
/// ([`ClientIp::network_key`]). Waiting means unexpired and not yet approved or denied. The
/// operator may change them (`ONE_PLUGIN_CONFIG`, `{"cli": {...}}`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Limits {
    /// Codes one caller may ask for in any hour (a sliding hour, so the turn of a clock hour
    /// does not double it).
    per_address_hour: i32,
    /// Codes one caller may have waiting at once. A person signing in needs one; a few cover a
    /// retry or two. So a network's share takes many addresses to fill.
    waiting_per_address: i64,
    /// Codes one network may have waiting at once: a backstop against whoever holds a whole
    /// network's addresses (an IPv6 /48 has 65,536 /64s). Unrelated people can share a network
    /// (a carrier's NAT, a cloud provider's range), so it is far above what one caller may hold:
    /// filling it takes `waiting_per_network / waiting_per_address` addresses in that network.
    waiting_per_network: i64,
    /// Codes waiting from everyone past which each network may hold only its fair share
    /// (`waiting_in_all` over the networks waiting, at least one): a bound on the table. Nobody's
    /// codes are ever deleted to admit someone else.
    waiting_in_all: i64,
    /// How often one process counts what everyone has waiting, in seconds: the count is read
    /// from this snapshot, never on every request.
    count_every_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_address_hour: 20,
            waiting_per_address: 5,
            waiting_per_network: 500,
            waiting_in_all: 100_000,
            count_every_secs: 10,
        }
    }
}

fn limits(config: &Value) -> PluginResult<Limits> {
    if config.is_null() {
        return Ok(Limits::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The codes everyone has waiting, as one process last counted them.
#[derive(Default)]
struct Everyone(Mutex<Option<(Instant, Waiting)>>);

#[derive(Debug, Clone, Copy)]
struct Waiting {
    codes: i64,
    networks: i64,
}

impl Everyone {
    /// The snapshot, counted again (on `conn`) when it is older than `every`.
    async fn waiting(
        &self,
        conn: &mut sqlx::PgConnection,
        every: Duration,
    ) -> Result<Waiting, sqlx::Error> {
        let last = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = last
            .filter(|(at, _)| !every.is_zero() && at.elapsed() < every)
            .map(|(_, waiting)| waiting);
        if let Some(waiting) = fresh {
            return Ok(waiting);
        }
        let row = sqlx::query(
            "SELECT count(*) AS codes, count(DISTINCT network) AS networks
               FROM p_cli.device_codes WHERE status = 'pending' AND expires_at > now()",
        )
        .fetch_one(&mut *conn)
        .await?;
        let waiting = Waiting {
            codes: row.try_get("codes")?,
            networks: row.try_get("networks")?,
        };
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), waiting));
        Ok(waiting)
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    secrets: SecretsDirectory,
    public_url: PublicUrl,
    limits: Limits,
    everyone: Arc<Everyone>,
}

/// The plugin.
#[derive(Default)]
pub struct CliPlugin {
    deps: OnceLock<Deps>,
}

impl CliPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// An RFC 6749 §5.2 error body.
fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    (
        status,
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response()
}

// ── the device flow (RFC 8628) ──────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct CodeRequest {
    client_id: String,
    scope: Option<String>,
}

async fn device_code(
    State(deps): State<Deps>,
    ip: ClientIp,
    Form(req): Form<CodeRequest>,
) -> Response {
    if req.client_id != CLIENT_ID {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "unknown client");
    }
    let network = ip.network_key();
    // The caller, as a hash of its rate key: the table lists no addresses.
    let requester = ever_one_auth::tokens::hash(&format!("device-code:{}", ip.rate_key()));
    let unavailable = || {
        oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "try again",
        )
    };
    // The check and the insert are one transaction, serialised per network: concurrent requests
    // cannot all read a count just under a limit and all insert.
    let Ok(mut tx) = deps.pool.begin().await else {
        return unavailable();
    };
    let admission = match admit(&deps, &mut tx, ip, &network, &requester).await {
        Ok(admission) => admission,
        Err(e) => {
            tracing::warn!(error = %e, "cli: device code limit not checked");
            return unavailable();
        }
    };
    if let Some((reason, description)) = admission.refusal() {
        tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in_throttled",
            method = "device", reason, %network, %ip);
        return oauth_error(StatusCode::TOO_MANY_REQUESTS, "slow_down", description);
    }
    let scopes = requested_scopes(req.scope.as_deref());
    let device_code = ever_one_auth::tokens::generate();
    let expires = OffsetDateTime::now_utc() + LIFETIME;
    // A user code collision is astronomically rare; try another rather than fail.
    let mut stored = None;
    for _ in 0..3 {
        let code = user_code();
        let inserted = sqlx::query(
            "INSERT INTO p_cli.device_codes
                (device_code_hash, user_code, client_id, scopes, expires_at, interval_s, network,
                 requester)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT DO NOTHING",
        )
        .bind(ever_one_auth::tokens::hash(&device_code))
        .bind(&code)
        .bind(CLIENT_ID)
        .bind(&scopes)
        .bind(expires)
        .bind(INTERVAL_SECS)
        .bind(&network)
        .bind(&requester)
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(done) if done.rows_affected() > 0 => {
                stored = Some(code);
                break;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, "cli: device code not stored");
                return unavailable();
            }
        }
    }
    let Some(code) = stored else {
        return unavailable();
    };
    if tx.commit().await.is_err() {
        return unavailable();
    }
    let base = deps.public_url.0.trim_end_matches('/');
    Json(json!({
        "device_code": device_code,
        "user_code": code,
        "verification_uri": format!("{base}/device"),
        "verification_uri_complete": format!("{base}/device?code={code}"),
        "expires_in": LIFETIME.as_secs(),
        "interval": INTERVAL_SECS,
    }))
    .into_response()
}

/// Whether a device code may be issued (S2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    Admitted,
    /// This caller already has its codes waiting.
    AddressWaiting,
    /// The caller's network already has its share of codes waiting.
    NetworkFull,
    /// Everyone together is past the safety valve, and this network holds its fair share.
    Busy,
    /// This caller asked for too many in the last hour.
    AddressLimited,
}

impl Admission {
    /// For a refusal: the reason the security log names, and what the caller is told.
    const fn refusal(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Admitted => None,
            Self::AddressWaiting => Some((
                "address_waiting",
                "too many sign-ins are waiting from this address; finish one, or wait for them to expire",
            )),
            Self::NetworkFull => Some((
                "network_waiting",
                "too many sign-ins are waiting from your network; try again in a few minutes",
            )),
            Self::Busy => Some((
                "waiting_in_all",
                "sign-in is busy and your network already has a sign-in waiting; try again in a few minutes",
            )),
            Self::AddressLimited => Some((
                "address_hourly",
                "too many device codes requested; try again later",
            )),
        }
    }
}

/// Admits one device code (S2), in `tx`, which holds the network's lock until it ends. What is
/// waiting is checked first, read-only, so a refused request costs the caller nothing: the
/// caller's own codes, the network's, and past the safety valve the network's fair share of the
/// table (from this process's snapshot of everyone's codes, not a count per request). Last, the
/// caller's hourly allowance is charged. Nobody's codes are ever deleted to admit anyone.
async fn admit(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    ip: ClientIp,
    network: &str,
    requester: &str,
) -> Result<Admission, sqlx::Error> {
    let limits = &deps.limits;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('p_cli.device_codes'), hashtext($1))")
        .bind(network)
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query(
        "SELECT count(*) AS network, count(*) FILTER (WHERE requester = $2) AS mine
           FROM p_cli.device_codes
          WHERE network = $1 AND status = 'pending' AND expires_at > now()",
    )
    .bind(network)
    .bind(requester)
    .fetch_one(&mut *tx)
    .await?;
    let (in_network, mine): (i64, i64) = (row.try_get("network")?, row.try_get("mine")?);
    if mine >= limits.waiting_per_address {
        return Ok(Admission::AddressWaiting);
    }
    if in_network >= limits.waiting_per_network {
        return Ok(Admission::NetworkFull);
    }
    let everyone = deps
        .everyone
        .waiting(&mut *tx, Duration::from_secs(limits.count_every_secs))
        .await?;
    if everyone.codes >= limits.waiting_in_all
        && in_network >= (limits.waiting_in_all / everyone.networks.max(1)).max(1)
    {
        return Ok(Admission::Busy);
    }
    let within = ever_one_auth::rate::hit_sliding(
        &mut *tx,
        &format!("device-code:ip:{}", ip.rate_key()),
        3600,
        limits.per_address_hour,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    Ok(if within {
        Admission::Admitted
    } else {
        Admission::AddressLimited
    })
}

#[derive(Debug, Deserialize)]
struct TokenRequest {
    grant_type: String,
    device_code: Option<String>,
    client_id: Option<String>,
}

#[allow(clippy::too_many_lines, reason = "one RFC 8628 §3.5 state machine")]
async fn token(State(deps): State<Deps>, Form(req): Form<TokenRequest>) -> Response {
    if req.grant_type != DEVICE_GRANT {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "device codes only",
        );
    }
    if req.client_id.as_deref() != Some(CLIENT_ID) {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "unknown client");
    }
    let Some(device_code) = req.device_code else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "device_code is required",
        );
    };
    let hash = ever_one_auth::tokens::hash(&device_code);
    // An approval under a team's SSO mints nothing once that sign-in ended (the identity was
    // unlinked, the provider removed, the session revoked) between approving and polling.
    // Checked before the row lock: the check reads through the core pool.
    if !approval_holds(&deps, &hash).await {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "access_denied",
            "the single sign-on that approved this ended; run `0 login` again",
        );
    }
    let Ok(mut tx) = deps.pool.begin().await else {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "try again",
        );
    };
    let row = sqlx::query(
        "SELECT status, scopes, expires_at, last_polled_at, interval_s, account_id, workspace_id,
                auth_method, approved_session_id, team_sso
           FROM p_cli.device_codes WHERE device_code_hash = $1 FOR UPDATE",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await;
    let Ok(Some(row)) = row else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "unknown device code",
        );
    };
    let now = OffsetDateTime::now_utc();
    let get = |c: &str| row.try_get::<Option<String>, _>(c).ok().flatten();
    let status = get("status").unwrap_or_default();
    let expires: OffsetDateTime = row.try_get("expires_at").unwrap_or(now);
    if expires <= now || status == "consumed" {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "expired_token",
            "start `0 login` again",
        );
    }
    if status == "denied" {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "access_denied",
            "the request was denied",
        );
    }
    let interval: i64 = row.try_get("interval_s").unwrap_or(INTERVAL_SECS);
    let last: Option<OffsetDateTime> = row.try_get("last_polled_at").ok().flatten();
    let _ = sqlx::query(
        "UPDATE p_cli.device_codes SET last_polled_at = now() WHERE device_code_hash = $1",
    )
    .bind(&hash)
    .execute(&mut *tx)
    .await;
    if status == "pending" {
        let too_fast = last.is_some_and(|l| (now - l).whole_seconds() < interval);
        if too_fast {
            let _ = sqlx::query(
                "UPDATE p_cli.device_codes SET interval_s = interval_s + 5 WHERE device_code_hash = $1",
            )
            .bind(&hash)
            .execute(&mut *tx)
            .await;
            let _ = tx.commit().await;
            return oauth_error(StatusCode::BAD_REQUEST, "slow_down", "poll less often");
        }
        let _ = tx.commit().await;
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "authorization_pending",
            "waiting for approval",
        );
    }
    // Approved: issue the key now, once.
    let (Some(account), Some(workspace)) = (
        get("account_id").and_then(|a| a.parse().ok()),
        get("workspace_id").and_then(|w| w.parse().ok()),
    ) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the approval is incomplete",
        );
    };
    let scopes: Vec<String> = row.try_get("scopes").unwrap_or_default();
    let permissions: Vec<String> = scopes
        .iter()
        .flat_map(|s| permissions_of(s).iter().map(|p| (*p).to_owned()))
        .collect();
    let method = get("auth_method");
    // A key issued under a team's own SSO lives 30 days, not 90 (spec 011 D9).
    let days = if method.as_deref().is_some_and(|m| m.starts_with("sso:")) {
        30
    } else {
        90
    };

    let issued = match ever_one_auth::api_keys::issue(
        &mut tx,
        account,
        workspace,
        "0 CLI (device login)",
        &permissions,
        Some(now + time::Duration::days(days)),
        method.as_deref(),
    )
    .await
    {
        Ok(k) => k,
        Err(e) => {
            tracing::warn!(error = %e, "cli: key not issued");
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "try again",
            );
        }
    };
    if row.try_get::<bool, _>("team_sso").unwrap_or(true)
        && ever_one_auth::api_keys::mark_team_sso(&mut tx, &issued.id)
            .await
            .is_err()
    {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "try again",
        );
    }
    let consumed = sqlx::query(
        "UPDATE p_cli.device_codes SET status = 'consumed', api_key_id = $2 WHERE device_code_hash = $1",
    )
    .bind(&hash)
    .bind(&issued.id)
    .execute(&mut *tx)
    .await;
    let principal = Principal::Account {
        account,
        session: ever_one_core::SessionId::new(),
    };
    let audited = ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&principal, "api_key.created")
            .in_workspace(workspace)
            .target(format!("api_key:{}", issued.id))
            .data(json!({ "via": "device-login", "scopes": scopes })),
    )
    .await;
    if consumed.is_err() || audited.is_err() || tx.commit().await.is_err() {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "try again",
        );
    }
    Json(json!({
        "access_token": issued.key,
        "token_type": "Bearer",
        "scope": scopes.join(" "),
        "expires_in": days * 24 * 3600,
    }))
    .into_response()
}

// ── the approval page's API (browser session) ───────────────────────────────

#[derive(Debug, Deserialize)]
struct CodeQuery {
    code: String,
}

#[derive(Debug, Serialize)]
struct Pending {
    user_code: String,
    scopes: Vec<String>,
    permissions: Vec<String>,
    /// What each requested scope grants, so the page can show what unticking one removes.
    scope_permissions: BTreeMap<String, Vec<String>>,
    status: String,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
}

fn browser(p: &SignedIn) -> ApiResult<()> {
    // Either kind of browser session: a team's SSO session approves for its own team only, since
    // the code takes the session's (bound) workspace.
    if p.principal.is_browser() {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "approving CLI access needs a browser session",
        ))
    }
}

async fn show(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(q): Query<CodeQuery>,
) -> ApiResult<Json<Pending>> {
    browser(&signed_in)?;
    let code = normalize_code(&q.code);
    let row = sqlx::query(
        "SELECT user_code, scopes, status, expires_at FROM p_cli.device_codes
          WHERE user_code = $1 AND expires_at > now()",
    )
    .bind(&code)
    .fetch_optional(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .ok_or_else(|| ApiError::not_found("that code is unknown or has expired"))?;
    let scopes: Vec<String> = row.try_get("scopes").map_err(|e| ApiError::from(pg(e)))?;
    Ok(Json(Pending {
        user_code: row
            .try_get("user_code")
            .map_err(|e| ApiError::from(pg(e)))?,
        scope_permissions: scopes
            .iter()
            .map(|s| {
                (
                    s.clone(),
                    permissions_of(s).iter().map(|p| (*p).to_owned()).collect(),
                )
            })
            .collect(),
        permissions: scopes
            .iter()
            .flat_map(|s| permissions_of(s).iter().map(|p| (*p).to_owned()))
            .collect(),
        scopes,
        status: row.try_get("status").map_err(|e| ApiError::from(pg(e)))?,
        expires_at: row
            .try_get("expires_at")
            .map_err(|e| ApiError::from(pg(e)))?,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Decide {
    code: String,
    approve: bool,
    /// The scopes approved: a non-empty subset of those requested (default: all of them that
    /// the approver's role can grant).
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

/// The approved scopes: `None` keeps what was requested; a subset narrows it; anything else
/// (an empty list, a scope never asked for) is refused.
fn approved_scopes(
    requested: &[String],
    chosen: Option<&[String]>,
) -> ApiResult<Option<Vec<String>>> {
    let Some(chosen) = chosen else {
        return Ok(None);
    };
    let mut out: Vec<String> = chosen.to_vec();
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err(ApiError::invalid(
            "approve at least one scope, or deny the request",
        ));
    }
    if let Some(extra) = out.iter().find(|s| !requested.contains(s)) {
        return Err(ApiError::invalid(format!(
            "`{extra}` was not requested; approve a subset of the requested scopes"
        )));
    }
    Ok(Some(out))
}

/// Whether a device code approved under a team's SSO (an `sso:` method) still has that sign-in
/// behind it; any other code, or one not approved yet, passes (spec 011 D9).
async fn approval_holds(deps: &Deps, hash: &str) -> bool {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT auth_method, approved_session_id FROM p_cli.device_codes
          WHERE device_code_hash = $1",
    )
    .bind(hash)
    .fetch_optional(&deps.pool)
    .await
    .ok()
    .flatten();
    let Some((Some(method), session)) = row else {
        return true;
    };
    if !method.starts_with("sso:") {
        return true;
    }
    match session.and_then(|s| s.parse().ok()) {
        Some(session) => deps
            .tenancy
            .session_satisfies(session, &method)
            .await
            .unwrap_or(false),
        None => false,
    }
}

/// The permission a scope needs in the approver's role before it can be granted at all. The
/// device page shows such a scope unticked and disabled when the role lacks it (spec 009 decision
/// 16); the server holds the same line, so a stale page or a direct call cannot store it.
fn needs(scope: &str) -> Option<&'static str> {
    match scope {
        "github:token" => Some("ever-auth:use"),
        _ => None,
    }
}

/// What the approval stores: the approver's choice (`approved_scopes`), refused if it holds a
/// scope their role cannot grant; or, when the page sent no choice, every requested scope the
/// role can grant (never the rest, and never nothing).
fn within_role(
    chosen: Option<Vec<String>>,
    requested: &[String],
    role: &BTreeSet<String>,
) -> ApiResult<Vec<String>> {
    let grantable = |scope: &String| needs(scope).is_none_or(|p| role.contains(p));
    let Some(chosen) = chosen else {
        let kept: Vec<String> = requested.iter().filter(|s| grantable(s)).cloned().collect();
        if kept.is_empty() {
            return Err(ApiError::invalid(
                "your role in this team can grant none of the requested scopes; deny it",
            ));
        }
        return Ok(kept);
    };
    if let Some(scope) = chosen.iter().find(|s| !grantable(s)) {
        return Err(ApiError::invalid(format!(
            "your role in this team cannot grant `{scope}`; untick it, or ask an admin"
        )));
    }
    Ok(chosen)
}

async fn decide(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Decide>,
) -> ApiResult<StatusCode> {
    if !p.is_browser() {
        return Err(ApiError::forbidden(
            "approving CLI access needs a browser session",
        ));
    }
    // The person must at least see the team's projects; the key never exceeds their role.
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "projects:read").await?;
    // The key records the sign-in method the team requires, which this session satisfies.
    let method = deps.tenancy.satisfied_method(&p, access.workspace).await?;
    let code = normalize_code(&body.code);
    let scopes = if body.approve {
        let requested: Vec<String> = sqlx::query_scalar(
            "SELECT scopes FROM p_cli.device_codes
              WHERE user_code = $1 AND status = 'pending' AND expires_at > now()",
        )
        .bind(&code)
        .fetch_optional(&deps.pool)
        .await
        .map_err(|e| ApiError::from(pg(e)))?
        .ok_or_else(|| ApiError::not_found("that code is unknown, already used or expired"))?;
        let chosen = approved_scopes(&requested, body.scopes.as_deref())?;
        let mut role = deps
            .tenancy
            .permissions_of(access.workspace, access.account)
            .await?
            .unwrap_or_default();
        // The person's own GitHub token never follows a team's SSO session (spec 011 T-b): a key
        // approved from one cannot be granted `github:token`.
        if p.team_sso() {
            role.remove("ever-auth:use");
        }
        Some(within_role(chosen, &requested, &role)?)
    } else {
        None
    };
    // The approved subset replaces the request, guarded so a concurrent change cannot widen it.
    let updated = sqlx::query(
        "UPDATE p_cli.device_codes
            SET status = $2, account_id = $3, workspace_id = $4, decided_at = now(),
                scopes = COALESCE($5, scopes), auth_method = $6, approved_session_id = $7,
                team_sso = $8
          WHERE user_code = $1 AND status = 'pending' AND expires_at > now()
            AND ($5::text[] IS NULL OR scopes @> $5)",
    )
    .bind(&code)
    .bind(if body.approve { "approved" } else { "denied" })
    .bind(access.account.to_string())
    .bind(access.workspace.to_string())
    .bind(scopes)
    .bind(method)
    .bind(p.session().map(|s| s.to_string()))
    .bind(p.team_sso())
    .execute(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .rows_affected();
    if updated == 0 {
        return Err(ApiError::not_found(
            "that code is unknown, already used or expired",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

// ── hosted settings (Zero `httpHostedSettings`) ─────────────────────────────

#[derive(Debug, Deserialize)]
struct SettingsQuery {
    project: String,
    env: Option<String>,
    resolve: Option<String>,
}

fn env_refs(config: &Value, env: Option<&str>) -> (BTreeMap<String, String>, Value) {
    let flat = |v: Option<&Value>| -> BTreeMap<String, String> {
        v.and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default()
    };
    let top = flat(config.get("env"));
    let mut environments = serde_json::Map::new();
    if let Some(envs) = config.get("environments").and_then(Value::as_object) {
        for (name, body) in envs {
            if name == "branches" || env.is_some_and(|e| e != name) {
                continue;
            }
            environments.insert(name.clone(), json!({ "env": flat(body.get("env")) }));
        }
    }
    (top, Value::Object(environments))
}

async fn hosted_settings(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<SettingsQuery>,
) -> ApiResult<Response> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "projects:read").await?;
    let project = deps.projects.resolve(access.workspace, &q.project).await?;
    let config = deps
        .projects
        .read_config(
            access.workspace,
            Some(&project),
            ConfigFile::ProjectConfig,
            access.account,
        )
        .await?
        .unwrap_or_else(|| json!({}));
    let (mut env, environments) = env_refs(&config, q.env.as_deref());
    if q.resolve.as_deref() == Some("1") {
        // R81: values only for those who may export them.
        Access::require(&deps.pool, &deps.tenancy, &p, "secrets:manage").await?;
        let environment = q.env.as_deref().unwrap_or("development");
        if let Some(e) = environments
            .get(environment)
            .and_then(|e| e.get("env"))
            .and_then(Value::as_object)
        {
            for (k, v) in e {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), s.to_owned());
                }
            }
        }
        let wanted: BTreeMap<String, String> = env
            .iter()
            .filter_map(|(var, h)| {
                h.strip_prefix("secret:")
                    .map(|s| (var.clone(), s.to_owned()))
            })
            .collect();
        let names: Vec<String> = wanted.values().cloned().collect();
        let values = deps
            .secrets
            .env_for(access.workspace, Some(&project), environment, &names)
            .await
            .map_err(|e| ApiError::from(OneError::invalid(e.to_string())))?;
        // An export, wherever it is asked for, leaves the same trail (R81).
        let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
        ever_one_audit::record(
            &mut tx,
            &ever_one_audit::Entry::new(&access.principal, "secrets.exported")
                .in_workspace(access.workspace)
                .target(format!("project:{}", project.id))
                .data(json!({ "environment": environment, "count": values.len(), "via": "cli" })),
        )
        .await
        .map_err(OneError::from)?;
        tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
        for (var, secret) in wanted {
            if let Some(v) = values.get(&secret) {
                env.insert(var, v.expose().to_owned());
            }
        }
    }
    Ok(Json(json!({
        "link": { "project": project.slug, "target": "ever" },
        "env": env,
        "environments": environments,
    }))
    .into_response())
}

// ── housekeeping ────────────────────────────────────────────────────────────

/// Every 15 minutes: device codes that expired more than [`EXPIRED_KEPT`] ago go (a code lives
/// 15 minutes, so the table holds well under an hour of them).
struct Prune(PgPool);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match sqlx::query(
            "DELETE FROM p_cli.device_codes WHERE expires_at < now() - make_interval(secs => $1)",
        )
        .bind(EXPIRED_KEPT.as_secs_f64())
        .execute(&self.0)
        .await
        {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

#[async_trait]
impl Plugin for CliPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// The device sign-in issues an API key (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::ApiKeys,
            ever_one_plugin_api::CoreAccess::RateLimits,
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_cli",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        limits(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let limits = limits(cx.config())?;
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            secrets: r.get::<SecretsDirectory>().unwrap_or_default(),
            public_url: r
                .get::<PublicUrl>()
                .unwrap_or_else(|| PublicUrl("http://localhost:8970".into())),
            limits,
            everyone: Arc::default(),
        });
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/device")?])
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Prune(d.pool.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: PRUNE_JOB,
            every: Duration::from_mins(15),
            payload: json!({}),
        }]
    }
}

impl HttpSurface for CliPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/device", get(show).post(decide))
            .with_state(deps)
    }

    fn root_router(&self) -> Option<Router> {
        let deps = self.deps.get().cloned()?;
        Some(
            Router::new()
                .route("/oauth/device/code", post(device_code))
                .route("/oauth/token", post(token))
                .route("/api/projects/settings", get(hosted_settings))
                .with_state(deps),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        approved_scopes, limits, normalize_code, permissions_of, requested_scopes, user_code,
        within_role,
    };

    #[test]
    fn limits_default_and_may_be_lowered() {
        let default = limits(&serde_json::Value::Null).unwrap();
        assert_eq!(default.waiting_per_address, 5);
        assert!(default.waiting_per_network >= 100 * default.waiting_per_address);
        let lowered = limits(&serde_json::json!({ "waiting_in_all": 1 })).unwrap();
        assert_eq!(lowered.waiting_in_all, 1);
        assert_eq!(lowered.per_address_hour, default.per_address_hour);
        assert!(limits(&serde_json::json!({ "waiting": 1 })).is_err());
    }

    #[test]
    fn codes_and_scopes() {
        let c = user_code();
        assert_eq!(c.len(), 9);
        assert_eq!(&c[4..5], "-");
        assert!(
            c.chars()
                .all(|ch| ch == '-' || "BCDFGHJKLMNPQRSTVWXZ".contains(ch))
        );
        assert_eq!(normalize_code("bcdf ghjk"), "BCDF-GHJK");
        assert_eq!(
            requested_scopes(Some("project:read project:deploy bogus project:read")),
            ["project:deploy", "project:read"]
        );
        assert_eq!(requested_scopes(None), ["project:read"]);
        assert!(permissions_of("project:deploy").contains(&"deployments:create"));
        assert_eq!(
            requested_scopes(Some("project:read github:token")),
            ["github:token", "project:read"]
        );
        assert_eq!(permissions_of("github:token"), ["ever-auth:use"]);
        // The approver narrows, never widens, and never empties.
        let asked = requested_scopes(Some("project:read github:token"));
        assert_eq!(approved_scopes(&asked, None).unwrap(), None);
        assert_eq!(
            approved_scopes(&asked, Some(&["project:read".to_owned()])).unwrap(),
            Some(vec!["project:read".to_owned()])
        );
        assert!(approved_scopes(&asked, Some(&["project:deploy".to_owned()])).is_err());
        assert!(approved_scopes(&asked, Some(&[])).is_err());

        // A role without `ever-auth:use` (a viewer) never grants GitHub access: a page that sends
        // no choice keeps the rest, an explicit choice of it is refused.
        let viewer: std::collections::BTreeSet<String> = ["projects:read".to_owned()].into();
        let member: std::collections::BTreeSet<String> =
            ["projects:read".to_owned(), "ever-auth:use".to_owned()].into();
        assert_eq!(
            within_role(None, &asked, &viewer).unwrap(),
            ["project:read"]
        );
        assert_eq!(within_role(None, &asked, &member).unwrap(), asked);
        assert!(within_role(Some(asked.clone()), &asked, &viewer).is_err());
        assert_eq!(
            within_role(Some(vec!["project:read".into()]), &asked, &viewer).unwrap(),
            ["project:read"]
        );
        let only_github = requested_scopes(Some("github:token"));
        assert!(
            within_role(None, &only_github, &viewer).is_err(),
            "never nothing"
        );
    }
}
