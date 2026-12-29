//! Connected accounts end to end (spec 081 / H60) on the assembled app, the fake provider and real
//! Postgres: the fake registers only when enabled; the credential backend is checked at boot; a
//! connect keeps the credential out of every table, event, audit row, log line and answer;
//! disconnect erases it (versions included) and keeps what was found; scans of an account find and
//! age items, keep a failed kind's items, and stop at the budget; an account is scanned hourly;
//! pending rows are pruned; another workspace's connection is not found anywhere.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_plugin_account_fake::{Script, fixtures, shared};
use ever_one_secrets_api::{
    SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsBackends, SecretsError,
};
use serde_json::{Value, json};
use sqlx::Row as _;

use super::{App, Client, app_with, logs, tables_holding, unique};

const URL: &str = "http://localhost:8971";

/// The fake account provider and the fixture source on; discovery's on-demand window lifted.
fn fake_on() -> Value {
    json!({
        "account-fake": { "enabled": true },
        "discovery-fake": { "enabled": true, "places": [] },
        "discovery": { "on_demand_interval_seconds": 0 }
    })
}

/// A signed-in owner of a fresh team, and the team's id.
async fn owner(app: &App, tag: &str) -> (Client, WorkspaceId) {
    let mut client = app.sign_in(&unique(tag)).await;
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Accounts {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws = team["id"].as_str().unwrap().parse().unwrap();
    (client, ws)
}

fn source_kinds(sources: &Value) -> Vec<String> {
    sources["source_kinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["kind"].as_str().unwrap().to_owned())
        .collect()
}

fn kind_ids(sources: &Value) -> Vec<String> {
    sources["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Connects the fake account `fixture` with `token`; answers the status and body.
async fn connect(client: &mut Client, fixture: &str, token: &str) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/accounts",
            Some(json!({ "provider": "fake", "fields": { "account": fixture, "token": token } })),
        )
        .await
}

async fn connect_ok(client: &mut Client, fixture: &str) -> Value {
    let (status, body) = connect(client, fixture, &format!("tok-{}", ulid::Ulid::new())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["state"], "ok", "{body}");
    body
}

async fn scan_now(client: &mut Client, id: &str) -> Value {
    let (status, body) = client
        .call(Method::POST, &format!("/v1/accounts/{id}/scan"), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// Every item of a connection (following the pages), with `extra` query parameters.
async fn items(client: &mut Client, id: &str, extra: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut cursor = String::new();
    loop {
        let (status, body) = client
            .call(
                Method::GET,
                &format!("/v1/discovery/items?source=account.fake:{id}&limit=500{extra}{cursor}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        out.extend(body["items"].as_array().unwrap().iter().cloned());
        match body["next"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => return out,
        }
    }
}

fn keys(items: &[Value]) -> Vec<String> {
    let mut keys: Vec<String> = items
        .iter()
        .map(|i| i["key"].as_str().unwrap().to_owned())
        .collect();
    keys.sort();
    keys
}

/// Adopting a server found in an account: it needs `compute` with a Pro plan, the agent's link, the
/// SSH stand-in and the DigitalOcean stand-in.
#[cfg(all(
    feature = "plugin-compute",
    feature = "plugin-billing",
    feature = "plugin-payments-fake",
    feature = "plugin-hello",
    feature = "plugin-cloud-digitalocean"
))]
mod adopt;
mod imports;
#[cfg(feature = "plugin-mcp")]
mod surfaces;

/// Serialises the tests that change process-wide state (the log capture's first install).
static SERIAL: Mutex<()> = Mutex::new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_provider_registers_its_source_and_kinds_only_when_enabled() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "fake-on").await;
    let (status, sources) = alice.call(Method::GET, "/v1/discovery/sources", None).await;
    assert_eq!(status, StatusCode::OK, "{sources}");
    assert!(
        source_kinds(&sources).contains(&"account.fake".to_owned()),
        "{sources}"
    );
    let kinds = kind_ids(&sources);
    for kind in ever_one_account_api::kinds::ALL {
        assert!(kinds.contains(&(*kind).to_owned()), "{kind}: {kinds:?}");
    }
    let (status, providers) = alice
        .call(Method::GET, "/v1/accounts/providers", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{providers}");
    let fake = provider(&providers, "fake").unwrap_or_else(|| panic!("{providers}"));
    assert_eq!(fake["methods"][0]["fields"][1]["secret"], true);

    // The script and the call log, per workspace, for its members only.
    let (status, _) = app
        .client()
        .call(
            Method::GET,
            &format!("/v1/account-fake/calls?workspace={ws}"),
            None,
        )
        .await;
    assert!(status.is_client_error(), "signed out: {status}");
    let (mut stranger, _) = owner(&app, "fake-stranger").await;
    let (status, _) = stranger
        .call(
            Method::GET,
            &format!("/v1/account-fake/calls?workspace={ws}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another team's member");
    let mut anyone = alice;
    let (status, body) = anyone
        .call(
            Method::POST,
            "/v1/account-fake/script",
            Some(
                json!({ "workspace": ws.to_string(), "revoked": true, "rate_limited_calls": 2,
                         "retry_after_seconds": 5 }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = anyone
        .call(
            Method::GET,
            &format!("/v1/account-fake/calls?workspace={ws}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["calls"], json!([]));
    let (status, _) = anyone
        .call(
            Method::POST,
            "/v1/account-fake/script",
            Some(json!({ "workspace": ws.to_string(), "surprise": 1 })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown script fields are refused"
    );
    shared().reset(ws);
    // One app at a time: the control below is a second one.
    drop((anyone, stranger, app));

    // Control: an app without the fake enabled lists neither the source nor its routes.
    let Some(off) = app_with(URL, json!({})).await else {
        return;
    };
    let (mut bob, _) = owner(&off, "fake-off").await;
    let (_, sources) = bob.call(Method::GET, "/v1/discovery/sources", None).await;
    assert!(
        !source_kinds(&sources).contains(&"account.fake".to_owned()),
        "{sources}"
    );
    let (_, providers) = bob.call(Method::GET, "/v1/accounts/providers", None).await;
    assert!(provider(&providers, "fake").is_none(), "{providers}");
    let (status, _) = off
        .client()
        .call(
            Method::GET,
            &format!("/v1/account-fake/calls?workspace={ws}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The provider `id` of an `accounts.providers` answer.
fn provider(answer: &Value, id: &str) -> Option<Value> {
    answer["providers"]
        .as_array()?
        .iter()
        .find(|p| p["id"] == id)
        .cloned()
}

#[cfg(feature = "plugin-cloud-hetzner")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hetzner_is_only_advertised_as_an_opt_in_inventory_preview() {
    for enabled in [false, true] {
        let Some(app) = app_with(URL, json!({"cloud-hetzner":{"enabled":enabled}})).await else {
            return;
        };
        let (mut owner, _) = owner(&app, "hetzner").await;
        let (status, list) = owner
            .call(Method::GET, "/v1/accounts/providers", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(provider(&list, "hetzner").is_none());
        let previews = list["previews"].as_array().unwrap();
        assert_eq!(previews.iter().any(|p| p["id"] == "hetzner"), enabled);
        let (status, sources) = owner.call(Method::GET, "/v1/discovery/sources", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !source_kinds(&sources)
                .iter()
                .any(|s| s == "account.hetzner")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_requires_connect_access_and_leaves_no_inventory_or_credential() {
    use ever_one_account_api::{
        AccountError, Credential, InventoryPreview, InventoryPreviews, ProviderObject, kinds,
    };

    struct Fixture(String);

    #[async_trait::async_trait]
    impl InventoryPreview for Fixture {
        fn id(&self) -> &'static str {
            "fixture"
        }
        fn title(&self) -> &'static str {
            "Fixture"
        }
        async fn preview(
            &self,
            _: &Credential,
            _: std::time::Instant,
        ) -> Result<Vec<ProviderObject>, AccountError> {
            Ok(vec![ProviderObject::new(kinds::SERVER, "123", &self.0)])
        }
    }

    let Some(app) = app_with(URL, json!({})).await else {
        return;
    };
    let name = unique("previewserver");
    let token = unique("previewtoken");
    app.assembled
        .composition
        .host
        .resources()
        .get::<InventoryPreviews>()
        .unwrap()
        .register(Arc::new(Fixture(name.clone())))
        .unwrap();
    let (mut owner, _) = owner(&app, "preview").await;
    let key = super::personal_key(&mut owner, json!(["accounts:read"])).await;
    let path = "/v1/accounts/preview";
    let body = json!({"provider":"fixture","fields":{"token":token}});
    let mut malformed = body.clone();
    malformed["fields"][token.as_str()] = json!(true);
    let (status, headers, bytes) = owner.call_raw(Method::POST, path, Some(malformed)).await;
    assert!(status.is_client_error());
    assert_eq!(headers["cache-control"], "no-store");
    assert!(!String::from_utf8_lossy(&bytes).contains(&token));
    let (status, _) = super::keyed(&app, &key)
        .call(Method::POST, path, Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, headers, bytes) = owner.call_raw(Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["cache-control"], "no-store");
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["items"][0]["name"], name);
    assert!(!response.to_string().contains(&token));
    for value in [&name, &token] {
        assert_eq!(tables_holding(&app, value).await, Vec::<String>::new());
    }
}

#[cfg(feature = "plugin-cloud-boat")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boat_registers_only_sandbox_inventory_for_organizations() {
    inventory_registration("boat", &["organization_id", "token"], "cloud.sandbox").await;
}

#[cfg(feature = "plugin-cloud-contabo")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contabo_registers_its_scoped_account_and_discovery_source_when_enabled() {
    inventory_registration(
        "contabo",
        &["tenant_id", "customer_id", "token"],
        "cloud.server",
    )
    .await;
}

#[cfg(feature = "plugin-cloud-linode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linode_registers_only_its_read_only_account_and_discovery_source_when_enabled() {
    inventory_registration("linode", &["token"], "cloud.server").await;
}

#[cfg(feature = "plugin-cloud-ovhcloud")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ovhcloud_registers_its_project_scoped_account_and_discovery_source_when_enabled() {
    inventory_registration("ovhcloud", &["region", "project", "token"], "cloud.server").await;
}

/// Inventory plugins are opt-in. Listing the providers requires no provider credentials.
#[cfg(any(
    feature = "plugin-cloud-boat",
    feature = "plugin-cloud-contabo",
    feature = "plugin-cloud-linode",
    feature = "plugin-cloud-ovhcloud"
))]
async fn inventory_registration(id: &str, fields: &[&str], kind: &str) {
    let plugin = format!("cloud-{id}");
    let source = format!("account.{id}");
    for enabled in [false, true] {
        let Some(app) = app_with(URL, json!({ (plugin.as_str()): { "enabled": enabled } })).await
        else {
            return;
        };
        let (mut owner, _) = owner(&app, &format!("{id}-{enabled}")).await;
        let (status, providers) = owner
            .call(Method::GET, "/v1/accounts/providers", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{providers}");
        let account = provider(&providers, id);
        assert_eq!(account.is_some(), enabled);
        if let Some(account) = account {
            assert_eq!(account["source_kind"], source);
            assert_eq!(account["kinds"], json!([kind]));
            let actual = account["methods"][0]["fields"].as_array().unwrap();
            assert_eq!(actual.len(), fields.len());
            for (field, name) in actual.iter().zip(fields) {
                assert_eq!(field["name"], *name);
                assert_eq!(field["secret"], *name == "token");
            }
        }
        let (status, sources) = owner.call(Method::GET, "/v1/discovery/sources", None).await;
        assert_eq!(status, StatusCode::OK, "{sources}");
        assert_eq!(source_kinds(&sources).contains(&source), enabled);
    }
}

#[cfg(all(
    feature = "plugin-cloud-contabo",
    feature = "plugin-cloud-ovhcloud",
    feature = "plugin-cloud-digitalocean"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_inventory_is_selected_per_provider_without_connecting() {
    let Some(app) = app_with(
        URL,
        json!({
            "cloud-digitalocean":{"enabled":true, "snapshot_inventory":true},
            "cloud-ovhcloud":{"enabled":true, "snapshot_inventory":true},
            "cloud-contabo":{"enabled":true, "snapshot_inventory":true}
        }),
    )
    .await
    else {
        return;
    };
    let (mut client, _) = owner(&app, "snapshot-capabilities").await;
    let (status, providers) = client
        .call(Method::GET, "/v1/accounts/providers", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    for (name, count) in [("digitalocean", 9), ("ovhcloud", 2), ("contabo", 2)] {
        let account = provider(&providers, name).unwrap();
        let kinds = account["kinds"].as_array().unwrap();
        assert_eq!(kinds.len(), count);
        assert!(kinds.contains(&json!("cloud.snapshot")));
        assert!(kinds.contains(&json!("cloud.server")));
    }
}

/// With its plugin on, DigitalOcean is an account provider (method `token`, its read-scope text), a
/// discovery source and the account kinds; with the plugin off it is none of them.
#[cfg(feature = "plugin-cloud-digitalocean")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digitalocean_is_an_account_provider_only_with_its_plugin_on() {
    let Some(app) = app_with(URL, json!({ "cloud-digitalocean": { "enabled": true } })).await
    else {
        return;
    };
    let (mut alice, _) = owner(&app, "do-on").await;
    let (_, providers) = alice
        .call(Method::GET, "/v1/accounts/providers", None)
        .await;
    let digitalocean =
        provider(&providers, "digitalocean").unwrap_or_else(|| panic!("{providers}"));
    assert_eq!(digitalocean["family"], "cloud");
    assert_eq!(digitalocean["source_kind"], "account.digitalocean");
    assert_eq!(digitalocean["methods"][0]["method"], "token");
    assert_eq!(digitalocean["methods"][0]["fields"][0]["name"], "token");
    assert_eq!(digitalocean["methods"][0]["fields"][0]["secret"], true);
    assert!(
        digitalocean["methods"][0]["scopes"]
            .as_str()
            .unwrap()
            .starts_with("Read scope is enough")
    );
    assert_eq!(digitalocean["kinds"].as_array().unwrap().len(), 8);
    let (_, sources) = alice.call(Method::GET, "/v1/discovery/sources", None).await;
    assert!(
        source_kinds(&sources).contains(&"account.digitalocean".to_owned()),
        "{sources}"
    );

    // Control: with the plugin off, neither the provider nor its source (one app at a time).
    drop((alice, app));
    let Some(off) = app_with(URL, json!({ "cloud-digitalocean": { "enabled": false } })).await
    else {
        return;
    };
    let (mut bob, _) = owner(&off, "do-off").await;
    let (_, providers) = bob.call(Method::GET, "/v1/accounts/providers", None).await;
    assert!(
        provider(&providers, "digitalocean").is_none(),
        "{providers}"
    );
    let (_, sources) = bob.call(Method::GET, "/v1/discovery/sources", None).await;
    assert!(
        !source_kinds(&sources).contains(&"account.digitalocean".to_owned()),
        "{sources}"
    );
}

/// The credential backend must read back and address a slot; checked once every plugin has started
/// (the backends register after `accounts`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_backend_that_cannot_hold_credentials_is_refused_at_boot() {
    let Some((database_url, db_roles)) = super::database().await else {
        return;
    };
    for (backend, why) in [
        ("github", "cannot hold credentials"),
        ("nowhere", "is not a configured secrets backend"),
    ] {
        let config = super::base_config(
            database_url.clone(),
            db_roles.clone(),
            URL,
            &json!({ "accounts": { "credential_backend": backend } }),
        );
        let _slot = super::slot().await;
        let Err(error) = crate::app::assemble(&config).await else {
            panic!("`{backend}` must not boot");
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("credential_backend") && message.contains(why),
            "{backend}: {message}"
        );
    }
    // Control: the default backend (`ever`) boots, and so does `openbao`'s absence not matter.
    let Some(app) = app_with(URL, json!({ "accounts": { "credential_backend": "ever" } })).await
    else {
        return;
    };
    let (mut alice, _) = owner(&app, "boot").await;
    let (status, _) = alice.call(Method::GET, "/v1/accounts", None).await;
    assert_eq!(status, StatusCode::OK);
}

/// A-H60-2: after connecting, the credential value is in no column of any schema, no outbox
/// payload, no audit row, no captured log line and no answer (control: the connection's id and the
/// field name are found). A refused credential writes no row (control: an accepted one does). The
/// `sentinel` database's connection field is stored nowhere (control: the database is an item, by
/// name).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_credential_is_stored_nowhere_but_its_backend() {
    let captured = {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        logs::install()
    };
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "sentinel").await;
    let refused = format!("revoked-SENTINEL-H60-R-{}", ulid::Ulid::new());
    let sentinel = format!("SENTINEL-H60-{}", ulid::Ulid::new());
    logs::watch(&refused);
    logs::watch(&sentinel);
    logs::watch("accounts: connected");

    // A refused credential writes nothing.
    let (status, body) = connect(&mut alice, "sentinel", &refused).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "credential_refused", "{body}");
    assert!(!body.to_string().contains(&refused));
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_accounts.connections WHERE workspace_id = $1")
            .bind(ws.to_string())
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(rows, 0, "a refused credential writes no row");

    // An accepted one.
    let (status, connected) = connect(&mut alice, "sentinel", &sentinel).await;
    assert_eq!(status, StatusCode::CREATED, "{connected}");
    let id = connected["id"].as_str().unwrap().to_owned();
    logs::watch(&id);
    assert_eq!(connected["credential"]["backend"], "ever");
    assert_eq!(
        connected["credential"]["fields"],
        json!(["account", "token"])
    );
    assert_eq!(connected["first_scan"]["status"], "ok", "{connected}");
    assert_eq!(connected["first_scan"]["first_scan"], true);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_accounts.connections WHERE workspace_id = $1")
            .bind(ws.to_string())
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(rows, 1, "control: an accepted credential writes its row");
    let (_, got) = alice
        .call(Method::GET, &format!("/v1/accounts/{id}"), None)
        .await;
    let (_, listed) = alice.call(Method::GET, "/v1/accounts", None).await;
    for answer in [&connected, &got, &listed] {
        assert!(
            !answer.to_string().contains(&sentinel),
            "an answer: {answer}"
        );
    }
    assert!(got["calls_this_hour"].as_i64().unwrap() > 0);

    // No table holds the value; the control finds the id and the field name.
    for needle in [&sentinel, &refused] {
        assert_eq!(
            tables_holding(&app, needle).await,
            Vec::<String>::new(),
            "{needle}"
        );
    }
    let holding_id = tables_holding(&app, &id).await;
    assert!(
        holding_id.contains(&"p_accounts.connections".to_owned())
            && holding_id.contains(&"public.one_outbox".to_owned())
            && holding_id.contains(&"public.one_audit".to_owned()),
        "control: {holding_id:?}"
    );
    let fields: Vec<String> =
        sqlx::query_scalar("SELECT credential_fields FROM p_accounts.connections WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(
        fields,
        ["account", "token"],
        "control: the field names are stored"
    );
    let event: Value = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE topic = $1 AND event_type = 'accounts.connected'",
    )
    .bind(format!("accounts:{ws}"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        event["id"],
        id.as_str(),
        "control: the event names the connection"
    );
    let audited: Value = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE workspace_id = $1 AND action = 'accounts.connect'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited["fields"], json!(["account", "token"]));

    // The database's connection field never left the provider object.
    assert_eq!(
        tables_holding(&app, fixtures::SENTINEL_DB_PASSWORD).await,
        Vec::<String>::new()
    );
    let found = items(&mut alice, &id, "").await;
    let db = found
        .iter()
        .find(|i| i["key"] == "cloud.database:db-s")
        .unwrap_or_else(|| panic!("control: the database is an item: {found:?}"));
    assert_eq!(db["name"], "sentinel-db");

    // A verify and a disconnect open and erase the credential: still in no log line.
    let (status, _) = alice
        .call(Method::POST, &format!("/v1/accounts/{id}/verify"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/accounts/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);

    // The captured log lines: no value; the control finds this connection (its connect line was
    // written before its id was known; the disconnect line names it).
    assert!(captured, "the log capture is the process's subscriber");
    {
        assert_eq!(logs::seen(&sentinel), 0, "a log line held the credential");
        assert_eq!(
            logs::seen(&refused),
            0,
            "a log line held the refused credential"
        );
        assert!(logs::seen(&id) > 0, "control: the log names the connection");
        assert!(
            logs::seen("accounts: connected") > 0,
            "control: the connect wrote its line"
        );
    }
    shared().reset(ws);
}

/// Connected snapshots are read through discovery, never adopted as machines or imported as apps.
#[cfg(feature = "plugin-mcp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connected_snapshots_are_workspace_scoped_read_only_discovery_items() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "snapshot-owner").await;
    let (mut bob, _) = owner(&app, "snapshot-other").await;
    let connection = connect_ok(&mut alice, "small").await;
    let id = connection["id"].as_str().unwrap();
    let calls = shared().calls(ws).len();
    let snapshots = items(&mut alice, id, "&kind=cloud.snapshot").await;
    assert_eq!(snapshots.len(), 1);
    let item = &snapshots[0];
    assert_eq!(item["key"], "cloud.snapshot:snap-101");
    assert_eq!(item["attrs"]["source_id"], "101");
    assert_eq!(item["attrs"]["size_gb"], 4.25);
    assert_eq!(item["attrs"]["min_disk_gb"], 80);
    assert_eq!(item["adopted"], false);
    let filter = json!({"source":format!("account.fake:{id}"),"kind":"cloud.snapshot"});
    let (status, listed) = alice
        .call(
            Method::POST,
            "/v1/actions/discovery.items.list",
            Some(json!({"input":filter})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["items"], json!(snapshots));
    for (client, expected) in [(&mut alice, json!(snapshots)), (&mut bob, json!([]))] {
        let (status, answer) = client
            .call(
                Method::POST,
                "/mcp",
                Some(json!({
                    "jsonrpc":"2.0","id":9,"method":"tools/call",
                    "params":{"name":"discovery__items__list","arguments":filter}
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["result"]["isError"], false, "{answer}");
        assert_eq!(answer["result"]["structuredContent"]["items"], expected);
    }
    let item_id = item["id"].as_str().unwrap();
    let (status, _) = bob
        .call(Method::GET, &format!("/v1/discovery/items/{item_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for (action, input, reason) in [
        (
            "accounts.adopt_server",
            json!({"item":item_id,"method":"connect"}),
            "not_adoptable",
        ),
        (
            "accounts.imports.plan",
            json!({"item":item_id}),
            "no_importer",
        ),
    ] {
        let (status, why) = alice
            .call(
                Method::POST,
                &format!("/v1/actions/{action}"),
                Some(json!({"input":input})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{action} {why}");
        assert!(
            why["detail"]
                .as_str()
                .is_some_and(|s| s.starts_with(reason)),
            "{action} {why}"
        );
    }
    assert_eq!(
        shared().calls(ws).len(),
        calls,
        "no live describe or mutation"
    );
    shared().reset(ws);
}

/// A-H60-6 (the credential half): after disconnect the backend holds nothing at the connection's
/// addresses, versions included (control: present before); what was found stays. A refused
/// credential turns a connection `revoked` and its creator is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_erases_the_credential_and_keeps_what_was_found() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "disconnect").await;
    let connected = connect_ok(&mut alice, "small").await;
    let id = connected["id"].as_str().unwrap().to_owned();
    let stored = |table: &'static str| {
        let id = id.clone();
        let pool = app.inspect().clone();
        async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM p_secrets_ever.{table} WHERE scope = $1"
            )))
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        stored("secret_values").await,
        2,
        "control: both fields stored"
    );
    assert!(
        stored("secret_versions").await >= 2,
        "control: their versions kept"
    );
    let before = keys(&items(&mut alice, &id, "").await);
    assert_eq!(before.len(), ever_one_account_api::kinds::ALL.len());

    // Verify again: ok. Then the provider refuses it: revoked, and the creator is told.
    let (status, verified) = alice
        .call(Method::POST, &format!("/v1/accounts/{id}/verify"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{verified}");
    assert_eq!(verified["state"], "ok");
    shared().script(
        ws,
        Script {
            revoked: Some(true),
            ..Script::default()
        },
    );
    let (_, revoked) = alice
        .call(Method::POST, &format!("/v1/accounts/{id}/verify"), None)
        .await;
    assert_eq!(revoked["state"], "revoked", "{revoked}");
    let told: Vec<(String, Value)> =
        sqlx::query_as("SELECT event_type, data FROM one_outbox WHERE topic = $1 ORDER BY seq")
            .bind(format!("accounts:{ws}"))
            .fetch_all(app.inspect())
            .await
            .unwrap();
    let types: Vec<&str> = told.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(
        types,
        [
            "accounts.connected",
            "accounts.verified",
            "accounts.revoked",
            "notify.requested"
        ]
    );
    assert_eq!(told[3].1["account_ids"][0], connected["created_by"]);
    // A revoked connection is not scanned.
    let (status, body) = alice
        .call(Method::POST, &format!("/v1/accounts/{id}/scan"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "revoked", "{body}");
    shared().script(
        ws,
        Script {
            revoked: Some(false),
            ..Script::default()
        },
    );

    // Disconnect: the addresses are empty, versions too; the items stay.
    let (status, gone) = alice
        .call(Method::DELETE, &format!("/v1/accounts/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["state"], "disconnected");
    assert_eq!(gone["credential_erased"], true);
    assert!(gone["credential"]["erased_at"].is_string());
    assert_eq!(stored("secret_values").await, 0);
    assert_eq!(stored("secret_versions").await, 0);
    assert_eq!(
        keys(&items(&mut alice, &id, "").await),
        before,
        "what was found stays"
    );
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/accounts/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "disconnected already");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "account.fake", "source_id": id })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no longer a place");
    let (_, listed) = alice.call(Method::GET, "/v1/accounts", None).await;
    assert_eq!(listed["accounts"], json!([]), "hidden unless asked for");
    let (_, all) = alice.call(Method::GET, "/v1/accounts?all=true", None).await;
    assert_eq!(all["accounts"][0]["id"], id.as_str());
    shared().reset(ws);
}

/// A-H60-3: `churn-a` then `churn-b` gives one `found` and, two scans later, one `gone`; a kind
/// whose list fails keeps its items (control: the servers' kind ages its missing one).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scans_of_an_account_find_and_age_items_and_a_failed_kind_keeps_its_own() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "churn").await;
    let connected = connect_ok(&mut alice, "churn-a").await;
    let id = connected["id"].as_str().unwrap().to_owned();
    assert_eq!(connected["first_scan"]["found"], 3, "{connected}");
    assert_eq!(
        keys(&items(&mut alice, &id, "").await),
        ["cloud.server:c-1", "cloud.server:c-2", "cloud.volume:cv-1"]
    );
    // The account changes; listing its volumes fails.
    shared().script(
        ws,
        serde_json::from_value(
            json!({ "fixture": "churn-b", "fail": { "cloud.volume": "invalid" } }),
        )
        .unwrap(),
    );
    let second = scan_now(&mut alice, &id).await;
    assert_eq!(second["found"], 1, "c-3: {second}");
    assert_eq!(second["gone"], 0, "a key is gone after two misses");
    assert_eq!(second["status"], "partial", "the volumes' kind failed");
    let third = scan_now(&mut alice, &id).await;
    assert_eq!(third["gone"], 1, "c-1: {third}");
    let now = keys(&items(&mut alice, &id, "").await);
    assert_eq!(
        now,
        ["cloud.server:c-2", "cloud.server:c-3", "cloud.volume:cv-1"],
        "the volume stays: its kind did not list"
    );
    let gone = keys(&items(&mut alice, &id, "&gone=true").await);
    assert_eq!(
        gone,
        ["cloud.server:c-1"],
        "control: the servers' kind aged c-1"
    );
    // Every call the provider got was a read.
    assert!(shared().calls(ws).iter().all(|c| c.method == "GET"));
    shared().reset(ws);
}

/// The budget stops a kind at half the provider's hourly rate (control: under it the kind
/// completes).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_budget_stops_a_kind_at_half_the_hourly_rate() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "budget").await;
    let connected = connect_ok(&mut alice, "paged").await;
    let id = connected["id"].as_str().unwrap().to_owned();
    let half = i32::try_from(ever_one_plugin_account_fake::BUDGET.per_hour / 2).unwrap();
    let set_spent = |calls: i32| {
        let pool = app.inspect().clone();
        let id = id.clone();
        async move {
            sqlx::query(
                "INSERT INTO p_accounts.budgets (connection_id, hour, calls)
                 VALUES ($1, date_trunc('hour', now()), $2)
                 ON CONFLICT (connection_id, hour) DO UPDATE SET calls = EXCLUDED.calls",
            )
            .bind(id)
            .bind(calls)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let servers = |scan: &Value| {
        scan["probes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "cloud.server")
            .cloned()
            .unwrap()
    };
    // One call left: the first page of servers, then the budget stops the kind.
    set_spent(half - 1).await;
    let stopped = scan_now(&mut alice, &id).await;
    let report = servers(&stopped);
    assert_eq!(report["status"], "skipped", "{stopped}");
    assert!(
        report["note"].as_str().unwrap().starts_with("budget"),
        "{report}"
    );
    assert_eq!(report["items"], 2, "the first page");
    // Control: under the budget, the kind completes (seven servers in four pages).
    set_spent(0).await;
    let complete = scan_now(&mut alice, &id).await;
    let report = servers(&complete);
    assert_eq!(report["status"], "ok", "{complete}");
    assert_eq!(report["items"], 7);
    shared().reset(ws);
}

/// With the clock moved, an account place is scanned at 60 minutes and not at 15 (control: a
/// fixture place is scanned at 15).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_is_scanned_hourly_and_other_places_every_fifteen_minutes() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "period").await;
    let connected = connect_ok(&mut alice, "small").await;
    let id = connected["id"].as_str().unwrap().to_owned();
    let place = format!("box-{}", ulid::Ulid::new().to_string().to_lowercase());
    ever_one_plugin_discovery_fake::shared().script(
        ws,
        &place,
        "Box",
        vec![ever_one_plugin_discovery_fake::Step::Fixture(
            "small-server",
        )],
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "fixture", "source_id": place })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let lists = || shared().calls(ws).iter().filter(|c| c.op == "list").count();
    let fixture_scans = || ever_one_plugin_discovery_fake::shared().calls(ws, &place);
    let age = |minutes: i32| {
        let pool = app.inspect().clone();
        async move {
            sqlx::query(
                "UPDATE p_discovery.scans SET started_at = now() - make_interval(mins => $2)
                  WHERE workspace_id = $1",
            )
            .bind(ws.to_string())
            .bind(minutes)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let sweep = || {
        let handler = app.jobs.handler("discovery.scan_due").unwrap();
        let payload = json!({ "workspace": ws.to_string() });
        async move {
            assert!(matches!(
                handler.run(payload).await,
                ever_one_plugin_api::JobOutcome::Done
            ));
        }
    };
    let (lists_before, fixture_before) = (lists(), fixture_scans());
    age(20).await;
    sweep().await;
    assert_eq!(lists(), lists_before, "an account is not due at 20 minutes");
    assert_eq!(
        fixture_scans(),
        fixture_before + 1,
        "control: a fixture place is due at 15"
    );
    age(61).await;
    sweep().await;
    assert!(lists() > lists_before, "an account is due at 60 minutes");
    let _ = id;
    shared().reset(ws);
}

/// A pending connection older than an hour is pruned with its addresses (control: one of 30 minutes
/// stays: well clear of the hour, so a slow run between the ageing `UPDATE` and the prune, both on
/// the database's `now()`, does not carry it over the cut-off). The hour itself is pinned by the
/// unit `jobs::tests::a_pending_connection_is_pruned_after_an_hour`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_connections_are_pruned_after_an_hour_with_their_addresses() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "prune").await;
    let old = connect_ok(&mut alice, "small").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let young = connect_ok(&mut alice, "paged").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // As a connect that crashed between its pending row and `ok` would have left them.
    for (id, minutes) in [(&old, 61), (&young, 30)] {
        sqlx::query(
            "UPDATE p_accounts.connections
                SET state = 'pending', created_at = now() - make_interval(mins => $2)
              WHERE id = $1",
        )
        .bind(id)
        .bind(minutes)
        .execute(app.inspect())
        .await
        .unwrap();
    }
    let handler = app.jobs.handler("accounts.prune").unwrap();
    assert!(matches!(
        handler.run(json!({})).await,
        ever_one_plugin_api::JobOutcome::Done
    ));
    let rows = |id: String| {
        let pool = app.inspect().clone();
        async move {
            let row: i64 =
                sqlx::query_scalar("SELECT count(*) FROM p_accounts.connections WHERE id = $1")
                    .bind(&id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let values: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM p_secrets_ever.secret_values WHERE scope = $1",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
            (row, values)
        }
    };
    assert_eq!(rows(old.clone()).await, (0, 0), "pruned with its addresses");
    assert_eq!(
        rows(young.clone()).await,
        (1, 2),
        "control: 30 minutes stays"
    );
    // A pending connection is not a connection anyone sees.
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/accounts/{young}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    shared().reset(ws);
}

/// Another workspace's `acc_`, `asl_` and `aim_` answer 404 on every route and action, and the
/// source never scans another workspace's connection (control: the owner's workspace answers).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tenancy() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, alice_ws) = owner(&app, "tenancy-a").await;
    let (mut bob, bob_ws) = owner(&app, "tenancy-b").await;
    let id = connect_ok(&mut alice, "small").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let calls_before = shared().calls(alice_ws).len();
    for (method, path) in [
        (Method::GET, format!("/v1/accounts/{id}")),
        (Method::POST, format!("/v1/accounts/{id}/verify")),
        (Method::POST, format!("/v1/accounts/{id}/scan")),
        (Method::DELETE, format!("/v1/accounts/{id}")),
    ] {
        let (status, body) = bob.call(method.clone(), &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
        // Control: the owner's workspace answers (the delete last).
        if method != Method::DELETE {
            let (status, body) = alice.call(method.clone(), &path, None).await;
            assert!(status.is_success(), "{method} {path}: {body}");
        }
    }
    for action in [
        "accounts.get",
        "accounts.verify",
        "accounts.scan",
        "accounts.disconnect",
    ] {
        let (status, body) = bob
            .call(
                Method::POST,
                &format!("/v1/actions/{action}"),
                Some(json!({ "input": { "connection": id } })),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {body}");
    }
    // Control: the same action answers in the owner's workspace.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/accounts.get",
            Some(json!({ "input": { "connection": id } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = bob
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "account.fake", "source_id": id })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the source never scans it");
    let (_, listed) = bob.call(Method::GET, "/v1/accounts", None).await;
    assert_eq!(listed["accounts"], json!([]));
    assert!(
        shared().calls(bob_ws).is_empty(),
        "nothing was called for bob"
    );
    // Alice's own calls only: her verify and scan above.
    assert!(shared().calls(alice_ws).len() > calls_before);

    // The global lookup of `acc_`, `asl_` and `aim_`.
    let link = format!("asl_{}", ulid::Ulid::new());
    let import = format!("aim_{}", ulid::Ulid::new());
    sqlx::query(
        "INSERT INTO p_accounts.server_links (id, workspace_id, connection_id, item_key, native_id,
                                              method)
         VALUES ($1, $2, $3, 'cloud.server:101', '101', 'connect')",
    )
    .bind(&link)
    .bind(alice_ws.to_string())
    .bind(&id)
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO p_accounts.imports (id, workspace_id, connection_id, source_kind, item_key,
                                         importer)
         VALUES ($1, $2, $3, 'account_item', 'app.project:prj-1', 'fake')",
    )
    .bind(&import)
    .bind(alice_ws.to_string())
    .bind(&id)
    .execute(app.inspect())
    .await
    .unwrap();
    // Adoptions (spec 081): another workspace's adoption answers 404 on its route and its action
    // and is never listed; adopting with another workspace's connection or found item answers 404
    // (control: the owner's workspace answers).
    let adoption = format!("/v1/accounts/adoptions/{link}");
    let (status, body) = bob.call(Method::GET, &adoption, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = alice.call(Method::GET, &adoption, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/actions/accounts.adoptions.get",
            Some(json!({ "input": { "adoption": link } })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/accounts.adoptions.get",
            Some(json!({ "input": { "adoption": link } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, listed) = bob
        .call(
            Method::POST,
            "/v1/actions/accounts.adoptions.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["adoptions"], json!([]), "{listed}");
    let (_, listed) = bob.call(Method::GET, "/v1/accounts/adoptions", None).await;
    assert_eq!(listed["adoptions"], json!([]), "{listed}");
    let (_, listed) = alice
        .call(Method::GET, "/v1/accounts/adoptions", None)
        .await;
    assert_eq!(listed["adoptions"][0]["id"], link.as_str(), "{listed}");
    let item = items(&mut alice, &id, "")
        .await
        .into_iter()
        .find(|i| i["key"] == "cloud.server:101")
        .expect("alice's scan found the machine");
    for input in [
        json!({ "connection": id, "native_id": "101", "method": "connect" }),
        json!({ "item": item["id"], "method": "connect" }),
    ] {
        let (status, body) = bob
            .call(Method::POST, "/v1/accounts/adoptions", Some(input.clone()))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{input}: {body}");
        let (status, body) = bob
            .call(
                Method::POST,
                "/v1/actions/accounts.adopt_server",
                Some(json!({ "input": input })),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{input}: {body}");
    }
    let resolvers = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("accounts"))
        .get::<ever_one_resources_api::ObjectResolvers>()
        .unwrap();
    let principal = |ws: WorkspaceId| {
        let pool = app.inspect().clone();
        async move {
            let account: String = sqlx::query_scalar(
                "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
            )
            .bind(ws.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
            ever_one_core::Principal::Assistant {
                on_behalf_of: account.parse().unwrap(),
                team_sso: false,
            }
        }
    };
    let (alice_p, bob_p) = (principal(alice_ws).await, principal(bob_ws).await);
    for object in [&id, &link, &import] {
        assert!(
            resolvers
                .resolve(&bob_p, bob_ws, object)
                .await
                .unwrap()
                .is_none(),
            "{object} from another workspace"
        );
        let found = resolvers.resolve(&alice_p, alice_ws, object).await.unwrap();
        assert!(found.is_some(), "control: {object} in its own workspace");
    }
    let row = sqlx::query("SELECT state FROM p_accounts.connections WHERE id = $1")
        .bind(&id)
        .fetch_one(app.inspect())
        .await
        .unwrap();
    assert_eq!(
        row.get::<String, _>(0),
        "ok",
        "bob's delete changed nothing"
    );
    shared().reset(alice_ws);
}

/// Spec 081 plan D2: the credential lender. Only `compute`'s copy of the slot borrows for
/// `compute.cloud_account`, and no other plugin's copy installs a lender. A lend for another
/// workspace's connection is refused as not found and writes no audit row, and so is one on behalf
/// of a person who is a stranger to the connection's workspace. The owner borrows the credential
/// they connected, and the platform itself does too; each lend writes one `accounts.lend` audit row
/// that names the borrower, the purpose, the provider and the field names, never a value, and the
/// principal. A revoked connection is not lent, nor a disconnected one, nor one of a provider the
/// purpose does not serve, and a revocation or a disconnect that commits while a lend is under way
/// stops it before its audit row: the test takes the row lock the real writers take, by running
/// their own statements (the plugin's, not copies), and waits for the lend's share lock only, not
/// for another writer that waits on the row too. Each refused lend writes one `info` line with its
/// outcome and the connection, and a lend that is made writes none. The slot has no user until H27
/// adds `compute`'s cloud accounts, so the test calls it directly, through `compute`'s copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_is_lent_only_in_its_own_workspace_and_each_lend_is_audited() {
    use ever_one_account_api::{CredentialLender, Lend, LendError, LendPurpose, Lent, Unusable};
    use ever_one_core::Principal;
    use ever_one_plugin_accounts::statements::{DISCONNECT, REVOKE};

    /// A lender another plugin would install in place of the real one.
    struct Nobody;

    #[async_trait::async_trait]
    impl Lend for Nobody {
        async fn lend(
            &self,
            _borrower: &'static str,
            _principal: &Principal,
            _workspace: WorkspaceId,
            _connection: &str,
            _purpose: LendPurpose,
        ) -> Result<Lent, LendError> {
            Err(LendError::Internal)
        }
    }

    let captured = {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        logs::install()
    };
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    assert!(captured, "the log capture is the process's subscriber");
    let (mut alice, alice_ws) = owner(&app, "lend-a").await;
    let (_bob, bob_ws) = owner(&app, "lend-b").await;
    let token = format!("tok-lent-{}", ulid::Ulid::new());
    let (status, connected) = connect(&mut alice, "small", &token).await;
    assert_eq!(status, StatusCode::CREATED, "{connected}");
    let id = connected["id"].as_str().unwrap().to_owned();
    // The lines of this connection's refused lends, by outcome.
    let refused_line = |outcome: &str| {
        format!("accounts: a lend was refused outcome={outcome} connection={id:?} ")
    };
    let outcomes = ["not_found", "unavailable", "refused"];
    for outcome in outcomes {
        logs::watch(&refused_line(outcome));
    }
    let refusals = || outcomes.map(|outcome| logs::seen(&refused_line(outcome)));
    let copy_of = |plugin: &'static str| {
        app.assembled
            .composition
            .host
            .resources_for(ever_one_plugin_api::PluginId::new(plugin))
            .get::<CredentialLender>()
            .expect("the credential lender slot")
    };
    let lender = copy_of("compute");
    let person = |ws: WorkspaceId| {
        let pool = app.inspect().clone();
        async move {
            let account: String = sqlx::query_scalar(
                "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
            )
            .bind(ws.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
            Principal::Account {
                account: account.parse().unwrap(),
                session: ever_one_core::SessionId::new(),
            }
        }
    };
    let (alice_p, bob_p) = (person(alice_ws).await, person(bob_ws).await);
    let purpose = LendPurpose::ComputeCloudAccount;
    let lends = || {
        let (id, pool) = (id.clone(), app.inspect().clone());
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM one_audit WHERE action = 'accounts.lend' AND target = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    // Only compute's copy borrows for compute, before the lender is asked; no plugin's copy but the
    // provider's installs a lender (a refused install changes nothing: compute's lends below reach
    // the real one).
    for plugin in ["discovery", "accounts"] {
        assert_eq!(
            copy_of(plugin).lend(&alice_p, alice_ws, &id, purpose).await,
            Err(LendError::NotTheBorrower("compute.cloud_account")),
            "{plugin} borrows for compute"
        );
    }
    for plugin in ["discovery", "compute"] {
        let refused = copy_of(plugin)
            .install(std::sync::Arc::new(Nobody))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("not-the-provider"), "{plugin}: {refused}");
    }
    assert!(
        copy_of("compute").bound_as_provider("accounts").is_err(),
        "a bound copy is never bound again"
    );

    // Another workspace's connection is not found, and nothing is audited.
    for (who, principal) in [("the platform", &Principal::System), ("bob", &bob_p)] {
        assert_eq!(
            lender.lend(principal, bob_ws, &id, purpose).await,
            Err(LendError::NotFound),
            "{who}, in bob's workspace"
        );
    }
    // Nor is it for a person who is a stranger to its workspace, even when the borrower passes the
    // connection's own workspace.
    assert_eq!(
        lender.lend(&bob_p, alice_ws, &id, purpose).await,
        Err(LendError::NotFound),
        "bob, in alice's workspace"
    );
    assert_eq!(lends().await, 0, "a refused lend writes no audit row");
    assert_eq!(refusals(), [3, 0, 0], "each refused lend writes one line");

    // The owner borrows what they connected: one audit row per lend, naming them.
    let lent = lender
        .lend(&alice_p, alice_ws, &id, purpose)
        .await
        .expect("the owner borrows their credential");
    assert_eq!(lent.provider, "fake");
    assert_eq!(
        lent.external_id,
        connected["external_id"].as_str().unwrap(),
        "{connected}"
    );
    assert_eq!(lent.credential.names(), ["account", "token"]);
    // Compared, never printed.
    assert!(
        lent.credential.get("token").map(SecretValue::expose) == Some(token.as_str()),
        "the lent token is not the connected one"
    );
    assert_eq!(lends().await, 1);
    let (actor, audited): (Value, Value) = sqlx::query_as(
        "SELECT actor, data FROM one_audit
          WHERE action = 'accounts.lend' AND target = $1 AND workspace_id = $2",
    )
    .bind(&id)
    .bind(alice_ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        audited,
        json!({ "borrower": "compute", "purpose": "compute.cloud_account", "provider": "fake",
                "fields": ["account", "token"] })
    );
    assert_eq!(actor, serde_json::to_value(&alice_p).unwrap(), "the actor");
    // The platform itself borrows too, for its own work (a reconcile, a scheduled job): the
    // contract allows it.
    lender
        .lend(&Principal::System, alice_ws, &id, purpose)
        .await
        .expect("a second lend, by the platform");
    assert_eq!(lends().await, 2, "each lend is audited");
    assert_eq!(refusals(), [3, 0, 0], "a lend that is made writes no line");
    assert_eq!(
        tables_holding(&app, &token).await,
        Vec::<String>::new(),
        "the lent value is stored nowhere"
    );
    let set = |column: &'static str, value: &'static str| {
        let id = id.clone();
        let pool = app.inspect().clone();
        async move {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE p_accounts.connections SET {column} = $2 WHERE id = $1"
            )))
            .bind(id)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
        }
    };

    // A revocation or a disconnect that commits while a lend is under way stops it: the lend reads
    // the connection again under a share lock before it writes its audit row. The test runs the
    // writer's own statement in a transaction it holds open (so it holds the row lock that writer
    // takes, `FOR NO KEY UPDATE`), waits until the lend waits on it, then commits. A weaker re-read
    // (`FOR KEY SHARE`) would not wait, and would lend. Another writer that waits on the row first
    // (as the scan or the verification could) must not end the wait: a decoy does, and only a
    // session waiting on a lock in the lend's `FOR SHARE` read counts.
    let raced = |statement: &'static str, by: Option<String>| {
        let (lender, id, pool, alice_p) = (
            lender.clone(),
            id.clone(),
            app.inspect().clone(),
            alice_p.clone(),
        );
        async move {
            let mut holder = pool.begin().await.unwrap();
            let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *holder)
                .await
                .unwrap();
            let write = sqlx::query(statement)
                .bind(alice_ws.to_string())
                .bind(id.clone());
            let write = match by {
                Some(by) => write.bind(by),
                None => write,
            };
            let written = write.execute(&mut *holder).await.unwrap();
            assert_eq!(written.rows_affected(), 1, "{statement}");
            // Waiting on the holder: any session (the decoy), or the lend only, a session waiting on
            // a lock in the lend's `FOR SHARE` read. That one waits behind the decoy, whose tuple
            // lock blocks it, so it is not asked who blocks it.
            let waiting = |only_the_lend: bool| {
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, i64>(
                        "SELECT count(*) FROM pg_stat_activity
                          WHERE CASE WHEN $2
                                THEN datname = current_database()
                                     AND wait_event_type = 'Lock'
                                     AND query LIKE '%FROM p_accounts.connections%FOR SHARE%'
                                     AND cardinality(pg_blocking_pids(pid)) > 0
                                ELSE $1 = ANY(pg_blocking_pids(pid)) END",
                    )
                    .bind(holder_pid)
                    .bind(only_the_lend)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                }
            };
            let decoy = {
                let (pool, id) = (pool.clone(), id.clone());
                tokio::spawn(async move {
                    sqlx::query(
                        "UPDATE p_accounts.connections SET updated_at = updated_at WHERE id = $1",
                    )
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
                })
            };
            let deadline = std::time::Instant::now() + super::GIVE_UP;
            while waiting(false).await == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the decoy never waited"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let under_way =
                tokio::spawn(async move { lender.lend(&alice_p, alice_ws, &id, purpose).await });
            while waiting(true).await == 0 {
                assert!(
                    !under_way.is_finished() && std::time::Instant::now() < deadline,
                    "the lend never waited on the writer's row lock"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            holder.commit().await.unwrap();
            decoy.await.unwrap();
            under_way.await.unwrap()
        }
    };
    let usable_again = || {
        let (id, pool) = (id.clone(), app.inspect().clone());
        async move {
            sqlx::query(
                "UPDATE p_accounts.connections
                    SET state = 'ok', last_error = NULL, disconnected_at = NULL,
                        disconnected_by = NULL
                  WHERE id = $1",
            )
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    // `connect::revoke`'s statement (`REVOKE`, `crates/plugins/accounts/src/connect.rs`).
    assert_eq!(
        raced(REVOKE, None).await,
        Err(LendError::Unavailable(Unusable::Revoked)),
        "a revocation that commits first stops the lend"
    );
    assert_eq!(lends().await, 2, "a stopped lend writes no audit row");
    usable_again().await;
    // `connect::disconnect`'s statement (`DISCONNECT`, the same file).
    let alice_account = alice_p.account().unwrap().to_string();
    assert_eq!(
        raced(DISCONNECT, Some(alice_account)).await,
        Err(LendError::NotFound),
        "a disconnect that commits first stops the lend"
    );
    assert_eq!(lends().await, 2, "a stopped lend writes no audit row");
    usable_again().await;

    // A connection of a provider the purpose does not serve is refused, a revoked one is not
    // lent, and neither is audited.
    set("family", "platform").await;
    assert_eq!(
        lender
            .lend(&Principal::System, alice_ws, &id, purpose)
            .await,
        Err(LendError::Refused("compute.cloud_account"))
    );
    set("family", "cloud").await;
    set("state", "revoked").await;
    assert_eq!(
        lender
            .lend(&Principal::System, alice_ws, &id, purpose)
            .await,
        Err(LendError::Unavailable(Unusable::Revoked)),
        "a revoked connection"
    );
    set("state", "ok").await;
    // A disconnected connection is not found.
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/accounts/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        lender
            .lend(&Principal::System, alice_ws, &id, purpose)
            .await,
        Err(LendError::NotFound)
    );
    assert_eq!(lends().await, 2, "no refused lend is audited");
    assert_eq!(
        refusals(),
        [5, 2, 1],
        "one line per refused lend: the race's two, the family's, the revoked and the disconnected"
    );
    shared().reset(alice_ws);
}

/// A disconnect that commits while a lend opens the credential (its erase then empties the backend,
/// so the read fails) stops the lend as a disconnect does, `NotFound`, not as a backend failure.
/// The backend double disconnects the connection with the plugin's own statement inside the read,
/// then fails it. Control: a read that fails while the connection is still usable is `Internal`.
/// Neither writes an audit row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_while_a_lend_opens_the_credential_answers_as_the_disconnect() {
    use ever_one_account_api::{CredentialLender, LendError, LendPurpose};
    use ever_one_core::Principal;

    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "lend-open").await;
    let id = connect_ok(&mut alice, "small").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let lender = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("compute"))
        .get::<CredentialLender>()
        .expect("the credential lender slot");
    let lend = || {
        lender.lend(
            &Principal::System,
            ws,
            &id,
            LendPurpose::ComputeCloudAccount,
        )
    };
    lend().await.expect("control: a usable connection is lent");
    let flaky = Flaky::install(&app);
    flaky.refuse_reads.store(true, Ordering::SeqCst);
    assert_eq!(
        lend().await,
        Err(LendError::Internal),
        "control: the backend failed and the connection is usable"
    );
    *flaky
        .disconnect_on_read
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(app.inspect().clone());
    assert_eq!(
        lend().await,
        Err(LendError::NotFound),
        "a disconnect that committed while the lend opened the credential"
    );
    let (state, audited): (String, i64) = sqlx::query_as(
        "SELECT c.state, (SELECT count(*) FROM one_audit
                           WHERE action = 'accounts.lend' AND target = c.id)
           FROM p_accounts.connections c WHERE c.id = $1",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(state, "disconnected", "the double disconnected it");
    assert_eq!(audited, 1, "only the control's lend is audited");
    shared().reset(ws);
}

/// The assistant is never offered an action whose input carries a credential (`writeOnly`), so a
/// request to connect through it keeps no credential in any tool call or model answer, and connects
/// nothing (control: a harmless tool call is offered, run and stored).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_assistant_is_never_handed_a_credential() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "assistant").await;
    let sentinel = format!("SENTINEL-H60-ASSIST-{}", ulid::Ulid::new());
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(
            r#"call accounts.connect {{"provider":"fake","fields":{{"account":"small","token":"{sentinel}"}}}}"#
        ),
    )
    .await;
    assert_eq!(
        convo["state"], "idle",
        "not waiting to run anything: {convo}"
    );
    // No tool call, tool result or answer of the model holds the value (the person's own words
    // stay in their own message).
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_assistant.messages
          WHERE conversation_id = $1 AND (role <> 'user' OR tool_calls::text LIKE '%' || $2 || '%')
            AND (content LIKE '%' || $2 || '%' OR tool_calls::text LIKE '%' || $2 || '%')",
    )
    .bind(convo["id"].as_str().unwrap())
    .bind(&sentinel)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(held, 0, "{convo}");
    let calls: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_assistant.messages
          WHERE conversation_id = $1 AND jsonb_array_length(tool_calls) > 0",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        calls, 0,
        "the model was not offered accounts.connect: {convo}"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_accounts.connections WHERE workspace_id = $1")
            .bind(ws.to_string())
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(rows, 0);

    // Control: an action without secret input is offered and its call is stored.
    let convo = super::ask(&app, &mut alice, "call accounts.providers {}").await;
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_assistant.messages
          WHERE conversation_id = $1 AND tool_calls::text LIKE '%accounts.providers%'",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(stored, 1, "{convo}");
}

// ── Security checks ─────────────────────────────────────────────────────────────────────────

/// The nightly verification works for a bounded time and continues where it stopped; two runs at
/// once (as on two servers) never verify the same connection; a connection whose hourly budget is
/// spent waits. With eight connections and a provider that takes 150 ms a call (a verification: one
/// verify, then ten probes four at a time), a run of one second stops with some verified and the
/// next run verifies exactly the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_nightly_verification_stops_in_time_and_never_verifies_a_connection_twice() {
    const N: usize = 8;
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "verify-all").await;
    let mut ids = Vec::new();
    for _ in 0..N {
        let id = connect_ok(&mut alice, "leaky").await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        // The fake has one account per fixture: renamed, the same one connects again.
        sqlx::query("UPDATE p_accounts.connections SET external_id = id WHERE id = $1")
            .bind(&id)
            .execute(app.inspect())
            .await
            .unwrap();
        ids.push(id);
    }
    let verifies = || {
        shared()
            .calls(ws)
            .iter()
            .filter(|c| c.op == "verify")
            .count()
    };
    let audited = |id: String| {
        let pool = app.inspect().clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM one_audit WHERE action = 'accounts.verify' AND target = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let handler = app.jobs.handler("accounts.verify_all").unwrap();
    let run = |payload: Value| {
        let handler = handler.clone();
        async move {
            assert!(matches!(
                handler.run(payload).await,
                ever_one_plugin_api::JobOutcome::Done
            ));
        }
    };
    let only = json!({ "workspace": ws.to_string() });
    shared().script(
        ws,
        Script {
            delay_ms: Some(150),
            ..Script::default()
        },
    );

    // A run of one second stops with part of the work done: after the verification under way, so
    // before the last. One whose second was over before its first verification did nothing.
    let before = verifies();
    let mut first = 0;
    for _ in 0..super::looks(1_000) {
        run(json!({ "workspace": ws.to_string(), "stop_after_ms": 1000 })).await;
        first = verifies() - before;
        if first > 0 {
            break;
        }
    }
    assert!(
        (1..N).contains(&first),
        "the run stopped in time: {first} of {N}"
    );
    let mut done = 0;
    for id in &ids {
        done += audited(id.clone()).await;
    }
    assert_eq!(usize::try_from(done).unwrap(), first);

    // The next run verifies the rest, and nothing twice.
    run(only.clone()).await;
    assert_eq!(
        verifies() - before,
        N,
        "every connection once over the two runs"
    );
    for id in &ids {
        assert_eq!(audited(id.clone()).await, 1, "{id}");
    }

    // Two runs at once: each connection is claimed by one of them.
    let night = || {
        let pool = app.inspect().clone();
        async move {
            sqlx::query(
                "UPDATE p_accounts.connections
                    SET verify_claimed_at = NULL, verified_at = now() - interval '1 day'
                  WHERE workspace_id = $1",
            )
            .bind(ws.to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    night().await;
    let before = verifies();
    tokio::join!(run(only.clone()), run(only.clone()));
    assert_eq!(
        verifies() - before,
        N,
        "two runs at once verified each connection once"
    );
    for id in &ids {
        assert_eq!(audited(id.clone()).await, 2, "{id}");
    }

    // A connection whose hourly budget is spent waits (control: the others are verified).
    night().await;
    let half = i32::try_from(ever_one_plugin_account_fake::BUDGET.per_hour / 2).unwrap();
    sqlx::query(
        "INSERT INTO p_accounts.budgets (connection_id, hour, calls)
         VALUES ($1, date_trunc('hour', now()), $2)
         ON CONFLICT (connection_id, hour) DO UPDATE SET calls = EXCLUDED.calls",
    )
    .bind(&ids[0])
    .bind(half)
    .execute(app.inspect())
    .await
    .unwrap();
    let before = verifies();
    run(only.clone()).await;
    assert_eq!(verifies() - before, N - 1);
    assert_eq!(
        audited(ids[0].clone()).await,
        2,
        "over budget: not verified"
    );
    for id in &ids[1..] {
        assert_eq!(audited(id.clone()).await, 3, "control: {id}");
    }
    finish_queued_verifications(&app, ws).await;
    shared().reset(ws);
}

/// The rest of a pass a nightly verification queued, which no drain runs, is marked done once its
/// test has run what it tests: nothing else would.
async fn finish_queued_verifications(app: &App, ws: WorkspaceId) {
    sqlx::query(
        "UPDATE one_job SET completed_at = now()
          WHERE kind = 'accounts.verify_all' AND payload->>'workspace' = $1
            AND completed_at IS NULL",
    )
    .bind(ws.to_string())
    .execute(app.inspect())
    .await
    .unwrap();
}

/// The nightly verification takes the connection tried longest ago first, not the one verified
/// longest ago (a connection that stays revoked or unreachable never moves its `verified_at` and
/// would be first every night, in front of the healthy ones); and a run that stops on its time
/// queues the rest of its pass, which a later run finishes without trying anything twice. Control:
/// a pass that is finished queues nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_nightly_verification_is_fair_and_continues_what_it_left() {
    const N: usize = 6;
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "verify-fair").await;
    let mut ids = Vec::new();
    for _ in 0..N {
        let id = connect_ok(&mut alice, "leaky").await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        sqlx::query("UPDATE p_accounts.connections SET external_id = id WHERE id = $1")
            .bind(&id)
            .execute(app.inspect())
            .await
            .unwrap();
        ids.push(id);
    }
    let handler = app.jobs.handler("accounts.verify_all").unwrap();
    let run = |payload: Value| {
        let handler = handler.clone();
        async move {
            assert!(matches!(
                handler.run(payload).await,
                ever_one_plugin_api::JobOutcome::Done
            ));
        }
    };
    // In the order they were verified: the audit rows of this workspace's verifications.
    let verified = || {
        let pool = app.inspect().clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT target FROM one_audit
                  WHERE action = 'accounts.verify' AND workspace_id = $1 ORDER BY at, id",
            )
            .bind(ws.to_string())
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let queued = || {
        let pool = app.inspect().clone();
        async move {
            sqlx::query_scalar::<_, Value>(
                "SELECT payload FROM one_job
                  WHERE kind = 'accounts.verify_all' AND payload->>'workspace' = $1
                    AND completed_at IS NULL ORDER BY id",
            )
            .bind(ws.to_string())
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let before = verified().await.len();

    // Three connections were tried an hour ago and have not verified for a month (they stay
    // refused, or their provider stays down); three were verified a day ago.
    let (stuck, healthy) = ids.split_at(3);
    sqlx::query(
        "UPDATE p_accounts.connections
            SET verified_at = now() - interval '30 days',
                verify_claimed_at = now() - interval '1 hour'
          WHERE id = ANY($1)",
    )
    .bind(stuck)
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE p_accounts.connections
            SET verified_at = now() - interval '1 day',
                verify_claimed_at = now() - interval '1 day'
          WHERE id = ANY($1)",
    )
    .bind(healthy)
    .execute(app.inspect())
    .await
    .unwrap();
    run(json!({ "workspace": ws.to_string() })).await;
    let order = verified().await[before..].to_vec();
    assert_eq!(order.len(), N, "every connection once: {order:?}");
    let mut first: Vec<String> = order[..3].to_vec();
    first.sort();
    let mut expected: Vec<String> = healthy.to_vec();
    expected.sort();
    assert_eq!(
        first, expected,
        "the ones tried longest ago come first, in front of the ones that never verify"
    );
    assert!(
        queued().await.is_empty(),
        "control: a pass that finished queues nothing"
    );

    // A run that stops on its time queues the rest of its pass.
    sqlx::query(
        "UPDATE p_accounts.connections
            SET verify_claimed_at = NULL, verified_at = now() - interval '1 day'
          WHERE workspace_id = $1",
    )
    .bind(ws.to_string())
    .execute(app.inspect())
    .await
    .unwrap();
    shared().script(
        ws,
        Script {
            delay_ms: Some(150),
            ..Script::default()
        },
    );
    let before = verified().await.len();
    let mut part = 0;
    for _ in 0..super::looks(400) {
        run(json!({ "workspace": ws.to_string(), "stop_after_ms": 400 })).await;
        part = verified().await.len() - before;
        if part > 0 {
            break;
        }
        // Its time was over before its first verification: it did nothing but queue its pass.
        finish_queued_verifications(&app, ws).await;
    }
    assert!((1..N).contains(&part), "the run stopped in time: {part}");
    let rest = queued().await;
    assert_eq!(rest.len(), 1, "the rest of the pass is queued: {rest:?}");
    assert!(
        rest[0]["since"].is_string(),
        "with the pass's start: {rest:?}"
    );

    // The queued run, as a worker would run it, but to the end: the rest, and nothing twice.
    let mut payload = rest[0].clone();
    payload.as_object_mut().unwrap().remove("stop_after_ms");
    shared().script(
        ws,
        Script {
            delay_ms: Some(0),
            ..Script::default()
        },
    );
    run(payload.clone()).await;
    let mut pass = verified().await[before..].to_vec();
    assert_eq!(pass.len(), N, "the pass tried every connection: {pass:?}");
    pass.sort();
    pass.dedup();
    assert_eq!(pass.len(), N, "and none twice");
    // The same payload again finds nothing left of its pass, and queues nothing more.
    run(payload).await;
    assert_eq!(verified().await.len() - before, N);
    assert_eq!(
        queued().await.len(),
        1,
        "nothing queued after the pass ended"
    );
    finish_queued_verifications(&app, ws).await;
    shared().reset(ws);
}

/// Spec 081: a drain of the job queue, which every sign-in and assistant turn of every test runs,
/// leaves the rest of a pass a nightly verification queued to the test that queued it. Otherwise a
/// drain in a parallel test would run it while that test ran the same rest itself, and the test
/// would count a verification still under way in the other run as missing ("5 instead of 6", in
/// both tests above). Control: the job is due, and a worker's claim takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_of_the_queue_leaves_the_rest_of_a_verification_to_its_test() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (_alice, ws) = owner(&app, "verify-queue").await;
    // The rest of a pass, as a run that stopped on its time queues it (this one is never run).
    let mut conn = app.inspect().acquire().await.unwrap();
    let id = ever_one_db::enqueue_job(
        &mut conn,
        &ever_one_core::JobSpec::now(
            "accounts.verify_all",
            json!({ "workspace": ws.to_string(), "since": "2026-11-15T00:00:00Z" }),
        ),
    )
    .await
    .unwrap();
    drop(conn);

    app.drain_jobs().await;
    let (claimed, completed): (bool, bool) = sqlx::query_as(
        "SELECT claimed_at IS NOT NULL, completed_at IS NOT NULL FROM one_job WHERE id = $1",
    )
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        (claimed, completed),
        (false, false),
        "the drain left the rest of the pass to the test that queued it"
    );

    // Control: it is due, and a worker's claim takes it (the condition of `claim_job`).
    let taken: Option<i64> = sqlx::query_scalar(
        "UPDATE one_job SET claimed_at = now(), attempts = attempts + 1
          WHERE id = $1 AND claimed_at IS NULL AND completed_at IS NULL AND parked_at IS NULL
            AND (run_at IS NULL OR run_at <= now())
         RETURNING id",
    )
    .bind(id)
    .fetch_optional(app.inspect())
    .await
    .unwrap();
    assert_eq!(taken, Some(id), "a worker would take it");
    finish_queued_verifications(&app, ws).await;
}

/// A second handle on `client`'s session (the same person in another tab).
fn twin(client: &Client) -> Client {
    Client {
        router: client.router.clone(),
        cookies: client.cookies.clone(),
        bearer: client.bearer.clone(),
        csrf: client.csrf,
        ip: client.ip.clone(),
    }
}

/// A scan reads its connection again before each page, so a disconnect in the middle of a scan
/// stops it with no further call to the provider and no item kept. Control: an uninterrupted scan
/// reads every page and keeps what it found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_during_a_scan_stops_it_before_the_next_call() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let paged: Vec<String> = fixtures::named("paged")
        .unwrap()
        .objects
        .iter()
        .map(|o| format!("{}:{}", o.kind, o.native_id))
        .collect();
    let server_pages = |calls: &[ever_one_plugin_account_fake::Call]| {
        calls
            .iter()
            .filter(|c| c.op == "list" && c.kind.as_deref() == Some("cloud.server"))
            .map(|c| c.page.clone())
            .collect::<Vec<_>>()
    };

    // Control: uninterrupted, every page of the servers is read and each server kept.
    let (mut bob, bob_ws) = owner(&app, "midscan-control").await;
    let id = connect_ok(&mut bob, "small").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    shared().script(
        bob_ws,
        Script {
            fixture: Some("paged".into()),
            ..Script::default()
        },
    );
    let before = shared().calls(bob_ws).len();
    scan_now(&mut bob, &id).await;
    assert_eq!(
        server_pages(&shared().calls(bob_ws)[before..]),
        [None, Some("2".into()), Some("4".into()), Some("6".into())]
    );
    let kept = keys(&items(&mut bob, &id, "").await);
    for key in &paged {
        assert!(kept.contains(key), "control: {key} kept: {kept:?}");
    }
    shared().reset(bob_ws);

    // A disconnect while the scan waits on the provider's first page. The fake logs a call when it
    // begins, then waits 5 s, and a call has 15 s: a try in which this machine was slower than
    // either says nothing about the scan, and another connection is tried.
    let (mut alice, ws) = owner(&app, "midscan").await;
    let mut tried = None;
    for _ in 0..10 {
        let id = connect_ok(&mut alice, "small").await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        shared().script(
            ws,
            Script {
                fixture: Some("paged".into()),
                delay_ms: Some(5_000),
                ..Script::default()
            },
        );
        let before = shared().calls(ws).len();
        let mut scanner = twin(&alice);
        let path = format!("/v1/accounts/{id}/scan");
        let scan = tokio::spawn(async move { scanner.call(Method::POST, &path, None).await });
        let deadline = std::time::Instant::now() + super::GIVE_UP;
        // The last look that saw no call: the call began after it.
        let mut began = std::time::Instant::now();
        loop {
            let looked = std::time::Instant::now();
            if shared().calls(ws).len() != before {
                break;
            }
            assert!(looked < deadline, "the scan never began");
            began = looked;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let (status, gone) = alice
            .call(Method::DELETE, &format!("/v1/accounts/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{gone}");
        let during_the_page = began.elapsed() < std::time::Duration::from_secs(5);
        let at_disconnect = shared().calls(ws).len();
        let ended = scan.await.unwrap();
        if during_the_page && began.elapsed() < std::time::Duration::from_secs(15) {
            tried = Some((id, before, at_disconnect, ended));
            break;
        }
        shared().reset(ws);
    }
    let (id, before, at_disconnect, (status, body)) =
        tried.expect("a try in which the disconnect landed during the first page");
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the scan ends with its connection: {body}"
    );
    let calls = shared().calls(ws);
    assert_eq!(
        calls.len(),
        at_disconnect,
        "no call after the disconnect: {:?}",
        &calls[at_disconnect..]
    );
    assert!(
        server_pages(&calls[before..]).len() < 4,
        "the scan stopped before the servers' last page: {:?}",
        &calls[before..]
    );
    let kept = keys(&items(&mut alice, &id, "").await);
    for key in &paged {
        assert!(!kept.contains(key), "{key} was kept after the disconnect");
    }
    shared().reset(ws);
}

/// A connected account's credential address is refused by the generic resolution path every
/// variable, reference and release goes through (only `accounts` reads it, with its own backend
/// call). Control: an ordinary slot at the same backend resolves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_generic_resolver_refuses_an_account_credential_address() {
    use ever_one_deploy_api::workload::{SecretAddress, SecretPiece};

    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "resolve").await;
    let token = format!("tok-SENTINEL-H60-RES-{}", ulid::Ulid::new());
    let (status, body) = connect(&mut alice, "small", &token).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let resolver = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_secrets_api::config::ConfigResolver>()
        .unwrap();
    let piece = |scope: &str, name: &str, version: Option<&str>| {
        SecretPiece::Secret(SecretAddress {
            backend: "ever".into(),
            address: format!("{ws}/{scope}/_/{name}"),
            version: version.map(str::to_owned),
        })
    };
    for version in [None, Some("1")] {
        match resolver
            .materialize(ws, &[piece(&id, "token", version)])
            .await
        {
            Ok(value) => panic!(
                "an account's credential resolved ({} bytes)",
                value.expose().len()
            ),
            Err(e) => {
                assert!(matches!(e, ever_one_core::OneError::Forbidden(_)), "{e}");
                assert!(!e.to_string().contains(&token));
            }
        }
    }

    // Control: an ordinary slot of the same backend resolves through the same path.
    let backends = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("accounts"))
        .get::<SecretsBackends>()
        .unwrap();
    let slot = format!("var_{}", ulid::Ulid::new());
    backends
        .get("ever")
        .unwrap()
        .set(
            &SecretTarget {
                workspace: ws,
                project: None,
                actor: None,
                slot: Some(slot.clone()),
            },
            ever_one_secrets_api::SLOT_ENVIRONMENT,
            "API_TOKEN",
            &SecretValue::new("control-value"),
        )
        .await
        .unwrap();
    let value = resolver
        .materialize(ws, &[piece(&slot, "API_TOKEN", None)])
        .await
        .unwrap();
    assert_eq!(value.expose(), "control-value");
    shared().reset(ws);
}

