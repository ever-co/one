//! `notifications` — the in-app inbox and the header bell.
//!
//! A durable [`EventConsumer`] turns platform events into per-account notifications, so no
//! plugin needs to know this one exists:
//!
//! - **team events** (`member.joined`, `member.role_changed`, `member.removed`,
//!   `team.transferred`) are translated here;
//! - **any plugin** can notify by appending a `notify.requested` event (on any topic) with
//!   `{ "account_ids": [...], "title", "body"?, "href"?, "kind"? }` — the seam deployments,
//!   billing and the assistant use later.
//!
//! Each notification is published on `notifications:<account>` (own account only), which the
//! bell listens to. Re-processing is idempotent (`UNIQUE (event_id, account_id)`). Read items older
//! than 90 days are pruned every six hours.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::str::FromStr as _;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ever_one_core::{AccountId, Event, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgConnection, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, HttpSurface, PublicUrl, SignedIn, TopicAccess, TopicRule,
};
use ever_one_plugin_api::{
    Capability, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet, Plugin,
    PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use serde::{Deserialize, Serialize};

mod actions;
mod catalog;
mod check;
mod defaults;
mod deliver;
mod digest;
mod manage;
mod manage_http;
mod noise;
mod pace;
mod personal;
mod personal_actions;
mod router;
mod rules;
pub mod secrets;
pub mod via;
mod webpush;

use deliver::DELIVER_JOB;
pub use deliver::replay;
pub use ever_one_notify_api::ACKNOWLEDGED_EVENT;
use sqlx::Row;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("notifications"),
    name: "Notifications",
    version: "0.1.0",
    description: "The in-app inbox: team events and any plugin's notify.requested.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::Page,
    ],
    permissions: &[personal::READ, manage::MANAGE],
    outbound_hosts: &[],
    // The contact a push service is given with the installation's VAPID key (Q-H17-5).
    env: &["ONE_VAPID_SUBJECT"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_020_120_000,
        name: "items",
        sql: include_str!("../migrations/20261020120000_items.sql"),
    },
    Migration {
        version: 20_261_123_300_000,
        name: "routing",
        sql: include_str!("../migrations/20261123300000_routing.sql"),
    },
    Migration {
        version: 20_261_123_300_100,
        name: "defaults",
        sql: include_str!("../migrations/20261123300100_defaults.sql"),
    },
    Migration {
        version: 20_261_124_300_000,
        name: "pace",
        sql: include_str!("../migrations/20261124300000_pace.sql"),
    },
    Migration {
        version: 20_261_129_300_000,
        name: "noise",
        sql: include_str!("../migrations/20261129300000_noise.sql"),
    },
    Migration {
        version: 20_261_129_300_100,
        name: "digests",
        sql: include_str!("../migrations/20261129300100_digests.sql"),
    },
    Migration {
        version: 20_261_129_300_200,
        name: "digest_claims",
        sql: include_str!("../migrations/20261129300200_digest_claims.sql"),
    },
    Migration {
        version: 20_261_130_300_000,
        name: "webpush_devices",
        sql: include_str!("../migrations/20261130300000_webpush_devices.sql"),
    },
    Migration {
        version: 20_261_201_300_000,
        name: "delivery_addressed",
        sql: include_str!("../migrations/20261201300000_delivery_addressed.sql"),
    },
];

/// The generic event any plugin appends to notify accounts.
pub const NOTIFY_EVENT: &str = "notify.requested";
const PRUNE_JOB: &str = "notifications.prune";
const CONSUMER: &str = "notifications.inbox";

/// What the router and the deliver job need (spec 038 / H17), set at init.
struct Routing {
    events: ever_one_notify_api::NotifyEvents,
    channels: ever_one_notify_api::NotifyChannels,
    tenancy: ever_one_tenancy::TenancyAuthorizer,
    sealer: Arc<ever_one_crypto::Sealer>,
    cx: ever_one_notify_api::RenderCx,
    /// The installation's VAPID key, for sends to browsers.
    push: webpush::Keys,
}

/// The plugin.
#[derive(Default)]
pub struct NotificationsPlugin {
    pool: OnceLock<PgPool>,
    routing: OnceLock<Routing>,
    /// A team's channels and rules, for the actions and routes.
    manage: OnceLock<manage::Manage>,
    /// A person's own preferences, devices and digest, and the catalogue.
    personal: OnceLock<personal::Personal>,
}

