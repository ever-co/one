//! Installations without a payment provider (spec 004 decision 19). Each app runs alone: billing's
//! hint consumer and jobs are shared by every test app, and these cannot act on another's hints.

use axum::http::{Method, StatusCode};
use ever_one_billing_api::{BillingGates, GatedWork, Meter, Metering, UsageEvent};
use ever_one_core::WorkspaceId;
use serde_json::{Value, json};

use super::sso::{Idp, connect, sso_app_alone};
use super::{App, Client, app_alone, unique};

const HOUR: i64 = 3_600;

async fn new_team(app: &App, who: &str) -> (Client, WorkspaceId) {
    let mut owner = app.sign_in(&unique(who)).await;
    let (status, team) = owner
        .call(Method::POST, "/v1/teams", Some(json!({ "name": who })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    (owner, team["id"].as_str().unwrap().parse().unwrap())
}

async fn add_server(owner: &mut Client) -> (StatusCode, Value) {
    owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "box-1" })),
        )
        .await
}

async fn record(app: &App, team: WorkspaceId, meter: Meter, quantity: i64) {
    let metering = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Metering>()
        .unwrap();
    let id = ulid::Ulid::new().to_string();
    metering
        .record(UsageEvent::now(team, meter, quantity, "test", &id))
        .await
        .unwrap();
}

fn gates(app: &App) -> BillingGates {
    app.assembled
        .composition
        .host
        .resources()
        .get::<BillingGates>()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_limited_without_a_payment_provider() {
    let no_provider = json!({ "payments-fake": { "enabled": false } });
    let Some((app, base)) = sso_app_alone(no_provider).await else {
        return;
    };
    let (mut owner, team) = new_team(&app, "selfhosted").await;

    let (status, server) = add_server(&mut owner).await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    let idp = Idp::new(&app, &base).await;
    connect(&mut owner, &team.to_string(), &idp).await;

    record(&app, team, Meter::RunnerSeconds, 1_000 * HOUR).await;
    record(&app, team, Meter::AiCostMicroUsd, 100_000_000).await;
    let gates = gates(&app);
    for work in [
        GatedWork::ConsoleStart,
        GatedWork::TaskStart,
        GatedWork::AiCall,
        GatedWork::ByoMeter,
        GatedWork::ByoCloud,
        GatedWork::ManagedServer,
        GatedWork::Sso,
        GatedWork::ByoKubernetes,
    ] {
        let answer = gates.check(team, work).await;
        assert!(answer.is_ok(), "{work:?}: {answer:?}");
    }

    let (status, billing) = owner.call(Method::GET, "/v1/billing", None).await;
    assert_eq!(status, StatusCode::OK, "{billing}");
    assert_eq!(billing["provider"], Value::Null);
    assert_eq!(billing["plan"]["unlimited"], true);
    assert_eq!(billing["standing"], "active");
    assert_eq!(billing["reason"], Value::Null);
    assert_eq!(billing["spent_minor"], 0);
    assert_eq!(billing["rates"], Value::Null, "no page names a price");
    let runner = billing["usage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["meter"] == "runner_seconds")
        .unwrap();
    assert_eq!(runner["used"], 1_000 * HOUR, "usage is still measured");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_provider_keeps_the_limits_when_its_key_is_missing() {
    // `fake` is named and not registered, as `stripe` is without its key.
    let settings = json!({
        "payments-fake": { "enabled": false },
        "billing": { "provider": "fake" },
    });
    let Some(app) = app_alone("http://localhost:8970", settings).await else {
        return;
    };
    let (mut owner, team) = new_team(&app, "keyless").await;

    let (status, body) = add_server(&mut owner).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    record(&app, team, Meter::RunnerSeconds, HOUR + 1).await;
    let gates = gates(&app);
    assert!(gates.check(team, GatedWork::Sso).await.is_err());
    assert!(gates.check(team, GatedWork::TaskStart).await.is_err());

    let (status, billing) = owner.call(Method::GET, "/v1/billing", None).await;
    assert_eq!(status, StatusCode::OK, "{billing}");
    assert_eq!(billing["plan"]["name"], "Hobby");
    assert_eq!(billing["standing"], "paused_by_cap");
}