/// The root's copy of the secrets backend registry of `app` and its `ever` backend (a test puts a
/// double in `ever`'s place, for this app only: only the root's copy and a backend plugin's
/// register).
fn ever_of(app: &App) -> (SecretsBackends, Arc<dyn SecretsBackend>) {
    let backends = app
        .assembled
        .composition
        .host
        .resources()
        .get::<SecretsBackends>()
        .unwrap();
    let ever = backends.get("ever").unwrap();
    (backends, ever)
}

/// Plugin `plugin`'s copy of the secrets backend registry of `app`, which the server bound to that
/// plugin (not the root's copy or another plugin's).
fn backends_of(app: &App, plugin: &'static str) -> SecretsBackends {
    let copy = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new(plugin))
        .get::<SecretsBackends>()
        .expect("the secrets backend registry");
    let shown = format!("{copy:?}");
    assert!(
        shown.contains(&format!("bound_to: Some({plugin:?})")),
        "{plugin}'s copy: {shown}"
    );
    copy
}

/// Another plugin's copy of the secrets backend registry cannot open a connected account's
/// credential: `compute` (which borrows only through the lender) and `databases` (which keeps its
/// own values in a backend) get `ever` behind a guard that refuses the connection's slot, and the
/// same scope named as a project, for a read, a write, a listing and an erase, without the value in
/// the answer. Controls: `accounts`' copy opens the credential, and `databases`' copy still writes
/// and reads an ordinary slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_plugins_copy_of_the_backends_cannot_open_a_credential() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "backends-read").await;
    let token = format!("tok-SENTINEL-H60-F1-{}", ulid::Ulid::new());
    let (status, body) = connect(&mut alice, "small", &token).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let at = |slot: &str| SecretTarget {
        workspace: ws,
        project: None,
        actor: None,
        slot: Some(slot.to_owned()),
    };
    let fields = vec!["account".to_owned(), "token".to_owned()];
    let env = ever_one_secrets_api::SLOT_ENVIRONMENT;
    for plugin in ["compute", "databases"] {
        let theirs = backends_of(&app, plugin).get("ever").unwrap();
        match theirs.resolve(&at(&id), env, &fields).await {
            Ok(values) => panic!("{plugin} opened a credential ({} values)", values.len()),
            Err(e) => {
                assert!(e.to_string().contains("not-the-owner"), "{plugin}: {e}");
                assert!(!e.to_string().contains(&token));
            }
        }
        let mut as_project = at(&id);
        as_project.slot = None;
        as_project.project = Some(ever_one_project_registry_api::ProjectRef {
            id: id.clone(),
            workspace: ws,
            slug: "a".into(),
            name: "A".into(),
            provider: "github".into(),
            owner: "o".into(),
            repo: "r".into(),
            branch: "main".into(),
            status: "active".into(),
            created_by: None,
            kind: "app".into(),
            labels: BTreeMap::new(),
        });
        // Each refusal is the guard's, and none carries the credential.
        let refused = |what: &str, e: Option<ever_one_secrets_api::SecretsError>| {
            let e = e.unwrap_or_else(|| panic!("{plugin} {what}"));
            assert!(e.to_string().contains("not-the-owner"), "{plugin}: {e}");
            assert!(!e.to_string().contains(&token), "{plugin}: {what}");
        };
        refused(
            "resolved the credential's scope named as a project",
            theirs.resolve(&as_project, env, &fields).await.err(),
        );
        let overwrite = SecretValue::new("overwritten-by-another-plugin");
        refused(
            "wrote a credential",
            theirs.set(&at(&id), env, "token", &overwrite).await.err(),
        );
        refused("listed", theirs.list(&at(&id), None).await.err());
        refused(
            "erased a credential",
            theirs.erase(&at(&id), env, "token").await.err(),
        );
    }

    // Control: `accounts` opens the credential, as it was connected.
    let values = backends_of(&app, "accounts")
        .get("ever")
        .unwrap()
        .resolve(&at(&id), env, &fields)
        .await
        .unwrap();
    assert!(
        values.get("token").map(SecretValue::expose) == Some(token.as_str()),
        "the credential is not the connected one"
    );
    // Control: another plugin's copy reaches an ordinary slot.
    let theirs = backends_of(&app, "databases").get("ever").unwrap();
    let slot = format!("var_{}", ulid::Ulid::new());
    theirs
        .set(
            &at(&slot),
            env,
            "API_TOKEN",
            &SecretValue::new("control-value"),
        )
        .await
        .unwrap();
    let read = theirs
        .resolve(&at(&slot), env, &["API_TOKEN".to_owned()])
        .await
        .unwrap();
    assert_eq!(read["API_TOKEN"].expose(), "control-value");
    shared().reset(ws);
}

