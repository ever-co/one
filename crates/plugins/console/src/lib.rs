//! `console` — the hosted console (rules R60–R68; spec 001 D4, D10, D20): a browser terminal
//! running the bare `0` TUI in the project's own repository, on whichever runner the project
//! selects.
//!
//! - `POST /v1/console/sessions {project}` starts a session: a per-session runner token (only its
//!   hash is stored), an explicit job environment (clone URL with the person's token, push-back as
//!   the person, `0` as the command, plus only the variables the operator lists in `pass_env`),
//!   then [`Runner::start`].
//! - `GET /rt/console/<id>` is the WebSocket: browsers attach with their session cookie
//!   (`console:read` to watch, `console:write` to type — viewers are read-only), the runner agent
//!   dials in with its bearer token. Scrollback is replayed on every attach, so leaving and coming
//!   back is a re-attach, not a new session.
//! - Sessions end when the program exits, when someone with `console:write` ends them, after
//!   `idle_minutes` with nobody watching, or after `max_minutes` (a minutely reaper).
//! - The program asks who it runs as with `EVER_AUTH_URL` + `EVER_AUTH_TOKEN` (an `onej_…` token,
//!   only its hash stored), written last into the job's environment so a project cannot replace
//!   them; the `ever-auth` plugin answers (spec 009). `GET /v1/console/identity`, the console-only
//!   endpoint that came first, stays as a deprecated alias while `legacy_identity` is on; with
//!   `ever-auth` in the build it never hands out the Git token (or the email) there.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod ai_cost;
pub mod relay;
pub mod v2;

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{AccountId, Authorizer, OneError, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal, HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_project_registry_api::{ConfigFile, ProjectDirectory, ProjectRef};
use ever_one_runner_api::{
    EndedReason, JobIdentities, JobIdentity, JobIdentityResolver, JobSpec, JobState,
    RunnerSelection, Runners, agent_env, program_env, relay_events, start_checked,
};
use ever_one_secrets_api::SecretsDirectory;
use ever_one_tenancy::{Access, TenancyAuthorizer};
use ever_one_vcs_api::VcsProviders;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::relay::{Frame, Relay, Viewer};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("console"),
    name: "Console",
    version: "0.1.0",
    description: "The hosted console: the 0 TUI in the project's repository, live in the browser.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::SecretsRead,
    ],
    permissions: &["console:read", "console:write", "console:create"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_020_160_000,
        name: "sessions",
        sql: include_str!("../migrations/20261020160000_sessions.sql"),
    },
    Migration {
        version: 20_261_020_160_100,
        name: "runner_heartbeat",
        sql: include_str!("../migrations/20261020160100_runner_heartbeat.sql"),
    },
    Migration {
        version: 20_261_025_900_000,
        name: "identity",
        sql: include_str!("../migrations/20261025900000_identity.sql"),
    },
    Migration {
        version: 20_261_026_300_000,
        name: "ai_cost",
        sql: include_str!("../migrations/20261026300000_ai_cost.sql"),
    },
    Migration {
        version: 20_261_027_200_000,
        name: "session_state",
        sql: include_str!("../migrations/20261027200000_session_state.sql"),
    },
    Migration {
        version: 20_261_028_100_300,
        name: "ended_detail",
        sql: include_str!("../migrations/20261028100300_ended_detail.sql"),
    },
    Migration {
        version: 20_261_030_000_000,
        name: "scoped",
        sql: include_str!("../migrations/20261030000000_scoped.sql"),
    },
    Migration {
        version: 20_261_221_000_000,
        name: "stop_asked",
        sql: include_str!("../migrations/20261221000000_stop_asked.sql"),
    },
];

const REAP_JOB: &str = "console.reap";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The relay base the runner dials (default: the public URL). In a cluster, an internal
    /// service URL keeps runner traffic off the edge.
    relay_url: Option<String>,
    /// The runner when neither the project nor the workspace picks one.
    default_runner: Option<String>,
    /// Runners a person may ask for when opening a session (default: none, so the operator's
    /// choice always wins and nobody can opt into a less isolated runner).
    selectable_runners: Vec<String>,
    /// The program in the PTY (spec 001 D20: the bare `0` TUI).
    command: String,
    /// Platform environment variables copied into every job (e.g. the model key `0` uses).
    pass_env: Vec<String>,
    /// Live sessions per workspace.
    max_sessions: i64,
    /// End a session nobody has watched for this long.
    idle_minutes: i64,
    /// End any session after this long.
    max_minutes: i64,
    /// Scrollback a browser that attaches later is shown, per session (R127; default 64 KiB, at
    /// most 1 MiB).
    scrollback_kib: usize,
    /// Keep `GET /v1/console/identity`, the console-only identity endpoint `ever-auth`
    /// supersedes (spec 009). Deprecated: on until `0` reads `/v1/ever-auth/*`; `false` removes
    /// the route (and, without `ever-auth`, the program's `EVER_AUTH_*`). With `ever-auth` in the
    /// build it answers who, never the Git token or the email: the token goes only through the
    /// audited, rate-limited, permission-checked `POST /v1/ever-auth/github-token`.
    legacy_identity: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            relay_url: None,
            default_runner: None,
            selectable_runners: Vec::new(),
            command: "0".into(),
            pass_env: Vec::new(),
            max_sessions: 5,
            idle_minutes: 30,
            max_minutes: 240,
            scrollback_kib: relay::SCROLLBACK_BYTES / 1024,
            legacy_identity: true,
        }
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    runners: Runners,
    selection: RunnerSelection,
    secrets: SecretsDirectory,
    projects: ProjectDirectory,
    vcs: VcsProviders,
    public_url: PublicUrl,
    relay: Relay,
    settings: Arc<Settings>,
    /// Billing's say before a console opens or takes input (open without a billing plugin).
    gates: ever_one_billing_api::BillingGates,
    /// Committed events, so a revocation closes a socket at once (spec 007 T4). Without a hub,
    /// the minute's re-check still does.
    hub: Option<ever_one_realtime::Hub>,
    /// Where the program's identity is answered (`ever-auth`), and where sessions answer for
    /// their identity tokens.
    identities: JobIdentities,
}

/// The plugin.
#[derive(Default)]
pub struct ConsolePlugin {
    deps: OnceLock<Deps>,
}

impl ConsolePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    let settings: Settings =
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?;
    if !(1..=1024).contains(&settings.scrollback_kib) {
        return Err(PluginError::config(
            MANIFEST.id,
            "`scrollback_kib` is 1–1024 (KiB of output kept per session)",
        ));
    }
    // R60: the runner dials only `ws`/`wss` (an `http(s)` base becomes one).
    if let Some(base) = settings.relay_url.as_deref()
        && ws_base(base).is_none()
    {
        return Err(PluginError::config(
            MANIFEST.id,
            "`relay_url` is an http, https, ws or wss URL",
        ));
    }
    Ok(settings)
}

#[async_trait]
impl Plugin for ConsolePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Who opened a console session (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Directory]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_console",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            runners: r.require::<Runners>(MANIFEST.id)?,
            selection: r.get::<RunnerSelection>().unwrap_or_default(),
            gates: r
                .get::<ever_one_billing_api::BillingGates>()
                .unwrap_or_default(),
            secrets: r.get::<SecretsDirectory>().unwrap_or_default(),
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            vcs: r.get::<VcsProviders>().unwrap_or_default(),
            public_url: r
                .get::<PublicUrl>()
                .unwrap_or_else(|| PublicUrl("http://localhost:8970".into())),
            relay: Relay::with_scrollback(settings(cx.config())?.scrollback_kib * 1024),
            settings: Arc::new(settings(cx.config())?),
            hub: r.get::<ever_one_realtime::Hub>(),
            identities: r.get::<JobIdentities>().unwrap_or_default(),
        };
        deps.identities.register(Arc::new(ConsoleIdentities {
            pool: deps.pool.clone(),
            max_minutes: deps.settings.max_minutes,
        }));
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/console")?,
            registrar.page("/console/:project")?,
        ])
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Reap(d.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: REAP_JOB,
            every: Duration::from_mins(1),
            payload: json!({}),
        }]
    }
}

impl HttpSurface for ConsolePlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        let router = Router::new()
            .route("/sessions", get(list).post(create))
            .route("/sessions/{id}", get(show).delete(end))
            .route("/sessions/{id}/state", get(primitive_state))
            .route("/runners", get(runners))
            // R110: the session's agent spans, as `0` exports them (OTLP/JSON).
            .route("/otlp/{token}/v1/traces", post(ai_cost::ingest));
        let router = if deps.settings.legacy_identity {
            router.route("/identity", get(identity))
        } else {
            router
        };
        router.with_state(deps)
    }

    fn root_router(&self) -> Option<Router> {
        let deps = self.deps.get().cloned()?;
        Some(
            Router::new()
                .route("/rt/console/{id}", get(socket))
                .with_state(deps),
        )
    }
}

