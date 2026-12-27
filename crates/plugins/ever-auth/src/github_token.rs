//! `POST /v1/ever-auth/github-token`: the framework's `getGitHubToken()` — the person's own GitHub
//! user-to-server token (spec 001 D15), never an installation token and never another member's.
//!
//! In order: resolve the credential; check it may have the token (an API key only with an
//! explicit `ever-auth:use` scope and never one an MCP client holds; a job only from a console
//! session unless the operator allows tasks; never a browser; and the role must grant
//! `ever-auth:use`); count it against the rate limits; ask the Git host for a token valid for
//! `min_token_minutes` (it may refresh, a network call: the handler opens no transaction for it,
//! and the host serializes refreshes per account without letting a slow GitHub drain the pool);
//! record the audit entry and commit; answer. If the audit write fails, no token is returned. The
//! token is held as a [`SecretValue`] and exposed only to serialize the answer: it is in no log
//! line, audit entry, event or URL.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use ever_one_core::OneError;
use ever_one_http_api::{ApiError, CurrentPrincipal};
use ever_one_secrets_api::SecretValue;
use serde::ser::SerializeStruct as _;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::caller::{self, Caller};
use crate::{Deps, Refusal, USE, db, forbidden, limit, pg, reason};

/// What a key without the explicit scope is told.
const LOGIN_AGAIN: &str = "Run `0 login` again and allow GitHub access.";
/// What a role without the permission is told.
const ASK_ADMIN: &str = "Ask an admin for the `ever-auth:use` permission.";
/// What a key a third-party MCP client holds is told.
const NOT_FOR_MCP: &str = "A key an MCP client holds never receives your GitHub token.";
/// What a job started from a team's single sign-on session is told (spec 011 T-b).
const NOT_FROM_SSO: &str = "Work started from your team's single sign-on never receives your GitHub \
                            token; start it from your full sign-in.";
/// What a task or render job is told (unless the operator allows them).
const NOT_FOR_TASKS: &str = "Tasks and renders do not get your GitHub token: they run repository \
                             code nobody watches. A console session or a `0 login` key does.";
/// The one job kind that gets the token by default: a session the person is in.
const CONSOLE: &str = "console";
/// What someone without a usable connection is told.
const CONNECT: &str = "Connect GitHub in Settings → Account → Git.";

/// The optional body. `{}` is the same as no body.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenRequest {
    /// For the audit trail only: `[a-z0-9-]{1,32}`, e.g. `ui`, `console`, `deploy`.
    purpose: Option<String>,
}

fn parse(body: &[u8]) -> Result<TokenRequest, Refusal> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(TokenRequest::default());
    }
    let request: TokenRequest = serde_json::from_slice(body).map_err(|_| {
        ApiError::invalid("The body is empty or JSON such as {\"purpose\": \"ui\"}.")
    })?;
    if let Some(purpose) = &request.purpose
        && !((1..=32).contains(&purpose.len())
            && purpose
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    {
        return Err(ApiError::invalid("`purpose` is 1–32 of a-z, 0-9 and -.").into());
    }
    Ok(request)
}

/// The 200 body (`EverAuthGitHubToken`). `Debug` never prints the token.
#[derive(Debug)]
pub(crate) struct TokenAnswer {
    token: SecretValue,
    login: Option<String>,
    expires_at: Option<OffsetDateTime>,
}

impl Serialize for TokenAnswer {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut body = serializer.serialize_struct("EverAuthGitHubToken", 5)?;
        // The one place the token leaves the process: the answer to the person's own `0`.
        body.serialize_field("token", self.token.expose())?;
        body.serialize_field("token_type", "bearer")?;
        body.serialize_field("host", "github")?;
        body.serialize_field("login", &self.login)?;
        body.serialize_field(
            "expires_at",
            &self.expires_at.and_then(|t| t.format(&Rfc3339).ok()),
        )?;
        body.end()
    }
}

/// 409: no token can be had (`token-unavailable`) or the stored one was refused
/// (`token-revoked`).
fn conflict(why: &'static str, detail: &str) -> Refusal {
    ApiError::conflict(detail).with_reason(why).into()
}