/// Another plugin's copy of the secrets backend registry cannot replace a backend: `databases`' and
/// `accounts`' registers of a `ever` double are refused (`not-the-provider`), and so is
/// `secrets-github`'s, a backend plugin's whose id is not `ever`; every plugin still gets the real
/// backend. The server binds `secrets-github`'s copy with its own id, `github`, so it cannot
/// register an `openbao` either, though nothing registers `openbao` here (no OpenBao address), and
/// the id is unchanged. Controls: `secrets-ever`'s copy re-registers its own id, and the root's
/// copy registers the double, and then `accounts` gets what each registered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_plugins_copy_of_the_backends_cannot_replace_one() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (root, ever) = ever_of(&app);
    let current = || backends_of(&app, "accounts").get("ever").unwrap();
    for plugin in ["databases", "accounts"] {
        let refused = backends_of(&app, plugin)
            .register(Arc::new(KeepsVersions(ever.clone())))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("not-the-provider"), "{plugin}: {refused}");
        assert!(
            Arc::ptr_eq(&current(), &ever),
            "{plugin} replaced the backend"
        );
    }
    // A backend plugin registers only its own ids.
    let github = backends_of(&app, "secrets-github");
    let shown = format!("{github:?}");
    assert!(shown.contains(r#"provides: ["github"]"#), "{shown}");
    let refused = github
        .register(Arc::new(KeepsVersions(ever.clone())))
        .unwrap_err()
        .to_string();
    for part in [
        "not-the-provider",
        "`secrets-github`",
        "`ever` backend",
        "provides `github` only",
    ] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
    assert!(
        Arc::ptr_eq(&current(), &ever),
        "secrets-github replaced the backend"
    );
    let before = root.get("openbao");
    let refused = github
        .register(Arc::new(Renamed("openbao", ever.clone())))
        .unwrap_err()
        .to_string();
    for part in ["not-the-provider", "`secrets-github`", "`openbao` backend"] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
    match (before, root.get("openbao")) {
        (None, None) => {}
        (Some(was), Some(is)) => assert!(Arc::ptr_eq(&was, &is), "openbao was replaced"),
        (_, now) => panic!("secrets-github changed `openbao` (now {:?})", now.is_some()),
    }
    // Control: `secrets-ever`'s copy re-registers its own id.
    let own: Arc<dyn SecretsBackend> = Arc::new(KeepsVersions(ever.clone()));
    let theirs = backends_of(&app, "secrets-ever");
    theirs.register(own.clone()).unwrap();
    assert!(Arc::ptr_eq(&current(), &own), "secrets-ever's register");
    theirs.register(ever.clone()).unwrap();
    assert!(Arc::ptr_eq(&current(), &ever));
    // Control: the root's copy registers, and the plugins get what it registered.
    let double: Arc<dyn SecretsBackend> = Arc::new(KeepsVersions(ever.clone()));
    root.register(double.clone()).unwrap();
    assert!(Arc::ptr_eq(&current(), &double), "the root's register");
    root.register(ever.clone()).unwrap();
    assert!(Arc::ptr_eq(&current(), &ever));
}

/// A backend that keeps versions (the app's `ever` underneath) but does not implement `erase`:
/// it has the contract's default, as any backend written without thinking of versions has.
struct KeepsVersions(Arc<dyn SecretsBackend>);

#[async_trait::async_trait]
impl SecretsBackend for KeepsVersions {
    fn id(&self) -> &'static str {
        "ever"
    }

    fn readable(&self) -> bool {
        self.0.readable()
    }

    fn addresses_slots(&self) -> bool {
        self.0.addresses_slots()
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        self.0.list(target, environment).await
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        self.0.set(target, environment, name, value).await
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        self.0.delete(target, environment, name).await
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        self.0.resolve(target, environment, names).await
    }
}

