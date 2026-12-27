//! The live tier (rule R144): tests against the real providers, each gated on its own credentials.
//! `.github/workflows/live.yml` runs them nightly and on demand before a sign-off.
//!
//! **Kept out of the normal run.** This module is compiled only with the server's `live` cargo
//! feature, which no default turns on, so `cargo test` (CI's `e2e` and `e2e-roles` jobs) never builds
//! or runs it. With the feature on, each test also needs `ONE_LIVE=1` and its own variables;
//! without them it prints one line naming what is missing and passes, so a run never fails or
//! hangs for want of credentials. It shares the e2e harness (`crate::e2e`) but is not part of that
//! suite.
//!
//! ```text
//! ONE_LIVE=1 DATABASE_URL=postgres://one:one@localhost:55441/one_live ONE_OPENROUTER_API_KEY=… \
//!   cargo test -p ever-one-server --features live --bin ever-one live:: -- --nocapture
//! ```
//!
//! | Test | Variables (`A or B`: either name) |
//! |---|---|
//! | `openrouter_turn_is_answered_and_billed_at_cost_live` | `DATABASE_URL`, `ONE_OPENROUTER_API_KEY` or `OPENROUTER_API_KEY`; optional `ONE_ASSISTANT_MODEL` |
//! | `stripe_test_mode_runs_us7_live` | `DATABASE_URL`, `STRIPE_SECRET_KEY` (`sk_test_…` only), `STRIPE_WEBHOOK_SECRET`, `STRIPE_PRICE_PRO`, `STRIPE_PRICE_METER_CONTROL_PLANE`; optional `STRIPE_PRICE_ENTERPRISE` |
//! | `github_app_push_reaches_the_watch_live` | `DATABASE_URL`, `ONE_GITHUB_APP_ID` or `GITHUB_APP_ID`, `ONE_GITHUB_APP_PRIVATE_KEY` or `GITHUB_APP_PRIVATE_KEY`, `ONE_LIVE_GITHUB_INSTALLATION_ID`, `ONE_LIVE_GITHUB_REPO` (`owner/name`); optional `ONE_LIVE_GITHUB_BRANCH` (default: the repository's default branch), `ONE_GITHUB_WEBHOOK_SECRET` or `GITHUB_WEBHOOK_SECRET` |
//! | `runner_k8s_runs_a_job_and_cleans_up_live` | `ONE_LIVE_K8S_API_SERVER`, `ONE_K8S_TOKEN`, `ONE_LIVE_K8S_NAMESPACE`; optional `ONE_K8S_CA_CERT` (PEM), `ONE_LIVE_K8S_IMAGE`, `ONE_LIVE_K8S_SERVICE_ACCOUNT` |
//!
//! `STRIPE_*`, `ONE_OPENROUTER_API_KEY`, `ONE_GITHUB_*`, `ONE_K8S_TOKEN` and `ONE_K8S_CA_CERT` are
//! the names the plugins read in a deployment (`ONE_K8S_CA_CERT` from ever-co/one#65), so one set
//! of values serves both. The bare `OPENROUTER_API_KEY` and `GITHUB_*` work only here: the tests
//! hand those values to the plugins through their config. `ONE_LIVE_*` are the tests' own.
//!
//! **Guards.** With `ONE_LIVE=1`, every test refuses a `STRIPE_SECRET_KEY` that is not a test-mode
//! key (`sk_test_…`), since any app a test starts would take it. The GitHub test commits only to a
//! repository whose name says `live` or `test`, or to an explicit `ONE_LIVE_GITHUB_BRANCH` that is
//! not the repository's default branch.
//!
//! Every test cleans up after itself, also when it fails, and a cleanup that fails is logged
//! without hiding the test's own failure: the Stripe customer goes (and its subscription with it),
//! the GitHub test's files are deleted again (its commits, and the delete commits, stay in the
//! branch's history), the Job and its Secret are deleted. Nothing here prints a credential or a
//! token minted from one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::too_many_lines,
    reason = "assertions in tests are the point; a skip line is for the human running them"
)]

use std::collections::{BTreeMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine as _;
use futures_util::FutureExt as _;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::Row as _;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use tokio::time::Instant;
use tower::ServiceExt as _;

use crate::e2e::{App, Client, app_with, beat, billing_until, run_job, unique, used_of};

/// The public URL the test apps run at (nothing listens there; links are only parsed).
const PUBLIC_URL: &str = "http://localhost:8970";

// ── the gate ────────────────────────────────────────────────────────────────

/// The variables one live test runs with, by the first name of each requirement.
struct Vars(BTreeMap<&'static str, String>);

impl Vars {
    fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }
}

/// A variable's value; empty counts as unset.
fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The first of `names` that is set.
fn env_any(names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| env(n))
}

/// The test's variables when `ONE_LIVE=1` and every requirement is set. Otherwise one line naming
/// everything missing, and `None`: the test then passes having done nothing. A requirement written
/// `A|B` is met by `A`, or by `B` as its other name, and is read back as `A`.
///
/// # Panics
/// With `ONE_LIVE=1`, when `STRIPE_SECRET_KEY` is set to anything but a test-mode key: every app a
/// live test starts would hand it to `payments-stripe`. The key itself is never printed.
fn armed(test: &str, needs: &[&'static str]) -> Option<Vars> {
    let mut missing = Vec::new();
    if env("ONE_LIVE").as_deref() == Some("1") {
        assert!(
            env("STRIPE_SECRET_KEY").is_none_or(|key| key.starts_with("sk_test_")),
            "{test}: STRIPE_SECRET_KEY is not a test-mode secret key (`sk_test_…`): the live tier \
             never runs against live Stripe"
        );
    } else {
        missing.push("ONE_LIVE=1".to_owned());
    }
    let mut found = BTreeMap::new();
    for need in needs {
        let first = need.split('|').next().unwrap_or(need);
        match need.split('|').find_map(env) {
            Some(value) => {
                found.insert(first, value);
            }
            None => missing.push(need.replace('|', " or ")),
        }
    }
    if missing.is_empty() {
        Some(Vars(found))
    } else {
        eprintln!("{test}: skipped, missing {}", missing.join(", "));
        None
    }
}

/// Runs `body`, then `cleanup` whatever happened, then fails if `body` did. The cleanup reports
/// its own failures and never panics; should it still, that is logged and the body's failure stays
/// the one reported (a cleanup panic after a passing body fails the test).
async fn with_cleanup(body: impl Future<Output = ()>, cleanup: impl Future<Output = ()>) {
    let outcome = AssertUnwindSafe(body).catch_unwind().await;
    let cleaned = AssertUnwindSafe(cleanup).catch_unwind().await;
    match (outcome, cleaned) {
        (Err(panic), cleaned) => {
            if cleaned.is_err() {
                eprintln!("the cleanup failed too (after the failure below)");
            }
            std::panic::resume_unwind(panic);
        }
        (Ok(()), Err(panic)) => std::panic::resume_unwind(panic),
        (Ok(()), Ok(())) => {}
    }
}

/// Logs a cleanup step that failed (cleanups report, never panic).
fn cleanup_failed(test: &str, what: &str, why: &str) {
    eprintln!("{test}: cleanup could not {what}: {why}");
}

/// An HTTP client for what a test sets up and checks behind the plugins.
fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("ever-one-live-tests")
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

/// A short tag for this run's names.
fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned()
}

