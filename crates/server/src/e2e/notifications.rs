//! Spec 038 / H17: routing notices to channels. Channels and rules are written with SQL here.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use ever_one_core::{Event, OneError};
use ever_one_notify_api::{EventSpec, NotifyEvents, Severity};
use ever_one_plugin_api::{BatchFailure, EventConsumer};
use ever_one_plugin_notify_fake::FakeChannel;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{App, Client, app, drain_as, join, unique};
use crate::replica::Replica;

/// Scenario 1: an H16 CPU alert reaching a Slack-shaped webhook.
#[cfg(all(feature = "plugin-observe", feature = "plugin-notify-chat"))]
mod cpu_alert_demo;
/// A team's own SMTP server, and fixed addresses only once confirmed.
#[cfg(feature = "plugin-mail-smtp")]
mod mail_override;
/// A team's channels and rules through the routes and the actions.
#[cfg(feature = "plugin-notify-chat")]
mod manage;
/// A person's own preferences, devices and digest; a team's delivery log.
#[cfg(feature = "plugin-notify-chat")]
mod personal;

pub(super) async fn team(owner: &mut Client) -> String {
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Notify {}", ulid::Ulid::new()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    team["id"].as_str().unwrap().to_owned()
}

pub(super) async fn channel(app: &App, workspace: &str, kind: &str, config: Value) -> String {
    let id = format!("nch_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_notifications.channels (id, workspace_id, kind, name, config)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&id)
    .bind(workspace)
    .bind(kind)
    .bind(format!("{kind} {id}"))
    .bind(config)
    .execute(app.inspect())
    .await
    .unwrap();
    id
}

pub(super) async fn rule(app: &App, workspace: &str, matching: Value, channels: &[&str]) {
    sqlx::query(
        "INSERT INTO p_notifications.rules (id, workspace_id, name, match, channel_ids)
         VALUES ($1, $2, 'test', $3, $4)",
    )
    .bind(format!(
        "nrl_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
    .bind(workspace)
    .bind(matching)
    .bind(channels.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>())
    .execute(app.inspect())
    .await
    .unwrap();
}

/// Runs jobs until no delivery of `workspace` is pending. Every test's drain claims from one queue,
/// so another test's may be running one of this team's deliveries when this drain finds nothing
/// left to claim.
pub(super) async fn settle(app: &App, workspace: &str) {
    for _ in 0..super::looks(100) {
        app.drain_jobs().await;
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_notifications.deliveries d
               JOIN p_notifications.notices n ON n.id = d.notice_id
              WHERE n.workspace_id = $1 AND d.status = 'pending'",
        )
        .bind(workspace)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if pending == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// A-H17-1 and A-H17-3 (part): a team event reaches the channels of the rules that take it, once
/// each: a fake channel, the owners' inbox and the owners' email. A rule for another category
/// reaches nothing (control). Processing the event again writes nothing new (decision 17).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one event's routes, then each place it landed"
)]
async fn a_team_event_reaches_the_channels_its_rules_name() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let owner_email = unique("route-owner");
    let mut owner = app.sign_in(&owner_email).await;
    let workspace = team(&mut owner).await;
    let member = join(&app, &mut owner, &unique("route-member"), "member").await;
    drop(member);
    // The join is routed before any rule exists, so only what follows the rules is delivered.
    app.drain_consumers().await;
    let routed = format!("routed-{tag}");
    let unrouted = format!("unrouted-{tag}");
    let fake = channel(&app, &workspace, "fake", json!({ "label": routed })).await;
    let control = channel(&app, &workspace, "fake", json!({ "label": unrouted })).await;
    let inbox = channel(
        &app,
        &workspace,
        "in_app",
        json!({ "recipients": { "roles": ["owner"] } }),
    )
    .await;
    let email = channel(
        &app,
        &workspace,
        "email",
        json!({ "recipients": { "roles": ["owner"] } }),
    )
    .await;
    rule(
        &app,
        &workspace,
        json!({ "events": ["member.*"] }),
        &[&fake, &inbox, &email],
    )
    .await;
    rule(
        &app,
        &workspace,
        json!({ "categories": ["billing"] }),
        &[&control],
    )
    .await;

    // Promote the member: `member.role_changed` on the team's topic.
    let (_, members) = owner
        .call(Method::GET, &format!("/v1/teams/{workspace}/members"), None)
        .await;
    let member_id = members
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "member")
        .and_then(|m| m["account_id"].as_str())
        .unwrap()
        .to_owned();
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{workspace}/members/{member_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    app.drain_consumers().await;
    settle(&app, &workspace).await;

    // The fake channel got it once, with the notice's title; the control channel nothing.
    let got = FakeChannel::shared().received_by(&routed);
    assert_eq!(got.len(), 1, "{got:#?}");
    assert_eq!(
        got[0].payload.body["title"],
        "A role in the team is now admin"
    );
    assert_eq!(got[0].payload.body["event_type"], "member.role_changed");
    assert_eq!(
        FakeChannel::shared().received_by(&unrouted),
        [] as [ever_one_plugin_notify_fake::Received; 0]
    );
    let delivered: Vec<(String, String)> = sqlx::query_as(
        "SELECT channel_id, status FROM p_notifications.deliveries d
           JOIN p_notifications.notices n ON n.id = d.notice_id
          WHERE n.workspace_id = $1 ORDER BY channel_id",
    )
    .bind(&workspace)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let mut want = vec![
        (fake.clone(), "sent".to_owned()),
        (email.clone(), "sent".to_owned()),
    ];
    want.sort();
    assert_eq!(
        delivered, want,
        "the inbox is written directly, not delivered"
    );

    // The owner's inbox and email.
    let (status, items) = owner.call(Method::GET, "/v1/notifications", None).await;
    assert_eq!(status, StatusCode::OK, "{items}");
    let routed_items: Vec<&Value> = items["items"]
        .as_array()
        .or_else(|| items.as_array())
        .unwrap()
        .iter()
        .filter(|i| {
            i["kind"] == "member.role_changed" && i["title"] == "A role in the team is now admin"
        })
        .collect();
    assert_eq!(routed_items.len(), 1, "{items}");
    let (status, mail) = owner
        .call(
            Method::GET,
            &format!("/v1/mail/captured?to={owner_email}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{mail}");
    assert!(
        mail.to_string().contains("A role in the team is now admin"),
        "{mail}"
    );

    // Processing again changes nothing.
    app.drain_consumers().await;
    settle(&app, &workspace).await;
    assert_eq!(FakeChannel::shared().received_by(&routed).len(), 1);
}

/// A local receiver of webhook notices: the headers and body of each request.
async fn receiver() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, String)>>>,
) {
    use std::sync::{Arc, Mutex};
    let got: Arc<Mutex<Vec<(axum::http::HeaderMap, String)>>> = Arc::default();
    let shared = Arc::clone(&got);
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |headers: axum::http::HeaderMap, body: String| {
            let shared = Arc::clone(&shared);
            async move {
                shared.lock().unwrap().push((headers, body));
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://127.0.0.1:{port}/hook"), got)
}

/// Decision 15: a team's default channels and rules are made once, the first time a notice is
/// routed for it, and one deleted is not made again; a `webhook` channel delivers a notice as
/// `ever.notice.v1`, signed with its own secret the Standard Webhooks way. The schema of that body
/// is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "the defaults, then one signed delivery, in order"
)]
async fn a_teams_defaults_are_made_once_and_a_webhook_notice_is_signed() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("hook-owner")).await;
    let workspace = team(&mut owner).await;
    let member = join(&app, &mut owner, &unique("hook-member"), "member").await;
    drop(member);
    app.drain_consumers().await;
    let count = |sql: &'static str| {
        let pool = app.inspect().clone();
        let workspace = workspace.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .bind(workspace)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let rules = "SELECT count(*) FROM p_notifications.rules
                  WHERE workspace_id = $1 AND created_by = 'system'";
    let channels = "SELECT count(*) FROM p_notifications.channels
                     WHERE workspace_id = $1 AND created_by = 'system'";
    assert_eq!(count(rules).await, 6, "decision 15's (a) to (f)");
    assert_eq!(count(channels).await, 6);
    sqlx::query(
        "DELETE FROM p_notifications.rules WHERE workspace_id = $1 AND builtin = 'billing'",
    )
    .bind(&workspace)
    .execute(app.inspect())
    .await
    .unwrap();

    // A webhook channel with a sealed secret, and a rule that sends the team's events to it.
    let (url, got) = receiver().await;
    let secret = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
    let hook = channel(&app, &workspace, "webhook", json!({ "url": url })).await;
    let keys = ever_one_crypto::Sealer::from_spec(super::E2E_SEAL_KEYS).unwrap();
    let sealed = ever_one_core::Sealing::seal_text(
        &keys,
        &json!({ "secret": secret }).to_string(),
        &format!("notify:{hook}"),
    )
    .unwrap();
    sqlx::query("UPDATE p_notifications.channels SET secret_sealed = $2 WHERE id = $1")
        .bind(&hook)
        .bind(sealed)
        .execute(app.inspect())
        .await
        .unwrap();
    rule(
        &app,
        &workspace,
        json!({ "events": ["member.*"] }),
        &[&hook],
    )
    .await;

    let (_, members) = owner
        .call(Method::GET, &format!("/v1/teams/{workspace}/members"), None)
        .await;
    let member_id = members
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "member")
        .and_then(|m| m["account_id"].as_str())
        .unwrap()
        .to_owned();
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{workspace}/members/{member_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    app.drain_consumers().await;
    settle(&app, &workspace).await;

    let received = got.lock().unwrap().clone();
    assert_eq!(received.len(), 1, "{received:?}");
    let (headers, body) = &received[0];
    let id = headers["webhook-id"].to_str().unwrap();
    let ts: i64 = headers["webhook-timestamp"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        headers["webhook-signature"].to_str().unwrap(),
        ever_one_plugin_webhooks::sign::signature(secret, id, ts, body).unwrap()
    );
    let sent: Value = serde_json::from_str(body).unwrap();
    assert_eq!(sent["type"], "ever.notice.v1");
    assert_eq!(sent["notice"]["event_type"], "member.role_changed");
    assert!(!body.contains(secret), "the secret never travels");
    // The defaults were not made again, so the deleted one stays deleted.
    assert_eq!(count(rules).await, 5);

    let (status, schema) = owner
        .call(Method::GET, "/v1/notifications/schema/notice.v1.json", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{schema}");
    assert_eq!(schema["$id"], "ever.notice.v1");
    let notice = &schema["properties"]["notice"];
    assert_eq!(
        notice["properties"]["covers"],
        json!({ "type": "array", "items": { "type": "string" } }),
        "spec 038: the event types a notice also stands for"
    );
    assert!(
        !notice["required"]
            .as_array()
            .is_some_and(|required| required.contains(&json!("covers"))),
        "a notice that covers nothing leaves it out"
    );
}

/// The columns of `schema` (text, JSON and arrays, as text) that hold `needle`, as `table.column`.
async fn columns_holding(pool: &sqlx::PgPool, schema: &str, needle: &str) -> Vec<String> {
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text FROM information_schema.columns
          WHERE table_schema = $1
            AND data_type IN ('text', 'character varying', 'jsonb', 'json', 'ARRAY')",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .unwrap();
    let mut found = Vec::new();
    for (table, column) in columns {
        let held: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM \"{schema}\".\"{table}\"
                             WHERE \"{column}\"::text LIKE '%' || $1 || '%')"
        )))
        .bind(needle)
        .fetch_one(pool)
        .await
        .unwrap();
        if held {
            found.push(format!("{table}.{column}"));
        }
    }
    found
}