// ── storage ─────────────────────────────────────────────────────────────────

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn api(e: sqlx::Error) -> ApiError {
    ApiError::from(pg(e))
}

/// A console session as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Session {
    /// Id (also the relay channel).
    pub id: String,
    /// Workspace.
    pub workspace_id: String,
    /// Project.
    pub project_id: String,
    /// Project slug.
    pub project_slug: String,
    /// Who started it.
    pub created_by: Option<String>,
    /// Runner token (`local`, `docker`, `k8s`, `triggerdev`).
    pub runner: String,
    /// `starting` | `running` | `ended`.
    pub state: String,
    /// The job is up and on the relay, so the terminal takes input (055 `ready`, R102). Before
    /// that the relay keeps the terminal's size and refuses input.
    pub ready: bool,
    /// Why it ended.
    pub ended_reason: Option<String>,
    /// Why the platform ended it (R60's `ended` event: `idle`, `max-duration`, `never-started`,
    /// `never-ready`, `runner-lost`, `ended-by-member`); `None` when the program ended itself.
    pub ended_detail: Option<String>,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Ended.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
}

const COLUMNS: &str = "id, workspace_id, project_id, project_slug, created_by, runner, state, ended_reason, ended_detail, created_at, ended_at";

fn session(r: &sqlx::postgres::PgRow) -> Result<Session, OneError> {
    let state: String = r.try_get("state").map_err(pg)?;
    Ok(Session {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        project_id: r.try_get("project_id").map_err(pg)?,
        project_slug: r.try_get("project_slug").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        runner: r.try_get("runner").map_err(pg)?,
        // `running` is set only when the agent dials the relay, after its checkout and the PTY.
        ready: state == "running",
        state,
        ended_reason: r.try_get("ended_reason").map_err(pg)?,
        ended_detail: r.try_get("ended_detail").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        ended_at: r.try_get("ended_at").map_err(pg)?,
    })
}

async fn load(
    pool: &PgPool,
    id: &str,
) -> Result<Option<(Session, String, Option<String>)>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS}, token_hash, job_id FROM p_console.sessions WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok((
            session(&r)?,
            r.try_get("token_hash").map_err(pg)?,
            r.try_get("job_id").map_err(pg)?,
        ))
    })
    .transpose()
}

/// Ends a session once and publishes `console.session_ended` with how long it ran (runner time,
/// metered by billing, spec 001 D18). `detail` is why the platform ended it (R60), kept for a
/// late page.
/// `only_while` ends it only from that state (`false` otherwise).
/// `owes_stop` also keeps the stop of its job owed (`stop_asked_at`), in the same write: an end
/// that is kept never loses the stop that goes with it.
async fn mark_ended(
    pool: &PgPool,
    id: &str,
    reason: &str,
    detail: Option<&str>,
    only_while: Option<&str>,
    owes_stop: bool,
) -> Result<bool, OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    let row = sqlx::query(
        "UPDATE p_console.sessions
            SET state = 'ended', ended_reason = $2, ended_detail = $3, ended_at = now(),
                stop_asked_at = CASE WHEN $5 THEN now() ELSE stop_asked_at END
         WHERE id = $1 AND state <> 'ended' AND ($4::text IS NULL OR state = $4)
         RETURNING workspace_id, project_id, runner,
                   COALESCE(GREATEST(0, EXTRACT(EPOCH FROM ended_at - started_at)), 0)::bigint
                       AS seconds",
    )
    .bind(id)
    .bind(reason)
    .bind(detail)
    .bind(only_while)
    .bind(owes_stop)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(false);
    };
    let workspace: String = row.try_get("workspace_id").map_err(pg)?;
    let project_id: Option<String> = row.try_get("project_id").map_err(pg)?;
    let runner: Option<String> = row.try_get("runner").map_err(pg)?;
    let seconds: i64 = row.try_get("seconds").map_err(pg)?;
    OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(
            format!("console:{workspace}"),
            "console.session_ended",
            json!({ "id": id, "workspace_id": workspace, "project_id": project_id,
                    "runner": runner, "reason": reason, "seconds": seconds }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(true)
}

async fn touch(pool: &PgPool, id: &str) {
    let _ = sqlx::query("UPDATE p_console.sessions SET last_activity_at = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await;
}

// ── HTTP ────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListQuery {
    project: Option<String>,
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Vec<Session>>> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "console:read").await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_console.sessions
         WHERE workspace_id = $1 AND ($2::text IS NULL OR project_slug = $2)
           AND (state <> 'ended' OR ended_at > now() - interval '1 day')
         ORDER BY created_at DESC LIMIT 50"
    )))
    .bind(access.workspace.to_string())
    .bind(q.project)
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    rows.iter()
        .map(session)
        .collect::<Result<Vec<_>, _>>()
        .map(Json)
        .map_err(ApiError::from)
}

#[derive(Deserialize)]
struct Create {
    project: String,
    runner: Option<String>,
    /// A named profile (`--profile <name>`, `[a-z0-9-]+`): its overlay applies to this session
    /// (spec 008, 027 FR-008). Recorded as the session's active profile.
    #[serde(default)]
    profile: Option<String>,
}

/// The WebSocket form of a relay base: `https` → `wss`, `http` → `ws`, `ws`/`wss` as they are;
/// `None` for any other scheme (R60: only `ws`/`wss` URLs).
fn ws_base(base: &str) -> Option<String> {
    let base = base.trim_end_matches('/');
    let (scheme, rest) = base.split_once("://")?;
    let ws = match scheme.to_ascii_lowercase().as_str() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        _ => return None,
    };
    (!rest.is_empty()).then(|| format!("{ws}://{rest}"))
}

/// `wss://host/rt/console/<id>?role=runner` from an `https://host` base. The configured base was
/// checked by [`settings`]; the public URL is always `http(s)`.
fn relay_url(base: &str, id: &str) -> String {
    let ws = ws_base(base).unwrap_or_else(|| base.trim_end_matches('/').to_owned());
    format!("{ws}/rt/console/{id}?role=runner")
}