impl NotificationsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The device endpoints' state (Web Push): routes and actions share it.
    fn devices_http(&self, pool: PgPool) -> webpush::Http {
        let devices = self.routing.get().map(|r| webpush::Devices {
            channels: r.channels.clone(),
            sealer: Arc::clone(&r.sealer),
            keys: r.push.clone(),
        });
        webpush::Http { pool, devices }
    }
}

/// The operator's settings (`notifications.*`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Address ranges channels may reach besides public addresses: a LAN chat or push server on a
    /// self-hosted installation (decision 4). Default: none.
    private_hosts: Vec<String>,
}

fn settings(config: &serde_json::Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    let settings: Settings = serde_json::from_value(config.clone())
        .map_err(|e| ever_one_plugin_api::PluginError::config(MANIFEST.id, e))?;
    for range in &settings.private_hosts {
        range
            .parse::<ever_one_outbound::public::Cidr>()
            .map_err(|e| {
                ever_one_plugin_api::PluginError::config(MANIFEST.id, format!("private_hosts: {e}"))
            })?;
    }
    Ok(settings)
}

#[async_trait]
impl Plugin for NotificationsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &serde_json::Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    /// Recipients and their addresses (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Directory]
    }

    /// A channel's secrets (spec 038 / H17 decision 5) and the installation's VAPID key, so
    /// `ever-one reseal` moves them to the current key. The AADs are those they are opened with.
    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_notifications.channels",
                column: "secret_sealed",
                key: &["id"],
                aad: "notify:{id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_notifications.vapid",
                column: "private_sealed",
                key: &["id"],
                aad: "notify:vapid:{id}",
                seals_plain: false,
            },
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_notifications",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let _ = self.pool.set(r.require::<PgPool>(MANIFEST.id)?);
        let console_url = r
            .get::<PublicUrl>()
            .map(|u| u.0.trim_end_matches('/').to_owned())
            .unwrap_or_default();
        let render_cx = ever_one_notify_api::RenderCx {
            instance_name: "Ever One".into(),
            console_url,
        };
        // The email of a notice, on development installations' mail previews.
        if let Some(previews) = r.get::<ever_one_mail_api::MailPreviews>() {
            let sample_cx = render_cx.clone();
            previews.register(
                "notifications.notice",
                Arc::new(move || {
                    let notice = ever_one_notify_api::conformance::samples().remove(3);
                    deliver::email_of(&notice, "dana@example.test", &sample_cx)
                }),
            );
        }
        let events = r.require::<ever_one_notify_api::NotifyEvents>(MANIFEST.id)?;
        catalog::declare(&events)
            .map_err(|e| ever_one_plugin_api::PluginError::config(MANIFEST.id, e.to_string()))?;
        let channels = r.require::<ever_one_notify_api::NotifyChannels>(MANIFEST.id)?;
        channels
            .private_hosts()
            .set(settings(cx.config())?.private_hosts)
            .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
        let sealer = r.require::<Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?;
        let _ = self.personal.set(personal::Personal {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            events: events.clone(),
            cx: render_cx.clone(),
        });
        let _ = self.manage.set(manage::Manage {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            channels: channels.clone(),
            mail: r.get::<ever_one_mail_api::MailTransports>(),
            sealer: Arc::clone(&sealer),
            cx: render_cx.clone(),
            tenancy: r.require::<ever_one_tenancy::TenancyAuthorizer>(MANIFEST.id)?,
        });
        // A team email channel's own server or account, resolved when its mail is sent.
        if let Some(mail) = r.get::<ever_one_mail_api::MailTransports>() {
            mail.register_configs(Arc::new(via::Overrides {
                pool: r.require::<PgPool>(MANIFEST.id)?,
                sealer: Arc::clone(&sealer),
                hosts: channels.private_hosts(),
            }));
        }
        let subject = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_VAPID_SUBJECT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| render_cx.console_url.clone());
        let push = webpush::Keys::new(
            r.require::<PgPool>(MANIFEST.id)?,
            Arc::clone(&sealer),
            subject,
        );
        let _ = self.routing.set(Routing {
            events,
            channels,
            tenancy: r.require::<ever_one_tenancy::TenancyAuthorizer>(MANIFEST.id)?,
            sealer,
            cx: render_cx,
            push,
        });
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/notifications")?,
            registrar.topic("notifications:")?,
            registrar.topic("notifications-admin:")?,
        ])
    }

    /// A team's channels and rules.
    fn actions(&self) -> Vec<Arc<dyn ever_one_plugin_api::Action>> {
        let (Some(manage), Some(personal), Some(pool)) =
            (self.manage.get(), self.personal.get(), self.pool.get())
        else {
            return Vec::new();
        };
        let mut all = actions::all(manage);
        all.extend(personal_actions::all(&personal_actions::Deps {
            manage: manage.clone(),
            personal: personal.clone(),
            devices: self.devices_http(pool.clone()),
        }));
        all
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        let Some(pool) = self.pool.get() else {
            return Vec::new();
        };
        let mut out = vec![Arc::new(Inbox(pool.clone())) as Arc<dyn EventConsumer>];
        if let Some(routing) = self.routing.get() {
            out.push(Arc::new(router::Router {
                pool: pool.clone(),
                events: routing.events.clone(),
                channels: routing.channels.clone(),
                tenancy: routing.tenancy.clone(),
                cx: routing.cx.clone(),
            }));
        }
        out
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        let Some(pool) = self.pool.get() else {
            return Vec::new();
        };
        let mut out = vec![Arc::new(Prune(pool.clone())) as Arc<dyn JobHandler>];
        if let Some(routing) = self.routing.get() {
            let deliver = deliver::Deliver {
                pool: pool.clone(),
                channels: routing.channels.clone(),
                sealer: Arc::clone(&routing.sealer),
                cx: routing.cx.clone(),
                push: routing.push.clone(),
            };
            out.push(Arc::new(deliver::Burst(deliver.clone())));
            out.push(Arc::new(deliver::Group(deliver.clone())));
            out.push(Arc::new(digest::Digest(deliver.clone())));
            out.push(Arc::new(deliver));
            out.push(Arc::new(router::Settle(router::Router {
                pool: pool.clone(),
                events: routing.events.clone(),
                channels: routing.channels.clone(),
                tenancy: routing.tenancy.clone(),
                cx: routing.cx.clone(),
            })));
            out.push(Arc::new(check::Check {
                pool: pool.clone(),
                sealer: Arc::clone(&routing.sealer),
                cx: routing.cx.clone(),
            }));
        }
        out
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![
            Schedule {
                kind: PRUNE_JOB,
                every: Duration::from_hours(6),
                payload: serde_json::json!({}),
            },
            // Channels failing for 5 days are disabled (decision 18).
            Schedule {
                kind: check::CHECK_JOB,
                every: Duration::from_hours(1),
                payload: serde_json::json!({}),
            },
        ]
    }
}