/// A-H17-6: a channel's credential is sealed at rest. It is split from the configuration by the
/// kind's secret fields and sealed under the channel's AAD; after a notice is routed and delivered
/// through the channel, no column of the plugin's schema, the job queue or the outbox holds it, and
/// a read shows it only as `…last4`. Control: the same scan finds it in a plain column.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one sealed channel, one delivery, then every place it could leak"
)]
async fn a_channels_credential_is_sealed_at_rest_and_read_masked() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let planted = format!("planted-credential-{tag}");
    let mut owner = app.sign_in(&unique("sealed-owner")).await;
    let workspace = team(&mut owner).await;
    let member = join(&app, &mut owner, &unique("sealed-member"), "member").await;
    drop(member);
    app.drain_consumers().await;

    // The input as an action will take it: the fake's `token` is its secret field.
    let label = format!("sealed-{tag}");
    let split = ever_one_plugin_notifications::secrets::split(
        &FakeChannel::shared(),
        &json!({ "label": label, "token": planted }),
    )
    .unwrap();
    assert!(!split.config.to_string().contains(&planted));
    let fake = channel(&app, &workspace, "fake", split.config.clone()).await;
    let keys = ever_one_crypto::Sealer::from_spec(super::E2E_SEAL_KEYS).unwrap();
    let mut conn = app.inspect().acquire().await.unwrap();
    ever_one_plugin_notifications::secrets::store(&mut conn, &keys, &fake, &split.secrets)
        .await
        .unwrap();
    drop(conn);
    rule(
        &app,
        &workspace,
        json!({ "events": ["member.*"] }),
        &[&fake],
    )
    .await;

    let (_, members) = owner
        .call(Method::GET, &format!("/v1/teams/{workspace}/members"), None)
        .await;
    let member_id = members
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "member")
        .and_then(|m| m["account_id"].as_str())
        .unwrap()
        .to_owned();
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{workspace}/members/{member_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    app.drain_consumers().await;
    settle(&app, &workspace).await;
    assert_eq!(
        FakeChannel::shared().received_by(&label).len(),
        1,
        "the channel was sent to, its secret opened"
    );

    // At rest: nowhere in the plugin's schema, the jobs or the outbox.
    let pool = app.inspect();
    assert_eq!(
        columns_holding(pool, "p_notifications", &planted).await,
        Vec::<String>::new()
    );
    for (sql, what) in [
        (
            "SELECT EXISTS (SELECT 1 FROM one_job WHERE payload::text LIKE '%' || $1 || '%')",
            "jobs",
        ),
        (
            "SELECT EXISTS (SELECT 1 FROM one_outbox WHERE data::text LIKE '%' || $1 || '%')",
            "outbox",
        ),
    ] {
        let held: bool = sqlx::query_scalar(sql)
            .bind(&planted)
            .fetch_one(pool)
            .await
            .unwrap();
        assert!(!held, "the {what} hold the credential");
    }
    let sealed: String =
        sqlx::query_scalar("SELECT secret_sealed FROM p_notifications.channels WHERE id = $1")
            .bind(&fake)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!sealed.contains(&planted));

    // A read answers it masked.
    let shown = ever_one_plugin_notifications::secrets::masked_of(pool, &keys, &fake)
        .await
        .unwrap();
    assert_eq!(
        shown,
        json!({ "token": format!("…{}", &tag[tag.len() - 4..]) })
    );

    // Control: the scan finds a credential written in a plain column.
    let control = format!("e2e_scan_{tag}");
    for sql in [
        format!("CREATE SCHEMA \"{control}\""),
        format!("CREATE TABLE \"{control}\".plain (secret text)"),
        format!("INSERT INTO \"{control}\".plain VALUES ('{planted}')"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .unwrap();
    }
    let found = columns_holding(pool, &control, &planted).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA \"{control}\" CASCADE"
    )))
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(found, vec!["plain.secret".to_owned()]);
}

// ── Delivery robustness ─────────────────────────────────────────────────────────────────────────

/// Writes `count` notices for `workspace` and a pending delivery of each to `channel`, with its
/// `notify.deliver` job, as the router would. Returns the deliveries' ids, oldest first.
async fn deliveries_to(app: &App, workspace: &str, channel: &str, count: usize) -> Vec<String> {
    let mut ids = Vec::new();
    for _ in 0..count {
        ids.push(delivery_to(app, workspace, channel, false).await);
    }
    ids
}

/// One of [`deliveries_to`]'s. Its job is queued already `claimed` by a worker when that is asked:
/// claimed afterwards, it might have been taken first by another test's drain.
async fn delivery_to(app: &App, workspace: &str, channel: &str, claimed: bool) -> String {
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut notice = ever_one_notify_api::conformance::samples().remove(3);
    notice.id = format!("ntc_{tag}");
    notice.workspace = workspace.to_owned();
    // Each its own subject: neither a repeat nor in a group of another.
    notice.dedupe_key = format!("{workspace}:test:{tag}");
    notice.group_key = format!("{workspace}:test:{tag}");
    let delivery = format!("ndl_{tag}");
    let mut tx = app.inspect().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO p_notifications.notices
             (id, workspace_id, event_type, category, severity, subject, body, dedupe_key,
              group_key, state, occurred_at)
         VALUES ($1, $2, $3, $4, 'critical', '{}', $5, $6, $7, 'none', now())",
    )
    .bind(&notice.id)
    .bind(workspace)
    .bind(&notice.event_type)
    .bind(&notice.category)
    .bind(serde_json::to_value(&notice).unwrap())
    .bind(&notice.dedupe_key)
    .bind(&notice.group_key)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO p_notifications.deliveries (id, notice_id, channel_id, workspace_id)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(&delivery)
    .bind(&notice.id)
    .bind(channel)
    .bind(workspace)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO one_job (kind, payload, claimed_at, attempts)
         VALUES ('notify.deliver', $1, CASE WHEN $2 THEN now() END, CASE WHEN $2 THEN 1 ELSE 0 END)",
    )
    .bind(json!({ "delivery": delivery }))
    .bind(claimed)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    delivery
}

