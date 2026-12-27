//! `ever-auth` — the framework's `EverAuthAdapter` for every `0` Ever One runs or signs in
//! (rules R21, R109; spec 009).
//!
//! Two endpoints answer the two questions the `0` dashboard asks:
//! - `GET /v1/ever-auth/whoami` — who, in which team, with which role and effective permissions,
//!   on which project (`getCurrentUser()` and `whoami`);
//! - `POST /v1/ever-auth/github-token` — the person's own GitHub user-to-server token with its
//!   expiry (`getGitHubToken()`): audited, rate-limited, refused to browsers, to keys that did
//!   not opt in with the `ever-auth:use` scope (and to any key an MCP client holds), and to task
//!   and render jobs unless the operator allows them (`task_github_token`).
//!
//! Three credentials, one answer: an API key (`0 login`'s device-grant key or a personal key), a
//! runner job's identity token (`onej_…`, `EVER_AUTH_TOKEN` in console, task and render jobs) or
//! a browser session (whoami only). The adapter is a view over the platform's only identity
//! (sessions, keys, tenancy roles): it mounts no auth handler of its own. Errors are problem+json
//! with a `reason` from the framework's `AuthErrorReason`. Without this plugin both routes are
//! 404, which `0` reads as "no identity", and jobs carry no `EVER_AUTH_*`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod caller;
mod github_token;
mod whoami;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ever_one_core::OneError;
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{ApiError, HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_runner_api::JobIdentities;
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_vcs_api::VcsProviders;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("ever-auth"),
    name: "Framework identity",
    version: "0.1.0",
    description: "Who a 0 runs as, and the person's own GitHub token for it (EverAuthAdapter).",
    capabilities: &[Capability::PluginRoute, Capability::DbReadCore],
    // Base roles grant by verb: `use` lands in member, admin and owner, never in viewer (R25).
    permissions: &["ever-auth:use"],
    outbound_hosts: &[],
    // Settings come from the plugin config; the public URL from the platform's resources.
    env: &[],
    storage: &[],
};

/// The permission that lets a credential fetch the person's GitHub token.
pub const USE: &str = "ever-auth:use";

/// The framework's `AuthErrorReason` values (`packages/plugins/ui/src/auth/contract.ts`).
pub(crate) mod reason {
    /// No identity: `0 login` has not produced a usable credential.
    pub(crate) const UNAUTHENTICATED: &str = "unauthenticated";
    /// The identity exists but no GitHub token is available.
    pub(crate) const TOKEN_UNAVAILABLE: &str = "token-unavailable";
    /// The previously granted token was revoked.
    pub(crate) const TOKEN_REVOKED: &str = "token-revoked";
    /// The credential lacks the scope or role for the operation.
    pub(crate) const FORBIDDEN: &str = "forbidden";
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The `VcsProvider` whose user token `github-token` returns (`fake` in tests).
    github_provider: String,
    /// The origin jobs receive as `EVER_AUTH_URL` (default: the public URL). `https://`, or
    /// `http://` on a loopback host only: the job token, and the GitHub token it fetches, cross
    /// it, and `0` refuses plain http anywhere else (spec 009 §5.1).
    job_url: Option<String>,
    /// Hand out tokens that never expire (an OAuth App, or a GitHub App with expiry off).
    allow_non_expiring_tokens: bool,
    /// Let task and render jobs fetch the person's GitHub token too, not only console sessions
    /// and keys. Off by default: a task runs repository code nobody is watching (a build, a
    /// `0 plugin …`), so a pushed change would otherwise get the token of whoever it runs as.
    task_github_token: bool,
    /// The least time a returned token stays valid; less left and it is refreshed first.
    min_token_minutes: i64,
    /// `whoami` calls per credential per minute.
    whoami_per_minute: i32,
    /// `github-token` calls per credential per minute.
    token_per_minute: i32,
    /// `github-token` calls per person per hour, all credentials together.
    token_per_hour_per_account: i32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            github_provider: "github".into(),
            job_url: None,
            allow_non_expiring_tokens: false,
            task_github_token: false,
            min_token_minutes: 15,
            whoami_per_minute: 120,
            token_per_minute: 30,
            token_per_hour_per_account: 300,
        }
    }
}

/// An origin (`https://host[:port]`): a scheme, a host, nothing after it.
fn is_origin(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.is_some_and(|r| !r.is_empty() && !r.contains(['/', '?', '#', '@', ' ']))
}

/// Whether an origin never leaves the machine (`127.0.0.1`, `localhost`, `[::1]`, any port): the
/// one place plain http is acceptable for an identity (spec 009 §5.1's transport rule).
fn is_loopback(origin: &str) -> bool {
    let host_port = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split_once(']').map(|(host, _)| host),
        None => host_port.split(':').next(),
    };
    host.is_some_and(|h| h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1")
}