impl HttpSurface for NotificationsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(pool) = self.pool.get().cloned() else {
            return Router::new();
        };
        let manage = match (self.manage.get(), self.personal.get(), self.routing.get()) {
            (Some(manage), Some(personal), Some(routing)) => {
                manage_http::router(manage_http::Http {
                    manage: manage.clone(),
                    personal: personal.clone(),
                    tenancy: routing.tenancy.clone(),
                })
            }
            _ => Router::new(),
        };
        Router::new()
            .route("/", get(list))
            .route("/count", get(count))
            .route("/read-all", post(read_all))
            .route("/{id}/read", post(read_one))
            .route("/schema/notice.v1.json", get(notice_schema))
            .route("/webpush", get(webpush::list).post(webpush::subscribe))
            .route("/webpush/{id}", delete(webpush::unsubscribe))
            .with_state(self.devices_http(pool))
            .merge(manage)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[
            TopicRule {
                prefix: "notifications:",
                access: TopicAccess::OwnAccount,
            },
            // A team's channels and rules changing, for the console's pages.
            TopicRule {
                prefix: "notifications-admin:",
                access: TopicAccess::Workspace {
                    permission: manage::MANAGE,
                },
            },
        ]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("notification.created", &["id"]),
            ("notification.read", &["id"]),
            ("notifications.changed", &["id"]),
        ]
    }
}

// ── the consumer ────────────────────────────────────────────────────────────

/// One notification to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    /// Recipient.
    pub account: AccountId,
    /// Workspace context, if any.
    pub workspace: Option<WorkspaceId>,
    /// Machine kind (`team.member_joined`, …).
    pub kind: String,
    /// Headline.
    pub title: String,
    /// Detail line.
    pub body: Option<String>,
    /// Where clicking goes (same-site path).
    pub href: Option<String>,
}

struct Inbox(PgPool);

fn upstream(e: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "postgres".into(),
        message: e.to_string(),
    }
}

fn str_field<'a>(data: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    data.get(key).and_then(serde_json::Value::as_str)
}

