//! Spec 038 / H17 (A-H17-15): a team's channels and rules managed through the REST routes and the
//! actions: credentials sealed and read back masked, a credential left out kept, a channel tested
//! through its real path, a rule made by the API routing a real event, fixed addresses confirmed
//! only by the button behind their link, and only admins and owners managing.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::super::{App, app_with, join, unique};
use super::team;

/// A Slack-shaped incoming webhook that records each message's JSON body.
async fn hook() -> (String, Arc<Mutex<Vec<Value>>>) {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let shared = Arc::clone(&got);
    let app = axum::Router::new().route(
        "/services/{*hook}",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let shared = Arc::clone(&shared);
            async move {
                shared.lock().unwrap().push(body);
                "ok"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (
        format!("http://127.0.0.1:{port}/services/T0/B0/ops-webhook-secret"),
        got,
    )
}

/// Runs the router and the jobs until `got` holds `n` messages.
async fn until_heard(app: &App, got: &Arc<Mutex<Vec<Value>>>, n: usize) {
    let started = Instant::now();
    while got.lock().unwrap().len() < n && started.elapsed() < crate::e2e::GIVE_UP {
        app.drain_consumers().await;
        app.drain_jobs().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "a channel's and a rule's whole life on every surface"
)]
async fn a_team_manages_its_channels_and_rules_through_the_api_and_the_actions() {
    let Some(app) = app_with("http://localhost:8973", json!({})).await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let mut owner = app.sign_in(&unique("manage-owner")).await;
    let workspace = team(&mut owner).await;
    let mut member = join(&app, &mut owner, &unique("manage-member"), "member").await;
    app.drain_consumers().await;

    // Only admins and owners manage (spec §3.7 item 27).
    let (status, _) = member
        .call(Method::GET, "/v1/notifications/channels", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member does not manage");

    // The kinds a team may add, with their schemas (the console's channel form): a browser is not
    // among them, the people channels are.
    let (status, _) = member
        .call(Method::GET, "/v1/notifications/kinds", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member does not manage");
    let (status, kinds) = owner
        .call(Method::GET, "/v1/notifications/kinds", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{kinds}");
    let kind = |name: &str| {
        kinds
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["kind"] == name)
            .cloned()
    };
    assert_eq!(
        kind("slack").unwrap()["secret_fields"],
        json!(["url"]),
        "{kinds}"
    );
    assert!(
        kind("slack").unwrap()["config_schema"].is_object(),
        "{kinds}"
    );
    assert_eq!(
        kind("email").unwrap()["secret_fields"],
        json!(["url", "api_key"])
    );
    assert!(kind("in_app").is_some(), "{kinds}");
    assert!(
        kind("webpush").is_none(),
        "a browser subscribes itself: {kinds}"
    );

    // A Slack channel: its webhook URL sealed, read back masked.
    let (url, got) = hook().await;
    let (status, slack) = owner
        .call(
            Method::POST,
            "/v1/notifications/channels",
            Some(json!({ "kind": "slack", "name": "ops", "secrets": { "url": url } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{slack}");
    let slack_id = slack["id"].as_str().unwrap().to_owned();
    assert_eq!(slack["config"]["url"], "…cret", "masked: {slack}");
    let stored: (Value, Option<String>) =
        sqlx::query_as("SELECT config, secret_sealed FROM p_notifications.channels WHERE id = $1")
            .bind(&slack_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(stored.0.get("url").is_none(), "{:?}", stored.0);
    assert!(stored.1.is_some_and(|s| !s.contains("ops-webhook-secret")));

    // Refused: a kind there is none of, a private address, a field the kind does not have.
    for (body, why) in [
        (json!({ "kind": "pager", "name": "x" }), "an unknown kind"),
        (
            json!({ "kind": "slack", "name": "x", "config": { "url": "http://10.0.0.1/hook" } }),
            "a private address",
        ),
        (
            json!({ "kind": "email", "name": "x", "config": { "recipents": {} } }),
            "a misspelt field",
        ),
        (
            json!({ "kind": "email", "name": "x",
                    "config": { "via": { "transport": "smtp", "from": "Ops <ops@x.example>",
                                         "url": "https://smtp.x.example" } } }),
            "a team server's URL that is not SMTP",
        ),
    ] {
        let (status, body) = owner
            .call(Method::POST, "/v1/notifications/channels", Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {body}");
    }

    // A change that leaves the credential out keeps it.
    let (status, renamed) = owner
        .call(
            Method::PATCH,
            &format!("/v1/notifications/channels/{slack_id}"),
            Some(json!({ "name": "ops alerts", "config": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "ops alerts");
    assert_eq!(renamed["config"]["url"], "…cret", "kept: {renamed}");

    // Test: a sample notice through the real path, and what the service said.
    let (status, tested) = owner
        .call(
            Method::POST,
            &format!("/v1/notifications/channels/{slack_id}/test"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(tested["status"], 200, "{tested}");
    {
        let heard = got.lock().unwrap();
        assert_eq!(heard.len(), 1, "{heard:?}");
        let title = heard[0]["attachments"][0]["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(title.starts_with("Test: "), "{title}");
    }

    // A rule made through the actions route takes a real event to the channel.
    let (status, rule) = owner
        .call(
            Method::POST,
            "/v1/actions/notifications.rules.create",
            Some(
                json!({ "input": { "name": "members", "match": { "events": ["member.*"] },
                                    "channel_ids": [slack_id] } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rule}");
    let rule_id = rule["id"].as_str().unwrap().to_owned();
    for (body, why) in [
        (
            json!({ "name": "x", "channel_ids": ["nch_someone_elses"] }),
            "another team's channel",
        ),
        (
            json!({ "name": "x", "scope": { "project": ["prj_1"] }, "channel_ids": [slack_id] }),
            "a misspelt scope field",
        ),
        (
            json!({ "name": "x", "delivery": "sometimes", "channel_ids": [slack_id] }),
            "an unknown delivery",
        ),
    ] {
        let (status, body) = owner
            .call(Method::POST, "/v1/notifications/rules", Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {body}");
    }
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
    until_heard(&app, &got, 2).await;
    assert_eq!(
        got.lock().unwrap().len(),
        2,
        "the rule routed the role change"
    );

    // Off, and on again.
    let (_, off) = owner
        .call(
            Method::POST,
            &format!("/v1/notifications/channels/{slack_id}/enable"),
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(off["state"], "disabled", "{off}");
    let (_, on) = owner
        .call(
            Method::POST,
            &format!("/v1/notifications/channels/{slack_id}/enable"),
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(on["state"], "active", "{on}");

    // An email channel's fixed address: a link that opens a page, whose button confirms it.
    let oncall = format!("oncall-{tag}@shop.example");
    let (status, email) = owner
        .call(
            Method::POST,
            "/v1/notifications/channels",
            Some(json!({ "kind": "email", "name": "on call",
                         "config": { "recipients": { "roles": ["owner"] } },
                         "addresses": [oncall] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{email}");
    let email_id = email["id"].as_str().unwrap().to_owned();
    assert_eq!(
        email["addresses"],
        json!([{ "address": oncall, "confirmed": false }])
    );
    let link = app
        .link_for(&oncall, "/v1/notifications/email/confirm?token=")
        .await;
    let path = &link[link.find("/v1/").unwrap()..];
    let mut stranger = app.client();
    let (status, _, page) = stranger.call_raw(Method::GET, path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&page).contains("method=\"post\""),
        "a button, not a confirmation"
    );
    let (_, listed) = owner
        .call(
            Method::GET,
            &format!("/v1/notifications/channels/{email_id}"),
            None,
        )
        .await;
    assert_eq!(
        listed["addresses"][0]["confirmed"], false,
        "opening confirms nothing"
    );
    let (status, _, done) = stranger.call_raw(Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&done));
    let (_, listed) = owner
        .call(
            Method::GET,
            &format!("/v1/notifications/channels/{email_id}"),
            None,
        )
        .await;
    assert_eq!(listed["addresses"][0]["confirmed"], true, "{listed}");
    let (status, _, _) = stranger.call_raw(Method::POST, path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a link confirms once");

    // The rules editor's preview: the email channel's owner and its confirmed address; the Slack
    // channel is its own audience; another team's channel is refused.
    let (status, preview) = owner
        .call(
            Method::POST,
            "/v1/notifications/rules/preview",
            Some(json!({ "channel_ids": [slack_id, email_id] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let of = |id: &str| {
        preview
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["channel_id"] == id)
            .cloned()
            .unwrap()
    };
    let email_reach = of(&email_id);
    assert_eq!(email_reach["addresses"], json!([oncall]), "{preview}");
    let people = email_reach["people"].as_array().unwrap();
    assert!(
        people.len() == 1 && people[0]["role"] == "owner",
        "the owner, by role: {preview}"
    );
    assert_eq!(of(&slack_id)["people"], json!([]), "{preview}");
    let (status, _) = owner
        .call(
            Method::POST,
            "/v1/notifications/rules/preview",
            Some(json!({ "channel_ids": ["nch_someone_elses"] })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "only the team's own channels"
    );

    // A rule to both; deleting one channel takes it out of the rule.
    let (status, both) = owner
        .call(
            Method::PATCH,
            &format!("/v1/notifications/rules/{rule_id}"),
            Some(json!({ "channel_ids": [slack_id, email_id] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{both}");
    let (status, _) = owner
        .call(
            Method::DELETE,
            &format!("/v1/notifications/channels/{email_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, rules) = owner
        .call(Method::GET, "/v1/notifications/rules", None)
        .await;
    let ours = rules
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == rule_id)
        .unwrap();
    assert_eq!(ours["channel_ids"], json!([slack_id]), "{ours}");

    // The actions answer what the routes do; every change is audited.
    let (status, by_action) = owner
        .call(
            Method::POST,
            "/v1/actions/notifications.channels.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_action}");
    let (_, by_route) = owner
        .call(Method::GET, "/v1/notifications/channels", None)
        .await;
    assert_eq!(by_action, by_route, "one answer on both surfaces");
    assert!(
        by_route
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == slack_id && c["config"]["url"] == "…cret"),
        "{by_route}"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE workspace_id = $1 AND action LIKE 'notifications.%'",
    )
    .bind(&workspace)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(audited >= 8, "each change audited: {audited}");
    let (status, _) = owner
        .call(
            Method::DELETE,
            &format!("/v1/notifications/rules/{rule_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}