/// A Git host failure, as the framework reads it (spec 009 decision 6).
fn failure(error: OneError) -> Refusal {
    match error {
        // The host refused the stored refresh token, or the sealed token no longer opens.
        OneError::Forbidden(_) => conflict(
            reason::TOKEN_REVOKED,
            "GitHub no longer accepts your connection. Reconnect GitHub in Settings → Account → Git.",
        ),
        OneError::NotConfigured(_) => ApiError::not_configured("GitHub is not set up here.")
            .with_reason(reason::TOKEN_UNAVAILABLE)
            .into(),
        // Unreachable, or an answer that made no sense: try again later.
        OneError::Upstream { .. } | OneError::Invalid(_) => {
            tracing::warn!(error = %error, "ever-auth: GitHub token unavailable");
            ApiError::upstream("github is unavailable")
                .with_reason(reason::TOKEN_UNAVAILABLE)
                .into()
        }
        other => other.into(),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one handover: who may hold the token, the limits, the grant and its audit"
)]
pub(crate) async fn handle(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<TokenAnswer>, Refusal> {
    let who = caller::resolve(&deps, &headers, principal).await?;
    let request = parse(&body)?;
    match &who.caller {
        // A browser never holds a Git token: the platform makes its own GitHub calls.
        Caller::Session { .. } => {
            return Err(forbidden(
                "A browser never receives your GitHub token; Ever makes its GitHub calls for you.",
            ));
        }
        // A key approved from a team's SSO session (spec 011 T-b).
        Caller::Key { principal, .. } if principal.team_sso() => {
            return Err(forbidden(NOT_FROM_SSO));
        }
        // Explicit opt-in only: an unscoped key (the member's full permissions) does not count.
        Caller::Key { key, .. } => {
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            let (name, scopes) = ever_one_auth::api_keys::describe(&mut conn, key)
                .await
                .map_err(db)?
                .map(|k| (k.name, k.scopes))
                .unwrap_or_default();
            drop(conn);
            // An MCP client's key acts for a third party: the token goes to the person's own `0`,
            // nowhere else, whatever scopes that client was granted.
            if name.starts_with(ever_one_auth::api_keys::MCP_NAME_PREFIX) {
                return Err(forbidden(NOT_FOR_MCP));
            }
            if !scopes.iter().any(|s| s == USE) {
                // Say what would help: a new `0 login` only if the role could grant it.
                let role_grants = deps
                    .tenancy
                    .permissions_of(who.workspace, who.account)
                    .await?
                    .is_some_and(|granted| granted.contains(USE));
                return Err(forbidden(if role_grants { LOGIN_AGAIN } else { ASK_ADMIN }));
            }
        }
        // Never for work started from a team's SSO session (spec 011 T-b). A task or a render runs
        // repository code nobody watches: by default only a console session gets the token.
        Caller::Job(job) if !job.git => return Err(forbidden(NOT_FROM_SSO)),
        Caller::Job(job) if job.kind != CONSOLE && !deps.settings.task_github_token => {
            return Err(forbidden(NOT_FOR_TASKS));
        }
        Caller::Job(_) => {}
    }
    if !who.permissions.contains(USE) {
        return Err(forbidden(ASK_ADMIN));
    }
    let settings = &deps.settings;
    limit(
        &deps.pool,
        &format!("ever-auth:token:{}", who.bucket()),
        60,
        settings.token_per_minute,
    )
    .await?;
    limit(
        &deps.pool,
        &format!("ever-auth:token-account:{}", who.account),
        3600,
        settings.token_per_hour_per_account,
    )
    .await?;

    let host = deps
        .vcs
        .get(&settings.github_provider)
        .ok_or_else(|| failure(OneError::NotConfigured("no GitHub provider".into())))?;
    let grant = host
        .user_grant(
            who.account,
            time::Duration::minutes(settings.min_token_minutes),
        )
        .await
        .map_err(failure)?
        .ok_or_else(|| conflict(reason::TOKEN_UNAVAILABLE, CONNECT))?;
    if grant.expires_at.is_none() && !settings.allow_non_expiring_tokens {
        return Err(conflict(
            reason::TOKEN_UNAVAILABLE,
            "This installation's GitHub tokens never expire, so it does not hand them out. \
             Ask the operator to turn on token expiry.",
        ));
    }

    // The trail first, then the answer: no audit entry, no token.
    let actor = who.actor();
    let entry = ever_one_audit::Entry::new(&actor, "ever-auth.github_token_issued")
        .in_workspace(who.workspace)
        .target(format!("account:{}", who.account))
        .data(json!({
            "via": who.via(),
            "credential": who.id(),
            "purpose": request.purpose,
            "host": "github",
            "login": grant.login,
            "expires_at": grant.expires_at.and_then(|t| t.format(&Rfc3339).ok()),
        }));
    let audited = match deps.pool.begin().await {
        Ok(mut tx) => match ever_one_audit::record(&mut tx, &entry).await {
            Ok(_) => tx.commit().await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e.to_string()),
    };
    if let Err(cause) = audited {
        tracing::error!(error = %cause, "ever-auth: no token issued, the audit entry failed");
        return Err(ApiError::internal().into());
    }
    Ok(Json(TokenAnswer {
        token: SecretValue::new(grant.token),
        login: grant.login,
        expires_at: grant.expires_at,
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use ever_one_core::OneError;
    use ever_one_secrets_api::SecretValue;

    use super::{CONNECT, TokenAnswer, conflict, failure, parse};
    use crate::{Refusal, forbidden, reason, unauthenticated};

    fn seen(r: &Refusal) -> (StatusCode, &str, Option<&str>) {
        (r.error.status_code(), r.error.kind, r.error.reason)
    }

    #[test]
    fn each_failure_maps_to_its_reason() {
        use reason::{FORBIDDEN, TOKEN_REVOKED, TOKEN_UNAVAILABLE, UNAUTHENTICATED};
        assert_eq!(
            seen(&unauthenticated()),
            (
                StatusCode::UNAUTHORIZED,
                "unauthenticated",
                Some(UNAUTHENTICATED)
            )
        );
        assert_eq!(
            seen(&forbidden("x")),
            (StatusCode::FORBIDDEN, "forbidden", Some(FORBIDDEN))
        );
        assert_eq!(
            seen(&conflict(TOKEN_UNAVAILABLE, CONNECT)),
            (StatusCode::CONFLICT, "conflict", Some(TOKEN_UNAVAILABLE))
        );
        assert_eq!(
            seen(&failure(OneError::forbidden(
                "reconnect GitHub (bad_refresh_token)"
            ))),
            (StatusCode::CONFLICT, "conflict", Some(TOKEN_REVOKED))
        );
        assert_eq!(
            seen(&failure(OneError::NotConfigured("x".into()))),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "not-configured",
                Some(TOKEN_UNAVAILABLE)
            )
        );
        assert_eq!(
            seen(&failure(OneError::Upstream {
                service: "github".into(),
                message: "timeout".into()
            })),
            (StatusCode::BAD_GATEWAY, "upstream", Some(TOKEN_UNAVAILABLE))
        );
        assert_eq!(
            seen(&failure(OneError::internal("db"))),
            (StatusCode::INTERNAL_SERVER_ERROR, "internal", None)
        );
        // A refused token never echoes what the host said.
        let revoked = failure(OneError::forbidden("reconnect GitHub (ghr_secret)"));
        assert!(!revoked.error.detail.contains("ghr_secret"));
    }

    #[test]
    fn the_token_answer_debug_is_redacted() {
        let answer = TokenAnswer {
            token: SecretValue::new("ghu_live_value"),
            login: Some("octo".into()),
            expires_at: None,
        };
        let printed = format!("{answer:?}");
        assert!(!printed.contains("ghu_live_value"), "{printed}");
        let body = serde_json::to_value(&answer).unwrap();
        assert_eq!(body["token"], "ghu_live_value");
        assert_eq!(body["token_type"], "bearer");
        assert_eq!(body["host"], "github");
        assert!(body["expires_at"].is_null());
    }

    #[test]
    fn the_body_is_optional_and_strict() {
        assert!(parse(b"").unwrap().purpose.is_none());
        assert!(parse(b"{}").unwrap().purpose.is_none());
        assert_eq!(
            parse(br#"{"purpose":"ui"}"#).unwrap().purpose.as_deref(),
            Some("ui")
        );
        assert!(parse(br#"{"purpose":"UI!"}"#).is_err());
        assert!(parse(br#"{"other":1}"#).is_err());
        assert!(parse(b"not json").is_err());
    }
}