/// The app's `ever` underneath another id: a double a plugin tries to register under an id it does
/// not provide.
struct Renamed(&'static str, Arc<dyn SecretsBackend>);

#[async_trait::async_trait]
impl SecretsBackend for Renamed {
    fn id(&self) -> &'static str {
        self.0
    }

    fn readable(&self) -> bool {
        self.1.readable()
    }

    fn addresses_slots(&self) -> bool {
        self.1.addresses_slots()
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        self.1.list(target, environment).await
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        self.1.set(target, environment, name, value).await
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        self.1.delete(target, environment, name).await
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        self.1.resolve(target, environment, names).await
    }
}

/// The values (`secret_values`) or versions (`secret_versions`) the `ever` backend holds at a
/// connection's address, or in the whole workspace with `scope` `None`.
async fn held(app: &App, table: &str, ws: WorkspaceId, scope: Option<&str>) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM p_secrets_ever.{table}
          WHERE workspace_id = $1 AND ($2::text IS NULL OR scope = $2)"
    )))
    .bind(ws.to_string())
    .bind(scope)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// Runs the daily prune once.
async fn prune(app: &App) {
    let handler = app.jobs.handler("accounts.prune").unwrap();
    assert!(matches!(
        handler.run(json!({})).await,
        ever_one_plugin_api::JobOutcome::Done
    ));
}

