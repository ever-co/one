//! `mail` — delivers every `mail.send` job through the configured transport.
//!
//! Transports are plugins too (`mail-smtp`, `mail-resend`) that register into the shared
//! [`MailTransports`] registry; this plugin contributes the always-available `log` transport and
//! the job handler. Configuration:
//!
//! ```json
//! { "mail": { "transport": "resend", "capture": false } }
//! ```
//!
//! `transport` picks one by id (default: the first non-`log` transport registered, else `log`).
//! A message that names a team's own server or account (`via`, spec 038 / H17 §3.2 item 7) goes
//! through that instead, whatever `transport` says.
//! `capture: true` keeps a copy of every message in `p_mail.captured` and serves it at
//! `GET /v1/mail/captured` — for local development and end-to-end tests, which read sign-in links
//! from it. Capture refuses to start unless the public URL is a loopback address: a captured
//! sign-in link is a session.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, PublicUrl};
use ever_one_mail_api::{MailTransport, MailTransports, Message, SEND_JOB};
use ever_one_plugin_api::{
    Capability, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("mail"),
    name: "Mail",
    version: "0.1.0",
    description: "Delivers queued mail through the configured transport; dev capture.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::JobsEnqueue,
        Capability::PluginRoute,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_020_110_000,
    name: "captured",
    sql: include_str!("../migrations/20261020110000_captured.sql"),
}];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    transport: Option<String>,
    #[serde(default)]
    capture: bool,
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    transports: MailTransports,
    settings: Settings,
    /// Opens queued messages (they rest sealed: they carry sign-in links).
    sealer: Arc<ever_one_crypto::Sealer>,
}

/// The plugin.
#[derive(Default)]
pub struct MailPlugin {
    deps: OnceLock<Deps>,
    previews: OnceLock<ever_one_mail_api::MailPreviews>,
}

impl MailPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn settings(config: &serde_json::Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// Whether the installation answers on loopback (capture and previews are for this machine only).
/// By the installation's own rule (`PublicUrl::is_loopback`): a user name in front of the host is
/// not loopback; any `127/8` address and a `.localhost` name are.
fn is_loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

/// Why `capture` is refused on an installation that is not this machine. It names the public URL
/// without a user name or password written in it.
fn capture_refusal(public_url: &str) -> String {
    format!(
        "`capture` is for local development only; the public URL is {}",
        PublicUrl(public_url.to_owned()).shown()
    )
}

#[async_trait]
impl Plugin for MailPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_mail",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &serde_json::Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let settings = settings(cx.config())?;
        let public_url = r.get::<PublicUrl>().map(|u| u.0).unwrap_or_default();
        if settings.capture && !is_loopback(&public_url) {
            return Err(PluginError::config(
                MANIFEST.id,
                capture_refusal(&public_url),
            ));
        }
        let transports = r.require::<MailTransports>(MANIFEST.id)?;
        transports.register(Arc::new(LogTransport));
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            transports,
            settings,
            sealer: r.require::<Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
        });
        // Previews only where nobody but the developer can reach them.
        if is_loopback(&public_url) {
            let _ = self.previews.set(
                r.get::<ever_one_mail_api::MailPreviews>()
                    .unwrap_or_default(),
            );
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|deps| vec![Arc::new(Send(deps.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }
}

impl HttpSurface for MailPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let mut router = match self.deps.get() {
            Some(deps) if deps.settings.capture => Router::new()
                .route("/captured", get(captured))
                .with_state(deps.clone()),
            _ => Router::new(),
        };
        if let Some(previews) = self.previews.get().cloned() {
            router = router.merge(
                Router::new()
                    .route("/previews", get(preview_list))
                    .route("/previews/{name}", get(preview_one))
                    .with_state(previews),
            );
        }
        router
    }
}

/// Every mail this build can send, by name (development installations only).
async fn preview_list(
    axum::extract::State(previews): axum::extract::State<ever_one_mail_api::MailPreviews>,
) -> axum::response::Html<String> {
    let items = previews.names().iter().fold(String::new(), |mut acc, n| {
        let _ = write!(acc, "<li><a href=\"/v1/mail/previews/{n}\">{n}</a></li>");
        acc
    });
    axum::response::Html(format!(
        "<!doctype html><meta charset=utf-8><title>Mail previews</title>\
         <body style=\"font-family:system-ui;max-width:40rem;margin:3rem auto\">\
         <h1>Mail previews</h1><ul>{items}</ul></body>"
    ))
}