/// Makes every queued job of `kind` whose payload's `field` is `value` due now: the fake clock
/// for a job queued for later.
async fn due_now(app: &App, kind: &str, field: &str, value: &str) {
    sqlx::query(
        "UPDATE one_job SET run_at = now()
          WHERE kind = $1 AND payload ->> $2 = $3 AND completed_at IS NULL AND parked_at IS NULL",
    )
    .bind(kind)
    .bind(field)
    .bind(value)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// Makes every queued job of `kind` whose payload's `field` is `value` due now ([`due_now`]), then
/// runs jobs.
async fn run_now(app: &App, kind: &str, field: &str, value: &str) {
    due_now(app, kind, field, value).await;
    finish(app, kind, &json!({ field: value })).await;
}

/// Runs jobs until no job of `kind` whose payload holds `holds` is due and unfinished. Every test's
/// drain claims from one queue: another test's drain may be running this test's job when this one
/// finds nothing left to claim, so a drain alone can return before the job has ended. A job queued
/// to run under 2 s after it was queued counts as due: a send put off for its channel's token
/// (decision 19) comes back in under a second and is no attempt, while a retry is queued 5 s or
/// more ahead and is waited for only once it is due.
async fn finish(app: &App, kind: &str, holds: &Value) {
    for _ in 0..super::looks(100) {
        app.drain_jobs().await;
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM one_job
                             WHERE kind = $1 AND payload @> $2 AND completed_at IS NULL
                               AND parked_at IS NULL
                               AND (run_at IS NULL OR run_at <= now()
                                    OR run_at < created_at + interval '2 seconds'))",
        )
        .bind(kind)
        .bind(holds)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if !open {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("a `{kind}` job holding {holds} was still unfinished at the end");
}

async fn delivery_state(app: &App, delivery: &str) -> (String, i32, Option<String>, bool) {
    sqlx::query_as(
        "SELECT status, attempts, last_error,
                EXISTS (SELECT 1 FROM one_job j
                         WHERE j.kind = 'notify.deliver' AND j.payload ->> 'delivery' = d.id
                           AND j.completed_at IS NULL
                           AND j.run_at >= j.created_at + interval '4 seconds')
           FROM p_notifications.deliveries d WHERE d.id = $1",
    )
    .bind(delivery)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// Decision 18 and 20: a service that keeps answering 503 is tried seven times on the schedule
/// (each later attempt queued for its time, the fake clock moving it to now), then the delivery is
/// failed with the reason, and the channel stays active (a 503 says nothing about it). A replay
/// queues it again from its first attempt, and once the service answers it is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_service_is_retried_on_the_schedule_then_replayed() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut owner = app.sign_in(&unique("retry-owner")).await;
    let workspace = team(&mut owner).await;
    let label = format!("retry-{tag}");
    let fake = channel(
        &app,
        &workspace,
        "fake",
        json!({ "label": label, "fault": "unavailable" }),
    )
    .await;
    // The next attempt is due five seconds after one at the soonest, so a step that took longer
    // than four may have run it too.
    let exact = |since: std::time::Instant| since.elapsed() < std::time::Duration::from_secs(4);
    let began = std::time::Instant::now();
    let delivery = deliveries_to(&app, &workspace, &fake, 1).await.remove(0);
    finish(&app, "notify.deliver", &json!({ "delivery": delivery })).await;
    let (status, attempts, error, later) = delivery_state(&app, &delivery).await;
    if exact(began) {
        assert_eq!((attempts, later), (1, true));
    }
    assert_eq!(status, "pending");
    assert!(error.is_some_and(|e| e.contains("503")));
    for want in 2..=7 {
        let began = std::time::Instant::now();
        run_now(&app, "notify.deliver", "delivery", &delivery).await;
        let (status, attempts, ..) = delivery_state(&app, &delivery).await;
        assert!(
            attempts == want || (attempts > want && !exact(began)),
            "{attempts} attempts, not {want}"
        );
        assert_eq!(status, if attempts == 7 { "failed" } else { "pending" });
    }
    assert_eq!(FakeChannel::shared().received_by(&label).len(), 7);
    let state: String =
        sqlx::query_scalar("SELECT state FROM p_notifications.channels WHERE id = $1")
            .bind(&fake)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(state, "active");
    // Nothing is queued once it failed.
    run_now(&app, "notify.deliver", "delivery", &delivery).await;
    assert_eq!(FakeChannel::shared().received_by(&label).len(), 7);

    // The service recovers; a replay sends it.
    sqlx::query("UPDATE p_notifications.channels SET config = $2 WHERE id = $1")
        .bind(&fake)
        .bind(json!({ "label": label }))
        .execute(app.inspect())
        .await
        .unwrap();
    let pool = app.inspect().clone();
    assert!(
        ever_one_plugin_notifications::replay(&pool, &delivery)
            .await
            .unwrap()
    );
    assert!(
        !ever_one_plugin_notifications::replay(&pool, "ndl_missing")
            .await
            .unwrap(),
        "control: nothing to replay"
    );
    finish(&app, "notify.deliver", &json!({ "delivery": delivery })).await;
    let (status, attempts, ..) = delivery_state(&app, &delivery).await;
    assert_eq!((status.as_str(), attempts), ("sent", 1));
    let got = FakeChannel::shared().received_by(&label);
    assert_eq!(got.len(), 8);
    assert!(
        got.iter().all(|r| r.key == delivery),
        "one idempotency key throughout"
    );
}

/// A-H17-10: a worker that claimed a delivery's job and stopped mid-attempt loses nothing: its
/// claim grows stale, the job runs again with the same idempotency key, and the delivery is sent
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_stopped_mid_delivery_loses_nothing() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut owner = app.sign_in(&unique("crash-owner")).await;
    let workspace = team(&mut owner).await;
    let label = format!("crash-{tag}");
    let fake = channel(&app, &workspace, "fake", json!({ "label": label })).await;
    // A worker claimed it, then stopped: no completion, no outcome recorded.
    let delivery = delivery_to(&app, &workspace, &fake, true).await;
    app.drain_jobs().await;
    assert_eq!(
        delivery_state(&app, &delivery).await.0,
        "pending",
        "control: a live claim is not taken over"
    );
    sqlx::query(
        "UPDATE one_job SET claimed_at = now() - interval '10 minutes'
          WHERE kind = 'notify.deliver' AND payload ->> 'delivery' = $1",
    )
    .bind(&delivery)
    .execute(app.inspect())
    .await
    .unwrap();
    finish(&app, "notify.deliver", &json!({ "delivery": delivery })).await;
    assert_eq!(delivery_state(&app, &delivery).await.0, "sent");
    let got = FakeChannel::shared().received_by(&label);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].key, delivery);
}

/// Decision 19: past the 20th delivery to one channel within a minute, the rest are grouped, and
/// one message listing them (the kind's digest) goes when the minute ends. The token bucket paces
/// the twenty (5 a second for the fake).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_past_twenty_goes_out_as_one_summary() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut owner = app.sign_in(&unique("burst-owner")).await;
    let workspace = team(&mut owner).await;
    let label = format!("burst-{tag}");
    let fake = channel(&app, &workspace, "fake", json!({ "label": label })).await;
    // Timed from before the deliveries are made: a parallel test's drain may send some at once.
    let started = std::time::Instant::now();
    let ids = deliveries_to(&app, &workspace, &fake, 25).await;
    settle(&app, &workspace).await;
    let statuses: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM p_notifications.deliveries WHERE channel_id = $1
          ORDER BY created_at, id",
    )
    .bind(&fake)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let count = |s: &str| statuses.iter().filter(|(_, status)| status == s).count();
    assert_eq!((count("sent"), count("grouped")), (20, 5), "{statuses:?}");
    // The bucket holds 5 and refills 5 a second: the 15 after the first 5 take 3 s.
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(2),
        "twenty at 5 a second take time: {:?}",
        started.elapsed()
    );
    let grouped: Vec<&str> = statuses
        .iter()
        .filter(|(_, s)| s == "grouped")
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(
        grouped,
        ids[20..].iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!(FakeChannel::shared().received_by(&label).len(), 20);

    run_now(&app, "notify.burst", "channel", &fake).await;
    let got = FakeChannel::shared().received_by(&label);
    assert_eq!(got.len(), 21);
    let summary = &got[20];
    assert_eq!(summary.payload.body["digest"].as_array().unwrap().len(), 5);
    let summarized: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_notifications.deliveries
          WHERE channel_id = $1 AND summarized_at IS NOT NULL",
    )
    .bind(&fake)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(summarized, 5);
    // Running the summary again sends nothing new.
    run_now(&app, "notify.burst", "channel", &fake).await;
    assert_eq!(FakeChannel::shared().received_by(&label).len(), 21);
}

/// A-H17-9: a gone destination makes the channel failing at once; failing for 5 days (the fake
/// clock), the hourly check disables it with its reason, says so on the team's topic, and tells the
/// owner in the inbox and by email. A delivery to it afterwards is suppressed. Control: a channel
/// failing for 4 days stays failing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "the failure, the check, then each place it shows"
)]
async fn a_channel_failing_five_days_is_disabled_and_the_owners_are_told() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let owner_email = unique("disable-owner");
    let mut owner = app.sign_in(&owner_email).await;
    let workspace = team(&mut owner).await;
    let label = format!("gone-{tag}");
    let gone = channel(
        &app,
        &workspace,
        "fake",
        json!({ "label": label, "fault": "gone" }),
    )
    .await;
    let young = channel(
        &app,
        &workspace,
        "fake",
        json!({ "label": format!("young-{tag}"), "fault": "gone" }),
    )
    .await;
    let first = deliveries_to(&app, &workspace, &gone, 1).await.remove(0);
    let control = deliveries_to(&app, &workspace, &young, 1).await.remove(0);
    settle(&app, &workspace).await;
    let (status, attempts, ..) = delivery_state(&app, &first).await;
    assert_eq!(
        (status.as_str(), attempts),
        ("failed", 1),
        "gone stops at once"
    );
    assert_eq!(delivery_state(&app, &control).await.0, "failed");
    for (id, days) in [(&gone, 6), (&young, 4)] {
        sqlx::query(
            "UPDATE p_notifications.channels
                SET failing_since = now() - make_interval(days => $2) WHERE id = $1 AND state = 'failing'",
        )
        .bind(id)
        .bind(days)
        .execute(app.inspect())
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO one_job (kind, payload) VALUES ('notifications.channels.check', '{}')",
    )
    .execute(app.inspect())
    .await
    .unwrap();
    finish(&app, "notifications.channels.check", &json!({})).await;
    let channels: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, state, disabled_reason FROM p_notifications.channels
          WHERE id = ANY($1) ORDER BY id",
    )
    .bind(vec![gone.clone(), young.clone()])
    .fetch_all(app.inspect())
    .await
    .unwrap();
    for (id, state, reason) in &channels {
        if *id == gone {
            assert_eq!(
                (state.as_str(), reason.as_deref()),
                ("disabled", Some("failing for 5 days"))
            );
        } else {
            assert_eq!(state, "failing", "control: 4 days is not 5");
        }
    }

    let event: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox
          WHERE topic = $1 AND event_type = 'notifications.channel_disabled'
            AND data ->> 'channel_id' = $2",
    )
    .bind(format!("team:{workspace}"))
    .bind(&gone)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(event, 1);
    let (status, items) = owner.call(Method::GET, "/v1/notifications", None).await;
    assert_eq!(status, StatusCode::OK, "{items}");
    assert!(
        items.to_string().contains("was turned off"),
        "the owner's inbox: {items}"
    );
    // The mail is a job of its own: wait for it (another test's drain may be sending it).
    let mut mail = Value::Null;
    for _ in 0..super::looks(100) {
        app.drain_jobs().await;
        let (status, got) = owner
            .call(
                Method::GET,
                &format!("/v1/mail/captured?to={owner_email}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{got}");
        mail = got;
        if mail.to_string().contains("was turned off") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(mail.to_string().contains("was turned off"), "{mail}");

    // Afterwards: suppressed, never sent.
    let before = FakeChannel::shared().received_by(&label).len();
    let later = deliveries_to(&app, &workspace, &gone, 1).await.remove(0);
    settle(&app, &workspace).await;
    assert_eq!(delivery_state(&app, &later).await.0, "suppressed");
    assert_eq!(FakeChannel::shared().received_by(&label).len(), before);
}

// ── Noise control ───────────────────────────────────────────────────────────────────────────────

/// A time `days` ago, as text, for [`happened`].
async fn days_ago(app: &App, days: i32) -> String {
    sqlx::query_scalar("SELECT (now() - make_interval(days => $1))::text")
        .bind(days)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// Appends `event_type` with `data` on the team's topic, as if it happened `secs` after `base`
/// (noise control's clock is the event's time). Returns its notice's id.
async fn happened(
    app: &App,
    workspace: &str,
    event_type: &str,
    mut data: Value,
    base: &str,
    secs: i64,
) -> String {
    let topic = format!("team:{workspace}");
    let id = ulid::Ulid::new().to_string();
    data["workspace_id"] = json!(workspace);
    let mut tx = app.inspect().begin().await.unwrap();
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO one_topic_seq (topic, last_seq) VALUES ($1, 1)
         ON CONFLICT (topic) DO UPDATE SET last_seq = one_topic_seq.last_seq + 1
         RETURNING last_seq",
    )
    .bind(&topic)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO one_outbox (id, topic, seq, event_type, data, created_at)
         VALUES ($1, $2, $3, $4, $5, $6::timestamptz + make_interval(secs => $7))",
    )
    .bind(&id)
    .bind(&topic)
    .bind(seq)
    .bind(event_type)
    .bind(data)
    .bind(base)
    .bind(secs)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    format!("ntc_{id}")
}