#[allow(
    clippy::too_many_lines,
    reason = "one linear start: checks, environment, row, runner, audit"
)]
async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Create>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "console:create").await?;
    if let Some(name) = body.profile.as_deref() {
        if v2::Op::parse(&serde_json::json!({ "kind": "profile", "profileName": name })).is_none() {
            return Err(ApiError::invalid(
                "a profile name is lowercase letters, digits and dashes",
            ));
        }
        // `--profile` is `0`'s flag: another program would take it as its own argument.
        if !runs_zero(&deps.settings.command) {
            return Err(ApiError::invalid(
                "profiles apply to the `0` console; this installation runs another program",
            ));
        }
    }
    // R68/R127: a paused team (spend cap, ended trial, a hold) opens no new console. The
    // refusal says `paused:` so the page shows the paused state, not a generic refusal.
    deps.gates
        .check(
            access.workspace,
            ever_one_billing_api::GatedWork::ConsoleStart,
        )
        .await
        .map_err(|e| match e {
            OneError::Forbidden(why) => OneError::Forbidden(format!("paused: {why}")),
            other => other,
        })?;
    let project = deps
        .projects
        .resolve(access.workspace, &body.project)
        .await?;
    if project.status != "active" {
        return Err(ApiError::invalid(format!(
            "the project is {} — reconnect it before opening a console",
            project.status
        )));
    }
    let live: i64 = sqlx::query(
        "SELECT count(*) AS n FROM p_console.sessions WHERE workspace_id = $1 AND state <> 'ended'",
    )
    .bind(access.workspace.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(api)?
    .try_get("n")
    .map_err(api)?;
    // R32: the lower of the plan's `sessions` limit and the operator's cap.
    let cap = deps
        .gates
        .capped(access.workspace, "sessions", deps.settings.max_sessions)
        .await
        .map_err(ApiError::from)?;
    if live >= cap {
        return Err(ApiError::too_many(format!(
            "this team already has {live} live consoles; end one first"
        )));
    }
    if let Some(wanted) = body.runner.as_deref()
        && !deps.settings.selectable_runners.iter().any(|r| r == wanted)
    {
        return Err(ApiError::invalid(format!(
            "runner-not-selectable: `{wanted}` cannot be chosen per session here"
        )));
    }
    // The project's (or team's) choice from `compute`; a chosen runner that is not set up here is
    // a typed error, never a silent fallback (R102).
    let chosen = deps
        .selection
        .runner_for(access.workspace, Some(&project.id))
        .await?;
    if let Some(c) = chosen.as_deref()
        && body.runner.is_none()
        && deps.runners.get(c).is_none()
    {
        return Err(ApiError::not_configured(format!(
            "runner-unprovisioned: the `{c}` runner this project uses is not set up here"
        )));
    }
    let runner = deps
        .runners
        .select(&[
            body.runner.as_deref(),
            chosen.as_deref(),
            deps.settings.default_runner.as_deref(),
        ])
        .ok_or_else(|| ApiError::not_configured("no runner is configured on this installation"))?;

    let id = ulid::Ulid::new().to_string().to_lowercase();
    let token = ever_one_auth::tokens::generate();
    // The program's own identity (R109, spec 009): `0` asks EVER_AUTH_URL who it runs as, with
    // this token. The runner agent's token never reaches the program; this one is all it gets.
    // The URL is `ever-auth`'s origin; without that plugin, the legacy endpoint while it is kept.
    let identity = deps
        .identities
        .auth_url()
        .or_else(|| {
            deps.settings.legacy_identity.then(|| {
                format!(
                    "{}/v1/console/identity",
                    deps.public_url.0.trim_end_matches('/')
                )
            })
        })
        .map(|url| (url, ever_one_auth::tokens::job_token()));
    let mut env = BTreeMap::new();
    // R110: `0` exports its agent spans here (a write-only token in the path: the framework sends
    // no auth headers from the environment); their `cost.usd` is metered as AI at cost. The full
    // traces URL, so a standard OTel SDK works too. Only an operator's own collector, passed
    // through `pass_env`, replaces it; a project's declared secrets cannot.
    let otlp_token = new_otlp_token();
    let otlp_endpoint = format!(
        "{}/v1/console/otlp/{otlp_token}/v1/traces",
        deps.public_url.0.trim_end_matches('/')
    );
    env.insert(OTLP_ENDPOINT.to_owned(), otlp_endpoint.clone());
    let base = deps
        .settings
        .relay_url
        .clone()
        .unwrap_or_else(|| deps.public_url.0.clone());
    env.insert(agent_env::URL.to_owned(), relay_url(&base, &id));
    env.insert(agent_env::TOKEN.to_owned(), token.clone());
    env.insert(
        agent_env::COMMAND.to_owned(),
        with_profile(&deps.settings.command, body.profile.as_deref()),
    );
    env.insert(agent_env::BRANCH.to_owned(), project.branch.clone());
    env.insert(agent_env::PUSH_BACK.to_owned(), "1".to_owned());
    // Clone (and push back) as the person, with their own token (R56). Never for a session
    // started from a team's SSO: that reaches the team only, not the person's Git connection.
    let scoped = p.team_sso();
    if project.provider == "github"
        && let Some(host) = deps.vcs.get("github")
        && let Some(t) = host.user_token(access.account).await?
    {
        let url = if scoped {
            // A public repository clones without credentials; a private one is refused.
            let wanted = ever_one_vcs_api::RepoRef {
                host: "github".into(),
                owner: project.owner.clone(),
                repo: project.repo.clone(),
            };
            if host.repo(&t, &wanted).await?.is_some_and(|r| r.private) {
                return Err(ApiError::forbidden(
                    "this repository is private: a console from your team's single sign-on cannot \
                     use your own GitHub access; open it from your full sign-in",
                ));
            }
            format!("https://github.com/{}/{}.git", project.owner, project.repo)
        } else {
            format!(
                "https://x-access-token:{t}@github.com/{}/{}.git",
                project.owner, project.repo
            )
        };
        env.insert(agent_env::CLONE_URL.to_owned(), url);
    }
    let mut conn = deps.pool.acquire().await.map_err(api)?;
    if let Some(a) = ever_one_auth::accounts::get(&mut conn, access.account)
        .await
        .map_err(|e| ApiError::from(OneError::from(e)))?
    {
        env.insert(
            agent_env::AUTHOR_NAME.to_owned(),
            if a.name.is_empty() {
                a.email.clone()
            } else {
                a.name
            },
        );
        env.insert(agent_env::AUTHOR_EMAIL.to_owned(), a.email);
    }
    drop(conn);
    let passed: Vec<(String, String)> = deps
        .settings
        .pass_env
        .iter()
        .filter_map(|name| {
            ever_one_plugin_api::env::operator_named(&crate::MANIFEST, name)
                .ok()
                .map(|value| (name.clone(), value))
        })
        .collect();
    // R81: secrets reach the program only as the env its `ever.yml` declares.
    let declared = declared_secrets(&deps, &access, &project).await;
    // R124: a project that declares the team's own model key runs on it, so its AI cost is the
    // team's own (never injected unasked: a production key is not every member's to read).
    let byok = ai_cost::is_teams_key(&declared);
    let otlp = (!deps.settings.pass_env.iter().any(|n| n == OTLP_ENDPOINT))
        .then_some(otlp_endpoint.as_str());
    layer_env(&mut env, passed, declared, otlp, identity.as_ref());
    sqlx::query(
        "INSERT INTO p_console.sessions
             (id, workspace_id, project_id, project_slug, created_by, runner, state, token_hash,
              identity_hash, otlp_hash, byok, scoped)
         VALUES ($1, $2, $3, $4, $5, $6, 'starting', $7, $8, $9, $10, $11)",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(&project.id)
    .bind(&project.slug)
    .bind(access.account.to_string())
    .bind(runner.id())
    .bind(ever_one_auth::tokens::hash(&token))
    .bind(
        identity
            .as_ref()
            .map(|(_, t)| ever_one_auth::tokens::hash(t)),
    )
    .bind(ever_one_auth::tokens::hash(&otlp_token))
    .bind(byok)
    .bind(scoped)
    .execute(&deps.pool)
    .await
    .map_err(api)?;
    if body.profile.is_some() {
        let selected = v2::Control::Profile(v2::ProfileSelection {
            session_id: id.clone(),
            profile_name: body.profile.clone(),
        });
        remember(&deps.pool, &id, &project.id, &selected).await;
    }

    let spec = JobSpec {
        kind: "console".into(),
        job_ref: id.clone(),
        data_repo: Some(ever_one_runner_api::DataRepoRef {
            host: project.provider.clone(),
            owner: project.owner.clone(),
            name: project.repo.clone(),
        }),
        env,
        payload: json!({ "session": id, "project": project.slug }),
    };
    match start_checked(&*runner, &spec).await {
        Ok(handle) => {
            sqlx::query("UPDATE p_console.sessions SET job_id = $2 WHERE id = $1")
                .bind(&id)
                .bind(&handle.id)
                .execute(&deps.pool)
                .await
                .map_err(api)?;
        }
        Err(error) => {
            let _ = mark_ended(&deps.pool, &id, "crashed", None, None, false).await;
            return Err(error.into());
        }
    }
    let mut tx = deps.pool.begin().await.map_err(api)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, "console.started")
            .in_workspace(access.workspace)
            .target(format!("console:{id}"))
            .data(
                json!({ "project": project.slug, "runner": runner.id(), "profile": body.profile }),
            ),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(api)?;
    let (s, _, _) = load(&deps.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("console session"))?;
    Ok((StatusCode::CREATED, Json(s)))
}

/// Loads a session the principal may `permission` in.
async fn authorized(
    deps: &Deps,
    p: &Principal,
    id: &str,
    permission: &str,
) -> ApiResult<(Session, Option<String>)> {
    let (s, _, job) = load(&deps.pool, id)
        .await?
        .ok_or_else(|| ApiError::not_found("console session"))?;
    let workspace = WorkspaceId::from_str(&s.workspace_id)
        .map_err(|_| ApiError::not_found("console session"))?;
    Access::require_in(&deps.tenancy, p, workspace, permission).await?;
    Ok((s, job))
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Session>> {
    Ok(Json(authorized(&deps, &p, &id, "console:read").await?.0))
}

/// Whether the console's program is `0` (`0`, `0.exe`, `/usr/local/bin/0`, `npx 0` is not).
fn runs_zero(command: &str) -> bool {
    let program = command.split_whitespace().next().unwrap_or_default();
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".cmd"))
        .unwrap_or(name);
    stem == "0"
}

/// The command with `--profile <name>` right after the program, before its own arguments (a
/// `0 console` command takes the flag as `0`'s, not as its subcommand's argument).
fn with_profile(command: &str, profile: Option<&str>) -> String {
    let Some(name) = profile else {
        return command.to_owned();
    };
    match command.trim().split_once(char::is_whitespace) {
        Some((program, rest)) => format!("{program} --profile {name} {}", rest.trim_start()),
        None => format!("{} --profile {name}", command.trim()),
    }
}