fn same_site(href: Option<&str>) -> Option<String> {
    href.filter(|h| h.starts_with('/') && !h.starts_with("//"))
        .map(str::to_owned)
}

async fn team_name(conn: &mut PgConnection, workspace: WorkspaceId) -> Result<String, OneError> {
    let row = sqlx::query("SELECT name FROM one_workspaces WHERE id = $1")
        .bind(workspace.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(upstream)?;
    Ok(row
        .and_then(|r| r.try_get::<String, _>("name").ok())
        .unwrap_or_else(|| "a team".into()))
}

async fn display_name(conn: &mut PgConnection, account: AccountId) -> Result<String, OneError> {
    let row = sqlx::query(
        "SELECT a.name, e.email FROM one_accounts a
         LEFT JOIN one_emails e ON e.account_id = a.id AND e.is_primary
         WHERE a.id = $1",
    )
    .bind(account.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(upstream)?;
    Ok(row.map_or_else(
        || "Someone".into(),
        |r| {
            let name: String = r.try_get("name").unwrap_or_default();
            let email: Option<String> = r.try_get("email").ok().flatten();
            if name.is_empty() {
                email.unwrap_or_else(|| "Someone".into())
            } else {
                name
            }
        },
    ))
}

async fn managers(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    except: AccountId,
) -> Result<Vec<AccountId>, OneError> {
    let rows = sqlx::query(
        "SELECT account_id FROM one_memberships
         WHERE workspace_id = $1 AND role IN ('owner', 'admin') AND account_id <> $2",
    )
    .bind(workspace.to_string())
    .bind(except.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(upstream)?;
    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<String, _>("account_id").ok())
        .filter_map(|id| AccountId::from_str(&id).ok())
        .collect())
}

impl Inbox {
    /// What one event means for whom.
    async fn drafts(&self, conn: &mut PgConnection, event: &Event) -> Result<Vec<Draft>, OneError> {
        let data = &event.data;
        if event.event_type == NOTIFY_EVENT {
            let title = str_field(data, "title").unwrap_or_default().trim();
            if title.is_empty() {
                return Ok(Vec::new());
            }
            let workspace = str_field(data, "workspace_id").and_then(|w| w.parse().ok());
            let mut accounts: Vec<AccountId> = data
                .get("account_ids")
                .and_then(serde_json::Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(serde_json::Value::as_str)
                        .filter_map(|id| id.parse().ok())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(single) = str_field(data, "account_id").and_then(|id| id.parse().ok()) {
                accounts.push(single);
            }
            accounts.sort_by_key(ToString::to_string);
            accounts.dedup();
            return Ok(accounts
                .into_iter()
                .take(1000)
                .map(|account| Draft {
                    account,
                    workspace,
                    kind: str_field(data, "kind").unwrap_or("notice").to_owned(),
                    title: title.chars().take(200).collect(),
                    body: str_field(data, "body").map(|b| b.chars().take(1000).collect()),
                    href: same_site(str_field(data, "href")),
                })
                .collect());
        }

        let Some(workspace) = event
            .topic
            .strip_prefix("team:")
            .and_then(|w| WorkspaceId::from_str(w).ok())
        else {
            return Ok(Vec::new());
        };
        let subject = str_field(data, "account_id")
            .or_else(|| str_field(data, "owner"))
            .and_then(|id| AccountId::from_str(id).ok());
        let Some(subject) = subject else {
            return Ok(Vec::new());
        };
        let team = team_name(conn, workspace).await?;
        let draft = |account, kind: &str, title: String, href: &str| Draft {
            account,
            workspace: Some(workspace),
            kind: kind.to_owned(),
            title,
            body: None,
            href: Some(href.to_owned()),
        };
        Ok(match event.event_type.as_str() {
            "member.joined" => {
                let who = display_name(conn, subject).await?;
                managers(conn, workspace, subject)
                    .await?
                    .into_iter()
                    .map(|m| {
                        draft(
                            m,
                            "team.member_joined",
                            format!("{who} joined {team}"),
                            "/settings/team?tab=members",
                        )
                    })
                    .collect()
            }
            "member.role_changed" => vec![draft(
                subject,
                "team.role_changed",
                format!(
                    "Your role in {team} is now {}",
                    str_field(data, "role").unwrap_or("updated")
                ),
                "/settings/team",
            )],
            "member.removed" => vec![draft(
                subject,
                "team.member_removed",
                format!("You are no longer a member of {team}"),
                "/",
            )],
            "team.transferred" => vec![draft(
                subject,
                "team.transferred",
                format!("You now own {team}"),
                "/settings/team",
            )],
            _ => Vec::new(),
        })
    }
}

/// Writes drafts idempotently and announces each on the recipient's topic.
async fn write(tx: &mut PgConnection, event_id: &str, drafts: &[Draft]) -> Result<usize, OneError> {
    let mut written = 0;
    for d in drafts {
        let id = ulid::Ulid::new().to_string();
        let inserted = sqlx::query(
            "INSERT INTO p_notifications.items
                 (id, event_id, account_id, workspace_id, kind, title, body, href)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (event_id, account_id) DO NOTHING",
        )
        .bind(&id)
        .bind(event_id)
        .bind(d.account.to_string())
        .bind(d.workspace.map(|w| w.to_string()))
        .bind(&d.kind)
        .bind(&d.title)
        .bind(&d.body)
        .bind(&d.href)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        if inserted.rows_affected() == 1 {
            written += 1;
            OutboxWriter::append(
                tx,
                &PendingEvent::new(
                    format!("notifications:{}", d.account),
                    "notification.created",
                    serde_json::json!({ "id": id }),
                ),
            )
            .await
            .map_err(OneError::from)?;
        }
    }
    Ok(written)
}

#[async_trait]
impl EventConsumer for Inbox {
    fn name(&self) -> &'static str {
        CONSUMER
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            NOTIFY_EVENT
                | "member.joined"
                | "member.role_changed"
                | "member.removed"
                | "team.transferred"
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let mut tx = self.0.begin().await.map_err(upstream)?;
        let drafts = self.drafts(&mut tx, event).await?;
        if !drafts.is_empty() {
            write(&mut tx, &event.id.to_string(), &drafts).await?;
        }
        tx.commit().await.map_err(upstream)?;
        Ok(())
    }
}

/// What the prune removes: read inbox items after 90 days; notices after 30 days, their deliveries
/// with them (spec 038 / H17 plan §1); confirmation links of fixed addresses after 7 days.
const PRUNES: [&str; 3] = [
    "DELETE FROM p_notifications.items
      WHERE read_at IS NOT NULL AND created_at < now() - interval '90 days'",
    "DELETE FROM p_notifications.notices WHERE created_at < now() - interval '30 days'",
    "UPDATE p_notifications.email_addresses SET token_hash = NULL
      WHERE confirmed_at IS NULL AND token_hash IS NOT NULL
        AND created_at < now() - interval '7 days'",
];

struct Prune(PgPool);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        for sql in PRUNES {
            if let Err(e) = sqlx::query(sql).execute(&self.0).await {
                return JobOutcome::Retry(e.to_string());
            }
        }
        JobOutcome::Done
    }
}