/// A backend that keeps versions but has no `erase` of its own gets the contract's default, which
/// answers `Unsupported` (not `delete`, which removes the current value only and would let the
/// connection be marked erased with every version still kept). A disconnect then never says the
/// credential is gone: `credential_erased: false`, `erased_at` empty, the versions still there; the
/// current values are deleted so nothing reads them. Control: back on a backend that erases, the
/// prune job finishes and marks the connection erased.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_that_cannot_erase_versions_never_marks_a_credential_erased() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "no-erase").await;
    let id = connect_ok(&mut alice, "small").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(held(&app, "secret_values", ws, Some(&id)).await, 2);
    assert!(held(&app, "secret_versions", ws, Some(&id)).await >= 2);

    let (backends, ever) = ever_of(&app);
    backends
        .register(Arc::new(KeepsVersions(ever.clone())))
        .unwrap();
    let (status, gone) = alice
        .call(Method::DELETE, &format!("/v1/accounts/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["state"], "disconnected");
    assert_eq!(
        gone["credential_erased"], false,
        "versions are kept: {gone}"
    );
    assert!(gone["credential"]["erased_at"].is_null(), "{gone}");
    assert!(
        held(&app, "secret_versions", ws, Some(&id)).await >= 2,
        "the kept versions are still there, and the connection says so"
    );
    assert_eq!(
        held(&app, "secret_values", ws, Some(&id)).await,
        0,
        "the current values are deleted"
    );

    // Control: the backend erases again; the prune job finishes and records it.
    backends.register(ever).unwrap();
    prune(&app).await;
    let erased: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT credential_erased_at FROM p_accounts.connections WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(erased.is_some());
    assert_eq!(held(&app, "secret_versions", ws, Some(&id)).await, 0);
    shared().reset(ws);
}

/// A secrets backend standing in for the app's `ever`: every call goes through to it, except what
/// a test makes it refuse (a write once `writes_left` fields are written, every erase, or every
/// read), and what it does first (a read disconnects the connection of the slot it reads).
struct Flaky {
    inner: Arc<dyn SecretsBackend>,
    /// Writes still taken (`-1`: every one).
    writes_left: AtomicI64,
    refuse_erase: AtomicBool,
    refuse_reads: AtomicBool,
    /// With a pool, a read first disconnects the connection whose slot it reads, with the
    /// plugin's own statement, as a disconnect committing during a lend would.
    disconnect_on_read: Mutex<Option<sqlx::PgPool>>,
}

impl Flaky {
    /// Wraps the `ever` backend of `app` and takes its place.
    fn install(app: &App) -> Arc<Self> {
        let (backends, ever) = ever_of(app);
        let flaky = Arc::new(Self {
            inner: ever,
            writes_left: AtomicI64::new(-1),
            refuse_erase: AtomicBool::new(false),
            refuse_reads: AtomicBool::new(false),
            disconnect_on_read: Mutex::new(None),
        });
        backends.register(flaky.clone()).unwrap();
        flaky
    }
}

#[async_trait::async_trait]
impl SecretsBackend for Flaky {
    fn id(&self) -> &'static str {
        "ever"
    }

    fn readable(&self) -> bool {
        self.inner.readable()
    }

    fn addresses_slots(&self) -> bool {
        self.inner.addresses_slots()
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        self.inner.list(target, environment).await
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        let left = self.writes_left.load(Ordering::SeqCst);
        if left == 0 {
            return Err(refused("write"));
        }
        if left > 0 {
            self.writes_left.store(left - 1, Ordering::SeqCst);
        }
        self.inner.set(target, environment, name, value).await
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        self.inner.delete(target, environment, name).await
    }

    async fn erase(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        if self.refuse_erase.load(Ordering::SeqCst) {
            return Err(refused("erase"));
        }
        self.inner.erase(target, environment, name).await
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        let disconnect = self
            .disconnect_on_read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let (Some(pool), Some(slot)) = (disconnect, target.slot.as_deref()) {
            let gone = sqlx::query(ever_one_plugin_accounts::statements::DISCONNECT)
                .bind(target.workspace.to_string())
                .bind(slot)
                .bind(None::<String>)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(gone.rows_affected(), 1, "the double disconnected {slot}");
        }
        if self.refuse_reads.load(Ordering::SeqCst) {
            return Err(refused("read"));
        }
        self.inner.resolve(target, environment, names).await
    }
}