/// `GET /v1/console/sessions/{id}/state`: what a re-attaching browser resumes (R66): the active
/// profile's name, the checkpoint handles and the worker ids. Nothing else is kept.
async fn primitive_state(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let (s, _) = authorized(&deps, &p, &id, "console:read").await?;
    let row = sqlx::query(
        "SELECT active_profile, checkpoint_refs, worker_ids FROM p_console.session_state
          WHERE session_id = $1",
    )
    .bind(&s.id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    let (profile, checkpoints, workers) = row.map_or_else(
        || (None, serde_json::json!([]), Vec::new()),
        |r| {
            (
                r.try_get::<Option<String>, _>("active_profile")
                    .ok()
                    .flatten(),
                r.try_get::<serde_json::Value, _>("checkpoint_refs")
                    .unwrap_or_else(|_| serde_json::json!([])),
                r.try_get::<Vec<String>, _>("worker_ids")
                    .unwrap_or_default(),
            )
        },
    );
    Ok(Json(serde_json::json!({
        "sessionId": s.id,
        "projectRef": s.project_id,
        "activeProfileName": profile,
        "checkpointRefs": checkpoints,
        "backgroundWorkerIds": workers,
    })))
}

/// Keeps what a governed control message says about the session, from the allowlist only (R66):
/// a profile's name, a checkpoint's handles, a worker's id. A failure is logged, never fatal to
/// the stream. Public: a relay run as its own deployment keeps state the same way.
pub async fn remember(pool: &PgPool, session: &str, project: &str, control: &v2::Control) {
    let done = match control {
        v2::Control::Profile(p) => {
            sqlx::query(
                "INSERT INTO p_console.session_state (session_id, project_id, active_profile)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (session_id) DO UPDATE
                    SET active_profile = EXCLUDED.active_profile, updated_at = now()",
            )
            .bind(session)
            .bind(project)
            .bind(&p.profile_name)
            .execute(pool)
            .await
        }
        v2::Control::Checkpoint(c) => {
            let handle = serde_json::json!([{
                "checkpointId": c.checkpoint_id,
                "dataRepoRef": c.data_repo_ref,
                "conversationRef": c.conversation_ref,
            }]);
            // One handle per checkpoint id (the newest), the newest 32 kept.
            sqlx::query(
                "INSERT INTO p_console.session_state (session_id, project_id, checkpoint_refs)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (session_id) DO UPDATE
                    SET checkpoint_refs = (
                            SELECT COALESCE(jsonb_agg(e ORDER BY n), '[]'::jsonb) FROM (
                              SELECT e, n FROM jsonb_array_elements(
                                         COALESCE((SELECT jsonb_agg(o ORDER BY m)
                                                     FROM jsonb_array_elements(
                                                            p_console.session_state.checkpoint_refs)
                                                          WITH ORDINALITY AS old(o, m)
                                                    WHERE o->>'checkpointId' IS DISTINCT FROM $4),
                                                  '[]'::jsonb)
                                         || EXCLUDED.checkpoint_refs)
                                       WITH ORDINALITY AS t(e, n)
                               ORDER BY n DESC LIMIT 32) kept),
                        updated_at = now()",
            )
            .bind(session)
            .bind(project)
            .bind(handle)
            .bind(&c.checkpoint_id)
            .execute(pool)
            .await
        }
        v2::Control::Worker(w) => {
            sqlx::query(
                "INSERT INTO p_console.session_state (session_id, project_id, worker_ids)
                 VALUES ($1, $2, ARRAY[$3])
                 ON CONFLICT (session_id) DO UPDATE
                    SET worker_ids = CASE
                            WHEN $3 = ANY(p_console.session_state.worker_ids)
                                THEN p_console.session_state.worker_ids
                            ELSE (SELECT array_agg(w ORDER BY n) FROM (
                                    SELECT w, n FROM unnest(
                                           p_console.session_state.worker_ids || EXCLUDED.worker_ids)
                                         WITH ORDINALITY AS t(w, n)
                                     ORDER BY n DESC LIMIT 32) kept)
                        END,
                        updated_at = now()",
            )
            .bind(session)
            .bind(project)
            .bind(&w.worker_id)
            .execute(pool)
            .await
        }
        _ => return,
    };
    if let Err(e) = done {
        tracing::warn!(session, kind = control.kind(), error = %e, "console: session state not kept");
    }
}

async fn end(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let (s, job) = authorized(&deps, &p, &id, "console:write").await?;
    end_session(&deps, &s, job.as_deref(), "closed", "ended-by-member", None).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Ends a session from the platform side. `why` (R60's `ended` event) reaches the browsers
/// attached here right before the `exit`, and is kept on the session for a page that loads later.
///
/// `only_while` ends it only if it is still in that state, and then stops its job: the
/// never-ready probe decides on an answer that can take seconds to come, and a runner that dialled
/// in meanwhile wins.
async fn end_session(
    deps: &Deps,
    s: &Session,
    job: Option<&str>,
    reason: &str,
    why: &str,
    only_while: Option<&str>,
) {
    // The platform's end is kept before the job is told to stop. A program stopped here exits with
    // a code of its own, and the first end wins, here and in the relay: told first, the runner
    // could report a member's end as a crash. A session that had already ended (its program
    // exited first) keeps its own story.
    let owes_stop = job.is_some();
    let ended_now = mark_ended(&deps.pool, &s.id, reason, Some(why), only_while, owes_stop).await;
    if only_while.is_some() && !matches!(ended_now, Ok(true)) {
        return;
    }
    if !matches!(ended_now, Ok(false)) {
        deps.relay.note(
            &s.id,
            Frame::event(relay_events::ENDED, json!({ "why": why })),
        );
    }
    deps.relay.end(&s.id);
    let Some(job) = job else { return };
    // A runner need not give a job a deadline, so a job whose stop is lost runs (and is billed)
    // until it exits by itself. The stop is therefore owed before it is asked, and the reaper asks
    // again whatever had no answer: a refusal, a runner that hangs, a runner this process does not
    // have, or an ask that ended with its request or its process.
    if !matches!(ended_now, Ok(true)) {
        // The session had ended already, or its end was not kept: nothing owes the stop yet.
        stop_asked(&deps.pool, &s.id, Stop::Owed).await;
    }
    match ask_to_stop(deps, &s.runner, job).await {
        Ok(()) => stop_asked(&deps.pool, &s.id, Stop::Answered).await,
        Err(error) => tracing::warn!(
            session = %s.id,
            job,
            runner = %s.runner,
            %error,
            "console: the session is ended but its job was not stopped; the reaper asks again"
        ),
    }
}

/// How long a runner has to answer one ask to stop a job.
const STOP_ANSWER: Duration = Duration::from_secs(10);

/// Asks `runner` to stop `job`. An error, one for a runner this process does not have or that did
/// not answer within [`STOP_ANSWER`] included, means the stop is still owed.
async fn ask_to_stop(deps: &Deps, runner: &str, job: &str) -> Result<(), OneError> {
    let at = deps
        .runners
        .get(runner)
        .ok_or_else(|| OneError::NotConfigured(format!("the runner `{runner}`")))?;
    tokio::time::timeout(STOP_ANSWER, at.end(job, EndedReason::Closed))
        .await
        .unwrap_or_else(|_| {
            Err(OneError::Upstream {
                service: runner.to_owned(),
                message: "no answer in time".into(),
            })
        })
}

/// What became of an ask to stop an ended session's job.
#[derive(Clone, Copy)]
enum Stop {
    /// It is about to be asked.
    Owed,
    /// The reaper's ask had no answer: the session goes to the back of its line. A stop another
    /// pass has cleared meanwhile stays cleared.
    Unanswered,
    /// The runner answered: nothing is owed.
    Answered,
}

async fn stop_asked(pool: &PgPool, id: &str, stop: Stop) {
    let sql = match stop {
        Stop::Owed => "UPDATE p_console.sessions SET stop_asked_at = now() WHERE id = $1",
        Stop::Unanswered => {
            "UPDATE p_console.sessions SET stop_asked_at = now()
              WHERE id = $1 AND stop_asked_at IS NOT NULL"
        }
        Stop::Answered => "UPDATE p_console.sessions SET stop_asked_at = NULL WHERE id = $1",
    };
    if let Err(error) = sqlx::query(sql).bind(id).execute(pool).await {
        tracing::error!(session = id, %error, "console: what became of a stop was not recorded");
    }
}

/// How many owed stops one reaper pass asks again. The asks run together, so a runner that hangs
/// holds the pass back by one [`STOP_ANSWER`], not by one per job.
const OWED_PER_PASS: i64 = 20;

/// Asks the runners again to stop the jobs of ended sessions whose stop had no answer
/// (`stop_asked_at`), the longest waiting first. An ask without an answer, or for a runner this
/// process does not have, moves the session to the back of the line; an answer clears it.
async fn ask_again(deps: &Deps) {
    let rows = sqlx::query(
        "SELECT id, runner, job_id FROM p_console.sessions
          WHERE stop_asked_at IS NOT NULL ORDER BY stop_asked_at LIMIT $1",
    )
    .bind(OWED_PER_PASS)
    .fetch_all(&deps.pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::error!(%error, "console: the owed stops were not read");
            return;
        }
    };
    let asks = rows.iter().map(|row| async move {
        let id: String = row.try_get("id").unwrap_or_default();
        let runner: String = row.try_get("runner").unwrap_or_default();
        let job: Option<String> = row.try_get("job_id").unwrap_or(None);
        let Some(job) = job else {
            // Nothing to stop.
            return (id, Stop::Answered);
        };
        match ask_to_stop(deps, &runner, &job).await {
            Ok(()) => {
                tracing::info!(
                    session = %id,
                    job = %job,
                    runner = %runner,
                    "console: the job of an ended session is stopped, asked again"
                );
                (id, Stop::Answered)
            }
            Err(error) => {
                tracing::debug!(
                    session = %id,
                    job = %job,
                    runner = %runner,
                    %error,
                    "console: an owed stop failed again"
                );
                (id, Stop::Unanswered)
            }
        }
    });
    for (id, stop) in futures_util::future::join_all(asks).await {
        stop_asked(&deps.pool, &id, stop).await;
    }
}

#[derive(Serialize)]
struct RunnerInfo {
    ids: Vec<String>,
    default: Option<String>,
}

async fn runners(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<RunnerInfo>> {
    Access::require(&deps.pool, &deps.tenancy, &p, "console:read").await?;
    Ok(Json(RunnerInfo {
        ids: deps.runners.ids(),
        default: deps.settings.default_runner.clone(),
    }))
}

// ── the WebSocket ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct SocketQuery {
    role: Option<String>,
    token: Option<String>,
}

async fn socket(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<SocketQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok(Some((s, token_hash, _))) = load(&deps.pool, &id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if q.role.as_deref() == Some("runner") {
        let presented = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_owned)
            .or(q.token);
        let ok = presented.is_some_and(|t| {
            ever_one_auth::tokens::constant_time_eq(&ever_one_auth::tokens::hash(&t), &token_hash)
        });
        // A runner whose socket dropped while it was still reporting (push-back, its own exit)
        // may come back within the grace after the session ended (R64).
        if !ok || (s.state == "ended" && grace_left(&s).is_none()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        return ws
            .max_message_size(relay::MAX_FRAME_BYTES)
            .on_upgrade(move |socket| runner_socket(deps, s, socket));
    }
    // Cross-site WebSocket hijacking: a browser socket must come from our own origin.
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok())
        && !same_origin(origin, &deps.public_url.0)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(workspace) = WorkspaceId::from_str(&s.workspace_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(e) = Access::require_in(&deps.tenancy, &p, workspace, "console:read").await {
        return ApiError::from(e).into_response();
    }
    // A console started from someone's full sign-in runs with their Git token: a team's SSO
    // session (or a key or the assistant from one) only watches it (spec 011 T-b).
    let console_scoped: bool =
        sqlx::query_scalar("SELECT scoped FROM p_console.sessions WHERE id = $1")
            .bind(&s.id)
            .fetch_optional(&deps.pool)
            .await
            .ok()
            .flatten()
            .unwrap_or(false);
    let sso_watcher = p.team_sso() && !console_scoped;
    // R127: attaching while paused is read-only (watching costs nothing; typing runs work).
    let writable = !sso_watcher
        && deps
            .tenancy
            .authorize(&p, workspace, "console:write")
            .await
            .is_ok()
        && s.state != "ended"
        && deps
            .gates
            .check(workspace, ever_one_billing_api::GatedWork::ConsoleStart)
            .await
            .is_ok();
    let account = p.account().map(|a| a.to_string()).unwrap_or_default();
    let (name, avatar_url) = viewer_identity(&deps, p.account()).await;
    let viewer = Viewer {
        account,
        name,
        avatar_url,
        writable,
    };
    let access = Watcher {
        principal: p,
        workspace,
        writable,
    };
    ws.max_message_size(relay::MAX_FRAME_BYTES)
        .on_upgrade(move |socket| browser_socket(deps, s, viewer, access, socket))
}

/// Who a browser socket acts for, re-checked while it is open (security walkthrough T4).
struct Watcher {
    principal: Principal,
    workspace: WorkspaceId,
    writable: bool,
}

/// How long a runner may still report (push-back, its own exit) after the platform ended the
/// session.
const RUNNER_GRACE: Duration = Duration::from_secs(120);

/// What is left of the runner's grace on a session that has ended (`None` once it is over, or
/// when the session is still live).
fn grace_left(s: &Session) -> Option<Duration> {
    if s.state != "ended" {
        return None;
    }
    let since = OffsetDateTime::now_utc() - s.ended_at?;
    let left = RUNNER_GRACE.checked_sub(Duration::try_from(since).ok()?)?;
    (!left.is_zero()).then_some(left)
}

/// Events after which an open socket re-checks at once rather than at the next minute: the team
/// deleted, a member removed or re-roled, a role edited or deleted, the team's SSO rule changed,
/// a session revoked.
const REVOKING: &[&str] = &[
    "team.deleted",
    "member.removed",
    "member.role_changed",
    "role.changed",
    "role.deleted",
    "team.sso_changed",
    "team.second_factor_changed",
    "team.transferred",
    "session.revoked",
];

/// Resolves when `events` delivers something that could revoke access (or when it fell behind,
/// which could hide one); never resolves without a subscription.
async fn revocation(events: Option<&mut ever_one_realtime::hub::Subscriber>) {
    use ever_one_realtime::hub::Delivery;
    let Some(events) = events else {
        return std::future::pending().await;
    };
    loop {
        match events.recv().await {
            Some(Delivery::Event(e)) if REVOKING.contains(&e.event_type.as_str()) => return,
            Some(Delivery::Lagged { .. }) => return,
            Some(Delivery::Event(_)) => {}
            None => return std::future::pending().await,
        }
    }
}

/// Where `0` exports its agent spans (R110).
const OTLP_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT";

/// What a run's trace (OTLP) token starts with (spec 081): the assistant's scrubbing hides it
/// by its whole shape (`ever_one_secrets_api::redact`), also inside the endpoint's URL. Tokens
/// issued before have no prefix and keep working: a session is found by the hash of the whole
/// token.
const OTLP_PREFIX: &str = "otrc_";

/// A new trace token: [`OTLP_PREFIX`] and 32 random bytes.
fn new_otlp_token() -> String {
    format!("{OTLP_PREFIX}{}", ever_one_auth::tokens::generate())
}

/// The protocol `0` speaks to that endpoint: the ingest reads OTLP/JSON.
const OTLP_PROTOCOL: &str = "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL";

/// How often an open browser socket re-checks its session and role.
const RECHECK: Duration = Duration::from_secs(60);

/// Whether the socket may stay as it is: a live session, still a member under the team's SSO rule,
/// still holding `console:read`, and `console:write` if it was attached writable (a lost write
/// role closes the socket; its reconnect attaches read-only).
async fn still_allowed(deps: &Deps, w: &Watcher) -> bool {
    if let Some(session) = w.principal.session() {
        let live = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM one_sessions
                             WHERE id = $1 AND revoked_at IS NULL AND expires_at > now())",
        )
        .bind(session.to_string())
        .fetch_one(&deps.pool)
        .await;
        if matches!(live, Ok(false)) {
            return false;
        }
    }
    match deps
        .tenancy
        .effective_permissions(&w.principal, w.workspace)
        .await
    {
        Ok(Some(granted)) => {
            granted.contains("console:read") && (!w.writable || granted.contains("console:write"))
        }
        Ok(None) | Err(OneError::Forbidden(_)) => false,
        // A database blip is not a reason to drop the socket; the next check decides.
        Err(_) => true,
    }
}

/// Who a console session's program runs as, by its identity token (spec 009): the session's
/// creator, in its team, while the session lives and before its `max_minutes` hard stop.
struct ConsoleIdentities {
    pool: PgPool,
    max_minutes: i64,
}

#[async_trait]
impl JobIdentityResolver for ConsoleIdentities {
    async fn resolve(&self, token_hash: &str) -> Result<Option<JobIdentity>, OneError> {
        let minutes = self.max_minutes.clamp(1, 7 * 24 * 60);
        let row = sqlx::query(
            "SELECT id, workspace_id, project_id, created_by, created_at, scoped
               FROM p_console.sessions
              WHERE identity_hash = $1 AND state <> 'ended' AND created_by IS NOT NULL
                AND created_at > now() - make_interval(mins => $2::int)",
        )
        .bind(token_hash)
        .bind(i32::try_from(minutes).unwrap_or(i32::MAX))
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?;
        let Some(row) = row else { return Ok(None) };
        let text = |k: &str| row.try_get::<String, _>(k).map_err(pg);
        let (Ok(workspace), Ok(account)) = (
            text("workspace_id")?.parse::<WorkspaceId>(),
            text("created_by")?.parse::<AccountId>(),
        ) else {
            return Ok(None);
        };
        let created_at: OffsetDateTime = row.try_get("created_at").map_err(pg)?;
        Ok(Some(JobIdentity {
            kind: "console",
            job_ref: text("id")?,
            workspace,
            account,
            project_id: Some(text("project_id")?),
            expires_at: Some(created_at + time::Duration::minutes(minutes)),
            git: !row.try_get::<bool, _>("scoped").map_err(pg)?,
        }))
    }
}

/// `GET /v1/console/identity` with `Authorization: Bearer $EVER_AUTH_TOKEN`: who a session's `0`
/// runs as — the person, their role in the team, the project, and their own Git token for it
/// (spec 001 D15: the person's token, never the App's). Only while the session is live, and only
/// under the person's current role.
///
/// **Deprecated** (spec 009): `GET /v1/ever-auth/whoami` and `POST /v1/ever-auth/github-token`
/// answer every `0` — console, task, laptop — with an audited, rate-limited token. Kept, behind
/// `legacy_identity`, for a build without `ever-auth` (where `EVER_AUTH_URL` still points here);
/// its answers say so (`Deprecation`, and a `Link` to the successor). With `ever-auth` in the
/// build, nothing finds this route through `EVER_AUTH_URL` any more, and the same session token
/// must not reach the Git token around that plugin's audit, rate limit, `ever-auth:use` check
/// and expiry rules: the answer then carries `git: null` and no email. Either way it stops at
/// the session's `max_minutes` hard stop, as `ever-auth` does, not a reaper pass later.
async fn identity(
    State(deps): State<Deps>,
    headers: HeaderMap,
) -> ApiResult<([(&'static str, &'static str); 2], Json<Value>)> {
    let presented = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(ApiError::unauthenticated)?;
    let row = sqlx::query(
        "SELECT workspace_id, project_id, created_by, scoped FROM p_console.sessions
          WHERE identity_hash = $1 AND state <> 'ended'
            AND created_at > now() - make_interval(mins => $2::int)",
    )
    .bind(ever_one_auth::tokens::hash(presented))
    .bind(i32::try_from(deps.settings.max_minutes.clamp(1, 7 * 24 * 60)).unwrap_or(i32::MAX))
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(ApiError::unauthenticated)?;
    let text = |k: &str| row.try_get::<String, _>(k).unwrap_or_default();
    let (Ok(workspace), Ok(account)) = (
        text("workspace_id").parse::<WorkspaceId>(),
        text("created_by").parse::<AccountId>(),
    ) else {
        return Err(ApiError::unauthenticated());
    };
    let mut conn = deps.pool.acquire().await.map_err(api)?;
    // Still a member: a person removed from the team has no identity in it.
    let role = ever_one_tenancy::workspaces::role_of(&mut conn, workspace, account)
        .await
        .map_err(|e| ApiError::from(OneError::from(e)))?
        .ok_or_else(ApiError::unauthenticated)?;
    let person = ever_one_auth::accounts::get(&mut conn, account)
        .await
        .map_err(|e| ApiError::from(OneError::from(e)))?
        .ok_or_else(ApiError::unauthenticated)?;
    drop(conn);
    let project = deps.projects.by_id(&text("project_id")).await.ok();
    // `ever-auth` answers this build's jobs: the token goes only through its audited route.
    let adapter = deps.identities.auth_url().is_some();
    let scoped = row.try_get::<bool, _>("scoped").unwrap_or(true);
    let git = match &project {
        Some(_) if adapter || scoped => None,
        Some(p) => match deps.vcs.get(&p.provider) {
            Some(host) => host
                .user_token(account)
                .await
                .ok()
                .flatten()
                .map(|token| json!({ "host": p.provider, "token": token })),
            None => None,
        },
        None => None,
    };
    let granted = deps
        .tenancy
        .permissions_of(workspace, account)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let deprecated = [
        ("deprecation", "true"),
        ("link", "</v1/ever-auth/whoami>; rel=\"successor-version\""),
    ];
    Ok((
        deprecated,
        Json(json!({
            "user": {
                "id": account.to_string(),
                "name": person.name,
                "email": (!adapter).then_some(person.email),
                "avatar_url": person.avatar_url,
            },
            "workspace": workspace.to_string(),
            "role": role,
            "permissions": granted,
            "project": project.map(|p| json!({
                "slug": p.slug, "provider": p.provider, "owner": p.owner, "repo": p.repo,
                "branch": p.branch,
            })),
            "git": git,
        })),
    ))
}

/// `https://one-app.ever.co` vs `https://one-app.ever.co/` (scheme + host + port must match).
fn same_origin(origin: &str, public_url: &str) -> bool {
    let norm = |u: &str| {
        let u = u.trim_end_matches('/');
        match u.find("://") {
            Some(i) => {
                let rest = &u[i + 3..];
                let host = rest.split('/').next().unwrap_or(rest);
                format!("{}://{}", &u[..i], host).to_ascii_lowercase()
            }
            None => u.to_ascii_lowercase(),
        }
    };
    norm(origin) == norm(public_url)
}

async fn viewer_identity(deps: &Deps, account: Option<AccountId>) -> (String, Option<String>) {
    let Some(account) = account else {
        return ("someone".into(), None);
    };
    let Ok(mut conn) = deps.pool.acquire().await else {
        return ("someone".into(), None);
    };
    match ever_one_auth::accounts::get(&mut conn, account).await {
        Ok(Some(a)) => (
            if a.name.is_empty() { a.email } else { a.name },
            a.avatar_url,
        ),
        _ => ("someone".into(), None),
    }
}

async fn browser_socket(
    deps: Deps,
    s: Session,
    viewer: Viewer,
    access: Watcher,
    socket: WebSocket,
) {
    let (mut tx, mut rx) = socket.split();
    let link = deps.relay.attach_browser(&s.id, viewer);
    touch(&deps.pool, &s.id).await;
    for frame in link.replay {
        if tx
            .send(Message::Text(frame.to_text().into()))
            .await
            .is_err()
        {
            deps.relay.detach_browser(&s.id, link.client);
            return;
        }
    }
    let mut live = link.live;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    let mut recheck = tokio::time::interval_at(tokio::time::Instant::now() + RECHECK, RECHECK);
    // The team's and the person's own events (spec 007 T4): a revocation re-checks now, not next
    // minute.
    let mut team_events = deps
        .hub
        .as_ref()
        .map(|h| h.subscribe(&format!("team:{}", access.workspace)));
    let mut own_events = match (&deps.hub, access.principal.account()) {
        (Some(h), Some(account)) => Some(h.subscribe(&format!("user:{account}"))),
        _ => None,
    };
    loop {
        let check = tokio::select! {
            _ = recheck.tick() => true,
            () = revocation(team_events.as_mut()) => true,
            () = revocation(own_events.as_mut()) => true,
            frame = live.recv() => match frame {
                Ok(frame) => {
                    if tx.send(Message::Text(frame.to_text().into())).await.is_err() {
                        break;
                    }
                    false
                }
                // R61: a browser that fell behind is never shown a gap. It is disconnected, and its
                // reconnect replays the screen from scrollback.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let notice = Frame::Error { message: "fell behind the output; reconnecting replays the screen".into() };
                    let _ = tx.send(Message::Text(notice.to_text().into())).await;
                    let _ = tx.send(Message::Close(None)).await;
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            incoming = rx.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if let Some(frame) = Frame::parse(&text) {
                        let id = match &frame {
                            Frame::Op { id, .. } => id.clone().filter(|i| v2::valid_op_id(i)),
                            _ => None,
                        };
                        // The person is told an action was not taken, and why (never what it
                        // said), beside the terminal rather than in it.
                        if let relay::Delivery::Refused(Some(why)) =
                            deps.relay.deliver(&s.id, link.client, frame)
                        {
                            let answer = Frame::Refused { id, message: format!("Not done: {why}.") };
                            if tx.send(Message::Text(answer.to_text().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    false
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => false,
            },
            _ = heartbeat.tick() => {
                touch(&deps.pool, &s.id).await;
                if tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
                false
            }
        };
        if check && !still_allowed(&deps, &access).await {
            let notice = Frame::Error {
                message: "your access to this console changed".into(),
            };
            let _ = tx.send(Message::Text(notice.to_text().into())).await;
            let _ = tx.send(Message::Close(None)).await;
            break;
        }
    }
    deps.relay.detach_browser(&s.id, link.client);
    touch(&deps.pool, &s.id).await;
}

/// What the control messages say is kept in order, off the stream: a slow database never holds up
/// the session's output.
fn state_writer(deps: &Deps, s: &Session) -> tokio::sync::mpsc::Sender<v2::Control> {
    let (keep, mut kept) = tokio::sync::mpsc::channel::<v2::Control>(64);
    let (pool, session, project) = (deps.pool.clone(), s.id.clone(), s.project_id.clone());
    tokio::spawn(async move {
        while let Some(control) = kept.recv().await {
            remember(&pool, &session, &project, &control).await;
        }
    });
    keep
}

async fn runner_socket(deps: Deps, s: Session, socket: WebSocket) {
    let (mut tx, mut rx) = socket.split();
    if grace_left(&s).is_some() {
        // Ended elsewhere (the reaper, another replica): this relay learns it before the runner
        // attaches, so browsers here see the end rather than "running".
        deps.relay.end(&s.id);
    }
    let (generation, mut input) = deps.relay.attach_runner(&s.id);
    let keep = state_writer(&deps, &s);
    let _ = sqlx::query(
        "UPDATE p_console.sessions SET state = 'running', started_at = COALESCE(started_at, now()),
             runner_seen_at = now()
         WHERE id = $1 AND state = 'starting'",
    )
    .bind(&s.id)
    .execute(&deps.pool)
    .await;
    // Liveness is what the runner sends (frames, or the pong to our ping), never our own clock:
    // a half-open socket stops answering and the reaper ends the session as `runner-lost`.
    let mut alive = tokio::time::interval(Duration::from_secs(30));
    let mut last_seen_write = tokio::time::Instant::now();
    // After the platform ends the session, the runner still pushes back and reports it, then
    // sends its own exit: its socket stays open for that, up to a grace period (R64). A runner
    // reconnecting within that grace is told to stop again, and keeps only what is left of it.
    let mut closing: Option<tokio::time::Instant> = None;
    if let Some(left) = grace_left(&s) {
        let stop = Frame::Exit {
            code: 0,
            reason: "closed".into(),
        };
        let _ = tx.send(Message::Text(stop.to_text().into())).await;
        closing = Some(tokio::time::Instant::now() + left);
    }
    loop {
        if closing.is_some_and(|until| tokio::time::Instant::now() > until) {
            break;
        }
        let heard = tokio::select! {
            _ = alive.tick() => {
                if tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
                false
            }
            frame = input.recv(), if closing.is_none() => match frame {
                Some(frame) => {
                    let stop = matches!(frame, Frame::Exit { .. });
                    if tx.send(Message::Text(frame.to_text().into())).await.is_err() {
                        break;
                    }
                    if stop {
                        closing = Some(tokio::time::Instant::now() + RUNNER_GRACE);
                    }
                    false
                }
                // Replaced by a newer runner connection.
                None => break,
            },
            incoming = rx.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let mut done = false;
                    if let Some(frame) = Frame::parse(&text) {
                        if let Frame::Exit { code, .. } = &frame {
                            let reason = if *code == 0 { "completed" } else { "crashed" };
                            let _ = mark_ended(&deps.pool, &s.id, reason, None, None, false).await;
                            done = closing.is_some();
                        }
                        // Only what `remember` keeps is queued: a burst of hooks never crowds out a
                        // checkpoint.
                        if let Some(control) = deps.relay.from_runner(&s.id, frame)
                            && matches!(
                                control,
                                v2::Control::Profile(_)
                                    | v2::Control::Checkpoint(_)
                                    | v2::Control::Worker(_)
                            )
                            && keep.try_send(control).is_err()
                        {
                            tracing::warn!(session = %s.id, "console: session state not kept (backlog)");
                        }
                    }
                    if done {
                        break;
                    }
                    true
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => true,
            },
        };
        if heard && last_seen_write.elapsed() >= Duration::from_secs(20) {
            last_seen_write = tokio::time::Instant::now();
            let _ =
                sqlx::query("UPDATE p_console.sessions SET runner_seen_at = now() WHERE id = $1")
                    .bind(&s.id)
                    .execute(&deps.pool)
                    .await;
        }
    }
    deps.relay.detach_runner(&s.id, generation);
    // If the platform ended it meanwhile (reaper, another replica), tell the browsers here.
    if let Ok(Some((now, _, _))) = load(&deps.pool, &s.id).await
        && now.state == "ended"
    {
        deps.relay.end(&s.id);
    }
}

/// The last layers of a session program's environment, in the order that decides who wins: the
/// operator's `pass_env` values, then the variables a project's `ever.yml` declares, then the
/// platform's own. The OTLP endpoint goes back over both (unless the operator passes their own
/// collector, `otlp: None`), and the program's identity goes last, after anything else under the
/// reserved `EVER_AUTH_` names is dropped, so nothing but the platform decides where the program
/// asks who it runs as (spec 009 decision 9).
fn layer_env(
    env: &mut BTreeMap<String, String>,
    passed: Vec<(String, String)>,
    declared: Vec<(String, String)>,
    otlp: Option<&str>,
    identity: Option<&(String, String)>,
) {
    // An operator's own collector (passed through `pass_env`) is theirs: a project's declared
    // secrets never replace its endpoint or protocol.
    let operators: Vec<(String, String)> = passed
        .iter()
        .filter(|(k, _)| k == OTLP_ENDPOINT || k == OTLP_PROTOCOL)
        .cloned()
        .collect();
    env.extend(passed);
    env.extend(declared);
    env.extend(operators);
    if let Some(endpoint) = otlp {
        env.insert(OTLP_ENDPOINT.to_owned(), endpoint.to_owned());
        // A project's own protocol setting never applies to this endpoint (Zero's exporter turns
        // itself off for `grpc`, and this ingest reads only JSON).
        env.insert(OTLP_PROTOCOL.to_owned(), "http/json".to_owned());
    }
    env.retain(|k, _| !k.starts_with(program_env::RESERVED_PREFIX));
    if let Some((url, token)) = identity {
        env.insert(program_env::AUTH_URL.to_owned(), url.clone());
        env.insert(program_env::AUTH_TOKEN.to_owned(), token.clone());
    }
}

/// The `development` env a project's `ever.yml` declares from secrets (`env:` and
/// `environments.development.env:` entries of the form `NAME: "secret:SECRET"`), resolved through
/// the `secrets` plugin. Failures are logged, never fatal: the console still opens.
async fn declared_secrets(
    deps: &Deps,
    access: &Access,
    project: &ProjectRef,
) -> Vec<(String, String)> {
    let Ok(Some(config)) = deps
        .projects
        .read_config(
            access.workspace,
            Some(project),
            ConfigFile::ProjectConfig,
            access.account,
        )
        .await
    else {
        return Vec::new();
    };
    let mut wanted: BTreeMap<String, String> = BTreeMap::new();
    for map in [
        config.get("env"),
        config
            .get("environments")
            .and_then(|e| e.get("development"))
            .and_then(|d| d.get("env")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_object)
    {
        for (var, handle) in map {
            if let Some(secret) = handle.as_str().and_then(|h| h.strip_prefix("secret:"))
                && ever_one_secrets_api::valid_secret_name(var)
            {
                wanted.insert(var.clone(), secret.to_owned());
            }
        }
    }
    if wanted.is_empty() {
        return Vec::new();
    }
    let names: Vec<String> = wanted.values().cloned().collect();
    match deps
        .secrets
        .env_for(access.workspace, Some(project), "development", &names)
        .await
    {
        Ok(values) => wanted
            .into_iter()
            .filter_map(|(var, secret)| values.get(&secret).map(|v| (var, v.expose().to_owned())))
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, project = %project.slug, "console: secrets not injected");
            Vec::new()
        }
    }
}

// ── the reaper ──────────────────────────────────────────────────────────────

/// Whether a session still starting has a job that already ended, so it will never be ready (a
/// container or pod that exited or failed, a Trigger.dev run that crashed or was cancelled, an
/// agent that gave up on the relay). Such a session ends now instead of after the 10-minute
/// `never-started` window.
///
/// Only a definite answer counts: each runner's `status` reports an error, not an ended job, when
/// it cannot say (an API error, a Docker daemon that does not answer), and such a session is asked
/// again next minute. A job that runs but is not ready (a pod still pulling its image or waiting
/// for a node) is left to `never-started`: a node an autoscaler adds can take minutes.
async fn never_ready(deps: &Deps, s: &Session, job: Option<&str>) -> bool {
    let (Some(job), Some(runner)) = (job, deps.runners.get(&s.runner)) else {
        return false;
    };
    runner
        .status(job)
        .await
        .is_ok_and(|h| h.state == JobState::Ended)
}

struct Reap(Deps);

#[async_trait]
impl JobHandler for Reap {
    fn kind(&self) -> &'static str {
        REAP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let deps = &self.0;
        // First, so the sessions this pass ends cannot hold the older stops back, and a stop that
        // fails below is asked again a minute later, not at once.
        ask_again(deps).await;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS}, job_id,
                    CASE
                      WHEN created_at < now() - make_interval(mins => $1::int) THEN 'max-duration'
                      WHEN state = 'starting' AND created_at < now() - interval '10 minutes' THEN 'never-started'
                      WHEN state = 'running' AND COALESCE(runner_seen_at, created_at) < now() - interval '3 minutes' THEN 'runner-lost'
                      WHEN COALESCE(last_activity_at, created_at) < now() - make_interval(mins => $2::int) THEN 'idle'
                    END AS why,
                    (state = 'starting' AND started_at IS NULL AND job_id IS NOT NULL
                       AND created_at < now() - interval '45 seconds') AS probe
             FROM p_console.sessions WHERE state <> 'ended'"
        )))
        .bind(i32::try_from(deps.settings.max_minutes).unwrap_or(240))
        .bind(i32::try_from(deps.settings.idle_minutes).unwrap_or(30))
        .fetch_all(&deps.pool)
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(e) => return JobOutcome::Retry(e.to_string()),
        };
        for r in &rows {
            let Ok(s) = session(r) else { continue };
            let job: Option<String> = r.try_get("job_id").unwrap_or(None);
            let why = if let Ok(Some(why)) = r.try_get::<Option<String>, _>("why") {
                why
            } else {
                let probe = r.try_get::<Option<bool>, _>("probe").ok().flatten() == Some(true);
                if !(probe && never_ready(deps, &s, job.as_deref()).await) {
                    continue;
                }
                "never-ready".to_owned()
            };
            tracing::info!(session = %s.id, %why, "ending console session");
            let reason = if matches!(
                why.as_str(),
                "runner-lost" | "never-started" | "never-ready"
            ) {
                "crashed"
            } else {
                "closed"
            };
            // A never-ready session ends only if its runner has not dialled in meanwhile.
            let only_while = (why == "never-ready").then_some("starting");
            end_session(deps, &s, job.as_deref(), reason, &why, only_while).await;
        }
        let _ = deps.relay.sweep();
        JobOutcome::Done
    }
}