// ── HTTP ────────────────────────────────────────────────────────────────────

/// `GET /v1/notifications/schema/notice.v1.json`: what a `webhook` channel's body is (spec 038 /
/// H17 decision 8), for whoever writes a receiver. Public: it describes a format, nothing of a team.
async fn notice_schema() -> Json<serde_json::Value> {
    let text = serde_json::json!({ "type": "string" });
    let id = serde_json::json!({ "type": ["string", "null"] });
    let notice = serde_json::json!({
        "type": "object",
        "required": ["id", "event_type", "category", "severity", "title", "summary", "fields",
                     "links", "workspace", "occurred_at", "dedupe_key", "group_key", "state"],
        "properties": {
            "id": text, "event_type": text, "category": text,
            "severity": { "enum": ["info", "success", "warning", "critical"] },
            "title": { "type": "string", "maxLength": 120 },
            "summary": { "type": "string", "maxLength": 500 },
            "fields": { "type": "array", "maxItems": 10, "items": { "type": "object",
                "required": ["label", "value"],
                "properties": { "label": text, "value": text } } },
            "links": { "type": "array", "maxItems": 3, "items": { "type": "object",
                "required": ["label", "url"],
                "properties": { "label": text, "url": { "type": "string", "format": "uri" } } } },
            "workspace": text, "project": id, "environment": id, "resource": id, "actor": id,
            "occurred_at": { "type": "string", "format": "date-time" },
            "dedupe_key": text, "group_key": text,
            "state": { "enum": ["open", "resolved", "none"] },
            "covers": { "type": "array", "items": text }
        }
    });
    Json(serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "ever.notice.v1",
        "title": "An Ever One notice, as a webhook channel sends it",
        "type": "object",
        "required": ["type"],
        "properties": {
            "type": { "const": "ever.notice.v1" },
            "notice": notice,
            "digest": { "type": "array", "items": notice }
        },
        "oneOf": [ { "required": ["notice"] }, { "required": ["digest"] } ]
    }))
}