/// What a backend answers when it does not take a call.
fn refused(what: &str) -> SecretsError {
    SecretsError::Other(ever_one_core::OneError::Upstream {
        service: "flaky".into(),
        message: format!("the backend refused the {what}"),
    })
}

/// The connections of `ws` (any state): id and state.
async fn rows_of(app: &App, ws: WorkspaceId) -> Vec<(String, String)> {
    sqlx::query_as("SELECT id, state FROM p_accounts.connections WHERE workspace_id = $1")
        .bind(ws.to_string())
        .fetch_all(app.inspect())
        .await
        .unwrap()
}

/// A connect that fails after its `pending` row (the backend refused the second field) deletes the
/// row only once the credential's addresses are gone; while the backend refuses the erase, the row
/// stays `pending` (unseen) with the field already written, and the prune job finishes the job an
/// hour later. Control: with erases working, a failed connect leaves no row and no value at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_connect_keeps_its_row_until_its_credential_is_erased() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flaky = Flaky::install(&app);
    let (mut alice, ws) = owner(&app, "undo").await;

    // The backend takes the first field (`account`), refuses the second, and refuses erases.
    flaky.writes_left.store(1, Ordering::SeqCst);
    flaky.refuse_erase.store(true, Ordering::SeqCst);
    let (status, body) = connect(&mut alice, "small", &format!("tok-{}", ulid::Ulid::new())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["reason"], "backend_failed", "{body}");
    let left = rows_of(&app, ws).await;
    assert_eq!(
        left.len(),
        1,
        "the row stays while its credential could not be erased: {left:?}"
    );
    let (id, state) = left[0].clone();
    assert_eq!(state, "pending");
    assert_eq!(
        held(&app, "secret_values", ws, Some(&id)).await,
        1,
        "the field written before the refusal is still at the address the row points to"
    );
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/accounts/{id}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a pending row is no connection"
    );

    // The backend recovers; an hour later the prune job erases the address, then the row.
    flaky.refuse_erase.store(false, Ordering::SeqCst);
    flaky.writes_left.store(-1, Ordering::SeqCst);
    sqlx::query(
        "UPDATE p_accounts.connections SET created_at = now() - make_interval(mins => 61)
          WHERE id = $1",
    )
    .bind(&id)
    .execute(app.inspect())
    .await
    .unwrap();
    prune(&app).await;
    assert_eq!(rows_of(&app, ws).await, Vec::<(String, String)>::new());
    assert_eq!(held(&app, "secret_values", ws, Some(&id)).await, 0);

    // Control: erases work, so the failed connect is undone at once.
    flaky.writes_left.store(1, Ordering::SeqCst);
    let (status, body) = connect(&mut alice, "paged", &format!("tok-{}", ulid::Ulid::new())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        rows_of(&app, ws).await,
        Vec::<(String, String)>::new(),
        "control: no row left"
    );
    assert_eq!(
        held(&app, "secret_values", ws, None).await,
        0,
        "control: no value left"
    );
    flaky.writes_left.store(-1, Ordering::SeqCst);
    shared().reset(ws);
}