#[cfg(test)]
mod tests {
    /// A new trace token carries its prefix, and the assistant's scrubbing hides it
    /// by its whole shape, also inside the endpoint's URL.
    #[test]
    fn a_new_trace_token_is_scrubbed_by_its_shape() {
        use ever_one_secrets_api::redact::{KEY_LABEL, scrub_key_shapes};

        let token = super::new_otlp_token();
        assert!(token.starts_with("otrc_"), "{token}");
        assert_eq!(
            scrub_key_shapes(&format!(
                "https://one.example/v1/console/otlp/{token}/v1/traces"
            )),
            format!("https://one.example/v1/console/otlp/{KEY_LABEL}/v1/traces")
        );
    }

    #[test]
    fn only_0_takes_a_profile() {
        assert!(super::runs_zero("0 console"));
        assert!(super::runs_zero("/usr/local/bin/0"));
        assert!(super::runs_zero("C:\\tools\\0.exe console"));
        assert!(!super::runs_zero("git hash-object --stdin"));
        assert!(!super::runs_zero("npx 0"));
    }

    #[test]
    fn a_profile_follows_the_program() {
        assert_eq!(super::with_profile("0 console", None), "0 console");
        assert_eq!(
            super::with_profile("0 console", Some("staging")),
            "0 --profile staging console"
        );
        assert_eq!(super::with_profile("0", Some("x")), "0 --profile x");
    }