fn db(e: sqlx::Error) -> ApiError {
    ApiError::from(OneError::from(DbError::sql(e)))
}

#[derive(Serialize)]
struct Item {
    id: String,
    kind: String,
    title: String,
    body: Option<String>,
    href: Option<String>,
    workspace_id: Option<String>,
    read: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    unread: bool,
    before: Option<String>,
    limit: Option<i64>,
}

async fn list(
    State(pool): State<PgPool>,
    signed_in: SignedIn,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Vec<Item>>> {
    let rows = sqlx::query(
        "SELECT id, kind, title, body, href, workspace_id, read_at, created_at
         FROM p_notifications.items
         WHERE account_id = $1 AND ($2 = false OR read_at IS NULL)
           AND ($3::text IS NULL OR id < $3)
           AND ($5::text IS NULL OR workspace_id = $5)
         ORDER BY id DESC LIMIT $4",
    )
    .bind(signed_in.account.to_string())
    .bind(q.unread)
    .bind(q.before)
    .bind(q.limit.unwrap_or(30).clamp(1, 100))
    .bind(bound(&signed_in))
    .fetch_all(&pool)
    .await
    .map_err(db)?;
    rows.iter()
        .map(|r| {
            Ok(Item {
                id: r.try_get("id")?,
                kind: r.try_get("kind")?,
                title: r.try_get("title")?,
                body: r.try_get("body")?,
                href: r.try_get("href")?,
                workspace_id: r.try_get("workspace_id")?,
                read: r.try_get::<Option<OffsetDateTime>, _>("read_at")?.is_some(),
                created_at: r.try_get("created_at")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map(Json)
        .map_err(db)
}

#[derive(Serialize)]
struct Count {
    unread: i64,
}

async fn count(State(pool): State<PgPool>, signed_in: SignedIn) -> ApiResult<Json<Count>> {
    let unread: i64 = sqlx::query(
        "SELECT count(*) AS n FROM p_notifications.items
          WHERE account_id = $1 AND read_at IS NULL AND ($2::text IS NULL OR workspace_id = $2)",
    )
    .bind(signed_in.account.to_string())
    .bind(bound(&signed_in))
    .fetch_one(&pool)
    .await
    .map_err(db)?
    .try_get("n")
    .map_err(db)?;
    Ok(Json(Count { unread }))
}

/// The one team a bound caller (an API key, a team's SSO session) sees notifications of.
fn bound(signed_in: &SignedIn) -> Option<String> {
    signed_in.principal.bound_workspace().map(|w| w.to_string())
}

async fn mark(
    pool: &PgPool,
    account: AccountId,
    id: Option<&str>,
    workspace: Option<String>,
) -> ApiResult<u64> {
    let mut tx = pool.begin().await.map_err(db)?;
    let result = sqlx::query(
        "UPDATE p_notifications.items SET read_at = now()
         WHERE account_id = $1 AND read_at IS NULL AND ($2::text IS NULL OR id = $2)
           AND ($3::text IS NULL OR workspace_id = $3)",
    )
    .bind(account.to_string())
    .bind(id)
    .bind(workspace)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if result.rows_affected() > 0 {
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("notifications:{account}"),
                "notification.read",
                serde_json::json!({ "id": id.unwrap_or("*") }),
            ),
        )
        .await
        .map_err(|e| ApiError::from(OneError::from(e)))?;
    }
    tx.commit().await.map_err(db)?;
    Ok(result.rows_affected())
}

async fn read_one(
    State(pool): State<PgPool>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    mark(&pool, signed_in.account, Some(&id), bound(&signed_in)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn read_all(State(pool): State<PgPool>, signed_in: SignedIn) -> ApiResult<Json<Count>> {
    let n = mark(&pool, signed_in.account, None, bound(&signed_in)).await?;
    Ok(Json(Count {
        unread: i64::try_from(n).unwrap_or(i64::MAX),
    }))
}

#[cfg(test)]
mod tests {
    use super::same_site;

    #[test]
    fn only_same_site_links_survive() {
        assert_eq!(
            same_site(Some("/projects/1")).as_deref(),
            Some("/projects/1")
        );
        assert_eq!(same_site(Some("//evil.example")), None);
        assert_eq!(same_site(Some("https://evil.example")), None);
        assert_eq!(same_site(None), None);
    }
}