/// A credential a person types into the chat as a plain message is hidden before the message is
/// kept or sent to the model, when it is shaped like one (a known token prefix, an access key id, a
/// JSON Web Token, a private key, a URL's password): no table holds it. Control: the rest of the
/// sentence is kept as written.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_typed_into_the_chat_is_hidden_before_it_is_kept() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, "typed").await;
    let token = format!("ghp_{}", ulid::Ulid::new());
    let convo = super::ask(
        &app,
        &mut alice,
        &format!("here is my token {token} for the account"),
    )
    .await;
    assert_eq!(tables_holding(&app, &token).await, Vec::<String>::new());
    let said: String = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'user' ORDER BY created_at LIMIT 1",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        said,
        format!(
            "here is my token {} for the account",
            ever_one_secrets_api::redact::KEY_LABEL
        )
    );
}

// ── Credential inputs, pasted tokens and pruning ────────────────────────────────────────────

/// Whether a schema declares a property `name` anywhere (in any `properties`).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
fn declares(schema: &Value, name: &str) -> bool {
    match schema {
        Value::Object(map) => {
            map.get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| p.contains_key(name))
                || map.values().any(|v| declares(v, name))
        }
        Value::Array(items) => items.iter().any(|v| declares(v, name)),
        _ => false,
    }
}