    /// Spec 009 decision 9: neither the operator's `pass_env` nor a project's declared variables
    /// can decide where the program asks who it runs as; and with no identity to give, the
    /// program gets no `EVER_AUTH_*` at all.
    #[test]
    fn the_platform_writes_the_programs_identity_last() {
        use std::collections::BTreeMap;

        let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        let passed = || {
            vec![
                pair("EVER_AUTH_URL", "https://operator.example"),
                pair("EVER_AUTH_TOKEN", "onej_operator"),
                pair("EVER_AUTH_OTHER", "x"),
                pair("HTTPS_PROXY", "http://proxy:3128"),
                pair(super::OTLP_ENDPOINT, "https://collector.example"),
                pair(super::OTLP_PROTOCOL, "http/protobuf"),
            ]
        };
        let declared = || {
            vec![
                pair("EVER_AUTH_URL", "https://project.example"),
                pair("API_KEY", "k"),
                pair(super::OTLP_ENDPOINT, "https://project.example/otlp"),
                pair(super::OTLP_PROTOCOL, "grpc"),
            ]
        };
        let identity = (
            "https://one-app.ever.co".to_owned(),
            "onej_platform".to_owned(),
        );

        let mut env = BTreeMap::new();
        super::layer_env(
            &mut env,
            passed(),
            declared(),
            Some("https://one-app.ever.co/otlp"),
            Some(&identity),
        );
        assert_eq!(env["EVER_AUTH_URL"], "https://one-app.ever.co");
        assert_eq!(env["EVER_AUTH_TOKEN"], "onej_platform");
        assert!(!env.contains_key("EVER_AUTH_OTHER"), "{env:?}");
        assert_eq!(env[super::OTLP_ENDPOINT], "https://one-app.ever.co/otlp");
        assert_eq!(
            env[super::OTLP_PROTOCOL],
            "http/json",
            "the ingest's protocol wins"
        );
        assert_eq!(env["HTTPS_PROXY"], "http://proxy:3128");
        assert_eq!(env["API_KEY"], "k");

        let mut env = BTreeMap::new();
        super::layer_env(&mut env, passed(), declared(), None, None);
        assert!(
            !env.keys().any(|k| k.starts_with("EVER_AUTH_")),
            "no identity, none from elsewhere: {env:?}"
        );
        assert_eq!(
            env[super::OTLP_ENDPOINT],
            "https://collector.example",
            "an operator who passes their own collector keeps it"
        );
        assert_eq!(
            env[super::OTLP_PROTOCOL],
            "http/protobuf",
            "and its protocol"
        );
    }