/// One mail rendered with sample data: its subject, then its HTML.
async fn preview_one(
    axum::extract::State(previews): axum::extract::State<ever_one_mail_api::MailPreviews>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    match previews.render(&name) {
        Some(m) => axum::response::Html(m.html).into_response(),
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

/// The development transport: logs the envelope, never the body (a body holds sign-in links).
struct LogTransport;

#[async_trait]
impl MailTransport for LogTransport {
    fn id(&self) -> &'static str {
        "log"
    }

    async fn send(&self, message: &Message) -> Result<(), OneError> {
        tracing::info!(
            to = %message.to,
            subject = %message.subject,
            tag = message.tag.as_deref().unwrap_or(""),
            headers = message.headers.len(),
            "mail (log transport; not delivered)"
        );
        Ok(())
    }
}

/// The `mail.send` handler.
struct Send(Deps);

impl Send {
    fn pick(&self) -> Option<Arc<dyn MailTransport>> {
        // An explicitly chosen transport that is missing is an outage, not a reason to fall
        // back to `log` and silently drop production mail.
        match self.0.settings.transport.as_deref() {
            Some(id) => self.0.transports.get(id),
            None => self.0.transports.pick(None),
        }
    }
}

#[async_trait]
impl JobHandler for Send {
    fn kind(&self) -> &'static str {
        SEND_JOB
    }

    /// A sent message leaves only its tag: the queue holds no mail it has delivered.
    fn done_payload(&self, payload: &serde_json::Value) -> Option<serde_json::Value> {
        Some(Message::sent_payload(payload))
    }

    async fn run(&self, payload: serde_json::Value) -> JobOutcome {
        let message = match Message::from_job(&payload, &self.0.sealer) {
            Ok(m) => m,
            // Sealed with a key another process may hold (a rollout or a key rotation): retry
            // there, rather than park mail that can still be sent.
            Err(e @ OneError::NotConfigured(_)) => return JobOutcome::Retry(e.to_string()),
            Err(e) => return JobOutcome::Park(e.to_string()),
        };
        if self.0.settings.capture
            && let Err(e) = capture(&self.0.pool, &message).await
        {
            return JobOutcome::Retry(e.to_string());
        }
        let transport = match &message.via {
            // A team's own server: its configuration resolved and its address checked now, so
            // a changed or removed one takes effect for mail already queued.
            Some(via) => match self.0.transports.via(via).await {
                Ok(t) => t,
                Err(e) => return e.into(),
            },
            None => match self.pick() {
                Some(t) => t,
                None => {
                    return JobOutcome::Retry(format!(
                        "mail transport `{}` is not configured",
                        self.0.settings.transport.as_deref().unwrap_or("?")
                    ));
                }
            },
        };
        match transport.send(&message).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

async fn capture(pool: &PgPool, message: &Message) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO p_mail.captured (recipient, subject, text_body, html_body, tag)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&message.to)
    .bind(&message.subject)
    .bind(&message.text)
    .bind(&message.html)
    .bind(&message.tag)
    .execute(pool)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

#[derive(Deserialize)]
struct CapturedQuery {
    to: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
struct Captured {
    id: i64,
    to: String,
    subject: String,
    text: String,
    tag: Option<String>,
    /// The first `http(s)://…` link in the text body — what a test clicks.
    link: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    at: OffsetDateTime,
}

fn first_link(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| w.starts_with("http://") || w.starts_with("https://"))
        .map(str::to_owned)
}

async fn captured(
    State(deps): State<Deps>,
    extensions: axum::http::Extensions,
    Query(query): Query<CapturedQuery>,
) -> ApiResult<Json<Vec<Captured>>> {
    // Captured mail holds sign-in links: only this machine may read it, whatever the public URL
    // says (security walkthrough T3). An in-process call (tests) has no peer.
    use axum::extract::ConnectInfo;
    use axum::extract::connect_info::MockConnectInfo;
    use std::net::SocketAddr;
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
        .or_else(|| extensions.get::<MockConnectInfo<SocketAddr>>().map(|c| c.0));
    // `to_canonical`: on a dual-stack bind an IPv4 client arrives as `::ffff:127.0.0.1`.
    if peer.is_some_and(|p| !p.ip().to_canonical().is_loopback()) {
        return Err(ApiError::not_found("not found"));
    }
    let rows = sqlx::query(
        "SELECT id, recipient, subject, text_body, tag, created_at FROM p_mail.captured
         WHERE ($1::text IS NULL OR recipient = lower($1)) ORDER BY id DESC LIMIT $2",
    )
    .bind(query.to.as_deref())
    .bind(query.limit.unwrap_or(20).clamp(1, 200))
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| ApiError::from(OneError::from(DbError::sql(e))))?;
    rows.iter()
        .map(|r| {
            let text: String = r.try_get("text_body")?;
            Ok(Captured {
                id: r.try_get("id")?,
                to: r.try_get("recipient")?,
                subject: r.try_get("subject")?,
                link: first_link(&text),
                text,
                tag: r.try_get("tag")?,
                at: r.try_get("created_at")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map(Json)
        .map_err(|e| ApiError::from(OneError::from(DbError::sql(e))))
}

#[cfg(test)]
mod tests {
    use super::{first_link, is_loopback};

    #[test]
    fn capture_is_loopback_only() {
        assert!(is_loopback("http://localhost:8970"));
        assert!(is_loopback("http://127.0.0.1:5173"));
        assert!(is_loopback("http://one.localhost"));
        assert!(!is_loopback("https://one-app.ever.co"));
        assert!(!is_loopback("https://localhost.evil.com"));
        assert!(!is_loopback("https://127.0.0.1:8970@one-app.ever.co"));
        assert!(!is_loopback("https://localhost@one-app.ever.co"));
        // The installation's own rule. `[::]` is no address of this machine;
        // any `127/8` address and `[::1]` are.
        assert!(!is_loopback("http://[::]:8970"));
        assert!(!is_loopback("http://admin@localhost:8970"));
        assert!(is_loopback("http://127.0.0.2:8970"));
        assert!(is_loopback("http://[::1]:8970"));
    }

    #[test]
    fn the_first_link_is_found() {
        assert_eq!(
            first_link("Open this:\nhttps://x/auth/verify?token=a\nbye").as_deref(),
            Some("https://x/auth/verify?token=a")
        );
    }

    /// The refusal of `capture` names the public URL without the user name or password
    /// written in it.
    #[test]
    fn its_capture_refusal_never_shows_the_public_urls_user_name_or_password() {
        let text = super::capture_refusal("http://admin:s3cret@localhost:8970");
        for secret in ["admin", "s3cret"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        assert!(text.contains("http://localhost:8970"), "{text}");
    }
}