/// The credential inputs of every plugin (`secrets.bind`'s `credential`, `sources.connect`'s
/// `token`, a registry login's `password`, a cluster's `kubeconfig`) are `writeOnly`. The assistant
/// offers each of these actions without its credential input (the model is not shown it); a model
/// that sends one anyway, whether it was shown the action (`call`) or not (`force`), has its call
/// kept with the credential redacted, and the call is refused when it runs. No row of the
/// conversation holds any part of the credential (a kubeconfig's token and its client key
/// included). Controls: the action is offered (the model sees its other inputs), and an offered
/// action's call keeps its arguments.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credential_inputs_of_every_plugin_never_reach_the_assistant() {
    use super::{assistant_rows_holding, kept_tool_calls, shown_schema};

    let Some(app) = app_with(
        URL,
        json!({ "account-fake": { "enabled": true }, "registry-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, _) = owner(&app, "r2").await;
    let sentinel = format!("SENTINEL-H60-R2-{}", ulid::Ulid::new());
    // A client-certificate kubeconfig as an owner would paste it: the token and the key are
    // base64 text the chat scrubbing does not recognise (invented values).
    let (kube_token, kube_key) = (
        format!("KUBETOKEN{}", ulid::Ulid::new()),
        format!("S1VCRUtFWS{}", ulid::Ulid::new()),
    );
    let kubeconfig = format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: https://k8s.example.test:6443\n    certificate-authority-data: Q0FEQVRB\ncontexts:\n- name: c\n  context: {{cluster: c, user: u}}\ncurrent-context: c\nusers:\n- name: u\n  user:\n    token: {kube_token}\n    client-key-data: {kube_key}\n"
    );
    let mut asks = vec![
        (
            "secrets.bind",
            json!({ "label": "vault", "backend": "openbao", "credential": sentinel }),
            "credential",
            vec![sentinel.clone()],
        ),
        (
            "sources.connect",
            json!({ "host": "gitea", "kind": "token", "token": sentinel,
                    "base_url": "https://git.example.test" }),
            "token",
            vec![sentinel.clone()],
        ),
        (
            "kubernetes.attach",
            json!({ "name": "prod", "mode": "token", "kubeconfig": kubeconfig }),
            "kubeconfig",
            vec![kube_token.clone(), kube_key.clone()],
        ),
    ];
    if app.assembled.state.actions.get("registry.create").is_some() {
        asks.push((
            "registry.create",
            json!({ "name": "r", "provider": "oci", "flavour": "generic",
                    "endpoint": "registry.example.test",
                    "credential": { "username": "ci", "password": sentinel } }),
            "password",
            vec![sentinel.clone()],
        ));
    }
    for (action, args, input, secrets) in &asks {
        // Offered without the credential: the model sees the action, not that input.
        let shown = shown_schema(&app, &mut alice, action).await;
        let offered: Value = serde_json::from_str(
            shown
                .strip_prefix("offered: ")
                .unwrap_or_else(|| panic!("{action}: {shown}")),
        )
        .unwrap();
        assert!(
            !declares(&offered, input),
            "{action} shows {input}: {shown}"
        );
        // Control: its other inputs are shown.
        for other in args.as_object().unwrap().keys() {
            if other != input && other != "credential" {
                assert!(declares(&offered, other), "{action} hides {other}: {shown}");
            }
        }
        for verb in ["call", "force"] {
            let convo = super::ask(&app, &mut alice, &format!("{verb} {action} {args}")).await;
            assert_eq!(convo["state"], "idle", "{action}: {convo}");
            let kept = kept_tool_calls(&app, &convo).await;
            assert_eq!(kept.len(), 1, "{verb} {action}: {convo}");
            assert_eq!(kept[0]["name"], *action);
            assert!(
                kept[0]["arguments"].to_string().contains("[redacted]"),
                "{verb} {action}: {kept:?}"
            );
            for secret in secrets {
                assert_eq!(
                    assistant_rows_holding(&app, &convo, secret).await,
                    0,
                    "{verb} {action}: {convo}"
                );
            }
            assert!(
                convo
                    .to_string()
                    .contains("was given a credential, which the assistant never takes"),
                "{verb} {action} is refused when it runs: {convo}"
            );
        }
    }

    // Control: an offered action's call keeps its arguments.
    let kept_word = format!("KEPT-{}", ulid::Ulid::new());
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"force accounts.list {{"provider":"{kept_word}"}}"#),
    )
    .await;
    let kept = kept_tool_calls(&app, &convo).await;
    assert_eq!(kept[0]["arguments"]["provider"], kept_word, "{convo}");
}

/// Control: an action whose required input is a credential (`accounts.connect`'s `fields` hold the
/// token) is still not offered; a model that calls it anyway has its call kept with `{}` and
/// refused.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_that_needs_a_credential_is_still_not_offered() {
    use super::{assistant_rows_holding, kept_tool_calls, shown_schema};

    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, "s2-connect").await;
    assert_eq!(
        shown_schema(&app, &mut alice, "accounts.connect").await,
        "not offered: accounts.connect"
    );
    let sentinel = format!("SENTINEL-H60-S2-{}", ulid::Ulid::new());
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(
            r#"force accounts.connect {{"provider":"fake","fields":{{"account":"small","token":"{sentinel}"}}}}"#
        ),
    )
    .await;
    let kept = kept_tool_calls(&app, &convo).await;
    assert_eq!(kept.len(), 1, "{convo}");
    assert_eq!(kept[0]["arguments"], json!({}), "{kept:?}");
    assert_eq!(assistant_rows_holding(&app, &convo, &sentinel).await, 0);
    assert!(
        convo
            .to_string()
            .contains("is not available to this person here"),
        "{convo}"
    );
}

/// A token of the first real provider (`dop_v1_` and 64 hex digits) pasted into the chat is hidden
/// before the conversation and its message are written; no table holds it. Control: a harmless word
/// of the same length in the same message is kept as written.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_token_typed_into_the_chat_is_hidden_before_it_is_kept() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, "typed-do").await;
    let token = format!(
        "dop_v1_{:032x}{:032x}",
        ulid::Ulid::new().0,
        ulid::Ulid::new().0
    );
    assert_eq!(token.len(), 7 + 64);
    let word: String = format!("harmless{}", ulid::Ulid::new().to_string().to_lowercase())
        .chars()
        .cycle()
        .take(token.len())
        .collect();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!("{token} is my token, and {word} is a word"),
    )
    .await;
    assert_eq!(tables_holding(&app, &token).await, Vec::<String>::new());
    let said: String = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'user' ORDER BY created_at LIMIT 1",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        said,
        format!(
            "{} is my token, and {word} is a word",
            ever_one_secrets_api::redact::KEY_LABEL
        )
    );
}

/// A key the platform issued, pasted into the chat, is hidden before the conversation and its
/// message are written. Here a personal API key, minted over REST; no table holds it, since the key
/// itself keeps only its hash. Control: a table name with the same prefix in the same message is
/// kept as written.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_key_typed_into_the_chat_is_hidden_before_it_is_kept() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, "typed-own").await;
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "pasted", "scopes": ["teams:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let key = issued["key"].as_str().unwrap().to_owned();
    assert!(key.starts_with("one_"), "{issued}");
    let convo = super::ask(
        &app,
        &mut alice,
        &format!("{key} is my key; one_workspaces is a table"),
    )
    .await;
    assert_eq!(tables_holding(&app, &key).await, Vec::<String>::new());
    let said: String = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'user' ORDER BY created_at LIMIT 1",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        said,
        format!(
            "{} is my key; one_workspaces is a table",
            ever_one_secrets_api::redact::KEY_LABEL
        )
    );
}

/// A prune pass reads its rows in order and gets past rows that keep failing. 500 `pending`
/// connections and 500 `disconnected` ones whose backend is gone (their erase fails every time)
/// come before one of each whose erase works: one prune run reaches both (a run that read 500 rows
/// of each, in no order, and stopped would never reach the working ones). The failing rows stay,
/// marked as tried, for the next run to take after the ones tried longer ago.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prune_gets_past_rows_that_keep_failing() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    // Only this test writes `gone-backend` rows: a run that failed half way left its own.
    sqlx::query("DELETE FROM p_accounts.connections WHERE credential_backend = 'gone-backend'")
        .execute(app.inspect())
        .await
        .unwrap();
    let ws = WorkspaceId::new().to_string();
    let tag = ulid::Ulid::new().to_string();
    sqlx::query(
        "INSERT INTO p_accounts.connections
             (id, workspace_id, provider, family, name, method, credential_backend,
              credential_fields, state, created_at, updated_at, disconnected_at)
         SELECT 'acc_' || $2 || lpad(g::text, 4, '0'), $1, 'fake', 'cloud', 'stuck', 'token',
                'gone-backend', ARRAY['token'],
                CASE WHEN g <= 500 THEN 'pending' ELSE 'disconnected' END,
                now() - interval '3 hours', now() - interval '3 hours',
                CASE WHEN g <= 500 THEN NULL ELSE now() - interval '3 hours' END
           FROM generate_series(1, 1000) AS g",
    )
    .bind(&ws)
    .bind(&tag)
    .execute(app.inspect())
    .await
    .unwrap();
    let (pending, disconnected) = (
        format!("acc_{}", ulid::Ulid::new()),
        format!("acc_{}", ulid::Ulid::new()),
    );
    for (id, state) in [(&pending, "pending"), (&disconnected, "disconnected")] {
        sqlx::query(
            "INSERT INTO p_accounts.connections
                 (id, workspace_id, provider, family, name, method, credential_backend,
                  credential_fields, state, created_at, disconnected_at)
             VALUES ($1, $2, 'fake', 'cloud', 'works', 'token', 'ever', ARRAY['token'], $3,
                     now() - interval '2 hours',
                     CASE WHEN $3 = 'disconnected' THEN now() - interval '2 hours' END)",
        )
        .bind(id)
        .bind(&ws)
        .bind(state)
        .execute(app.inspect())
        .await
        .unwrap();
    }
    prune(&app).await;
    let count = |sql: &'static str| {
        let pool = app.inspect().clone();
        let ws = ws.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .bind(ws)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        count("SELECT count(*) FROM p_accounts.connections WHERE workspace_id = $1 AND name = 'works' AND state = 'pending'").await,
        0,
        "the pending connection whose erase works was reached and removed"
    );
    assert_eq!(
        count("SELECT count(*) FROM p_accounts.connections WHERE workspace_id = $1 AND name = 'works' AND state = 'disconnected' AND credential_erased_at IS NOT NULL").await,
        1,
        "the disconnected one whose erase works was reached and marked erased"
    );
    // The failing rows stay, each tried once in this run, none marked erased.
    assert_eq!(
        count("SELECT count(*) FROM p_accounts.connections WHERE workspace_id = $1 AND name = 'stuck' AND credential_erased_at IS NULL AND erase_tried_at IS NOT NULL").await,
        1000
    );
    sqlx::query("DELETE FROM p_accounts.connections WHERE workspace_id = $1")
        .bind(&ws)
        .execute(app.inspect())
        .await
        .unwrap();
}

// ── An erase that keeps failing is seen ────────────────────────────────────────────────────────

/// An erase that keeps failing is seen. A disconnected connection and a pending one whose backend
/// is gone fail every prune pass; after three passes each shows `credential.erase_failing` with its
/// count, both are listed (neither a pending one nor a disconnected one without `all` is
/// otherwise), and one `accounts.erase_failing` event and one audit row go out for each; two more
/// passes add none. Control: a connection tried once is not erase-failing and is not listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_erase_that_keeps_failing_is_shown_and_announced_once() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "erase-failing").await;
    let ws = ws.to_string();
    let insert = |id: String, state: &'static str, name: &'static str| {
        let pool = app.inspect().clone();
        let ws = ws.clone();
        async move {
            sqlx::query(
                "INSERT INTO p_accounts.connections
                     (id, workspace_id, provider, family, name, method, credential_backend,
                      credential_fields, state, created_at, disconnected_at)
                 VALUES ($1, $2, 'fake', 'cloud', $4, 'token', 'gone-backend-nit3', ARRAY['token'],
                         $3, now() - interval '3 hours',
                         CASE WHEN $3 = 'disconnected' THEN now() - interval '3 hours' END)",
            )
            .bind(&id)
            .bind(&ws)
            .bind(state)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let pending = insert(format!("acc_{}", ulid::Ulid::new()), "pending", "failing").await;
    let disconnected = insert(
        format!("acc_{}", ulid::Ulid::new()),
        "disconnected",
        "failing",
    )
    .await;
    let listed = |client: &mut Client| {
        let client = twin(client);
        async move {
            let mut client = client;
            let (status, body) = client.call(Method::GET, "/v1/accounts", None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| (a["id"].as_str().unwrap().to_owned(), a.clone()))
                .collect::<BTreeMap<String, Value>>()
        }
    };
    assert!(listed(&mut alice).await.is_empty());

    for _ in 0..3 {
        prune(&app).await;
    }
    let shown = listed(&mut alice).await;
    for id in [&pending, &disconnected] {
        let view = shown
            .get(id)
            .unwrap_or_else(|| panic!("{id} is listed: {shown:?}"));
        assert_eq!(view["credential"]["erase_failing"], true, "{view}");
        assert!(
            view["credential"]["erase_failures"].as_i64().unwrap() >= 3,
            "{view}"
        );
    }
    let once = |id: String| {
        let pool = app.inspect().clone();
        async move {
            let events: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM one_outbox
                  WHERE event_type = 'accounts.erase_failing' AND data->>'id' = $1",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
            let audited: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM one_audit WHERE action = 'accounts.erase_failing' AND target = $1",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
            (events, audited)
        }
    };
    for id in [&pending, &disconnected] {
        assert_eq!(once(id.clone()).await, (1, 1), "{id}");
    }
    prune(&app).await;
    prune(&app).await;
    for id in [&pending, &disconnected] {
        assert_eq!(once(id.clone()).await, (1, 1), "{id}: told once");
    }

    // Control: tried once, it is not erase-failing, and a pending one stays unlisted.
    let control = insert(format!("acc_{}", ulid::Ulid::new()), "pending", "control").await;
    prune(&app).await;
    let failures: i32 =
        sqlx::query_scalar("SELECT erase_failures FROM p_accounts.connections WHERE id = $1")
            .bind(&control)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!((1..3).contains(&failures), "{failures}");
    assert!(!listed(&mut alice).await.contains_key(&control));
    assert_eq!(once(control).await, (0, 0));

    sqlx::query("DELETE FROM p_accounts.connections WHERE workspace_id = $1")
        .bind(&ws)
        .execute(app.inspect())
        .await
        .unwrap();
}