    use super::{RUNNER_GRACE, Session, grace_left, relay_url, same_origin};
    use time::OffsetDateTime;

    #[test]
    fn a_runner_may_reconnect_only_within_the_grace() {
        let session = |state: &str, ended_secs_ago: Option<i64>| Session {
            id: "s".into(),
            workspace_id: "w".into(),
            project_id: "p".into(),
            project_slug: "p".into(),
            created_by: None,
            runner: "local".into(),
            state: state.into(),
            ready: state == "running",
            ended_reason: None,
            ended_detail: None,
            created_at: OffsetDateTime::now_utc(),
            ended_at: ended_secs_ago
                .map(|s| OffsetDateTime::now_utc() - time::Duration::seconds(s)),
        };
        assert!(
            grace_left(&session("running", None)).is_none(),
            "live: no grace needed"
        );
        let left = grace_left(&session("ended", Some(30))).expect("within the grace");
        assert!(left < RUNNER_GRACE && left > std::time::Duration::from_secs(80));
        assert!(grace_left(&session("ended", Some(121))).is_none(), "over");
        assert!(grace_left(&session("ended", None)).is_none());
    }

    #[test]
    fn only_our_origin_may_open_a_browser_socket() {
        assert!(same_origin(
            "https://one-app.ever.co",
            "https://one-app.ever.co/"
        ));
        assert!(!same_origin(
            "https://evil.example",
            "https://one-app.ever.co"
        ));
        assert!(!same_origin(
            "http://one-app.ever.co",
            "https://one-app.ever.co"
        ));
    }

    #[test]
    fn relay_urls_follow_the_scheme() {
        assert_eq!(
            relay_url("https://one-app.ever.co/", "abc"),
            "wss://one-app.ever.co/rt/console/abc?role=runner"
        );
        assert_eq!(
            relay_url("http://localhost:8970", "x"),
            "ws://localhost:8970/rt/console/x?role=runner"
        );
        assert_eq!(
            relay_url("wss://relay.internal:8443", "x"),
            "wss://relay.internal:8443/rt/console/x?role=runner"
        );
        // R60: only ws/wss reach a runner; any other relay base is refused at configuration.
        let configured = |base: &str| super::settings(&serde_json::json!({ "relay_url": base }));
        assert!(configured("http://one.svc:8970").is_ok());
        assert!(configured("ws://one.svc:8970").is_ok());
        for refused in [
            "ftp://relay.example",
            "file:///tmp/sock",
            "relay.example",
            "https://",
        ] {
            assert!(configured(refused).is_err(), "{refused}");
        }
    }
}
