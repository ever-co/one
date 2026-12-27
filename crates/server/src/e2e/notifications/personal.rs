//! Spec 038 / H17 (A-H17-15): a person's own preferences, devices and digest, the event catalogue,
//! and a team's delivery log with replay, through the routes and the actions.

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::super::{App, app_with, join, unique};
use super::team;

/// A Slack-shaped hook that answers `status` (shared, so a test can mend it; at 0 it holds its
/// answer until that changes) and records each message.
async fn hook(status: Arc<AtomicU16>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let shared = Arc::clone(&got);
    let app = axum::Router::new().route(
        "/services/{*hook}",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let shared = Arc::clone(&shared);
            let status = Arc::clone(&status);
            async move {
                shared.lock().unwrap().push(body);
                while status.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let code =
                    StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap_or(StatusCode::OK);
                (code, "answer")
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://127.0.0.1:{port}/services/T0/B0/log"), got)
}

/// Runs the router and the jobs until `done` holds.
async fn until(app: &App, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() && started.elapsed() < crate::e2e::GIVE_UP {
        app.drain_consumers().await;
        app.drain_jobs().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "a person's settings, then a team's log, in order"
)]
async fn a_person_sets_their_preferences_and_a_team_reads_and_replays_its_log() {
    let Some(app) = app_with("http://localhost:8974", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("personal-owner")).await;
    let workspace = team(&mut owner).await;
    let mut member = join(&app, &mut owner, &unique("personal-member"), "member").await;
    app.drain_consumers().await;

    // A person's own preferences: the defaults, then theirs.
    let (status, prefs) = member
        .call(Method::GET, "/v1/notifications/preferences", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{prefs}");
    assert_eq!(prefs["timezone"], "UTC");
    assert_eq!(
        prefs["digest"],
        json!({ "cadence": "daily", "at": "08:00" })
    );
    let (status, prefs) = member
        .call(
            Method::PATCH,
            "/v1/notifications/preferences",
            Some(json!({
                "per_event": { "alert.firing": "mute", "alerts": "in_app" },
                "timezone": "Europe/Berlin",
                "quiet_hours": { "start": "22:00", "end": "07:00" },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{prefs}");
    assert_eq!(prefs["per_event"]["alert.firing"], "mute");
    assert_eq!(prefs["timezone"], "Europe/Berlin");
    for (body, why) in [
        (
            json!({ "per_event": { "nope.event": "mute" } }),
            "an event there is none of",
        ),
        (
            json!({ "per_event": { "alerts": "loud" } }),
            "a setting there is none of",
        ),
        (
            json!({ "timezone": "Mars/Olympus" }),
            "a zone there is none of",
        ),
        (
            json!({ "quiet_hours": { "start": "22:00" } }),
            "quiet hours without an end",
        ),
        (
            json!({ "digest": { "cadence": "weekly" } }),
            "a cadence there is none of",
        ),
    ] {
        let (status, body) = member
            .call(Method::PATCH, "/v1/notifications/preferences", Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {body}");
    }
    let (_, cleared) = member
        .call(
            Method::PATCH,
            "/v1/notifications/preferences",
            Some(json!({ "quiet_hours": null })),
        )
        .await;
    assert!(cleared["quiet_hours"].is_null(), "{cleared}");
    assert_eq!(cleared["per_event"]["alerts"], "in_app", "kept: {cleared}");
    let (status, by_action) = member
        .call(
            Method::POST,
            "/v1/actions/notifications.preferences.get",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_action}");
    assert_eq!(by_action, cleared, "one answer on both surfaces");

    // The catalogue, for everyone; their devices' key.
    let (status, catalogue) = member
        .call(Method::GET, "/v1/notifications/catalogue", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{catalogue}");
    assert!(
        catalogue
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_type"] == "alert.firing" && e["category"] == "alerts"),
        "{catalogue}"
    );
    let (status, devices) = member
        .call(
            Method::POST,
            "/v1/actions/notifications.webpush.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{devices}");
    assert!(devices["public_key"].is_string(), "{devices}");

    // A team's log: a Slack channel whose service refuses, then mends.
    let answer = Arc::new(AtomicU16::new(400));
    let (url, got) = hook(Arc::clone(&answer)).await;
    let (status, slack) = owner
        .call(
            Method::POST,
            "/v1/notifications/channels",
            Some(json!({ "kind": "slack", "name": "log", "secrets": { "url": url } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{slack}");
    let slack_id = slack["id"].as_str().unwrap().to_owned();
    // And an email channel whose rule puts the same notices in the owner's digest.
    let (status, email) = owner
        .call(
            Method::POST,
            "/v1/notifications/channels",
            Some(json!({ "kind": "email", "name": "digest",
                         "config": { "recipients": { "roles": ["owner"] } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{email}");
    for (name, channel, delivery) in [
        ("to slack", slack_id.as_str(), "immediate"),
        ("to the digest", email["id"].as_str().unwrap(), "digest"),
    ] {
        let (status, rule) = owner
            .call(
                Method::POST,
                "/v1/notifications/rules",
                Some(json!({ "name": name, "match": { "events": ["member.*"] },
                             "channel_ids": [channel], "delivery": delivery })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{rule}");
    }
    let (status, _) = member
        .call(Method::GET, "/v1/notifications/deliveries", None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a member does not read the log"
    );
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
    let log_path = format!("/v1/notifications/deliveries?channel={slack_id}");
    until(&app, || !got.lock().unwrap().is_empty()).await;
    let mut failed = Value::Null;
    for _ in 0..crate::e2e::looks(50) {
        let (status, listed) = owner.call(Method::GET, &log_path, None).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        if listed[0]["status"] == "failed" {
            failed = listed[0].clone();
            break;
        }
        app.drain_jobs().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(failed["status"], "failed", "a 400 fails at once: {failed}");
    assert!(
        failed["last_error"]
            .as_str()
            .is_some_and(|e| e.contains("(400)")),
        "the service's answer: {failed}"
    );
    assert_eq!(failed["event_type"], "member.role_changed", "{failed}");
    let delivery = failed["id"].as_str().unwrap().to_owned();

    // Replay: pending until the service answers, whichever test's drain sends it.
    answer.store(0, Ordering::SeqCst);
    let (status, replayed) = owner
        .call(
            Method::POST,
            &format!("/v1/notifications/deliveries/{delivery}/replay"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    let (status, again) = owner
        .call(
            Method::POST,
            &format!("/v1/notifications/deliveries/{delivery}/replay"),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "pending, not replayed again: {again}"
    );
    // The service is mended: sent.
    answer.store(200, Ordering::SeqCst);
    until(&app, || got.lock().unwrap().len() >= 2).await;
    let mut sent = Value::Null;
    for _ in 0..crate::e2e::looks(50) {
        let (_, listed) = owner.call(Method::GET, &log_path, None).await;
        if listed[0]["status"] == "sent" {
            sent = listed[0].clone();
            break;
        }
        app.drain_jobs().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(sent["status"], "sent", "{sent}");

    // The owner's digest holds the role change.
    let (status, preview) = owner
        .call(Method::GET, "/v1/notifications/digest/preview", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert!(preview["items"].as_u64().unwrap_or(0) >= 1, "{preview}");
    assert!(preview["first_due_at"].is_string(), "{preview}");
    assert!(
        preview["subject"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Your digest: "),
        "{preview}"
    );
}