/// Sleeps until `at` has passed.
async fn wait_until(at: OffsetDateTime) {
    while OffsetDateTime::now_utc() < at {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Posts `body` to the app's router as a provider's webhook delivery with these headers. The
/// answer as JSON, or as a JSON string when it is plain text.
async fn deliver(
    app: &App,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

/// A new team of a newly signed-in person: the client (the team is its active one) and the id.
async fn team(app: &App, who: &str, name: &str) -> (Client, String) {
    let mut person = app.sign_in(&unique(who)).await;
    let (status, team) = person
        .call(Method::POST, "/v1/teams", Some(json!({ "name": name })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let id = team["id"].as_str().unwrap().to_owned();
    (person, id)
}

// ── OpenRouter: one assistant turn ──────────────────────────────────────────

/// Polls a conversation, running due jobs in-line as the worker would, until it stops thinking.
async fn settled(app: &App, client: &mut Client, id: &str, within: Duration) -> Value {
    let deadline = Instant::now() + within;
    loop {
        app.drain_jobs().await;
        let (status, convo) = client
            .call(
                Method::GET,
                &format!("/v1/assistant/conversations/{id}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{convo}");
        if convo["state"] != "thinking" {
            return convo;
        }
        assert!(
            Instant::now() < deadline,
            "the conversation never settled: {convo}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// One real model turn through the assistant and the `model-openrouter` gateway (spec 001 D9): the
/// answer is stored with the tokens and the cost OpenRouter reported, and billing meters that cost
/// once, at cost (R124: `ai_cost_micro_usd` is passed through 1:1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openrouter_turn_is_answered_and_billed_at_cost_live() {
    let Some(vars) = armed(
        "openrouter_turn_is_answered_and_billed_at_cost_live",
        &["DATABASE_URL", "ONE_OPENROUTER_API_KEY|OPENROUTER_API_KEY"],
    ) else {
        return;
    };
    // The key reaches the plugin through its config, as an operator's would. The model is the
    // plugin's default unless `ONE_ASSISTANT_MODEL` names another (the plugin reads it itself).
    let Some(app) = app_with(
        PUBLIC_URL,
        json!({
            "assistant": { "gateway": "openrouter" },
            "model-openrouter": { "api_key": vars.get("ONE_OPENROUTER_API_KEY") },
        }),
    )
    .await
    else {
        return;
    };
    let (mut owner, team_id) = team(&app, "live-ai", &format!("Live AI {}", tag())).await;
    let (status, created) = owner
        .call(
            Method::POST,
            "/v1/assistant/conversations",
            Some(json!({ "content": "Reply with the single word: pong. Do not use any tool." })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let convo = settled(&app, &mut owner, &id, Duration::from_secs(180)).await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let answer = convo["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .cloned()
        .expect("an assistant message");
    assert_eq!(
        answer["status"], "done",
        "the turn failed (the message says why): {answer}"
    );
    let text = answer["content"].as_str().unwrap_or_default();
    assert!(
        !text.trim().is_empty(),
        "the model answered nothing: {convo}"
    );

    // What the turn recorded per model call: tokens and OpenRouter's own cost (`usage.include`).
    let pool = app.inspect();
    let calls = sqlx::query(
        "SELECT id, prompt_tokens, completion_tokens, cost_micro_usd FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'assistant' AND prompt_tokens IS NOT NULL
          ORDER BY seq",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(!calls.is_empty(), "no model call was recorded");
    let mut total = 0;
    let mut billed = Vec::new();
    for call in &calls {
        let message: String = call.get("id");
        let prompt: Option<i64> = call.get("prompt_tokens");
        let completion: Option<i64> = call.get("completion_tokens");
        let cost: Option<i64> = call.get("cost_micro_usd");
        assert!(
            prompt.unwrap_or(0) > 0 && completion.unwrap_or(0) > 0,
            "OpenRouter reported no token usage for {message}"
        );
        let cost =
            cost.expect("OpenRouter reported no cost (the request asks for `usage.include`)");
        assert!(
            cost > 0,
            "a priced model costs something; pick one with ONE_ASSISTANT_MODEL"
        );
        total += cost;
        billed.push((format!("assistant:{message}"), cost));
    }

    // Billing meters exactly that, once per call, on the conversation's team.
    let b = billing_until(&app, &mut owner, |b| {
        used_of(b, "ai_cost_micro_usd") == total
    })
    .await;
    assert_eq!(b["plan"]["key"], "hobby", "{b}");
    for (usage, cost) in &billed {
        let row = sqlx::query(
            "SELECT workspace_id, meter, quantity, source FROM p_billing.usage WHERE id = $1",
        )
        .bind(usage)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("no usage row {usage}: {e}"));
        assert_eq!(row.get::<String, _>("workspace_id"), team_id);
        assert_eq!(row.get::<String, _>("meter"), "ai_cost_micro_usd");
        assert_eq!(row.get::<String, _>("source"), "assistant");
        assert_eq!(
            row.get::<i64, _>("quantity"),
            *cost,
            "R124: AI is billed at cost, never marked up"
        );
    }
}

// ── Stripe test mode: the US7 run ───────────────────────────────────────────

/// The builder-time Prices' rate: $0.10 an hour, in cents per second, rounded up at 12 places
/// (spec 013).
const BUILDER_CENTS_PER_SECOND: &str = "0.002777777778";
/// The Stripe meters spec 013 added.
const BUILDER_METER: &str = "ever_builder_seconds";
const CONTROL_PLANE_METER: &str = "ever_control_plane_cents";

/// Stripe's REST API with the test-mode key, for what the test sets up and checks behind the
/// plugin. Errors are reported by Stripe's message only.
struct StripeApi {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl StripeApi {
    /// One call, without panicking (cleanups use it): an unreachable Stripe is an `Err`.
    async fn try_call(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<(u16, Value), String> {
        let request = self
            .http
            .request(method.clone(), format!("{}{path}", self.base))
            .bearer_auth(&self.key);
        let request = if method == Method::GET {
            request.query(params)
        } else {
            request.form(params)
        };
        let response = request
            .send()
            .await
            .map_err(|e| format!("Stripe is unreachable: {}", e.without_url()))?;
        let status = response.status().as_u16();
        Ok((status, response.json().await.unwrap_or(Value::Null)))
    }

    async fn ok(&self, method: Method, path: &str, params: &[(&str, &str)]) -> Value {
        let (status, body) = self
            .try_call(method.clone(), path, params)
            .await
            .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {}",
            body["error"]["message"]
        );
        body
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Value {
        self.ok(Method::GET, path, query).await
    }

    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Value {
        self.ok(Method::POST, path, form).await
    }
}

/// A Price's unit amount in cents as written (`unit_amount_decimal`), without trailing zeros.
fn cents(price: &Value) -> String {
    let raw = price["unit_amount_decimal"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| price["unit_amount"].as_i64().map(|c| c.to_string()))
        .unwrap_or_default();
    if raw.contains('.') {
        raw.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        raw
    }
}

/// Checks that `price` is an active, metered USD Price on the summing meter `event_name`, and
/// returns its unit amount in cents and the meter's id.
async fn metered_price(
    stripe: &StripeApi,
    price: &str,
    meters: &[Value],
    event_name: &str,
) -> (String, String) {
    let p = stripe.get(&format!("/v1/prices/{price}"), &[]).await;
    assert_eq!(p["active"], true, "{price} is archived");
    assert_eq!(p["currency"], "usd", "{price}");
    assert_eq!(
        p["recurring"]["usage_type"], "metered",
        "{price} must be metered: a plan checkout sends no quantity (spec 013)"
    );
    let meter_id = p["recurring"]["meter"]
        .as_str()
        .unwrap_or_else(|| panic!("{price} is not on a billing meter (`recurring.meter`)"));
    let meter = meters
        .iter()
        .find(|m| m["id"] == meter_id)
        .unwrap_or_else(|| panic!("{price}'s meter {meter_id} is not an active meter"));
    assert_eq!(
        meter["event_name"], event_name,
        "{price} must bill the `{event_name}` meter"
    );
    assert_eq!(
        meter["default_aggregation"]["formula"], "sum",
        "{event_name} sums"
    );
    (cents(&p), meter_id.to_owned())
}

/// The `customer.subscription.created` event Stripe recorded for `subscription`.
async fn subscription_created(stripe: &StripeApi, subscription: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let events = stripe
            .get(
                "/v1/events",
                &[("type", "customer.subscription.created"), ("limit", "100")],
            )
            .await;
        if let Some(event) = events["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e["data"]["object"]["id"] == subscription)
        {
            return event.clone();
        }
        assert!(
            Instant::now() < deadline,
            "Stripe recorded no `customer.subscription.created` for {subscription}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Polls a meter's summary for `customer` from `since` until it reaches `want` (Stripe counts
/// meter events asynchronously).
async fn meter_reaches(
    stripe: &StripeApi,
    meter: &str,
    customer: &str,
    since: OffsetDateTime,
    want: i64,
) {
    let start = (since.unix_timestamp().div_euclid(60) * 60).to_string();
    let want_f = f64::from(i32::try_from(want).unwrap());
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let end =
            ((OffsetDateTime::now_utc().unix_timestamp() + 120).div_euclid(60) * 60).to_string();
        let summaries = stripe
            .get(
                &format!("/v1/billing/meters/{meter}/event_summaries"),
                &[
                    ("customer", customer),
                    ("start_time", &start),
                    ("end_time", &end),
                    ("limit", "100"),
                ],
            )
            .await;
        let total: f64 = summaries["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["aggregated_value"].as_f64())
            .sum();
        if (total - want_f).abs() < 0.5 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Stripe's meter {meter} counts {total} for this customer, not {want}, after 5 minutes"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// An invoice line's Price id, in the shape of any API version.
fn line_price(line: &Value) -> Option<&str> {
    line["price"]["id"]
        .as_str()
        .or_else(|| line["pricing"]["price_details"]["price"].as_str())
        .or_else(|| line["price"].as_str())
        .or_else(|| line["plan"]["id"].as_str())
}

/// Compute's report of node time on a connected cloud (`compute.byo_node_minutes`), published as
/// compute publishes it.
async fn node_time(app: &App, team_id: &str, server: &str, id: &str, minutes: i64) {
    let mut tx = app.inspect().begin().await.unwrap();
    ever_one_db::OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(
            format!("compute:{team_id}"),
            "compute.byo_node_minutes",
            json!({ "id": id, "workspace_id": team_id, "server_id": server,
                    "cluster": "cloud:digitalocean", "minutes": minutes }),
        ),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// What the US7 run created in Stripe, for the cleanup.
#[derive(Default)]
struct StripeMade {
    customer: Option<String>,
    session: Option<String>,
}

/// Spec 004 §3 against Stripe's test mode, through `payments-stripe`'s real client: Hobby →
/// metered minutes → the Pro checkout → the spend cap pauses → raised, it resumes → cancel now.
/// Along the way, spec 013's live check: the Prices and meters are as specified, a Pro
/// checkout on the metered builder Price succeeds with no quantity, both new meters' events are
/// accepted, and the final invoice carries the flushed builder and node time, its control-plane
/// line equal to the fee and its builder line within 1¢ of the closed period's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stripe_test_mode_runs_us7_live() {
    let Some(vars) = armed(
        "stripe_test_mode_runs_us7_live",
        &[
            "DATABASE_URL",
            "STRIPE_SECRET_KEY",
            "STRIPE_WEBHOOK_SECRET",
            "STRIPE_PRICE_PRO",
            "STRIPE_PRICE_METER_CONTROL_PLANE",
        ],
    ) else {
        return;
    };
    // Never live Stripe: `armed` refused any key but `sk_test_…` before any app could start.
    let stripe = StripeApi {
        http: http(),
        base: "https://api.stripe.com".into(),
        key: vars.get("STRIPE_SECRET_KEY").to_owned(),
    };
    let pro = vars.get("STRIPE_PRICE_PRO").to_owned();
    let control_plane = vars.get("STRIPE_PRICE_METER_CONTROL_PLANE").to_owned();

    // ── 0. The Stripe objects (item 8's table) ─────────────────────────────
    let meters = stripe
        .get(
            "/v1/billing/meters",
            &[("status", "active"), ("limit", "100")],
        )
        .await["data"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let (rate, builder_meter) = metered_price(&stripe, &pro, &meters, BUILDER_METER).await;
    assert_eq!(rate, BUILDER_CENTS_PER_SECOND, "STRIPE_PRICE_PRO's rate");
    if let Some(enterprise) = env("STRIPE_PRICE_ENTERPRISE") {
        let (rate, _) = metered_price(&stripe, &enterprise, &meters, BUILDER_METER).await;
        assert_eq!(
            rate, BUILDER_CENTS_PER_SECOND,
            "STRIPE_PRICE_ENTERPRISE's rate"
        );
    }
    let (rate, control_plane_meter) =
        metered_price(&stripe, &control_plane, &meters, CONTROL_PLANE_METER).await;
    assert_eq!(rate, "1", "STRIPE_PRICE_METER_CONTROL_PLANE is 1¢ per unit");

    let Some(app) = app_with(PUBLIC_URL, json!({ "billing": { "provider": "stripe" } })).await
    else {
        return;
    };
    let made = Mutex::new(StripeMade::default());
    let run = Us7 {
        app: &app,
        stripe: &stripe,
        secret: vars.get("STRIPE_WEBHOOK_SECRET"),
        pro: &pro,
        control_plane: &control_plane,
        builder_meter: &builder_meter,
        control_plane_meter: &control_plane_meter,
        made: &made,
    };
    with_cleanup(Box::pin(run.go()), async {
        const NAME: &str = "stripe_test_mode_runs_us7_live";
        let (customer, session) = {
            let made = made
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (made.customer.clone(), made.session.clone())
        };
        if let Some(session) = session {
            // Open only if the run stopped before expiring it; an expired one refuses, harmlessly.
            let expire = format!("/v1/checkout/sessions/{session}/expire");
            if let Err(e) = stripe.try_call(Method::POST, &expire, &[]).await {
                cleanup_failed(NAME, &format!("expire {session}"), &e);
            }
        }
        if let Some(customer) = customer {
            // Deleting the customer cancels any subscription it still has, at once.
            match stripe
                .try_call(Method::DELETE, &format!("/v1/customers/{customer}"), &[])
                .await
            {
                Ok((200, _)) => {}
                Ok((status, body)) => cleanup_failed(
                    NAME,
                    &format!("delete {customer}"),
                    &format!("{status} {}", body["error"]["message"]),
                ),
                Err(e) => cleanup_failed(NAME, &format!("delete {customer}"), &e),
            }
        }
    })
    .await;
}

/// One US7 run's inputs.
struct Us7<'a> {
    app: &'a App,
    stripe: &'a StripeApi,
    secret: &'a str,
    pro: &'a str,
    control_plane: &'a str,
    builder_meter: &'a str,
    control_plane_meter: &'a str,
    made: &'a Mutex<StripeMade>,
}

impl Us7<'_> {
    async fn go(self) {
        use ever_one_billing_api::{BillingGates, GatedWork, Meter, Metering, UsageEvent};

        let Us7 {
            app,
            stripe,
            secret,
            pro,
            control_plane,
            builder_meter,
            control_plane_meter,
            made,
        } = self;
        let pool = app.inspect();
        let tag = tag();
        let (mut owner, team_id) = team(app, "live-payer", &format!("Live billing {tag}")).await;
        let ws: ever_one_core::WorkspaceId = team_id.parse().unwrap();
        let resources = app.assembled.composition.host.resources();
        let metering = resources.get::<Metering>().unwrap();
        let gates = resources.get::<BillingGates>().unwrap();

        // ── 1. Hobby, no card (R31) ────────────────────────────────────────────
        let (status, b) = owner.call(Method::GET, "/v1/billing", None).await;
        assert_eq!(status, StatusCode::OK, "{b}");
        assert_eq!(b["plan"]["key"], "hobby");
        assert_eq!(
            b["provider"], "stripe",
            "payments-stripe is configured: {b}"
        );

        // ── 2. Metered minutes: free within Hobby's hour, then paused (no card yet) ──
        metering
            .record(UsageEvent::now(
                ws,
                Meter::RunnerSeconds,
                3_000,
                "live",
                &format!("{tag}-a"),
            ))
            .await
            .unwrap();
        let b = billing_until(app, &mut owner, |b| used_of(b, "runner_seconds") == 3_000).await;
        assert_eq!(b["spent_minor"], 0, "{b}");
        metering
            .record(UsageEvent::now(
                ws,
                Meter::RunnerSeconds,
                1_000,
                "live",
                &format!("{tag}-b"),
            ))
            .await
            .unwrap();
        billing_until(app, &mut owner, |b| b["standing"] == "paused_by_cap").await;
        assert!(gates.check(ws, GatedWork::TaskStart).await.is_err());

        // ── 3. Upgrade: a hosted Checkout on the metered builder Price, no quantity ──
        let (status, c) = owner
            .call(
                Method::POST,
                "/v1/billing/checkout",
                Some(json!({ "plan": "pro" })),
            )
            .await;
        // Billing made the customer before the session: kept for the cleanup before any assert.
        let customer: Option<String> = sqlx::query_scalar(
            "SELECT customer_id FROM p_billing.accounts WHERE workspace_id = $1",
        )
        .bind(&team_id)
        .fetch_one(pool)
        .await
        .unwrap();
        made.lock().unwrap().customer.clone_from(&customer);
        assert_eq!(
            status,
            StatusCode::OK,
            "Stripe refused the plan checkout: {c}"
        );
        let customer = customer.expect("the team's Stripe customer");
        let session = c["id"].as_str().unwrap().to_owned();
        made.lock().unwrap().session = Some(session.clone());
        assert!(session.starts_with("cs_test_"), "{c}");
        assert!(
            c["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("https://checkout.stripe.com/")),
            "{c}"
        );
        let items = stripe
            .get(
                &format!("/v1/checkout/sessions/{session}/line_items"),
                &[("limit", "10")],
            )
            .await;
        let mut on_offer: Vec<String> = items["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| i["price"]["id"].as_str().map(str::to_owned))
            .collect();
        on_offer.sort();
        let mut expected = vec![pro.to_owned(), control_plane.to_owned()];
        expected.sort();
        assert_eq!(
            on_offer, expected,
            "the builder Price and the control plane's ride on every plan checkout"
        );
        // The hosted page needs a browser. The session is expired instead, and the subscription
        // is created through the API as the page's completion creates it: the session's Prices
        // and metadata, paid with Stripe's test card.
        stripe
            .post(&format!("/v1/checkout/sessions/{session}/expire"), &[])
            .await;
        let card = stripe
            .post(
                "/v1/payment_methods/pm_card_visa/attach",
                &[("customer", &customer)],
            )
            .await;
        let card = card["id"].as_str().unwrap().to_owned();
        stripe
            .post(
                &format!("/v1/customers/{customer}"),
                &[("invoice_settings[default_payment_method]", &card)],
            )
            .await;
        let subscription = stripe
            .post(
                "/v1/subscriptions",
                &[
                    ("customer", &customer),
                    ("items[0][price]", pro),
                    ("items[1][price]", control_plane),
                    ("metadata[plan]", "pro"),
                ],
            )
            .await;
        assert_eq!(subscription["status"], "active", "{subscription}");
        let subscription = subscription["id"].as_str().unwrap().to_owned();

        // Billing converges from a delivery (R36). A real one needs a public URL this run does not
        // have, so Stripe's own event is read back from the Events API and signed with
        // STRIPE_WEBHOOK_SECRET as Stripe signs a delivery.
        let event = subscription_created(stripe, &subscription).await;
        let body = event.to_string();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let forged = format!("t={now},v1=00");
        let (status, _) = deliver(
            app,
            "/v1/hooks/payments/stripe",
            &[("stripe-signature", &forged)],
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "an unverified delivery");
        let signature =
            ever_one_plugin_payments_stripe::webhook::sign_for_test(secret, now, body.as_bytes());
        let (status, ack) = deliver(
            app,
            "/v1/hooks/payments/stripe",
            &[("stripe-signature", &signature)],
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ack}");
        assert_eq!(ack["received"], event["id"], "{ack}");
        // The alias path, the same delivery again: acknowledged, acted on once.
        let (status, _) = deliver(
            app,
            "/api/webhooks/stripe",
            &[("stripe-signature", &signature)],
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let acted: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_billing.provider_events WHERE provider = 'stripe' AND id = $1",
        )
        .bind(event["id"].as_str().unwrap())
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(acted, 1, "the replayed delivery is acted on once");
        let b = billing_until(app, &mut owner, |b| b["plan"]["key"] == "pro").await;
        assert_eq!(b["status"], "active", "{b}");
        assert_eq!(
            b["standing"], "active",
            "a new period: the Hobby overage closed with it ({b})"
        );
        assert!(gates.check(ws, GatedWork::TaskStart).await.is_ok());
        let period_start = OffsetDateTime::parse(
            b["period_start"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        // Everything below is dated after Stripe's period start, whatever the clocks' skew.
        wait_until(period_start + time::Duration::seconds(5)).await;

        // ── 4. The spend cap pauses (R34): a connected cluster's $10 minimum on a $5 cap ──
        let (status, body) = owner
            .call(
                Method::PUT,
                "/v1/billing/cap",
                Some(json!({ "cap_minor": 500 })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let server = format!("srv_live_{tag}");
        node_time(
            app,
            &team_id,
            &server,
            &format!("compute-node:{server}:1"),
            146_000,
        )
        .await;
        let b = billing_until(app, &mut owner, |b| b["standing"] == "paused_by_cap").await;
        assert_eq!(
            used_of(&b, "control_plane_cents"),
            1_000,
            "the minimum: {b}"
        );
        assert!(
            b["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("spend cap"),
            "{b}"
        );
        assert!(gates.check(ws, GatedWork::TaskStart).await.is_err());
        // Reported now: Stripe accepts the control-plane meter's event and counts it.
        run_job(app, "billing.report_usage").await;
        meter_reaches(stripe, control_plane_meter, &customer, period_start, 1_000).await;

        // ── 5. Raising the cap resumes ─────────────────────────────────────────
        let (status, _) = owner
            .call(
                Method::PUT,
                "/v1/billing/cap",
                Some(json!({ "cap_minor": 5_000 })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        billing_until(app, &mut owner, |b| b["standing"] == "active").await;
        assert!(gates.check(ws, GatedWork::ConsoleStart).await.is_ok());

        // ── 6. Builder and node time the cancel must flush, then cancel now ────
        // A builder minute inside the period (minutes are whole, from the database clock).
        let minute = period_start.unix_timestamp().div_euclid(60) * 60 + 65;
        wait_until(OffsetDateTime::from_unix_timestamp(minute).unwrap()).await;
        let (status, body) = beat(&mut owner, &team_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["recorded"], true, "{body}");
        // 599 more builders' minutes, written as their heartbeats write them: 600 builder-minutes
        // are 36,000 s, a dollar at $0.10 an hour, so the invoice's 1¢ tolerance means something.
        sqlx::query(
            "INSERT INTO p_billing.builder_minutes (workspace_id, account_id, minute)
             SELECT $1, 'live-builder-' || n, date_trunc('minute', now())
               FROM generate_series(1, 599) AS n",
        )
        .bind(&team_id)
        .execute(pool)
        .await
        .unwrap();
        // Node time compute reported and billing has not settled yet, made the way the closing
        // e2e makes it: 4,000 more node-minutes take the fee from $10.00 to $10.27.
        sqlx::query(
            "INSERT INTO p_billing.node_minutes (id, workspace_id, cluster, server_id, minutes, at, since)
             VALUES ($1, $2, 'cloud:digitalocean', $3, 4000, now(), now())",
        )
        .bind(format!("compute-node:{server}:2"))
        .bind(&team_id)
        .bind(&server)
        .execute(pool)
        .await
        .unwrap();
        let fee = 1_027;
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/billing/cancel",
                Some(json!({ "at_period_end": false })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let b = billing_until(app, &mut owner, |b| b["plan"]["key"] == "hobby").await;
        assert_eq!(b["status"], "canceled", "{b}");

        // Both new meters' events were accepted: every row reported, none set aside.
        let rows = sqlx::query(
            "SELECT meter, quantity, reported_at IS NOT NULL AS reported, report_error
               FROM p_billing.usage
              WHERE workspace_id = $1 AND billable
                AND meter IN ('builder_seconds', 'control_plane_cents')",
        )
        .bind(&team_id)
        .fetch_all(pool)
        .await
        .unwrap();
        let mut reported = BTreeMap::<String, i64>::new();
        for row in &rows {
            let meter: String = row.get("meter");
            let error: Option<String> = row.get("report_error");
            assert!(row.get::<bool, _>("reported"), "{meter} not reported");
            assert_eq!(error, None, "Stripe refused a {meter} event");
            *reported.entry(meter).or_default() += row.get::<i64, _>("quantity");
        }
        assert_eq!(
            reported.get("builder_seconds"),
            Some(&BUILDER_SECONDS),
            "the flushed builder minutes"
        );
        assert_eq!(reported.get("control_plane_cents"), Some(&fee));
        let accrued: i64 = sqlx::query_scalar(
            "SELECT accrued_cents FROM p_billing.control_plane WHERE workspace_id = $1",
        )
        .bind(&team_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(accrued, fee, "fee_cents on 150,000 node-minutes");
        // The cancel closes the Pro period, and then the sliver between that close and the
        // provider's answer: the period that was billed is the one that spent.
        let lines: Value = sqlx::query_scalar(
            "SELECT lines FROM p_billing.periods
              WHERE workspace_id = $1 AND paid ORDER BY spent_minor DESC LIMIT 1",
        )
        .bind(&team_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let builder_minor = lines
            .as_array()
            .into_iter()
            .flatten()
            .find(|l| l["meter"] == "builder_seconds")
            .and_then(|l| l["overage_minor"].as_i64())
            .expect("the closed period's builder line");
        assert_eq!(
            builder_minor, 100,
            "36,000 builder-seconds at $0.10 an hour"
        );
        meter_reaches(
            stripe,
            builder_meter,
            &customer,
            period_start,
            BUILDER_SECONDS,
        )
        .await;
        meter_reaches(stripe, control_plane_meter, &customer, period_start, fee).await;

        // ── 7. The final invoice (R37) ─────────────────────────────────────────
        let sub = stripe
            .get(&format!("/v1/subscriptions/{subscription}"), &[])
            .await;
        assert_eq!(sub["status"], "canceled", "{sub}");
        let invoice = sub["latest_invoice"]
            .as_str()
            .expect("the cancel cut a final invoice")
            .to_owned();
        // Stripe counts usage asynchronously: the lines are read for a few minutes.
        let deadline = Instant::now() + Duration::from_secs(300);
        let (state, control, builder) = loop {
            let state = stripe.get(&format!("/v1/invoices/{invoice}"), &[]).await["status"]
                .as_str()
                .unwrap_or("unknown")
                .to_owned();
            let lines = stripe
                .get(
                    &format!("/v1/invoices/{invoice}/lines"),
                    &[("limit", "100")],
                )
                .await;
            let lines = lines["data"].as_array().cloned().unwrap_or_default();
            let (control, builder) = (line_totals(&lines, control_plane), line_totals(&lines, pro));
            if control.0 == fee && builder.0 == BUILDER_SECONDS {
                break (state, control, builder);
            }
            assert!(
                Instant::now() < deadline,
                "after 5 minutes the final invoice {invoice} ({state}) bills {} control-plane \
                 units (want {fee}) and {} builder-seconds (want {BUILDER_SECONDS}): it misses \
                 usage reported just before the cancel (Stripe counts meter events \
                 asynchronously, and the invoice was cut first)",
                control.0,
                builder.0
            );
            tokio::time::sleep(Duration::from_secs(15)).await;
        };
        assert_eq!(
            control.1, fee,
            "the control-plane line equals fee_cents exactly (invoice {invoice}, {state})"
        );
        assert!(
            (builder.1 - builder_minor).abs() <= 1,
            "the builder line ({}¢) is within 1¢ of the closed period's ({builder_minor}¢) \
             (invoice {invoice}, {state})",
            builder.1
        );
    }
}

/// The builder time the US7 run bills: 600 builder-minutes.
const BUILDER_SECONDS: i64 = 36_000;

/// An invoice's quantity and amount (cents) on `price`, over all its lines.
fn line_totals(lines: &[Value], price: &str) -> (i64, i64) {
    lines
        .iter()
        .filter(|l| line_price(l) == Some(price))
        .fold((0, 0), |(q, a), l| {
            (
                q + l["quantity"].as_i64().unwrap_or(0),
                a + l["amount"].as_i64().unwrap_or(0),
            )
        })
}

// ── GitHub App: a push through the watch ────────────────────────────────────

/// GitHub's REST API as the App (a JWT) or an installation (a token). Responses that carry a
/// token are never printed.
struct GitHubApi {
    http: reqwest::Client,
    base: String,
    app_id: String,
    key: String,
}

impl GitHubApi {
    /// An App JWT with the claims `vcs-github` signs.
    fn jwt(&self) -> String {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        ever_one_crypto::rs256_jwt(
            &self.key,
            &json!({ "iat": now - 60, "exp": now + 540, "iss": self.app_id }),
        )
        .expect("ONE_GITHUB_APP_PRIVATE_KEY is a usable PEM")
    }

    /// One call, without panicking (cleanups use it): an unreachable GitHub is an `Err`.
    async fn try_call(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), String> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token)
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| format!("GitHub is unreachable: {}", e.without_url()))?;
        let status = response.status().as_u16();
        Ok((status, response.json().await.unwrap_or(Value::Null)))
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let what = format!("{method} {path}");
        self.try_call(method, path, token, body)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"))
    }

    /// An installation token for the test's own use, with `body`'s permissions.
    async fn token(&self, installation: &str, body: Value, why: &str) -> String {
        let (status, granted) = self
            .call(
                Method::POST,
                &format!("/app/installations/{installation}/access_tokens"),
                &self.jwt(),
                Some(body),
            )
            .await;
        assert_eq!(
            status, 201,
            "an installation token for {why}: {}",
            granted["message"]
        );
        granted["token"].as_str().unwrap().to_owned()
    }
}

/// The test repository, through a token that writes to it.
struct TestRepo<'a> {
    gh: &'a GitHubApi,
    token: String,
    owner: String,
    name: String,
    branch: String,
}

impl TestRepo<'_> {
    /// Commits `path` with `content` on the branch; the commit's SHA.
    async fn put(&self, path: &str, content: &str) -> String {
        let (status, body) = self
            .gh
            .call(
                Method::PUT,
                &format!("/repos/{}/{}/contents/{path}", self.owner, self.name),
                &self.token,
                Some(json!({
                    "message": format!("live test: add {path}"),
                    "content": base64::engine::general_purpose::STANDARD.encode(content),
                    "branch": self.branch,
                })),
            )
            .await;
        assert_eq!(status, 201, "committing {path}: {}", body["message"]);
        body["commit"]["sha"].as_str().unwrap().to_owned()
    }

    /// Deletes `path` again with a commit of its own (a cleanup: failures are logged, never
    /// raised).
    async fn remove(&self, path: &str) {
        const NAME: &str = "github_app_push_reaches_the_watch_live";
        let what = format!("remove {path}");
        let at = format!(
            "/repos/{}/{}/contents/{path}?ref={}",
            self.owner, self.name, self.branch
        );
        let file = match self.gh.try_call(Method::GET, &at, &self.token, None).await {
            Ok((404, _)) => return,
            Ok((200, file)) => file,
            Ok((status, body)) => {
                return cleanup_failed(NAME, &what, &format!("{status} {}", body["message"]));
            }
            Err(e) => return cleanup_failed(NAME, &what, &e),
        };
        let deleted = self
            .gh
            .try_call(
                Method::DELETE,
                &format!("/repos/{}/{}/contents/{path}", self.owner, self.name),
                &self.token,
                Some(json!({
                    "message": format!("live test: remove {path}"),
                    "sha": file["sha"],
                    "branch": self.branch,
                })),
            )
            .await;
        match deleted {
            Ok((200, _)) => {}
            Ok((status, body)) => {
                cleanup_failed(NAME, &what, &format!("{status} {}", body["message"]));
            }
            Err(e) => cleanup_failed(NAME, &what, &e),
        }
    }
}

/// GitHub's own delivery of the push of `sha` to the App's webhook, from the App's recent
/// deliveries (recorded wherever the webhook URL points): its id and payload.
async fn app_delivery(gh: &GitHubApi, repo_id: i64, sha: &str) -> (String, Value) {
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut read = HashSet::new();
    loop {
        let (status, list) = gh
            .call(
                Method::GET,
                "/app/hook/deliveries?per_page=100",
                &gh.jwt(),
                None,
            )
            .await;
        assert_eq!(status, 200, "the App's deliveries: {}", list["message"]);
        for delivery in list
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["event"] == "push" && d["repository_id"].as_i64() == Some(repo_id))
        {
            let id = delivery["id"].to_string();
            if !read.insert(id.clone()) {
                continue;
            }
            let (status, full) = gh
                .call(
                    Method::GET,
                    &format!("/app/hook/deliveries/{id}"),
                    &gh.jwt(),
                    None,
                )
                .await;
            if status == 200 && full["request"]["payload"]["after"] == sha {
                return (
                    full["guid"].as_str().unwrap_or_default().to_owned(),
                    full["request"]["payload"].clone(),
                );
            }
        }
        assert!(
            Instant::now() < deadline,
            "GitHub recorded no delivery of the push of {sha} within 3 minutes: is the App's \
             webhook active and subscribed to push events?"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// One look at the watch's decision for `sha` by `trigger`, once the consumers have caught up.
async fn decided(app: &App, watch: &str, sha: &str, trigger: &str) -> Option<PgRow> {
    app.drain_consumers().await;
    sqlx::query(
        "SELECT class, action, outcome, detail FROM p_projects.rerender_events
          WHERE watch_id = $1 AND sha = $2 AND trigger = $3",
    )
    .bind(watch)
    .bind(sha)
    .bind(trigger)
    .fetch_optional(app.inspect())
    .await
    .unwrap()
}

/// The watch's decision for `sha` by `trigger`, waiting for the consumers to reach it.
async fn decision(app: &App, watch: &str, sha: &str, trigger: &str) -> PgRow {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(row) = decided(app, watch, sha, trigger).await {
            return row;
        }
        assert!(
            Instant::now() < deadline,
            "the watch decided nothing for {sha} ({trigger})"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Runs the reconciler until the watch has decided for `sha`: a branch head GitHub has not caught
/// up with yet, or a GitHub hiccup, only means another pass.
async fn reconciled(app: &App, watch: &str, sha: &str) -> PgRow {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        run_job(app, "projects.reconcile").await;
        if let Some(row) = decided(app, watch, sha, "reconciler").await {
            return row;
        }
        assert!(
            Instant::now() < deadline,
            "the reconciler decided nothing for {sha} in 3 minutes"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// The GitHub App on a test installation (R50–R57): the watch's installation token, minted and
/// narrowed by `vcs-github` itself, reads but cannot write; the repository is read through the
/// plugin; a real push reaches the watch through the signed webhook (GitHub's own delivery, from
/// the App's recent deliveries, when `ONE_GITHUB_WEBHOOK_SECRET` is set), which decides a re-bake
/// keyed `rebake:<watch>:<sha>`; then a content commit no delivery announced is found by the
/// reconciler through the host's compare.
///
/// It commits only to a repository whose name says `live` or `test`, or to an explicit
/// `ONE_LIVE_GITHUB_BRANCH` that is not the repository's default branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_app_push_reaches_the_watch_live() {
    use ever_one_plugin_api::{Plugin as _, PluginContext, Resources};
    use ever_one_vcs_api::{RepoRef, VcsProviders};

    const NAME: &str = "github_app_push_reaches_the_watch_live";
    let Some(vars) = armed(
        NAME,
        &[
            "DATABASE_URL",
            "ONE_GITHUB_APP_ID|GITHUB_APP_ID",
            "ONE_GITHUB_APP_PRIVATE_KEY|GITHUB_APP_PRIVATE_KEY",
            "ONE_LIVE_GITHUB_INSTALLATION_ID",
            "ONE_LIVE_GITHUB_REPO",
        ],
    ) else {
        return;
    };
    let (owner, name) = vars
        .get("ONE_LIVE_GITHUB_REPO")
        .split_once('/')
        .expect("ONE_LIVE_GITHUB_REPO is `owner/name`");
    // The guard, before anything touches GitHub: a repository made for tests, or a branch of its
    // own (checked against the default branch below, once the repository is read).
    // Whole words only: `contest` or `latest-site` is not a test repository.
    let named_for_tests = name
        .to_ascii_lowercase()
        .split(['-', '_', '.'])
        .any(|word| matches!(word, "live" | "test" | "tests"));
    let chosen_branch = env("ONE_LIVE_GITHUB_BRANCH");
    assert!(
        named_for_tests || chosen_branch.is_some(),
        "{NAME}: refusing to commit to {owner}/{name}: its name has no `live` or `test` word. \
         Use a test repository, or set ONE_LIVE_GITHUB_BRANCH to a branch that is not its default"
    );
    let installation = vars.get("ONE_LIVE_GITHUB_INSTALLATION_ID").to_owned();
    let real_secret = env_any(&["ONE_GITHUB_WEBHOOK_SECRET", "GITHUB_WEBHOOK_SECRET"]);
    let gh = GitHubApi {
        http: http(),
        base: "https://api.github.com".into(),
        app_id: vars.get("ONE_GITHUB_APP_ID").to_owned(),
        key: vars.get("ONE_GITHUB_APP_PRIVATE_KEY").to_owned(),
    };

    // ── 1. The App is installed on the test repository ─────────────────────
    let (status, found) = gh
        .call(
            Method::GET,
            &format!("/repos/{owner}/{name}/installation"),
            &gh.jwt(),
            None,
        )
        .await;
    assert_eq!(
        status, 200,
        "the App is not installed on {owner}/{name}: {}",
        found["message"]
    );
    assert_eq!(
        found["id"].to_string(),
        installation,
        "ONE_LIVE_GITHUB_INSTALLATION_ID is the installation on {owner}/{name}"
    );

    // Without the App's own secret the payload is built here and signed with one of this run's.
    let secret = real_secret
        .clone()
        .unwrap_or_else(|| format!("live-{}", ulid::Ulid::new()));
    let config = json!({
        // The connect flow (OAuth as the person) is not exercised: these only wake the plugin.
        "client_id": "live-test", "client_secret": "live-test",
        "app_id": vars.get("ONE_GITHUB_APP_ID"),
        "private_key": vars.get("ONE_GITHUB_APP_PRIVATE_KEY"),
        "webhook_secret": secret,
    });
    let Some(app) = app_with(PUBLIC_URL, json!({ "vcs-github": config })).await else {
        return;
    };
    let repo_ref = RepoRef {
        host: "github".into(),
        owner: owner.to_owned(),
        repo: name.to_owned(),
    };

    // ── 2. The watch's token, minted and narrowed by the plugin (R56) ──────
    // A second instance of `vcs-github`, started as the host starts it on the app's own resources
    // (with a registry of its own, so the app's is untouched): its token comes from the code every
    // watch read uses.
    let plugin = ever_one_plugin_vcs_github::GitHubPlugin::new();
    let shared = app.assembled.composition.host.resources();
    plugin
        .init(&PluginContext::with_resources(
            ever_one_plugin_vcs_github::MANIFEST.id,
            config,
            Resources::new()
                .with(app.inspect().clone())
                .with(
                    shared
                        .get::<std::sync::Arc<ever_one_crypto::Sealer>>()
                        .expect("the app's sealer"),
                )
                .with(VcsProviders::new()),
        ))
        .await
        .expect("vcs-github starts");
    let watch_token = plugin
        .provider()
        .expect("vcs-github is awake")
        .watch_token_of(&repo_ref)
        .await
        .expect("the watch's token")
        .expect("the App is installed on the repository");
    let (status, repo) = gh
        .call(
            Method::GET,
            &format!("/repos/{owner}/{name}"),
            &watch_token,
            None,
        )
        .await;
    assert_eq!(status, 200, "reading the repository: {}", repo["message"]);
    let repo_id = repo["id"].as_i64().unwrap();
    let default_branch = repo["default_branch"].as_str().unwrap_or("main").to_owned();
    let branch = chosen_branch.unwrap_or_else(|| default_branch.clone());
    assert!(
        named_for_tests || branch != default_branch,
        "{NAME}: refusing to commit to {owner}/{name}'s default branch `{default_branch}`: its \
         name says neither `live` nor `test`"
    );
    let (status, _) = gh
        .call(
            Method::POST,
            &format!("/repos/{owner}/{name}/git/blobs"),
            &watch_token,
            Some(json!({ "content": "live", "encoding": "utf-8" })),
        )
        .await;
    assert_eq!(status, 403, "the watch's token must not write (R56)");
    // The test's own commits: a token that writes, narrowed to the one repository.
    let write_token = gh
        .token(
            &installation,
            json!({ "repositories": [name], "permissions": { "contents": "write", "metadata": "read" } }),
            "the test's commits (the App needs Contents: write on the test installation)",
        )
        .await;
    let test_repo = TestRepo {
        gh: &gh,
        token: write_token,
        owner: owner.to_owned(),
        name: name.to_owned(),
        branch: branch.clone(),
    };

    let tag = tag();
    let structural = format!("live/{tag}.txt");
    let content = format!("content/live-{tag}.md");
    let project = ulid::Ulid::new().to_string();
    let run = async {
        let (mut person, team_id) = team(&app, "live-gh", &format!("Live watch {tag}")).await;
        let (_, me) = person.call(Method::GET, "/v1/auth/me", None).await;
        let account = me["account"]["id"].as_str().unwrap().to_owned();
        let ws: ever_one_core::WorkspaceId = team_id.parse().unwrap();
        let pool = app.inspect();
        // Connecting a repository goes through the person's own GitHub token (OAuth in a browser),
        // which a headless run does not have: the project and its watch are written as the connect
        // writes them. The six-hourly member-access re-check (spec 007 T9) asks members' own tokens
        // too, so the watch is marked as just checked.
        sqlx::query(
            "INSERT INTO p_projects.projects
                 (id, workspace_id, slug, name, provider, owner, repo, branch, status, visibility,
                  registry_path, created_by)
             VALUES ($1, $2, $3, $3, 'github', $4, $5, $6, 'active', 'private', $7, $8)",
        )
        .bind(&project)
        .bind(&team_id)
        .bind(format!("live-{tag}"))
        .bind(owner)
        .bind(name)
        .bind(&branch)
        .bind(format!("projects/live-{tag}.yml"))
        .bind(&account)
        .execute(pool)
        .await
        .unwrap();
        let watch = ulid::Ulid::new().to_string();
        sqlx::query(
            "INSERT INTO p_projects.watches
                 (id, project_id, workspace_id, provider, installation, owner, repo, watched_ref,
                  access_checked_at)
             VALUES ($1, $2, $3, 'github', $4, $5, $6, $7, now())",
        )
        .bind(&watch)
        .bind(&project)
        .bind(&team_id)
        .bind(&installation)
        .bind(owner)
        .bind(name)
        .bind(format!("refs/heads/{branch}"))
        .execute(pool)
        .await
        .unwrap();

        // ── 3. Reads through the app's plugin, on the installation token it mints ──
        let vcs = app
            .assembled
            .composition
            .host
            .resources()
            .get::<VcsProviders>()
            .unwrap()
            .get("github")
            .expect("vcs-github is awake");
        let rendered = vcs
            .watch_head(ws, &repo_ref, &branch)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no branch `{branch}` on {owner}/{name}"));
        // The site was rendered from the branch as it is now.
        sqlx::query("UPDATE p_projects.watches SET last_rendered_sha = $2 WHERE id = $1")
            .bind(&watch)
            .bind(&rendered)
            .execute(pool)
            .await
            .unwrap();

        // ── 4. A push the watch must re-bake for: a file outside `content/` ──
        let text = format!("Ever One live test {tag}\n");
        let pushed = test_repo.put(&structural, &text).await;
        assert_eq!(
            vcs.watch_file(ws, &repo_ref, &structural, &pushed)
                .await
                .unwrap()
                .as_deref(),
            Some(text.as_str()),
            "read back through the plugin"
        );
        let listed = vcs
            .watch_list(ws, &repo_ref, "live", &pushed)
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(listed.contains(&format!("{tag}.txt")), "{listed:?}");

        // ── 5. The delivery, over the signed webhook (R53) ─────────────────
        let (delivery, payload) = if real_secret.is_some() {
            app_delivery(&gh, repo_id, &pushed).await
        } else {
            eprintln!(
                "{NAME}: ONE_GITHUB_WEBHOOK_SECRET not set; delivering a push payload built here \
                 instead of GitHub's own"
            );
            (
                ulid::Ulid::new().to_string(),
                json!({
                    "ref": format!("refs/heads/{branch}"), "before": rendered, "after": pushed,
                    "installation": { "id": installation.parse::<i64>().unwrap() },
                    "repository": { "id": repo_id, "name": name, "owner": { "login": owner } },
                    "commits": [{ "id": pushed, "added": [structural], "modified": [], "removed": [] }],
                }),
            )
        };
        // Re-serialised, so signed again: GitHub's signature covers the bytes it sent.
        let body = payload.to_string();
        let signature = format!(
            "sha256={}",
            ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), body.as_bytes())
        );
        let unsigned = [
            ("x-github-event", "push"),
            ("x-hub-signature-256", "sha256=00"),
            ("x-github-delivery", delivery.as_str()),
        ];
        let (status, _) = deliver(&app, "/v1/hooks/github", &unsigned, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "an unverified delivery");
        let signed = [
            ("x-github-event", "push"),
            ("x-hub-signature-256", signature.as_str()),
            ("x-github-delivery", delivery.as_str()),
        ];
        let (status, said) = deliver(&app, "/v1/hooks/github", &signed, &body).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!(said, "push accepted");
        let (status, said) = deliver(&app, "/api/webhooks/data-repo", &signed, &body).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!(said, "duplicate delivery", "one event per delivery");

        // ── 6. The watch decides a re-bake (R52) ───────────────────────────
        let row = decision(&app, &watch, &pushed, "webhook").await;
        assert_eq!(row.get::<String, _>("action"), "rebake");
        assert_eq!(row.get::<String, _>("class"), "structural");
        assert_eq!(row.get::<String, _>("outcome"), "accepted");
        let advanced: Option<String> =
            sqlx::query_scalar("SELECT last_rendered_sha FROM p_projects.watches WHERE id = $1")
                .bind(&watch)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(advanced.as_deref(), Some(pushed.as_str()));
        let requested: Value = sqlx::query_scalar(
            "SELECT data FROM one_outbox
              WHERE event_type = 'project.rerender_requested'
                AND data->>'watch_id' = $1 AND data->>'sha' = $2",
        )
        .bind(&watch)
        .bind(&pushed)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(
            requested["rebake_key"],
            format!("rebake:{watch}:{pushed}"),
            "{requested}"
        );

        // ── 7. The reconciler finds a commit no delivery announced (R54) ───
        let text = format!("# Live test {tag}\n");
        let later = test_repo.put(&content, &text).await;
        let row = reconciled(&app, &watch, &later).await;
        assert_eq!(row.get::<String, _>("action"), "revalidate");
        assert_eq!(row.get::<String, _>("class"), "content");
        let detail: Value = row.get("detail");
        assert!(
            detail["keys"]
                .as_array()
                .is_some_and(|k| k.iter().any(|k| *k == content)),
            "the precise diff names the file: {detail}"
        );
    };
    with_cleanup(Box::pin(run), async {
        // Delete commits of their own: the test's commits stay in the branch's history.
        test_repo.remove(&structural).await;
        test_repo.remove(&content).await;
        if let Err(e) = sqlx::query("DELETE FROM p_projects.projects WHERE id = $1")
            .bind(&project)
            .execute(app.inspect())
            .await
        {
            cleanup_failed(
                NAME,
                &format!("delete the project {project}"),
                &e.to_string(),
            );
        }
    })
    .await;
}

// ── runner-k8s: one Job on the dev cluster ──────────────────────────────────

/// The Kubernetes API, for what the test checks behind the runner.
struct Kube {
    http: reqwest::Client,
    api: String,
    token: String,
}

impl Kube {
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> (u16, Value) {
        let response = self
            .http
            .get(format!("{}{path}", self.api))
            .bearer_auth(&self.token)
            .query(query)
            .send()
            .await
            .expect("the API server is reachable");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn delete(&self, path: &str) -> u16 {
        self.http
            .delete(format!("{}{path}", self.api))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_or(0, |r| r.status().as_u16())
    }
}

/// `runner-k8s` against a real cluster (spec 001 D4), through its `api_server` override,
/// `ONE_K8S_TOKEN` and, for a cluster with its own CA, `ONE_K8S_CA_CERT`: one tiny Job starts in
/// the namespace with the Secret it owns, runs to its end, and once ended, the Job, its pod and its
/// Secret are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_k8s_runs_a_job_and_cleans_up_live() {
    use ever_one_plugin_api::{Plugin as _, PluginContext, Resources};
    use ever_one_runner_api::{EndedReason, JobSpec, JobState, Runners};

    const NAME: &str = "runner_k8s_runs_a_job_and_cleans_up_live";
    let Some(vars) = armed(
        NAME,
        &[
            "ONE_LIVE_K8S_API_SERVER",
            "ONE_K8S_TOKEN",
            "ONE_LIVE_K8S_NAMESPACE",
        ],
    ) else {
        return;
    };
    let api = vars
        .get("ONE_LIVE_K8S_API_SERVER")
        .trim_end_matches('/')
        .to_owned();
    let ns = vars.get("ONE_LIVE_K8S_NAMESPACE").to_owned();
    let mut config = json!({
        "api_server": api, "namespace": ns, "deadline_minutes": 15,
        "cpu": "250m", "memory": "256Mi",
    });
    if let Some(image) = env("ONE_LIVE_K8S_IMAGE") {
        config["image"] = json!(image);
    }
    if let Some(account) = env("ONE_LIVE_K8S_SERVICE_ACCOUNT") {
        config["service_account"] = json!(account);
    }
    // The plugin as the host starts it; it reads ONE_K8S_TOKEN itself.
    let runners = Runners::new();
    ever_one_plugin_runner_k8s::K8sRunnerPlugin::new()
        .init(&PluginContext::with_resources(
            ever_one_plugin_runner_k8s::MANIFEST.id,
            config,
            Resources::new().with(runners.clone()),
        ))
        .await
        .expect("runner-k8s starts");
    let runner = runners.get("k8s").expect("runner-k8s registered");
    // An API server signed by the cluster's own CA (DigitalOcean's is): `ONE_K8S_CA_CERT` (PEM),
    // which runner-k8s reads itself from ever-co/one#65 on. The test's own checks trust it too.
    let mut kube_http = reqwest::Client::builder()
        .user_agent("ever-one-live-tests")
        .timeout(Duration::from_secs(30));
    if let Some(pem) = env("ONE_K8S_CA_CERT") {
        kube_http = kube_http.add_root_certificate(
            reqwest::Certificate::from_pem(pem.as_bytes())
                .expect("ONE_K8S_CA_CERT is a PEM certificate"),
        );
    }
    let kube = Kube {
        http: kube_http.build().unwrap(),
        api,
        token: vars.get("ONE_K8S_TOKEN").to_owned(),
    };
    let job_ref = format!("live-{}", tag());
    let name = format!("ever-one-job-{job_ref}");
    let job_path = format!("/apis/batch/v1/namespaces/{ns}/jobs/{name}");
    let secret_path = format!("/api/v1/namespaces/{ns}/secrets/{name}");
    let pods_of = format!("job-name={name}");
    let pods_path = format!("/api/v1/namespaces/{ns}/pods");
    // Task mode running `true`. Its callback is a closed loopback port: this run is not reachable
    // from the cluster, so the agent cannot report its result and exits non-zero after a few
    // retries. The test asserts that the container ran, not how the agent reported.
    let spec = JobSpec {
        kind: "task".into(),
        job_ref,
        data_repo: None,
        env: BTreeMap::from(
            [
                ("ONE_RUNNER_MODE", "task"),
                ("ONE_RUNNER_TOKEN", "live-test"),
                ("ONE_RUNNER_CALLBACK", "http://127.0.0.1:9/live"),
                ("ONE_RUNNER_COMMAND", "true"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
        ),
        payload: Value::Null,
    };
    let run = async {
        let handle = runner.start(&spec).await.expect("the Job starts");
        assert_eq!(handle.id, name);
        assert_eq!(handle.state, JobState::Starting);
        // The API server holds the locked-down Job the plugin wrote, and the Secret it owns.
        let (status, job) = kube.get(&job_path, &[]).await;
        assert_eq!(status, 200, "{}", job["message"]);
        assert_eq!(
            job["metadata"]["labels"]["app.kubernetes.io/managed-by"],
            "ever-one"
        );
        assert_eq!(job["spec"]["backoffLimit"], 0);
        assert_eq!(job["spec"]["activeDeadlineSeconds"], 900);
        assert_eq!(job["spec"]["ttlSecondsAfterFinished"], 600);
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["securityContext"]["runAsNonRoot"], true);
        assert_eq!(
            pod["containers"][0]["envFrom"][0]["secretRef"]["name"],
            name.as_str()
        );
        let (status, secret) = kube.get(&secret_path, &[]).await;
        assert_eq!(status, 200, "{}", secret["message"]);
        let owner = &secret["metadata"]["ownerReferences"][0];
        assert_eq!(owner["kind"], "Job", "the Job owns its Secret");
        assert_eq!(owner["uid"], job["metadata"]["uid"]);

        // It runs to its end (an image pull can take minutes).
        let deadline = Instant::now() + Duration::from_secs(600);
        let ended = loop {
            let handle = runner.status(&name).await.expect("the Job's status");
            if handle.state == JobState::Ended {
                break handle;
            }
            if Instant::now() >= deadline {
                let (_, job) = kube.get(&job_path, &[]).await;
                let (_, pods) = kube.get(&pods_path, &[("labelSelector", &pods_of)]).await;
                panic!(
                    "the Job did not end in 10 minutes: {} {}",
                    job["status"], pods["items"][0]["status"]
                );
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        assert!(
            matches!(
                ended.ended_reason,
                Some(EndedReason::Completed | EndedReason::Crashed)
            ),
            "{ended:?}"
        );
        let (status, pods) = kube.get(&pods_path, &[("labelSelector", &pods_of)]).await;
        assert_eq!(status, 200, "{}", pods["message"]);
        let pod = &pods["items"][0];
        let terminated = &pod["status"]["containerStatuses"][0]["state"]["terminated"];
        assert!(
            terminated["startedAt"].is_string(),
            "the runner container never started: {}",
            pod["status"]
        );
        eprintln!(
            "{NAME}: the runner ran and exited {} ({:?})",
            terminated["exitCode"], ended.ended_reason
        );

        // Ended: the Job goes, and its pod and Secret with it (owner references).
        runner
            .end(&name, EndedReason::Closed)
            .await
            .expect("the Job is deleted");
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let handle = runner.status(&name).await.expect("the Job's status");
            let (secret, _) = kube.get(&secret_path, &[]).await;
            let (_, pods) = kube.get(&pods_path, &[("labelSelector", &pods_of)]).await;
            let pods_left = pods["items"].as_array().map_or(0, Vec::len);
            if handle.ended_reason == Some(EndedReason::Closed) && secret == 404 && pods_left == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "not cleaned up in 3 minutes: job {:?}, secret {secret}, {pods_left} pods",
                handle.state
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    };
    with_cleanup(Box::pin(run), async {
        // Whatever happened: the Job (Background propagation takes its pod) and the Secret.
        let _ = runner.end(&name, EndedReason::Closed).await;
        let status = kube.delete(&secret_path).await;
        if !matches!(status, 200 | 202 | 404) {
            eprintln!("{NAME}: could not delete the Secret {name}: {status}");
        }
    })
    .await;
}

// ── external secret managers (spec 030 / H09) ───────────────────────────────

/// Binds a real secret manager in a fresh team and asks it for the key names at `path`: the
/// same authenticated read a deploy does, without printing or storing a value.
async fn manager_answers(test: &str, backend: &str, config: Value, credential: &str, path: &str) {
    let Some(app) = app_with(PUBLIC_URL, json!({})).await else {
        return;
    };
    let (mut owner, _) = team(&app, "live-secrets", &format!("Live secrets {}", tag())).await;
    let (status, bound) = owner
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(
                json!({ "label": "live", "backend": backend, "config": config,
                         "credential": credential }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{test}: bind: {bound}");
    let (status, keys) = owner
        .call(
            Method::GET,
            &format!("/v1/secrets/bindings/live/keys?path={path}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{test}: keys: {keys}");
    assert!(
        keys["keys"].as_array().is_some_and(|k| !k.is_empty()),
        "{test}: the manager named no key at `{path}`: {keys}"
    );
    let (status, gone) = owner
        .call(Method::DELETE, "/v1/secrets/bindings/live", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{test}: unbind: {gone}");
}

/// AWS Secrets Manager (or Parameter Store with `ONE_LIVE_AWS_SERVICE=ssm`) answers a signed
/// read of `ONE_LIVE_AWS_SECRET` with the access key in `ONE_LIVE_AWS_CREDENTIAL` (the JSON a
/// binding takes).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aws_secret_manager_answers_live() {
    let test = "aws_secret_manager_answers_live";
    let Some(vars) = armed(
        test,
        &[
            "DATABASE_URL",
            "ONE_LIVE_AWS_REGION",
            "ONE_LIVE_AWS_CREDENTIAL",
            "ONE_LIVE_AWS_SECRET",
        ],
    ) else {
        return;
    };
    let service = env("ONE_LIVE_AWS_SERVICE").unwrap_or_else(|| "secretsmanager".into());
    manager_answers(
        test,
        "aws",
        json!({ "region": vars.get("ONE_LIVE_AWS_REGION"), "service": service }),
        vars.get("ONE_LIVE_AWS_CREDENTIAL"),
        vars.get("ONE_LIVE_AWS_SECRET"),
    )
    .await;
}

/// Google Cloud Secret Manager answers for the service account key in
/// `ONE_LIVE_GCP_CREDENTIAL`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gcp_secret_manager_answers_live() {
    let test = "gcp_secret_manager_answers_live";
    let Some(vars) = armed(
        test,
        &[
            "DATABASE_URL",
            "ONE_LIVE_GCP_PROJECT",
            "ONE_LIVE_GCP_CREDENTIAL",
            "ONE_LIVE_GCP_SECRET",
        ],
    ) else {
        return;
    };
    manager_answers(
        test,
        "gcp",
        json!({ "project": vars.get("ONE_LIVE_GCP_PROJECT") }),
        vars.get("ONE_LIVE_GCP_CREDENTIAL"),
        vars.get("ONE_LIVE_GCP_SECRET"),
    )
    .await;
}

/// Azure Key Vault answers for the application whose client secret is
/// `ONE_LIVE_AZURE_CREDENTIAL`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_key_vault_answers_live() {
    let test = "azure_key_vault_answers_live";
    let Some(vars) = armed(
        test,
        &[
            "DATABASE_URL",
            "ONE_LIVE_AZURE_VAULT",
            "ONE_LIVE_AZURE_TENANT",
            "ONE_LIVE_AZURE_CLIENT_ID",
            "ONE_LIVE_AZURE_CREDENTIAL",
            "ONE_LIVE_AZURE_SECRET",
        ],
    ) else {
        return;
    };
    manager_answers(
        test,
        "azure",
        json!({
            "vault": vars.get("ONE_LIVE_AZURE_VAULT"),
            "tenant": vars.get("ONE_LIVE_AZURE_TENANT"),
            "client_id": vars.get("ONE_LIVE_AZURE_CLIENT_ID"),
        }),
        vars.get("ONE_LIVE_AZURE_CREDENTIAL"),
        vars.get("ONE_LIVE_AZURE_SECRET"),
    )
    .await;
}

/// Infisical (the hosted one, or `ONE_LIVE_INFISICAL_ADDR`) lists the secrets of
/// `ONE_LIVE_INFISICAL_PATH` (`<environment>[/<folder>]`) for the token or machine identity in
/// `ONE_LIVE_INFISICAL_CREDENTIAL`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn infisical_answers_live() {
    let test = "infisical_answers_live";
    let Some(vars) = armed(
        test,
        &[
            "DATABASE_URL",
            "ONE_LIVE_INFISICAL_PROJECT",
            "ONE_LIVE_INFISICAL_CREDENTIAL",
            "ONE_LIVE_INFISICAL_PATH",
        ],
    ) else {
        return;
    };
    let mut config = json!({ "project": vars.get("ONE_LIVE_INFISICAL_PROJECT") });
    if let Some(addr) = env("ONE_LIVE_INFISICAL_ADDR") {
        config["addr"] = json!(addr);
    }
    manager_answers(
        test,
        "infisical",
        config,
        vars.get("ONE_LIVE_INFISICAL_CREDENTIAL"),
        vars.get("ONE_LIVE_INFISICAL_PATH"),
    )
    .await;
}