/// Whether jobs may be told to send their identity to `origin`: TLS, unless it is loopback.
fn is_safe_job_url(origin: &str) -> bool {
    origin.starts_with("https://") || is_loopback(origin)
}

/// What `init` warns about the address jobs are handed, when it falls back to the public URL
/// (`job_url` unset): one that is not an origin, or is plain http off loopback. A configured
/// `job_url` passes both checks before it is taken; the public URL is the operator's, so it is
/// said rather than refused. Without the origin check, `http://localhost:80@evil.example.com`
/// (whose host is `evil.example.com`) read as loopback, and jobs were handed it with no warning.
/// The text shows the address without a user name or password.
fn job_url_warning(job_url: &str) -> Option<String> {
    if is_origin(job_url) && is_safe_job_url(job_url) {
        return None;
    }
    Some(format!(
        "ever-auth: jobs are handed {} to reach the adapter, which is not an https origin or a \
         loopback one; `0` refuses that, so set `job_url` (or ONE_PUBLIC_URL) to an https origin",
        PublicUrl(job_url.to_owned()).shown()
    ))
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let mut s: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if let Some(url) = s.job_url.as_mut() {
        *url = url.trim_end_matches('/').to_owned();
        if !is_origin(url) {
            return Err(PluginError::config(
                MANIFEST.id,
                "`job_url` is an origin such as https://one-app.ever.co (no path)",
            ));
        }
        if !is_safe_job_url(url) {
            return Err(PluginError::config(
                MANIFEST.id,
                "`job_url` is https, or http only on a loopback host (127.0.0.1, localhost, \
                 [::1]): the job's token and the GitHub token it fetches cross it",
            ));
        }
    }
    if s.github_provider.trim().is_empty() {
        return Err(PluginError::config(
            MANIFEST.id,
            "`github_provider` names a Git host plugin",
        ));
    }
    if !(1..=60).contains(&s.min_token_minutes) {
        return Err(PluginError::config(
            MANIFEST.id,
            "`min_token_minutes` is 1–60",
        ));
    }
    if s.whoami_per_minute < 1 || s.token_per_minute < 1 || s.token_per_hour_per_account < 1 {
        return Err(PluginError::config(
            MANIFEST.id,
            "rate limits are at least 1",
        ));
    }
    Ok(s)
}

#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) projects: ProjectDirectory,
    pub(crate) vcs: VcsProviders,
    pub(crate) identities: JobIdentities,
    settings: Arc<Settings>,
}

/// The plugin.
#[derive(Default)]
pub struct EverAuthPlugin {
    deps: OnceLock<Deps>,
}