/// What the fake channel `label` received: each message's title, or `digest of N`.
fn titles(label: &str) -> Vec<String> {
    FakeChannel::shared()
        .received_by(label)
        .iter()
        .map(|r| {
            r.payload.body["digest"].as_array().map_or_else(
                || {
                    r.payload.body["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                },
                |items| format!("digest of {}", items.len()),
            )
        })
        .collect()
}

/// The delivery of `notice` to `channel`: its status and why it was held.
async fn delivery_of(app: &App, notice: &str, channel: &str) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT status, suppressed_reason FROM p_notifications.deliveries
          WHERE notice_id = $1 AND channel_id = $2",
    )
    .bind(notice)
    .bind(channel)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// A new team with a fake channel taking its every `fake.*` event: the team, the channel, and
/// the channel's label.
async fn noisy(app: &App, tag: &str, name: &str) -> (String, String, String) {
    let mut owner = app.sign_in(&unique(name)).await;
    let workspace = team(&mut owner).await;
    let label = format!("{name}-{tag}");
    let fake = channel(app, &workspace, "fake", json!({ "label": label })).await;
    rule(app, &workspace, json!({ "events": ["fake.*"] }), &[&fake]).await;
    (workspace, fake, label)
}

/// A-H17-7, decision 21 (scenario 5): a condition that keeps recurring is sent once, then once a
/// repeat interval (24 h) has passed; its resolution goes once; it opening again after that is a
/// new incident. Acknowledged, it is not repeated however long it lasts, and its resolution
/// still goes. Each held notice is in the delivery log with why. Another subject is its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recurring_condition_repeats_once_an_interval_and_resolves_once() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let (workspace, fake, label) = noisy(&app, &tag, "repeat").await;
    let base = days_ago(&app, 4).await;
    let db = json!({ "subject": "db-1" });
    let h = 3600;
    let mut notices = Vec::new();
    for (event, at) in [
        ("fake.down", 0),
        ("fake.down", h),
        ("fake.down", 25 * h),
        ("fake.up", 26 * h),
        ("fake.up", 26 * h + 300),
        ("fake.down", 27 * h),
    ] {
        notices.push(happened(&app, &workspace, event, db.clone(), &base, at).await);
    }
    let other = json!({ "subject": "db-2" });
    let other = happened(&app, &workspace, "fake.down", other, &base, 2 * h).await;
    app.drain_consumer("notifications.router").await;
    // Acknowledged: its repeat a day later is held; its resolution goes.
    let ack = json!({ "event_type": "fake.down", "subject": "db-1" });
    happened(&app, &workspace, "notify.acknowledged", ack, &base, 28 * h).await;
    notices.push(happened(&app, &workspace, "fake.down", db.clone(), &base, 52 * h).await);
    notices.push(happened(&app, &workspace, "fake.up", db.clone(), &base, 53 * h).await);
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;

    let mut log = Vec::new();
    for notice in &notices {
        log.push(delivery_of(&app, notice, &fake).await);
    }
    let held = |why: &str| ("suppressed".to_owned(), Some(why.to_owned()));
    let sent = ("sent".to_owned(), None);
    assert_eq!(
        log,
        vec![
            sent.clone(),
            held("a repeat within the repeat interval"),
            sent.clone(),
            sent.clone(),
            held("the resolution was already sent"),
            sent.clone(),
            held("the condition is acknowledged"),
            sent.clone(),
        ]
    );
    assert_eq!(delivery_of(&app, &other, &fake).await, sent);
    let mut got = titles(&label);
    got.sort();
    assert_eq!(
        got,
        [
            "db-1 is down",
            "db-1 is down",
            "db-1 is down",
            "db-1 is up",
            "db-1 is up",
            "db-2 is down",
        ]
    );
}

/// A-H17-7, decision 23: a subject toggling every 2 minutes is sent for its first five changes;
/// the fifth starts the silence and each change meanwhile extends it. Stable for 15 minutes, it
/// is reported once in the state it settled in (`notify.settle`).
///
/// Its changes are the last quarter of an hour's, so that the silence is still on when they are
/// routed. One already over would be ended by the first drain of another test that comes between
/// two passes of the router, and the changes routed after it would go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flapping_subject_goes_silent_until_it_is_stable() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let (workspace, fake, label) = noisy(&app, &tag, "flap").await;
    let base = days_ago(&app, 0).await;
    let web = json!({ "subject": "web-1" });
    let mut notices = Vec::new();
    for n in 0..8_i64 {
        let event = if n % 2 == 0 { "fake.down" } else { "fake.up" };
        let secs = 120 * (n - 7);
        notices.push(happened(&app, &workspace, event, web.clone(), &base, secs).await);
    }
    let log = || async {
        let mut log = Vec::new();
        for notice in &notices {
            log.push(delivery_of(&app, notice, &fake).await.0);
        }
        log
    };
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;
    let mut want = ["sent"; 8];
    want[5..].fill("suppressed");
    assert_eq!(log().await, want, "silent after the fifth change");
    // The fake clock: it has been stable for 15 minutes.
    sqlx::query("UPDATE p_notifications.throttle SET flapping_until = now() WHERE channel_id = $1")
        .bind(&fake)
        .execute(app.inspect())
        .await
        .unwrap();
    run_now(&app, "notify.settle", "channel", &fake).await;
    settle(&app, &workspace).await;
    want[7] = "sent";
    assert_eq!(
        log().await,
        want,
        "the settled state (up) went once the silence ended"
    );
    let settled: Option<String> =
        sqlx::query_scalar("SELECT last_state FROM p_notifications.throttle WHERE channel_id = $1")
            .bind(&fake)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(settled.as_deref(), Some("resolved"));
    assert_eq!(titles(&label).len(), 6);
}

/// A-H17-7, decision 22 (scenario 5): twelve subjects of one kind within a minute: the first goes
/// at once, the other eleven in one message listing them when the minute ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notices_of_one_kind_within_a_minute_go_as_one_message() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let (workspace, fake, label) = noisy(&app, &tag, "group").await;
    let base = days_ago(&app, 0).await;
    for n in 0..12_i64 {
        let node = json!({ "subject": format!("node-{n}") });
        happened(&app, &workspace, "fake.notice", node, &base, n).await;
    }
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;
    let statuses: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, group_due_at::text FROM p_notifications.deliveries WHERE channel_id = $1
          ORDER BY id",
    )
    .bind(&fake)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let grouped: Vec<_> = statuses.iter().filter(|(s, _)| s == "grouped").collect();
    assert_eq!((statuses.len(), grouped.len()), (12, 11), "{statuses:?}");
    let windows: std::collections::BTreeSet<_> = grouped.iter().map(|(_, due)| due).collect();
    assert_eq!(windows.len(), 1, "one window: {statuses:?}");
    assert_eq!(titles(&label), ["node-0 needs a look"]);
    run_now(&app, "notify.group", "channel", &fake).await;
    assert_eq!(titles(&label), ["node-0 needs a look", "digest of 11"]);
    // Running it again sends nothing new.
    run_now(&app, "notify.group", "channel", &fake).await;
    assert_eq!(titles(&label).len(), 2);
}

/// A backlog routed late: a notice that joins a window after that window's message went is not
/// lost, but goes in another message for the window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notice_routed_after_its_windows_message_went_goes_in_another() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let (workspace, fake, label) = noisy(&app, &tag, "late").await;
    let base = days_ago(&app, 0).await;
    // Five minutes ago: the window node-1 opens ended four minutes ago, so its message goes now.
    for n in 0..2_i64 {
        let node = json!({ "subject": format!("node-{n}") });
        happened(&app, &workspace, "fake.notice", node, &base, n - 300).await;
    }
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;
    // A late window's message goes at the end of the 5-second slot it was joined in (not sooner:
    // a delivery joining in that slot counts on it).
    let sent = |n: usize| {
        let (app, label) = (&app, &label);
        async move {
            for _ in 0..super::looks(100) {
                app.drain_jobs().await;
                if titles(label).len() >= n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    };
    sent(2).await;
    let mut got = titles(&label);
    got.sort();
    assert_eq!(got, ["digest of 1", "node-0 needs a look"]);
    // node-2 happened within that window, and is routed only now.
    let node = json!({ "subject": "node-2" });
    happened(&app, &workspace, "fake.notice", node, &base, -298).await;
    app.drain_consumer("notifications.router").await;
    sent(3).await;
    let mut got = titles(&label);
    got.sort();
    assert_eq!(got, ["digest of 1", "digest of 1", "node-0 needs a look"]);
    let unsent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_notifications.deliveries
          WHERE channel_id = $1 AND status = 'grouped' AND summarized_at IS NULL",
    )
    .bind(&fake)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(unsent, 0);
}

