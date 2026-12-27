//! The request-time resolver: session cookie or API key → [`Principal`].

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use ever_one_core::Principal;
use ever_one_db::PgPool;
use ever_one_http_api::{ApiError, PrincipalResolver};
use time::{Duration, OffsetDateTime};

use crate::{api_keys, cookies, sessions};

/// Resolves the session cookie (`one_session`) or an API key (`Authorization: Bearer one_…`).
#[derive(Clone)]
pub struct SessionResolver {
    pool: PgPool,
}

impl SessionResolver {
    /// A resolver over the identity tables.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl PrincipalResolver for SessionResolver {
    async fn resolve(&self, parts: &Parts) -> Principal {
        self.resolve_or_refuse(parts)
            .await
            .unwrap_or(Principal::Anonymous)
    }

    /// One lookup per request: a key that is recognised but refused (paused, used from outside
    /// its networks, over its rate limit) answers as itself (spec 044 / H23 decisions 14, 15).
    async fn resolve_or_refuse(&self, parts: &Parts) -> Result<Principal, ApiError> {
        let now = OffsetDateTime::now_utc();
        let Ok(mut conn) = self.pool.acquire().await else {
            return Ok(Principal::Anonymous);
        };

        if let Some(raw) = bearer(parts) {
            let client = ever_one_http_api::client_ip(&parts.headers, &parts.extensions).0;
            return match api_keys::resolve(&mut conn, raw, now, client).await {
                Ok(api_keys::Lookup::Live(key)) => Ok(Principal::ApiKey {
                    account: key.account,
                    workspace: key.workspace,
                    key: key.id,
                    team_sso: key.team_sso,
                }),
                Ok(api_keys::Lookup::Paused) => Err(ApiError::credential_refused(
                    StatusCode::UNAUTHORIZED,
                    "key_paused",
                    "Key paused",
                    "This API key is paused. Resume it in your account's API keys, or use another.",
                )),
                Ok(api_keys::Lookup::AddressRefused) => Err(ApiError::credential_refused(
                    StatusCode::FORBIDDEN,
                    "address_not_allowed",
                    "Address not allowed",
                    "This API key is not allowed from this network.",
                )),
                Ok(api_keys::Lookup::RateLimited) => Err(ApiError::too_many(
                    "This API key made more requests this minute than its limit allows.",
                )),
                Ok(api_keys::Lookup::Unknown) | Err(_) => Ok(Principal::Anonymous),
            };
        }

        let Some(token) = cookies::read(&parts.headers, cookies::SESSION) else {
            return Ok(Principal::Anonymous);
        };
        Ok(match sessions::resolve(&mut conn, &token, now).await {
            Ok(Some(live)) => {
                if now - live.last_seen_at > Duration::minutes(1) {
                    let _ = sessions::touch(&mut conn, live.id, now).await;
                }
                match live.scope {
                    Some(workspace) => Principal::WorkspaceSession {
                        account: live.account,
                        session: live.id,
                        workspace,
                    },
                    None => Principal::Account {
                        account: live.account,
                        session: live.id,
                    },
                }
            }
            _ => Principal::Anonymous,
        })
    }
}

/// The bearer credential of a request, if any.
fn bearer(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
}