impl EverAuthPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for EverAuthPlugin {
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::Directory,
            ever_one_plugin_api::CoreAccess::CredentialRead,
            ever_one_plugin_api::CoreAccess::RateLimits,
        ]
    }

    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let settings = settings(cx.config())?;
        let identities = r.require::<JobIdentities>(MANIFEST.id)?;
        // From here on, console and task jobs carry EVER_AUTH_URL + EVER_AUTH_TOKEN.
        let job_url = settings.job_url.clone().unwrap_or_else(|| {
            r.get::<PublicUrl>()
                .map_or_else(|| "http://localhost:8970".into(), |u| u.0)
                .trim_end_matches('/')
                .to_owned()
        });
        if let Some(warning) = job_url_warning(&job_url) {
            // The public URL is the operator's; say so rather than refuse to start.
            tracing::warn!("{warning}");
        }
        identities
            .set_auth_url(job_url)
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            vcs: r.get::<VcsProviders>().unwrap_or_default(),
            identities,
            settings: Arc::new(settings),
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for EverAuthPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/whoami", get(whoami::handle))
            .route("/github-token", post(github_token::handle))
            .with_state(deps)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the two routes' documented responses, side by side"
    )]
    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        use utoipa::openapi::path::{HttpMethod, OperationBuilder, PathItem};
        use utoipa::openapi::{
            ComponentsBuilder, ContentBuilder, ObjectBuilder, OpenApiBuilder, PathsBuilder, Ref,
            ResponseBuilder, Type,
        };

        /// The problem+json every refusal carries, with the framework's `reason` where one
        /// applies (spec 009 decision 6).
        const PROBLEM: &str = "EverAuthProblem";
        let text = || ObjectBuilder::new().schema_type(Type::String);
        let problem = ObjectBuilder::new()
            .property("type", text())
            .property("title", text())
            .property("status", ObjectBuilder::new().schema_type(Type::Integer))
            .property("detail", text())
            .property(
                "reason",
                text()
                    .description(Some(
                        "The framework's `AuthErrorReason`, where one applies.",
                    ))
                    .enum_values(Some([
                        reason::UNAUTHENTICATED,
                        reason::TOKEN_UNAVAILABLE,
                        reason::TOKEN_REVOKED,
                        reason::FORBIDDEN,
                    ])),
            )
            .required("type")
            .required("title")
            .required("status");
        let operation = |summary: &str, answers: &[(&str, &str)]| {
            answers
                .iter()
                .fold(
                    OperationBuilder::new()
                        .tag("ever-auth")
                        .summary(Some(summary)),
                    |op, (status, description)| {
                        let response = ResponseBuilder::new().description(*description);
                        let response = if status.starts_with('2') {
                            response
                        } else {
                            response.content(
                                "application/problem+json",
                                ContentBuilder::new()
                                    .schema(Some(Ref::from_schema_name(PROBLEM)))
                                    .build(),
                            )
                        };
                        op.response(*status, response)
                    },
                )
                .build()
        };
        let paths = PathsBuilder::new()
            .path(
                "/v1/ever-auth/whoami",
                PathItem::new(
                    HttpMethod::Get,
                    operation(
                        "Who this credential acts as (the framework's getCurrentUser)",
                        &[
                            (
                                "200",
                                "The person, team, role, effective permissions, project and \
                                 credential.",
                            ),
                            ("400", "A malformed query."),
                            ("401", "No identity (reason `unauthenticated`)."),
                            (
                                "403",
                                "Not allowed: an SSO sign-in is required, or `?project=` \
                                 without `projects:read` (reason `forbidden`).",
                            ),
                            ("404", "`?project=` names no project in this team."),
                            ("429", "Rate limited; see `Retry-After`."),
                        ],
                    ),
                ),
            )
            .path(
                "/v1/ever-auth/github-token",
                PathItem::new(
                    HttpMethod::Post,
                    operation(
                        "The person's own GitHub token (the framework's getGitHubToken)",
                        &[
                            (
                                "200",
                                "The token, its login and expiry. Audited; never cached.",
                            ),
                            ("400", "The body is neither empty nor `{\"purpose\": …}`."),
                            ("401", "No identity (reason `unauthenticated`)."),
                            (
                                "403",
                                "Not allowed: a browser, a key without the `ever-auth:use` \
                                 scope, a role without it, or a task (reason `forbidden`).",
                            ),
                            (
                                "409",
                                "GitHub not connected, or a token that never expires (reason \
                                 `token-unavailable`); GitHub refused the stored connection \
                                 (reason `token-revoked`).",
                            ),
                            ("429", "Rate limited; see `Retry-After`."),
                            ("500", "The audit entry failed, so no token was issued."),
                            (
                                "502",
                                "GitHub is unreachable or slow (reason `token-unavailable`).",
                            ),
                            (
                                "503",
                                "GitHub is not set up here (reason `token-unavailable`).",
                            ),
                        ],
                    ),
                ),
            );
        Some(
            OpenApiBuilder::new()
                .paths(paths)
                .components(Some(
                    ComponentsBuilder::new().schema(PROBLEM, problem).build(),
                ))
                .build(),
        )
    }
}

// ── shared plumbing ─────────────────────────────────────────────────────────

/// A refusal: a problem+json body, and `Retry-After` when rate-limited.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) error: ApiError,
    pub(crate) retry_after: Option<u64>,
}