/// A summary lists at most 500 grouped deliveries, and the job runs again for the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_summary_past_five_hundred_goes_on_in_another() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut owner = app.sign_in(&unique("many-owner")).await;
    let workspace = team(&mut owner).await;
    let label = format!("many-{tag}");
    let fake = channel(&app, &workspace, "fake", json!({ "label": label })).await;
    let sample = ever_one_notify_api::conformance::samples().remove(3);
    let body = serde_json::to_value(sample).unwrap();
    sqlx::query(
        "WITH n AS (
            INSERT INTO p_notifications.notices
                 (id, workspace_id, event_type, category, severity, subject, body, dedupe_key,
                  group_key, state, occurred_at)
            SELECT 'ntc_' || $1 || '_' || i, $2, 'deployment.failed', 'deployments', 'critical',
                   '{}', $3, 'k' || i, 'g' || i, 'none', now()
              FROM generate_series(1, 501) AS i
            RETURNING id)
         INSERT INTO p_notifications.deliveries (id, notice_id, channel_id, workspace_id, status)
         SELECT 'ndl_' || substr(n.id, 5), n.id, $4, $2, 'grouped' FROM n",
    )
    .bind(&tag)
    .bind(&workspace)
    .bind(body)
    .bind(&fake)
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query("INSERT INTO one_job (kind, payload) VALUES ('notify.burst', $1)")
        .bind(json!({ "channel": fake }))
        .execute(app.inspect())
        .await
        .unwrap();
    for _ in 0..super::looks(100) {
        app.drain_jobs().await;
        if titles(&label).len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(titles(&label), ["digest of 500", "digest of 1"]);
}

// ── Digests and quiet hours ────────────────────────────────────────────────────────────────────