impl From<ApiError> for Refusal {
    fn from(error: ApiError) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

impl From<OneError> for Refusal {
    fn from(error: OneError) -> Self {
        ApiError::from(error).into()
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut response = self.error.into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

pub(crate) fn pg(e: sqlx::Error) -> Refusal {
    OneError::from(DbError::sql(e)).into()
}

pub(crate) fn db(e: DbError) -> Refusal {
    OneError::from(e).into()
}

/// 401 with the framework's `unauthenticated`.
pub(crate) fn unauthenticated() -> Refusal {
    ApiError {
        detail: "Sign in with `0 login`, or run inside a live Ever job.".into(),
        ..ApiError::unauthenticated()
    }
    .with_reason(reason::UNAUTHENTICATED)
    .into()
}

/// 403 with the framework's `forbidden`.
pub(crate) fn forbidden(detail: impl Into<String>) -> Refusal {
    ApiError::forbidden(detail)
        .with_reason(reason::FORBIDDEN)
        .into()
}

/// Counts a call against a fixed window (keyed by credential, never by IP: security T7); 429 with
/// the seconds left in the window once over.
pub(crate) async fn limit(
    pool: &PgPool,
    bucket: &str,
    window_secs: i64,
    max: i32,
) -> Result<(), Refusal> {
    let now = OffsetDateTime::now_utc();
    let mut conn = pool.acquire().await.map_err(pg)?;
    if ever_one_auth::rate::hit(&mut conn, bucket, window_secs, max, now)
        .await
        .map_err(db)?
    {
        return Ok(());
    }
    let left = window_secs - now.unix_timestamp().rem_euclid(window_secs);
    Err(Refusal {
        error: ApiError::too_many(format!("Too many requests; retry in {left} seconds.")),
        retry_after: Some(u64::try_from(left.max(1)).unwrap_or(1)),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{is_loopback, is_origin, job_url_warning, settings};

    #[test]
    fn settings_default_and_validate() {
        let s = settings(&serde_json::Value::Null).unwrap();
        assert_eq!(s.github_provider, "github");
        assert_eq!(
            (
                s.whoami_per_minute,
                s.token_per_minute,
                s.token_per_hour_per_account
            ),
            (120, 30, 300)
        );
        assert!(!s.allow_non_expiring_tokens);
        assert!(
            !s.task_github_token,
            "tasks get no GitHub token unless allowed"
        );
        let s = settings(&json!({ "job_url": "https://one.ever.svc:8443/" })).unwrap();
        assert_eq!(s.job_url.as_deref(), Some("https://one.ever.svc:8443"));
        assert!(settings(&json!({ "job_url": "https://one-app.ever.co/v1" })).is_err());
        // The job's token, and the GitHub token it fetches, never cross a network in the clear.
        assert!(settings(&json!({ "job_url": "http://one.ever.svc:8080" })).is_err());
        for loopback in [
            "http://localhost:8970",
            "http://127.0.0.1",
            "http://[::1]:8080/",
        ] {
            assert!(
                settings(&json!({ "job_url": loopback })).is_ok(),
                "{loopback}"
            );
        }
        assert!(settings(&json!({ "min_token_minutes": 0 })).is_err());
        assert!(settings(&json!({ "token_per_minute": 0 })).is_err());
        assert!(settings(&json!({ "bogus": 1 })).is_err());
        assert!(is_origin("https://one-app.ever.co"));
        assert!(!is_origin("ftp://x"));
        assert!(!is_origin("https://"));
        assert!(is_loopback("http://LOCALHOST:1"));
        assert!(!is_loopback("http://localhost.evil.example"));
        assert!(!is_loopback("http://127.0.0.10"));
        assert!(!is_loopback("http://[::2]:80"));
    }

    /// With `job_url` unset, the public URL jobs are handed must be an origin
    /// too, so a user name in front of a loopback host is warned about, and the warning shows
    /// neither the user name nor the password.
    #[test]
    fn a_public_url_with_a_user_name_in_front_of_loopback_is_warned_about() {
        for url in [
            "http://localhost:80@evil.example.com",
            "http://127.0.0.1:8970@evil.example.com",
            "http://admin:s3cret@localhost:8970",
        ] {
            let Some(warning) = job_url_warning(url) else {
                panic!("{url}: no warning");
            };
            for secret in ["localhost:80", "127.0.0.1:8970", "admin", "s3cret"] {
                assert!(!warning.contains(secret), "{url}: {secret} in {warning}");
            }
            assert!(warning.contains("not shown"), "{warning}");
        }
        for url in [
            "https://one-app.ever.co",
            "http://localhost:8970",
            "http://127.0.0.1",
        ] {
            assert_eq!(job_url_warning(url), None, "{url}");
        }
        let warning = job_url_warning("http://one.ever.svc:8080").unwrap_or_default();
        assert!(warning.contains("http://one.ever.svc:8080"), "{warning}");
    }

    #[test]
    fn the_openapi_fragment_names_every_failure() {
        use ever_one_http_api::HttpSurface as _;

        let doc = serde_json::to_value(super::EverAuthPlugin::new().openapi().unwrap()).unwrap();
        let token = &doc["paths"]["/v1/ever-auth/github-token"]["post"]["responses"];
        for status in [
            "200", "400", "401", "403", "409", "429", "500", "502", "503",
        ] {
            assert!(token[status].is_object(), "github-token {status}: {token}");
        }
        assert!(
            token["200"]["content"].is_null(),
            "the token's own body is not a problem"
        );
        assert!(token["409"]["content"]["application/problem+json"].is_object());
        let whoami = &doc["paths"]["/v1/ever-auth/whoami"]["get"]["responses"];
        assert!(whoami["404"].is_object(), "{whoami}");
        let reasons = &doc["components"]["schemas"]["EverAuthProblem"]["properties"]["reason"];
        assert_eq!(
            reasons["enum"].as_array().map(Vec::len),
            Some(4),
            "{reasons}"
        );
    }
}