/// The digest items of `channel`: (account, due as UTC text), by due.
async fn items_of(app: &App, channel: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT account_id, to_char(due_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI')
           FROM p_notifications.digest_items WHERE channel_id = $1 ORDER BY due_at, account_id",
    )
    .bind(channel)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The last Sunday of `month` (one of 31 days): when Berlin's clocks change.
fn last_sunday(year: i32, month: time::Month) -> time::Date {
    let end = time::Date::from_calendar_date(year, month, 31).unwrap();
    end - time::Duration::days(i64::from(end.weekday().number_days_from_sunday()))
}

/// A-H17-8, scenario 3: quiet hours 22:00 to 07:00 Europe/Berlin, on a person (for their email)
/// and on a team channel. On the night the clock goes forward, a warning at 23:00 waits for the
/// 07:00 catch-up (05:00 UTC, summer time) and a critical at 23:30 goes at once. A daily digest
/// at 08:00 local is at 07:00 UTC on the first morning of winter time.
///
/// The nights are next year's, so that no digest is due before the test says so. One due in the
/// past is the first job of the queue every test's drain claims from: another test's sent it, and
/// removed what it held, before this one had looked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one night's notices, then each place they landed"
)]
async fn quiet_hours_hold_until_their_local_end_and_criticals_pass() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let owner_email = unique("quiet-owner");
    let mut owner = app.sign_in(&owner_email).await;
    let workspace = team(&mut owner).await;
    let me: String = sqlx::query_scalar(
        "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
    )
    .bind(&workspace)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO p_notifications.preferences (account_id, quiet_hours, timezone, digest)
         VALUES ($1, $2, 'Europe/Berlin', '{\"cadence\": \"daily\", \"at\": \"08:00\"}')",
    )
    .bind(&me)
    .bind(json!({ "start": "22:00", "end": "07:00" }))
    .execute(app.inspect())
    .await
    .unwrap();
    let label = format!("quiet-{tag}");
    let fake = channel(&app, &workspace, "fake", json!({ "label": label })).await;
    sqlx::query("UPDATE p_notifications.channels SET quiet_hours = $2 WHERE id = $1")
        .bind(&fake)
        .bind(json!({ "start": "22:00", "end": "07:00", "timezone": "Europe/Berlin" }))
        .execute(app.inspect())
        .await
        .unwrap();
    let email = channel(
        &app,
        &workspace,
        "email",
        json!({ "recipients": { "roles": ["owner"] } }),
    )
    .await;
    rule(
        &app,
        &workspace,
        json!({ "events": ["fake.*"] }),
        &[&fake, &email],
    )
    .await;
    let daily_label = format!("daily-{tag}");
    let daily = channel(&app, &workspace, "fake", json!({ "label": daily_label })).await;
    sqlx::query("UPDATE p_notifications.channels SET digest = $2 WHERE id = $1")
        .bind(&daily)
        .bind(json!({ "cadence": "daily", "at": "08:00", "timezone": "Europe/Berlin" }))
        .execute(app.inspect())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO p_notifications.rules (id, workspace_id, name, match, channel_ids, delivery)
         VALUES ($1, $2, 'daily', $3, $4, 'digest')",
    )
    .bind(format!("nrl_{tag}"))
    .bind(&workspace)
    .bind(json!({ "events": ["fake.notice"] }))
    .bind(vec![daily.clone()])
    .execute(app.inspect())
    .await
    .unwrap();

    let next_year = time::OffsetDateTime::now_utc().year() + 1;
    // The Sundays the clock goes forward and back.
    let spring = last_sunday(next_year, time::Month::March);
    let autumn = last_sunday(next_year, time::Month::October);
    let night = format!("{} 22:00:00+00", spring.previous_day().unwrap());
    let warning = json!({ "subject": "disk-1" });
    let warned = happened(&app, &workspace, "fake.notice", warning, &night, 0).await;
    let critical = json!({ "subject": "web-1" });
    happened(&app, &workspace, "fake.down", critical, &night, 1800).await;
    let warning = json!({ "subject": "disk-2" });
    let morning = format!("{} 07:00:00+00", autumn.previous_day().unwrap());
    happened(&app, &workspace, "fake.notice", warning, &morning, 0).await;
    app.drain_consumer("notifications.router").await;

    // The warning waits until 07:00 summer time, for the channel and for the person.
    assert_eq!(
        items_of(&app, &fake).await,
        [(String::new(), format!("{spring} 05:00"))]
    );
    assert_eq!(
        items_of(&app, &email).await[0],
        (me.clone(), format!("{spring} 05:00"))
    );
    assert_eq!(delivery_of(&app, &warned, &fake).await.0, "held");
    // The daily digest: 08:00 on the March warning's next morning, and on the autumn one's, the
    // first of winter time.
    assert_eq!(
        items_of(&app, &daily).await,
        [
            (String::new(), format!("{spring} 06:00")),
            (String::new(), format!("{autumn} 07:00")),
        ]
    );

    // Every digest is due (the fake clock): they go, and the critical went at once. Two workers
    // first: the daily channel's two due digests may run together, and still list each notice once.
    for digest in [&fake, &email, &daily] {
        due_now(&app, "notify.digest", "channel", digest).await;
    }
    tokio::join!(app.drain_jobs(), app.drain_jobs());
    settle(&app, &workspace).await;
    for digest in [&fake, &email, &daily] {
        finish(&app, "notify.digest", &json!({ "channel": digest })).await;
    }
    let mut got = titles(&label);
    got.sort();
    // The autumn warning was outside quiet hours: it went at once.
    assert_eq!(got, ["digest of 1", "disk-2 needs a look", "web-1 is down"]);
    assert_eq!(delivery_of(&app, &warned, &fake).await.0, "sent");
    let listed: usize = FakeChannel::shared()
        .received_by(&daily_label)
        .iter()
        .filter_map(|r| r.payload.body["digest"].as_array().map(Vec::len))
        .sum();
    assert_eq!(listed, 2, "both notices went in the daily digests");
    assert_eq!(items_of(&app, &fake).await, [] as [(String, String); 0]);
    assert_eq!(items_of(&app, &email).await, [] as [(String, String); 0]);
    // The mails are jobs of their own: wait for them (another test's drain may be sending them).
    let wants = [
        "[Critical] web-1 is down",
        "Your digest: 1 notices",
        "disk-1 needs a look",
    ];
    let mut mail = String::new();
    for _ in 0..super::looks(100) {
        app.drain_jobs().await;
        let (status, got) = owner
            .call(
                Method::GET,
                &format!("/v1/mail/captured?to={owner_email}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{got}");
        mail = got.to_string();
        if wants.iter().all(|want| mail.contains(want)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    for want in wants {
        assert!(mail.contains(want), "{want}: {mail}");
    }
}

/// A channel that tracks conditions (`fake_paging`, standing for a paging service) behind a
/// critical-only, digest-only rule, under all-day quiet hours with no critical bypass, is still
/// sent each notice at once and alone: two conditions opening within a minute are not grouped. It
/// hears a condition's opening, its acknowledgement (a notice of type `notify.acknowledged`) and
/// its resolution, which is a success and passes the rule's severity floor because the channel was
/// sent the opening. The resolution of a condition it was never sent stays out (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paging_channel_hears_a_condition_open_acknowledged_and_resolved() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut owner = app.sign_in(&unique("pager")).await;
    let workspace = team(&mut owner).await;
    let label = format!("pager-{tag}");
    let pager = channel(&app, &workspace, "fake_paging", json!({ "label": label })).await;
    let quiet =
        json!({ "start": "00:00", "end": "23:59", "critical_bypass": false, "timezone": "UTC" });
    sqlx::query("UPDATE p_notifications.channels SET quiet_hours = $2 WHERE id = $1")
        .bind(&pager)
        .bind(quiet)
        .execute(app.inspect())
        .await
        .unwrap();
    rule(
        &app,
        &workspace,
        json!({ "events": ["fake.*"], "min_severity": "critical" }),
        &[&pager],
    )
    .await;
    sqlx::query("UPDATE p_notifications.rules SET delivery = 'digest' WHERE workspace_id = $1 AND name = 'test'")
        .bind(&workspace)
        .execute(app.inspect())
        .await
        .unwrap();
    let base = days_ago(&app, 1).await;
    let db = json!({ "subject": "db-1" });
    let opened = happened(&app, &workspace, "fake.down", db.clone(), &base, 0).await;
    let other = json!({ "subject": "db-2" });
    let other = happened(&app, &workspace, "fake.down", other, &base, 10).await;
    let never = json!({ "subject": "db-3" });
    let never = happened(&app, &workspace, "fake.up", never, &base, 20).await;
    app.drain_consumer("notifications.router").await;
    let ack = json!({ "event_type": "fake.down", "subject": "db-1" });
    happened(&app, &workspace, "notify.acknowledged", ack, &base, 30).await;
    let resolved = happened(&app, &workspace, "fake.up", db, &base, 40).await;
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;

    let sent = ("sent".to_owned(), None);
    for notice in [&opened, &other, &resolved] {
        assert_eq!(delivery_of(&app, notice, &pager).await, sent, "{notice}");
    }
    let stray: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_notifications.deliveries WHERE notice_id = $1")
            .bind(&never)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(
        stray, 0,
        "control: a resolution of a condition the channel never heard"
    );
    let mut got: Vec<(String, String)> = FakeChannel::shared()
        .received_by(&label)
        .iter()
        .map(|r| {
            let body = &r.payload.body;
            assert!(body.get("digest").is_none(), "each notice alone: {body}");
            (
                body["event_type"].as_str().unwrap_or_default().to_owned(),
                body["title"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    got.sort();
    let want = [
        ("fake.down", "db-1 is down"),
        ("fake.down", "db-2 is down"),
        ("fake.up", "db-1 is up"),
        ("notify.acknowledged", "db-1 is down"),
    ];
    assert_eq!(got, want.map(|(e, t)| (e.to_owned(), t.to_owned())));
}

/// One request a push service fixture received: its headers and its body as sent.
type Pushed = (axum::http::HeaderMap, Vec<u8>);

/// A local push service: it records each message and answers the status queued (201 when none).
async fn push_service() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<Pushed>>>,
    std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<u16>>>,
) {
    use std::sync::{Arc, Mutex};
    let got: Arc<Mutex<Vec<Pushed>>> = Arc::default();
    let answers: Arc<Mutex<std::collections::VecDeque<u16>>> = Arc::default();
    let (shared, queued) = (Arc::clone(&got), Arc::clone(&answers));
    let app = axum::Router::new().route(
        "/push/{device}",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let (shared, queued) = (Arc::clone(&shared), Arc::clone(&queued));
                async move {
                    shared.lock().unwrap().push((headers, body.to_vec()));
                    let status = queued.lock().unwrap().pop_front().unwrap_or(201);
                    StatusCode::from_u16(status).unwrap()
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://127.0.0.1:{port}/push/"), got, answers)
}

/// Deliveries of `notice` to `channel`.
async fn deliveries_of(app: &App, notice: &str, channel: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_notifications.deliveries WHERE notice_id = $1 AND channel_id = $2",
    )
    .bind(notice)
    .bind(channel)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// A-H17-12 and scenario 6: a person subscribes a browser. A critical notice that reaches their
/// inbox arrives on it as an RFC 8291 message the browser decrypts, with a VAPID token for the push
/// service's origin that verifies with the key the browser subscribed with; a warning under the
/// device's floor stays off it. The subscription's keys are sealed. A 410 removes the device:
/// disabled, its keys erased, out of the person's devices.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "a subscription, two notices, then a gone browser, in order"
)]
async fn a_browser_gets_its_persons_critical_notices_until_its_subscription_ends() {
    use ever_one_plugin_notify_push::webpush::{browser, service};
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut owner = app.sign_in(&unique("push-owner")).await;
    let workspace = team(&mut owner).await;
    let inbox = channel(
        &app,
        &workspace,
        "in_app",
        json!({ "recipients": { "roles": ["owner"] } }),
    )
    .await;
    rule(&app, &workspace, json!({ "events": ["fake.*"] }), &[&inbox]).await;
    let (base, got, answers) = push_service().await;
    // A day ago, two minutes apart: notices of one kind within a minute go as one message
    // (decision 22), and these are each their own.
    let at = days_ago(&app, 1).await;
    let keys = browser::new_keys();
    let subscription = json!({
        "endpoint": format!("{base}{tag}"),
        "expirationTime": null,
        "keys": { "p256dh": keys.p256dh, "auth": keys.auth },
        "label": "Phone",
        "min_severity": "critical",
    });
    let (status, device) = owner
        .call(
            Method::POST,
            "/v1/notifications/webpush",
            Some(subscription.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{device}");
    let id = device["id"].as_str().unwrap().to_owned();
    assert_eq!(device["min_severity"], "critical");
    let (status, again) = owner
        .call(
            Method::POST,
            "/v1/notifications/webpush",
            Some(subscription),
        )
        .await;
    assert_eq!(
        (status, again["id"].as_str()),
        (StatusCode::OK, Some(id.as_str())),
        "the same browser again is the same device"
    );
    let (status, listed) = owner
        .call(Method::GET, "/v1/notifications/webpush", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let public_key = listed["public_key"].as_str().unwrap().to_owned();
    assert_eq!(listed["devices"].as_array().map(Vec::len), Some(1));
    assert_eq!(listed["devices"][0]["id"], id.as_str());
    let (config, sealed): (Value, Option<String>) =
        sqlx::query_as("SELECT config, secret_sealed FROM p_notifications.channels WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(config.get("auth").is_none() && config.get("p256dh").is_none());
    let sealed = sealed.expect("the keys are sealed");
    assert!(!sealed.contains(&keys.auth) && !sealed.contains(&keys.p256dh));
    let bad = json!({
        "endpoint": "ftp://push.example.test/x",
        "keys": { "p256dh": keys.p256dh, "auth": keys.auth },
    });
    let (status, _) = owner
        .call(Method::POST, "/v1/notifications/webpush", Some(bad))
        .await;
    assert!(
        status.is_client_error() && status != StatusCode::NOT_FOUND,
        "control: not a push service URL ({status})"
    );

    let critical = happened(
        &app,
        &workspace,
        "fake.down",
        json!({ "subject": format!("web-{tag}") }),
        &at,
        0,
    )
    .await;
    let warning = happened(
        &app,
        &workspace,
        "fake.notice",
        json!({ "subject": format!("disk-{tag}") }),
        &at,
        1,
    )
    .await;
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;
    assert_eq!(delivery_of(&app, &critical, &id).await.0, "sent");
    assert_eq!(
        deliveries_of(&app, &warning, &id).await,
        0,
        "a warning is under the device's floor"
    );
    let pushed = got.lock().unwrap().clone();
    assert_eq!(pushed.len(), 1);
    let (headers, body) = &pushed[0];
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(header("content-encoding"), "aes128gcm");
    assert_eq!(header("ttl"), "86400");
    assert_eq!(header("urgency"), "high");
    let (claims, key) = service::vapid_claims(&header("authorization")).unwrap();
    assert_eq!(
        key, public_key,
        "signed with the key the browser subscribed with"
    );
    assert_eq!(claims["aud"], base.trim_end_matches("/push/"));
    assert!(claims["sub"].as_str().is_some_and(|s| !s.is_empty()));
    let plain = browser::decrypt(body, &keys.private, &keys.auth).unwrap();
    let message: Value = serde_json::from_slice(&plain).unwrap();
    assert_eq!(message["title"], format!("web-{tag} is down"));
    assert_eq!(message["severity"], "critical");
    assert_eq!(message["id"], critical.as_str());

    // The browser is gone: its push service answers 410.
    answers.lock().unwrap().push_back(410);
    let second = happened(
        &app,
        &workspace,
        "fake.down",
        json!({ "subject": format!("db-{tag}") }),
        &at,
        120,
    )
    .await;
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;
    assert_eq!(delivery_of(&app, &second, &id).await.0, "failed");
    let (state, reason, sealed): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT state, disabled_reason, secret_sealed FROM p_notifications.channels WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(state, "disabled");
    assert_eq!(
        reason.as_deref(),
        Some("the browser ended its subscription")
    );
    assert!(sealed.is_none(), "its keys are erased");
    let (_, listed) = owner
        .call(Method::GET, "/v1/notifications/webpush", None)
        .await;
    assert_eq!(
        listed["devices"],
        json!([]),
        "it leaves the person's devices"
    );
    let third = happened(
        &app,
        &workspace,
        "fake.down",
        json!({ "subject": format!("api-{tag}") }),
        &at,
        240,
    )
    .await;
    app.drain_consumer("notifications.router").await;
    settle(&app, &workspace).await;
    assert_eq!(
        deliveries_of(&app, &third, &id).await,
        0,
        "nothing more goes to it"
    );
    assert_eq!(got.lock().unwrap().len(), 2);
    // A person has at most 20 devices; the removed one is not among them.
    for n in 0..=20 {
        let other = browser::new_keys();
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/notifications/webpush",
                Some(json!({
                    "endpoint": format!("{base}{tag}-{n}"),
                    "keys": { "p256dh": other.p256dh, "auth": other.auth },
                })),
            )
            .await;
        let expected = if n < 20 {
            StatusCode::CREATED
        } else {
            StatusCode::CONFLICT
        };
        assert_eq!(status, expected, "device {n}: {body}");
    }
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/notifications/webpush",
            Some(json!({
                "endpoint": format!("{base}{tag}"),
                "keys": { "p256dh": keys.p256dh, "auth": keys.auth },
            })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the removed browser back makes 21: {body}"
    );
    let path = format!("/v1/notifications/webpush/{id}");
    let (status, _) = owner.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = owner.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Rolling upgrades (spec 056 decision 28a) ────────────────────────────────────────────────────

/// One build of the router on a cursor of the test's own: an app's real router under the test's
/// consumer name, handed only the test's event types (`prefix`). The suite's apps share the real
/// router's cursor and route each other's events; this one neither moves that cursor nor routes
/// another test's events a second time.
struct RouterBuild {
    name: &'static str,
    prefix: String,
    router: Arc<dyn EventConsumer>,
}

#[async_trait::async_trait]
impl EventConsumer for RouterBuild {
    fn name(&self) -> &'static str {
        self.name
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type.starts_with(&self.prefix) && self.router.wants(event_type)
    }

    fn declares(&self) -> Option<Vec<String>> {
        let types = self.router.declares()?;
        Some(
            types
                .into_iter()
                .filter(|t| t.starts_with(&self.prefix))
                .collect(),
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        self.router.handle(event).await
    }

    async fn handle_batch(&self, events: &[Event]) -> Result<(), BatchFailure> {
        self.router.handle_batch(events).await
    }
}

/// Declares `event_type` in `app`'s catalogue: a type that app's build of the router knows.
fn knows(app: &App, event_type: &'static str) {
    app.assembled
        .composition
        .host
        .resources()
        .get::<NotifyEvents>()
        .expect("the notification catalogue")
        .register(EventSpec {
            event_type,
            category: "fake",
            default_severity: Severity::Info,
            production_severity: None,
            severity_field: None,
            title: "{subject} changed",
            summary: "",
            link: None,
            fields: &[("subject", "Subject")],
            default_on: false,
            resolved_by: None,
            dedupe_by: &[],
            quiet_when: None,
            read_permission: None,
        })
        .expect("a valid declaration");
}

/// Which of `notices` a router made.
async fn routed(app: &App, notices: &[&String]) -> Vec<bool> {
    let made: Vec<String> =
        sqlx::query_scalar("SELECT id FROM p_notifications.notices WHERE id = ANY($1)")
            .bind(notices.iter().map(ToString::to_string).collect::<Vec<_>>())
            .fetch_all(app.inspect())
            .await
            .unwrap();
    notices.iter().map(|n| made.contains(n)).collect()
}

/// Spec 056 decision 28a (A-H35-21): two builds of the router on one stream, 1.4 and 1.5, where
/// only 1.5 declares one event type. The 1.4 pass routes what it knows and stops before that type,
/// rather than moving the shared cursor past it for good; the 1.5 pass routes it and what follows.
/// Without the hold, the 1.4 pass moved the cursor past it and no router ever saw it. With no
/// other build alive (1.5 gone, and a 1.4 replica with other settings that knows the type is the
/// same build) the 1.4 pass moves past a type it does not know, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_router_waits_before_an_event_only_a_newer_build_knows() {
    let Some(old_app) = app().await else { return };
    let Some(new_app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let prefix = format!("t{tag}.");
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let (known, added) = (
        leak(format!("{prefix}known")),
        leak(format!("{prefix}added")),
    );
    knows(&old_app, known);
    knows(&new_app, known);
    knows(&new_app, added);
    let name = leak(format!("notifications.router.{tag}"));
    let build = |app: &App| RouterBuild {
        name,
        prefix: prefix.clone(),
        router: app.consumer("notifications.router"),
    };
    let (old, new) = (build(&old_app), build(&new_app));
    let newer: Arc<Vec<Arc<dyn EventConsumer>>> = Arc::new(vec![Arc::new(build(&new_app))]);
    let (v14, v15) = (
        Replica::of_build("1.4.0", ""),
        Arc::new(Replica::of_build("1.5.0", "")),
    );
    let pool = old_app.assembled.state.pool.clone();
    // A consumer's first pass sets its cursor at "now".
    drain_as(&pool, &old, Some(&v14)).await;
    // The 1.5 build is alive (it beats) until it stops: a drain may wait on the suite's longest
    // transaction for longer than a replica stays alive unheard.
    let alive = |replica: &Arc<Replica>, stop: &CancellationToken| {
        crate::replica::start(
            Arc::clone(replica),
            pool.clone(),
            "worker",
            Arc::clone(&newer),
            stop.clone(),
        )
    };
    let stop_v15 = CancellationToken::new();
    let v15_beats = alive(&v15, &stop_v15).await.unwrap();

    let workspace = ulid::Ulid::new().to_string();
    let base = days_ago(&old_app, 0).await;
    let at = |subject: &str| json!({ "subject": subject });
    let first = happened(&old_app, &workspace, known, at("a"), &base, 0).await;
    let only_new = happened(&old_app, &workspace, added, at("a"), &base, 1).await;
    let after = happened(&old_app, &workspace, known, at("b"), &base, 2).await;
    drain_as(&pool, &old, Some(&v14)).await;
    assert_eq!(
        routed(&old_app, &[&first, &only_new, &after]).await,
        [true, false, false],
        "the 1.4 router routes what it knows and waits before the type only 1.5 knows"
    );
    drain_as(&pool, &new, Some(v15.as_ref())).await;
    assert_eq!(
        routed(&old_app, &[&first, &only_new, &after]).await,
        [true, true, true],
        "the 1.5 router routes that type and what follows it"
    );
    drain_as(&pool, &old, Some(&v14)).await;

    // 1.5 stops (its row goes); a 1.4 replica whose settings know the type is the same build,
    // and holds nothing.
    stop_v15.cancel();
    v15_beats.await.unwrap();
    let same = Arc::new(Replica::of_build("1.4.0", ""));
    let stop_same = CancellationToken::new();
    let same_beats = alive(&same, &stop_same).await.unwrap();
    let unknown = happened(&old_app, &workspace, added, at("c"), &base, 3).await;
    let last = happened(&old_app, &workspace, known, at("c"), &base, 4).await;
    drain_as(&pool, &old, Some(&v14)).await;
    drain_as(&pool, &new, Some(same.as_ref())).await;
    stop_same.cancel();
    same_beats.await.unwrap();
    assert_eq!(
        routed(&old_app, &[&unknown, &last]).await,
        [false, true],
        "with no other build alive, the 1.4 router moves past the type it does not know"
    );
}

/// The events `consumer`'s passes recorded as moved past unhandled (decision 28a's bound): each
/// event's id, its type and the builds that wanted it, oldest first.
async fn passed_by(app: &App, consumer: &str) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT event_id, event_type, builds FROM one_consumer_passed WHERE consumer = $1
          ORDER BY passed_at, event_id",
    )
    .bind(consumer)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// Spec 056 decision 28a's bound (A-H35-22): the 1.5 build is alive but never takes the event only
/// it knows (a leftover replica, or a build whose worker never comes). The 1.4 pass holds before
/// it, and so before everything after it, for the bound (2 s here), then moves past it: the event
/// after it is routed, and the one it passed is recorded with its type and the build that wanted
/// it. A later event of that type is passed at once, while the same 1.5 replica is the one that
/// wants it. A 1.5 replica that starts since (the new build's worker) is waited for again, and
/// routes it. The beat's clean-up deletes a passed event after 30 days, and the metrics' gauge
/// counts those days.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_router_moves_past_a_held_event_after_the_bound() {
    let Some(old_app) = app().await else { return };
    let Some(new_app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let prefix = format!("t{tag}.");
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let (known, added) = (
        leak(format!("{prefix}known")),
        leak(format!("{prefix}added")),
    );
    knows(&old_app, known);
    knows(&new_app, known);
    knows(&new_app, added);
    let name = leak(format!("notifications.router.{tag}"));
    let build = |app: &App| RouterBuild {
        name,
        prefix: prefix.clone(),
        router: app.consumer("notifications.router"),
    };
    let (old, new) = (build(&old_app), build(&new_app));
    let newer: Arc<Vec<Arc<dyn EventConsumer>>> = Arc::new(vec![Arc::new(build(&new_app))]);
    let bound = std::time::Duration::from_secs(2);
    let v14 = Replica::of_build("1.4.0", "").holding_at_most(bound);
    let pool = old_app.assembled.state.pool.clone();
    drain_as(&pool, &old, Some(&v14)).await;
    let alive = |replica: &Arc<Replica>, stop: &CancellationToken| {
        crate::replica::start(
            Arc::clone(replica),
            pool.clone(),
            "worker",
            Arc::clone(&newer),
            stop.clone(),
        )
    };
    let leftover = Arc::new(Replica::of_build("1.5.0", ""));
    let stop = CancellationToken::new();
    let leftover_beats = alive(&leftover, &stop).await.unwrap();

    let workspace = ulid::Ulid::new().to_string();
    let base = days_ago(&old_app, 0).await;
    let at = |subject: &str| json!({ "subject": subject });
    let event_of = |notice: &String| notice.trim_start_matches("ntc_").to_owned();
    let only_new = happened(&old_app, &workspace, added, at("a"), &base, 0).await;
    let after = happened(&old_app, &workspace, known, at("a"), &base, 1).await;
    drain_as(&pool, &old, Some(&v14)).await;
    assert_eq!(
        routed(&old_app, &[&only_new, &after]).await,
        [false, false],
        "within the bound the 1.4 router waits before the type only 1.5 knows, and so before \
         what follows it"
    );
    assert_eq!(
        passed_by(&old_app, name).await,
        [] as [(String, String, String); 0]
    );
    tokio::time::sleep(bound + std::time::Duration::from_millis(500)).await;
    drain_as(&pool, &old, Some(&v14)).await;
    assert_eq!(
        routed(&old_app, &[&only_new, &after]).await,
        [false, true],
        "past the bound the 1.4 router moves past it and routes what follows"
    );
    let wanted = |notice: &String| (event_of(notice), added.to_owned(), "1.5.0".to_owned());
    assert_eq!(passed_by(&old_app, name).await, [wanted(&only_new)]);

    // That type again, wanted by the same 1.5 replica: passed at once, and recorded.
    let again = happened(&old_app, &workspace, added, at("b"), &base, 2).await;
    let next = happened(&old_app, &workspace, known, at("b"), &base, 3).await;
    drain_as(&pool, &old, Some(&v14)).await;
    assert_eq!(
        routed(&old_app, &[&again, &next]).await,
        [false, true],
        "the 1.4 router passes that type at once while the same replica wants it"
    );
    assert_eq!(
        passed_by(&old_app, name).await,
        [wanted(&only_new), wanted(&again)]
    );

    // A 1.5 replica that starts since is waited for again, and its pass routes the event.
    let worker = Arc::new(Replica::of_build("1.5.0", ""));
    let worker_beats = alive(&worker, &stop).await.unwrap();
    let held = happened(&old_app, &workspace, added, at("c"), &base, 4).await;
    let behind = happened(&old_app, &workspace, known, at("c"), &base, 5).await;
    drain_as(&pool, &old, Some(&v14)).await;
    assert_eq!(
        routed(&old_app, &[&held, &behind]).await,
        [false, false],
        "a 1.5 replica that started since is waited for"
    );
    drain_as(&pool, &new, Some(worker.as_ref())).await;
    stop.cancel();
    leftover_beats.await.unwrap();
    worker_beats.await.unwrap();
    assert_eq!(
        routed(&old_app, &[&held, &behind]).await,
        [true, true],
        "the new 1.5 replica's pass routes the type and what follows it"
    );
    assert_eq!(
        passed_by(&old_app, name).await.len(),
        2,
        "nothing more passed"
    );

    // Kept 30 days: the beat's clean-up deletes older rows, and the metrics' gauge counts those
    // days.
    sqlx::query(
        "INSERT INTO one_consumer_passed (consumer, event_id, event_type, builds, passed_at)
         VALUES ($1, 'old', $2, '1.5.0', now() - make_interval(days => 31)),
                ($1, 'recent', $2, '1.5.0', now() - make_interval(days => 29))",
    )
    .bind(name)
    .bind(added)
    .execute(old_app.inspect())
    .await
    .unwrap();
    crate::replica::forget_old(&pool).await.unwrap();
    let kept: Vec<String> = passed_by(&old_app, name)
        .await
        .into_iter()
        .map(|(event, _, _)| event)
        .collect();
    assert!(
        kept.contains(&"recent".to_owned()) && !kept.contains(&"old".to_owned()),
        "the row of 31 days ago goes, the one of 29 days ago stays: {kept:?}"
    );
    let mut conn = pool.acquire().await.unwrap();
    let counts = crate::replica::passed_counts(&mut conn).await.unwrap();
    assert_eq!(
        counts.iter().find(|(c, _)| c == name).map(|(_, n)| *n),
        Some(3),
        "the gauge counts the two passed events and the one of 29 days ago"
    );
}

// ── A-H17-14: the load test (run by hand) ───────────────────────────────────────────────────────

/// A-H17-14: 10,000 notices a minute over 1,000 channels (100 teams of 10 channels; each channel
/// gets one every 6 s), with the router's consumer loop (one pass at a time, however many workers
/// run) and `ONE_LOAD_JOB_LOOPS` job loops (default 1: one worker's, as `serve` runs them; each
/// worker a deployment adds brings one more). A send's lateness is when the provider got it (the
/// fake answers at once, so there is no provider latency) less when it was meant to go: its event's
/// time, or, for a summary, its group window's end (decision 22 holds a kind's later notices for
/// that minute by design). p99 ≤ 5 s. It prints one JSON line, with when the last notice was routed
/// (`routed_s`) apart from when the last was sent (`drained_s`). Its pools hold `ONE_LOAD_POOL`
/// connections (default: 8, and 2 more per job loop), so the producer's inserts, the router and the
/// job loops do not queue on the suite's six. Run it alone, on a database of its own (the events it
/// leaves unrouted stay in that database's outbox, and later suites' router drains there stall on
/// them): `cargo test -p ever-one-server --all-features -- --ignored --nocapture
/// e2e::notifications::ten_thousand`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "A-H17-14's load test: about three minutes of load, run by hand"]
#[allow(
    clippy::too_many_lines,
    reason = "setup, a minute of load, then the measurement"
)]
async fn ten_thousand_notices_a_minute_over_a_thousand_channels_go_within_five_seconds() {
    const TEAMS: usize = 100;
    const LANES: usize = 10;
    const NOTICES: usize = 10_000;
    // One batch every 100 ms for a minute.
    const TICKS: usize = 600;
    let loops: usize = std::env::var("ONE_LOAD_JOB_LOOPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1);
    let connections: u32 = std::env::var("ONE_LOAD_POOL")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| 8 + 2 * u32::try_from(loops).unwrap_or(1));
    let Some(app) = super::app_pooled(connections).await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let label = format!("load-{tag}");
    // The teams are only ids (a workspace id is a ULID, or the router skips the event): the
    // router reads a team's rules and channels, and a fake channel has no members to resolve.
    let teams: Vec<String> = (0..TEAMS).map(|_| ulid::Ulid::new().to_string()).collect();
    for workspace in &teams {
        for lane in 0..LANES {
            let fake = channel(&app, workspace, "fake", json!({ "label": label })).await;
            sqlx::query(
                "INSERT INTO p_notifications.rules (id, workspace_id, name, scope, match, channel_ids)
                 VALUES ($1, $2, 'load', $3, $4, $5)",
            )
            .bind(format!(
                "nrl_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            ))
            .bind(workspace)
            .bind(json!({ "labels": { "lane": lane.to_string() } }))
            .bind(json!({ "events": ["fake.notice"] }))
            .bind(vec![fake])
            .execute(app.inspect())
            .await
            .unwrap();
        }
    }
    // Start from an empty queue and a router that is caught up.
    app.drain_consumer("notifications.router").await;
    app.drain_jobs().await;

    // One worker: the router's consumer loop and one job loop, as `serve` runs them.
    let pool = app.assembled.state.pool.clone();
    let stop = tokio_util::sync::CancellationToken::new();
    let router = app.consumer("notifications.router");
    let consume = tokio::spawn({
        let (pool, stop) = (pool.clone(), stop.clone());
        async move {
            while !stop.is_cancelled() {
                let busy = crate::worker::consume_once(
                    &pool,
                    router.as_ref(),
                    crate::worker::WhenBusy::Skip,
                )
                .await
                .is_ok_and(|n| n > 0);
                if !busy {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        }
    });
    let kinds: Vec<String> = app
        .jobs
        .kinds()
        .into_iter()
        .filter(|kind| !super::RUN_BY_HAND.contains(&kind.as_str()))
        .collect();
    let work: Vec<_> = (0..loops)
        .map(|_| {
            let (pool, stop, jobs, kinds) =
                (pool.clone(), stop.clone(), app.jobs.clone(), kinds.clone());
            tokio::spawn(async move {
                while !stop.is_cancelled() {
                    let worked = crate::worker::work_once(&pool, &jobs, &kinds)
                        .await
                        .unwrap_or(false);
                    if !worked {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                }
            })
        })
        .collect();

    // A minute of notices: notice n goes to team n % 100, lane (n / 100) % 10, so each channel
    // gets one every 1,000 notices (6 s).
    let started = std::time::Instant::now();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
    for t in 0..TICKS {
        tick.tick().await;
        let batch = (t * NOTICES / TICKS..(t + 1) * NOTICES / TICKS).map(|n| {
            let lane = (n / TEAMS) % LANES;
            let data =
                json!({ "subject": format!("n-{n}"), "labels": { "lane": lane.to_string() } });
            happened(&app, &teams[n % TEAMS], "fake.notice", data, "now", 0)
        });
        futures_util::future::join_all(batch).await;
    }
    let produced = started.elapsed();

    // Wait until every notice is routed and every delivery sent or summarised: at most three
    // minutes more (the last group windows end a minute after their first notice).
    let want = i64::try_from(NOTICES).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let mut last_routed = None;
    loop {
        let (noticed, open): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (WHERE d.status = 'pending'
                                                 OR (d.status = 'grouped' AND d.summarized_at IS NULL))
               FROM p_notifications.deliveries d
               JOIN p_notifications.notices n ON n.id = d.notice_id
              WHERE n.workspace_id = ANY($1)",
        )
        .bind(&teams)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if noticed == want && last_routed.is_none() {
            last_routed = Some(started.elapsed());
        }
        if noticed == want && open == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "3 min after the load: {noticed} of {want} routed, {open} not yet sent"
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let drained = started.elapsed();
    stop.cancel();
    consume.await.unwrap();
    for work in work {
        work.await.unwrap();
    }

    // When each delivery was meant to go, in ms since the epoch.
    let meant: std::collections::HashMap<String, f64> = sqlx::query_as(
        "SELECT d.id, extract(epoch FROM COALESCE(d.group_due_at, n.occurred_at))::float8 * 1000
           FROM p_notifications.deliveries d
           JOIN p_notifications.notices n ON n.id = d.notice_id
          WHERE n.workspace_id = ANY($1)",
    )
    .bind(&teams)
    .fetch_all(app.inspect())
    .await
    .unwrap()
    .into_iter()
    .collect();
    let got = FakeChannel::shared().received_by(&label);
    let summaries: Vec<_> = got.iter().filter(|r| r.key.starts_with("burst_")).collect();
    let listed: usize = summaries
        .iter()
        .filter_map(|r| r.payload.body["digest"].as_array().map(Vec::len))
        .sum();
    let at_once = got.len() - summaries.len();
    assert_eq!(
        at_once + listed,
        NOTICES,
        "every notice went once, alone or in a summary"
    );
    let mut late: Vec<f64> = got
        .iter()
        .map(|r| {
            let id = r.key.strip_prefix("burst_").unwrap_or(&r.key);
            let sent =
                r.at.duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64()
                    * 1000.0;
            sent - meant[id]
        })
        .collect();
    late.sort_by(f64::total_cmp);
    let pct = |p: usize| late[(late.len() * p).div_ceil(100) - 1];
    let (p50, p95, p99, max) = (pct(50), pct(95), pct(99), late[late.len() - 1]);
    eprintln!(
        "{}",
        json!({
            "scenario": "notifications", "notices": NOTICES, "channels": TEAMS * LANES,
            "job_loops": loops, "pool": connections, "sends": got.len(), "at_once": at_once,
            "summaries": summaries.len(), "produced_s": produced.as_secs_f64(),
            "routed_s": last_routed.unwrap_or(drained).as_secs_f64(), "drained_s": drained.as_secs_f64(),
            "p50_ms": p50, "p95_ms": p95, "p99_ms": p99, "max_ms": max, "budget_p99_ms": 5000,
        })
    );
    assert!(
        p99 <= 5000.0,
        "p99 {p99:.0} ms over the 5 s budget (p50 {p50:.0}, p95 {p95:.0}, max {max:.0})"
    );
}
