//! Adopting a server found in a connected account, end to end (spec 081, A-H60-4), on the assembled
//! app, the fake account provider, real Postgres, the real agent in this process and `compute`'s
//! SSH stand-in:
//!
//! - the connect path: the answer shows the token and the install command once; an agent that
//!   links with that token makes the adoption `joined`, and the next scan's item names the server
//!   (`one_node`); a second adopt of the same machine answers `already_adopted` with the first
//!   adoption and calls no provider;
//! - the SSH path: `compute.servers.ssh.set`, then `compute.servers.bootstrap`; the agent the
//!   bootstrap installs links and the adoption ends `joined`;
//! - an adoption stopped after any of its steps (as if the process died there) and asked again
//!   with the same input ends `joined`, with one server for the machine;
//! - removing an adopted server through `compute` calls neither the account's provider nor the
//!   cloud stand-in (control: a `kind: cloud` server's removal deletes its machine once);
//! - A removed server's adoption is released (by `compute`'s announcement, a scan, or the next
//!   adopt) and its machine adopted again; a server whose agent linked before keeps its token; one
//!   machine is one server (a platform-made one, or through two connections of one account); an
//!   adopt keeps to the connection's wait and budget; the SSH input checks the host key and the key
//!   is forgotten once the adoption ends unless kept.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_plugin_account_fake::shared;
use ever_one_plugin_compute::ssh_standin::Host;
use ever_one_runner_agent::link::Transport;
use serde_json::{Value, json};

use super::super::{App, Client, bootstrap, link, unique};
use super::{connect_ok, items, scan_now};

/// The fake account provider and the fixture source on, discovery's on-demand window lifted, and
/// DigitalOcean's stand-in as the cloud at `api_base`.
fn plugins(api_base: &str) -> Value {
    let mut on = super::fake_on();
    on["cloud-digitalocean"] = json!({ "api_base": api_base, "enabled": true });
    on
}

/// A Pro team (servers of one's own come with it) with the fake account `small` connected: the
/// owner, the team, and the connection's id.
async fn team_with_an_account(app: &App, tag: &str) -> (Client, WorkspaceId, String) {
    let (mut owner, ws) = super::super::pro_team(app, &unique(tag), &format!("Adopt {tag}")).await;
    let connection = connect_ok(&mut owner, "small").await;
    let id = connection["id"].as_str().unwrap().to_owned();
    (owner, ws, id)
}

async fn adopt(owner: &mut Client, body: Value) -> (StatusCode, Value) {
    owner
        .call(Method::POST, "/v1/accounts/adoptions", Some(body))
        .await
}

async fn adoption(owner: &mut Client, id: &str) -> Value {
    let (status, view) = owner
        .call(Method::GET, &format!("/v1/accounts/adoptions/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    view
}

/// Runs the adoption's watch until the adoption is `state`: each look is made due now, as its
/// 15 seconds passing would.
async fn watch_until(app: &App, owner: &mut Client, id: &str, state: &str) -> Value {
    let program: String = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE kind = 'accounts.adopt_watch' AND subject = $1",
    )
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let mut last = Value::Null;
    for _ in 0..crate::e2e::looks(250) {
        last = adoption(owner, id).await;
        if last["state"] == state {
            return last;
        }
        sqlx::query(
            "UPDATE one_program SET next_run_at = now() WHERE id = $1 AND status = 'waiting'",
        )
        .bind(&program)
        .execute(app.inspect())
        .await
        .unwrap();
        app.drive_program(&program).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the adoption did not become {state}: {last}");
}

/// A-H60-4 (connect path).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_adopted_with_connect_joins_when_its_agent_links_and_is_adopted_once() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (base, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&base)).await else {
        return;
    };
    let (mut owner, ws, connection) = team_with_an_account(&app, "adopt-connect").await;
    let found = items(&mut owner, &connection, "").await;
    let item = found
        .iter()
        .find(|i| i["key"] == "cloud.server:101")
        .expect("the fixture's server is found");
    assert_eq!(item["attrs"]["one_node"], Value::Null, "not adopted yet");

    let body = json!({ "item": item["id"], "method": "connect" });
    let (status, adopted) = adopt(&mut owner, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let id = adopted["adoption"]["id"].as_str().unwrap().to_owned();
    let server = adopted["server"].as_str().unwrap().to_owned();
    assert_eq!(adopted["adoption"]["state"], "waiting_link", "{adopted}");
    assert_eq!(adopted["adoption"]["method"], "connect");
    assert_eq!(adopted["adoption"]["native_id"], "101");
    assert_eq!(adopted["adoption"]["server"], server.as_str());
    let token = adopted["token"]
        .as_str()
        .expect("the token, once")
        .to_owned();
    assert!(
        adopted["install"]["docker"]
            .as_str()
            .is_some_and(|c| c.contains(&token)),
        "{adopted}"
    );
    // The server is the team's own, naming the machine at its provider, and named after the
    // provider and the machine's id: not its name there, which can change between two tries.
    let (status, servers) = owner.call(Method::GET, "/v1/compute/servers", None).await;
    assert_eq!(status, StatusCode::OK, "{servers}");
    let row = servers
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == server.as_str())
        .cloned()
        .expect("the server");
    assert_eq!(row["name"], "fake-101", "{row}");
    assert_eq!(row["kind"], "byo", "{row}");
    assert_eq!(row["provider_ref"], "101", "{row}");
    // Neither the token nor the install command is kept anywhere it could be read again.
    let (_, again) = owner
        .call(Method::GET, &format!("/v1/accounts/adoptions/{id}"), None)
        .await;
    assert!(!again.to_string().contains(&token), "{again}");

    // A second adopt of the same machine: `already_adopted`, naming the first, and no provider
    // call (the live link is found first).
    let calls = shared().calls(ws).len();
    let (status, refused) = adopt(&mut owner, body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "already_adopted", "{refused}");
    assert!(
        refused["detail"].as_str().unwrap().contains(&id),
        "{refused}"
    );
    let (status, by_id) = adopt(
        &mut owner,
        json!({ "connection": connection, "native_id": "101", "method": "connect" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{by_id}");
    assert_eq!(shared().calls(ws).len(), calls, "no provider call");

    // The watch looks; the agent is not linked yet: still waiting.
    let view = watch_until(&app, &mut owner, &id, "waiting_link").await;
    assert_eq!(view["target"], adopted["target"]);
    // An agent links with the token from the answer.
    let agent = link::agent(&link::base(&app), &token, Transport::WebSocket, &scratch);
    link::link_mode(&mut owner, &server, "ws", 20).await;
    let joined = watch_until(&app, &mut owner, &id, "joined").await;
    assert!(joined["joined_at"].is_string(), "{joined}");
    let (status, list) = owner
        .call(Method::GET, "/v1/accounts/adoptions?state=joined", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["adoptions"][0]["id"], id.as_str(), "{list}");
    // The next scan's item names the server.
    scan_now(&mut owner, &connection).await;
    let found = items(&mut owner, &connection, "").await;
    let item = found
        .iter()
        .find(|i| i["key"] == "cloud.server:101")
        .unwrap();
    assert_eq!(item["attrs"]["one_node"], server.as_str(), "{item}");
    // One event per step, on the accounts topic.
    for kind in [
        "accounts.server_adoption_started",
        "accounts.server_adopted",
    ] {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM one_outbox WHERE event_type = $1 AND data->>'id' = $2",
        )
        .bind(kind)
        .bind(&id)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert_eq!(n, 1, "{kind}");
    }
    agent.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// SSH path: `compute.servers.ssh.set`, then `compute.servers.bootstrap`; the agent the bootstrap
/// installs links and the adoption ends `joined`. Removing the server through `compute` calls
/// neither the account's provider nor the cloud stand-in (control: a `kind: cloud` server's removal
/// deletes its machine once).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_adopted_over_ssh_joins_and_its_removal_calls_no_provider() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, deleted) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let base = link::base(&app);
    let agents = Arc::new(Mutex::new(Vec::new()));
    let host = Host::new(bootstrap::answers(base, agents.clone(), false));
    let addr = host.serve().await.unwrap();
    let (mut owner, ws, connection) = team_with_an_account(&app, "adopt-ssh").await;
    // The person's key, already on the machine.
    let key = bootstrap::uploaded("adopted");
    let public = russh::keys::PrivateKey::from_openssh(&key)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    bootstrap::install_key(&host, &public);

    let (status, adopted) = adopt(
        &mut owner,
        json!({ "connection": connection, "native_id": "101", "method": "ssh",
                "ssh": { "user": "root", "host": addr.ip().to_string(), "port": addr.port(),
                         "private_key": key } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let id = adopted["adoption"]["id"].as_str().unwrap().to_owned();
    let server = adopted["server"].as_str().unwrap().to_owned();
    assert_eq!(adopted["adoption"]["state"], "bootstrapping", "{adopted}");
    assert_eq!(
        adopted["token"],
        Value::Null,
        "the bootstrap enrols the agent"
    );
    assert_eq!(adopted["install"], Value::Null);
    let program = adopted["adoption"]["program"].as_str().unwrap().to_owned();
    // The two compute actions ran, in order, for this server (their audit rows).
    let ran: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit
          WHERE workspace_id = $1 AND target = $2 AND action IN ('compute.servers_ssh_set', 'compute.servers_bootstrap_started')
          ORDER BY at, id",
    )
    .bind(ws.to_string())
    .bind(format!("server:{server}"))
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        ran,
        [
            "compute.servers_ssh_set",
            "compute.servers_bootstrap_started"
        ],
        "ssh.set, then bootstrap, as the person"
    );
    // The key is kept by `compute` only, sealed: not in this plugin's tables, nor in any answer.
    assert!(!adopted.to_string().contains("PRIVATE KEY"), "{adopted}");
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_accounts.server_links AS r WHERE strpos(r::text, 'PRIVATE KEY') > 0",
    )
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(held, 0);

    // The bootstrap installs the agent, which enrols and links; then the watch joins.
    let view = bootstrap::finish(&app, &mut owner, &program).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    let joined = watch_until(&app, &mut owner, &id, "joined").await;
    assert_eq!(joined["server"], server.as_str(), "{joined}");
    for agent in agents.lock().unwrap().iter() {
        agent.cancel();
    }

    // Removing the adopted server calls no provider: not the account's, not the cloud's.
    let calls = shared().calls(ws).len();
    let (status, body) = owner
        .call(
            Method::DELETE,
            &format!("/v1/compute/servers/{server}"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(shared().calls(ws).len(), calls, "the account's provider");
    assert!(deleted.lock().unwrap().is_empty(), "the cloud stand-in");

    // Control: a server a connected cloud made is deleted at that cloud, once.
    let (status, body) = owner
        .call(
            Method::PUT,
            "/v1/compute/clouds/digitalocean",
            Some(json!({ "token": "dop_v1_e2e" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "made-1", "kind": "cloud", "provider": "digitalocean" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let (status, body) = owner
        .call(
            Method::DELETE,
            &format!("/v1/compute/servers/{}", made["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(deleted.lock().unwrap().len(), 1, "the control's machine");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The live servers this team made for machine 101 of `connection` (its adoption's request key).
async fn servers_for_101(app: &App, ws: WorkspaceId, connection: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.servers
          WHERE workspace_id = $1 AND request_key = $2 AND deleted_at IS NULL",
    )
    .bind(ws.to_string())
    .bind(format!("{connection}:adopt:101"))
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// The team's one adoption: its id and its server.
async fn the_adoption(owner: &mut Client) -> (String, String) {
    let (status, list) = owner
        .call(Method::GET, "/v1/accounts/adoptions", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let all = list["adoptions"].as_array().unwrap();
    assert_eq!(all.len(), 1, "one adoption: {list}");
    (
        all[0]["id"].as_str().unwrap().to_owned(),
        all[0]["server"].as_str().unwrap().to_owned(),
    )
}

/// Calls the action `name` as `owner`.
async fn act(owner: &mut Client, name: &str, input: Value) -> Value {
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/actions/{name}"),
            Some(json!({ "input": input })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

/// The same adoption, retried after it stopped at each step as if the process died there (connect
/// path), ends with one server for the machine and the adoption `joined`, every try sending
/// `compute` the same input (no try is refused for its request key):
/// - after the provider described the machine: nothing was written, and the retry adopts it;
/// - after `compute` made the server: the retry gets the same server (`repeated`) and, the first
///   answer being lost, a new token with its install command;
/// - after the link: the retry is `already_adopted`, naming the adoption and how to finish it
///   (a new token through `compute.servers.token.rotate`), which then works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connect_adoption_retried_after_a_stop_at_each_step_ends_joined_with_one_server() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (base, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&base)).await else {
        return;
    };
    for step in ["described", "created", "linked"] {
        let (mut owner, ws, connection) =
            team_with_an_account(&app, &format!("stop-connect-{step}")).await;
        let body = json!({ "connection": connection, "native_id": "101", "method": "connect" });
        ever_one_plugin_accounts::crash::arm(&connection, step);
        let (status, stopped) = adopt(&mut owner, body.clone()).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{step}: {stopped}"
        );

        let (status, retried) = adopt(&mut owner, body.clone()).await;
        let (id, server, token) = if step == "linked" {
            assert_eq!(status, StatusCode::CONFLICT, "{step}: {retried}");
            assert_eq!(retried["reason"], "already_adopted", "{retried}");
            let (id, server) = the_adoption(&mut owner).await;
            let detail = retried["detail"].as_str().unwrap();
            assert!(
                detail.contains(&id)
                    && detail.contains("compute.servers.token.rotate")
                    && detail.contains(&server),
                "{step}: {detail}"
            );
            let issued = act(
                &mut owner,
                "compute.servers.token.rotate",
                json!({ "server": server }),
            )
            .await;
            (id, server, issued["token"].as_str().unwrap().to_owned())
        } else {
            assert_eq!(status, StatusCode::CREATED, "{step}: {retried}");
            assert_eq!(retried["repeated"], step == "created", "{step}: {retried}");
            let token = retried["token"]
                .as_str()
                .unwrap_or_else(|| panic!("{step}: a token, once: {retried}"))
                .to_owned();
            (
                retried["adoption"]["id"].as_str().unwrap().to_owned(),
                retried["server"].as_str().unwrap().to_owned(),
                token,
            )
        };
        assert_eq!(servers_for_101(&app, ws, &connection).await, 1, "{step}");

        let agent = link::agent(&link::base(&app), &token, Transport::WebSocket, &scratch);
        link::link_mode(&mut owner, &server, "ws", 20).await;
        let joined = watch_until(&app, &mut owner, &id, "joined").await;
        assert_eq!(joined["server"], server.as_str(), "{step}: {joined}");
        agent.stop().await;
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The same for the SSH path: stopped after `compute` made the server, the retry sets SSH and
/// bootstraps; stopped after the link, or after `compute.servers.ssh.set`, the retry is
/// `already_adopted`, naming how to finish it (`compute.servers.ssh.set`, then
/// `compute.servers.bootstrap`), which then works. Each ends `joined`, with one server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ssh_adoption_retried_after_a_stop_at_each_step_ends_joined_with_one_server() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let agents = Arc::new(Mutex::new(Vec::new()));
    let key = bootstrap::uploaded("adopted");
    let public = russh::keys::PrivateKey::from_openssh(&key)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();

    for step in ["created", "linked", "ssh_set"] {
        // A machine of its own for each stop, with the person's key on it.
        let host = Host::new(bootstrap::answers(link::base(&app), agents.clone(), false));
        let addr = host.serve().await.unwrap();
        bootstrap::install_key(&host, &public);
        let ssh = json!({ "user": "root", "host": addr.ip().to_string(), "port": addr.port(),
                          "private_key": key });
        let (mut owner, ws, connection) =
            team_with_an_account(&app, &format!("stop-ssh-{step}")).await;
        let body = json!({ "connection": connection, "native_id": "101", "method": "ssh",
                           "ssh": ssh });
        ever_one_plugin_accounts::crash::arm(&connection, step);
        let (status, stopped) = adopt(&mut owner, body.clone()).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{step}: {stopped}"
        );

        let (status, retried) = adopt(&mut owner, body.clone()).await;
        let (id, program) = if step == "created" {
            assert_eq!(status, StatusCode::CREATED, "{step}: {retried}");
            assert_eq!(retried["repeated"], true, "{step}: {retried}");
            assert_eq!(
                retried["token"],
                Value::Null,
                "the bootstrap enrols the agent"
            );
            (
                retried["adoption"]["id"].as_str().unwrap().to_owned(),
                retried["adoption"]["program"].as_str().unwrap().to_owned(),
            )
        } else {
            assert_eq!(status, StatusCode::CONFLICT, "{step}: {retried}");
            assert_eq!(retried["reason"], "already_adopted", "{retried}");
            let (id, server) = the_adoption(&mut owner).await;
            let detail = retried["detail"].as_str().unwrap();
            assert!(
                detail.contains(&id)
                    && detail.contains("compute.servers.ssh.set")
                    && detail.contains("compute.servers.bootstrap")
                    && detail.contains(&server),
                "{step}: {detail}"
            );
            let mut set = ssh.clone();
            set["server"] = json!(server);
            act(&mut owner, "compute.servers.ssh.set", set).await;
            let started = act(
                &mut owner,
                "compute.servers.bootstrap",
                json!({ "server": server }),
            )
            .await;
            (id, started["program"].as_str().unwrap().to_owned())
        };
        assert_eq!(servers_for_101(&app, ws, &connection).await, 1, "{step}");
        let view = bootstrap::finish(&app, &mut owner, &program).await;
        assert_eq!(view["status"], "succeeded", "{step}: {view}");
        watch_until(&app, &mut owner, &id, "joined").await;
    }
    for agent in agents.lock().unwrap().iter() {
        agent.cancel();
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The server's token hash as `compute` keeps it.
async fn token_hash(app: &App, server: &str) -> String {
    sqlx::query_scalar("SELECT token_hash FROM p_compute.servers WHERE id = $1")
        .bind(server)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// How many events of `kind` and audit rows of `action` name the adoption `id`.
async fn written(app: &App, kind: &str, action: &str, id: &str) -> (i64, i64) {
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = $1 AND data->>'id' = $2",
    )
    .bind(kind)
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM one_audit WHERE action = $1 AND target = $2")
            .bind(action)
            .bind(id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    (events, audits)
}

/// A person who first got a new token (`compute.servers.token.rotate`, which ends every earlier
/// enrolment) and then chose the SSH bootstrap ends with one working agent: the bootstrap makes its
/// own enrolment after the rotate. Neither earlier token opens a link.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rotate_then_the_ssh_bootstrap_ends_with_one_working_agent() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let agents = Arc::new(Mutex::new(Vec::new()));
    let host = Host::new(bootstrap::answers(link::base(&app), agents.clone(), false));
    let addr = host.serve().await.unwrap();
    let key = bootstrap::uploaded("adopted");
    let public = russh::keys::PrivateKey::from_openssh(&key)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    bootstrap::install_key(&host, &public);
    let (mut owner, ws, connection) = team_with_an_account(&app, "rotate-then-ssh").await;
    let (status, adopted) = adopt(
        &mut owner,
        json!({ "connection": connection, "native_id": "101", "method": "connect" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let id = adopted["adoption"]["id"].as_str().unwrap().to_owned();
    let server = adopted["server"].as_str().unwrap().to_owned();
    let first = adopted["token"].as_str().unwrap().to_owned();
    let rotated = act(
        &mut owner,
        "compute.servers.token.rotate",
        json!({ "server": server }),
    )
    .await;
    let second = rotated["token"].as_str().unwrap().to_owned();

    act(
        &mut owner,
        "compute.servers.ssh.set",
        json!({ "server": server, "user": "root", "host": addr.ip().to_string(),
                "port": addr.port(), "private_key": key }),
    )
    .await;
    let started = act(
        &mut owner,
        "compute.servers.bootstrap",
        json!({ "server": server }),
    )
    .await;
    let view = bootstrap::finish(&app, &mut owner, started["program"].as_str().unwrap()).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    link::link_mode(&mut owner, &server, "ws", 20).await;
    watch_until(&app, &mut owner, &id, "joined").await;
    assert_eq!(servers_for_101(&app, ws, &connection).await, 1);
    let base = link::base(&app);
    for (which, token) in [("first", &first), ("second", &second)] {
        let status = reqwest::Client::new()
            .post(format!("{base}/v1/compute/agent/heartbeat"))
            .bearer_auth(token)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status.as_u16(), 401, "the {which} token");
    }
    for agent in agents.lock().unwrap().iter() {
        agent.cancel();
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A server whose agent has linked before keeps its token. Its adoption expired while the agent
/// works (here it is stopped for a moment, as in a reconnect, so it is linked nowhere when the
/// person adopts the machine again): the new adoption answers no token and says why, rotates
/// nothing, and the agent links again with its own token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopted_again_a_server_whose_agent_linked_before_keeps_its_token() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let (mut owner, _, connection) = team_with_an_account(&app, "linked-before").await;
    let body = json!({ "connection": connection, "native_id": "101", "method": "connect" });
    let (status, adopted) = adopt(&mut owner, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let first = adopted["adoption"]["id"].as_str().unwrap().to_owned();
    let server = adopted["server"].as_str().unwrap().to_owned();
    let token = adopted["token"].as_str().unwrap().to_owned();
    let agent = link::agent(&link::base(&app), &token, Transport::WebSocket, &scratch);
    link::link_mode(&mut owner, &server, "ws", 20).await;
    agent.stop().await;
    link::link_mode(&mut owner, &server, "offline", 10).await;
    // The adoption expired (as its 24 hours would have, before the agent linked).
    sqlx::query(
        "UPDATE p_accounts.server_links SET state = 'expired', released_at = now() WHERE id = $1",
    )
    .bind(&first)
    .execute(app.inspect())
    .await
    .unwrap();
    let before = token_hash(&app, &server).await;

    let (status, again) = adopt(&mut owner, body).await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    assert_eq!(again["repeated"], true, "{again}");
    assert_eq!(again["server"], server.as_str(), "{again}");
    assert_eq!(again["token"], Value::Null, "no new token: {again}");
    assert_eq!(again["install"], Value::Null, "{again}");
    assert!(
        again["next"]
            .as_str()
            .is_some_and(|n| n.contains("linked before")),
        "{again}"
    );
    assert_eq!(token_hash(&app, &server).await, before, "nothing rotated");
    // The agent comes back with its own token, and the new adoption joins.
    let agent = link::agent(&link::base(&app), &token, Transport::WebSocket, &scratch);
    link::link_mode(&mut owner, &server, "ws", 20).await;
    let id = again["adoption"]["id"].as_str().unwrap().to_owned();
    watch_until(&app, &mut owner, &id, "joined").await;
    agent.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Removing an adopted server releases its adoption (its event and audit row); the next scan's item
/// no longer names the removed server, and the machine is adopted again as a new server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_adopted_server_is_released_and_its_machine_adopted_again() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let (mut owner, _, connection) = team_with_an_account(&app, "removed").await;
    let body = json!({ "connection": connection, "native_id": "101", "method": "connect" });
    let (status, adopted) = adopt(&mut owner, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let id = adopted["adoption"]["id"].as_str().unwrap().to_owned();
    let server = adopted["server"].as_str().unwrap().to_owned();
    let token = adopted["token"].as_str().unwrap().to_owned();
    let agent = link::agent(&link::base(&app), &token, Transport::WebSocket, &scratch);
    link::link_mode(&mut owner, &server, "ws", 20).await;
    watch_until(&app, &mut owner, &id, "joined").await;
    scan_now(&mut owner, &connection).await;
    let one_node = |found: &[Value]| {
        found
            .iter()
            .find(|i| i["key"] == "cloud.server:101")
            .map(|i| i["attrs"]["one_node"].clone())
            .unwrap_or_default()
    };
    assert_eq!(
        one_node(&items(&mut owner, &connection, "").await),
        server.as_str()
    );
    agent.stop().await;

    let (status, body_) = owner
        .call(
            Method::DELETE,
            &format!("/v1/compute/servers/{server}"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body_}");
    // The next scan's item names no server.
    scan_now(&mut owner, &connection).await;
    assert_eq!(
        one_node(&items(&mut owner, &connection, "").await),
        Value::Null
    );
    let released = adoption(&mut owner, &id).await;
    assert_eq!(released["state"], "released", "{released}");
    assert!(released["released_at"].is_string(), "{released}");
    assert_eq!(
        written(
            &app,
            "accounts.server_released",
            "accounts.adoption_released",
            &id
        )
        .await,
        (1, 1)
    );
    // The machine is adopted again, as a new server.
    let (status, again) = adopt(&mut owner, body).await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    assert_ne!(again["server"], server.as_str(), "{again}");
    assert_eq!(again["repeated"], false, "{again}");
    assert!(again["token"].is_string(), "{again}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The same for an adoption still waiting for its agent: once its server is removed it is
/// released (when `compute` announces the removal, or when the machine is adopted again), never
/// pointed at a new token for a server that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_adoption_whose_server_was_removed_is_released() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    // Through `compute`'s announcement (the consumer), then through a new adoption.
    for by_consumer in [true, false] {
        let (mut owner, _, connection) =
            team_with_an_account(&app, &format!("waiting-removed-{by_consumer}")).await;
        let body = json!({ "connection": connection, "native_id": "101", "method": "connect" });
        let (status, adopted) = adopt(&mut owner, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{adopted}");
        let id = adopted["adoption"]["id"].as_str().unwrap().to_owned();
        let server = adopted["server"].as_str().unwrap().to_owned();
        let (status, body_) = owner
            .call(
                Method::DELETE,
                &format!("/v1/compute/servers/{server}"),
                None,
            )
            .await;
        assert!(status.is_success(), "{status} {body_}");
        if by_consumer {
            app.drain_consumers().await;
            let view = adoption(&mut owner, &id).await;
            assert_eq!(view["state"], "released", "{by_consumer}: {view}");
        }
        let (status, again) = adopt(&mut owner, body).await;
        assert_eq!(status, StatusCode::CREATED, "{by_consumer}: {again}");
        assert_ne!(again["server"], server.as_str(), "{again}");
        let view = adoption(&mut owner, &id).await;
        assert_eq!(view["state"], "released", "{by_consumer}: {view}");
        assert_eq!(
            written(
                &app,
                "accounts.server_released",
                "accounts.adoption_released",
                &id
            )
            .await,
            (1, 1),
            "{by_consumer}"
        );
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A machine the platform made as one of this workspace's servers (`cloud` or `managed`: the
/// platform set its reference, so it is trusted) is not adopted as a second one; the refusal names
/// the server. Control: once that server is gone the machine is adopted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_the_platform_made_as_a_server_is_not_adopted_as_another() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    for kind in ["cloud", "managed"] {
        let (mut owner, ws, connection) =
            team_with_an_account(&app, &format!("platform-made-{kind}")).await;
        let (status, made) = owner
            .call(
                Method::POST,
                "/v1/compute/servers",
                Some(json!({ "name": "made-101" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        let made = made["id"].as_str().unwrap().to_owned();
        // As the platform makes one: its kind, and the machine's reference at the provider.
        sqlx::query(
            "UPDATE p_compute.servers SET kind = $2, provider = 'fake', provider_ref = '101'
              WHERE id = $1",
        )
        .bind(&made)
        .bind(kind)
        .execute(app.inspect())
        .await
        .unwrap();
        let body = json!({ "connection": connection, "native_id": "101", "method": "connect" });
        let (status, refused) = adopt(&mut owner, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{kind}: {refused}");
        let detail = refused["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains(&made) && detail.contains("already this workspace's server"),
            "{kind}: {refused}"
        );
        assert_eq!(servers_for_101(&app, ws, &connection).await, 0, "{kind}");

        sqlx::query("UPDATE p_compute.servers SET deleted_at = now() WHERE id = $1")
            .bind(&made)
            .execute(app.inspect())
            .await
            .unwrap();
        let (status, adopted) = adopt(&mut owner, body).await;
        assert_eq!(status, StatusCode::CREATED, "control, {kind}: {adopted}");
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// An account disconnected and connected again is the same account; a machine adopted through the
/// first connection is not adopted again through the second. Another workspace's adoption of the
/// same account's machine is its own (control: nothing of it shows).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_is_not_adopted_twice_through_two_connections_of_one_account() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let (mut owner, ws, first) = team_with_an_account(&app, "reconnected").await;
    let (status, adopted) = adopt(
        &mut owner,
        json!({ "connection": first, "native_id": "101", "method": "connect" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let id = adopted["adoption"]["id"].as_str().unwrap().to_owned();
    let (status, body) = owner
        .call(Method::DELETE, &format!("/v1/accounts/{first}"), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    let second = connect_ok(&mut owner, "small").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(second, first);
    let (status, refused) = adopt(
        &mut owner,
        json!({ "connection": second, "native_id": "101", "method": "connect" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "already_adopted", "{refused}");
    assert!(
        refused["detail"].as_str().unwrap().contains(&id),
        "{refused}"
    );
    let servers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.servers
          WHERE workspace_id = $1 AND request_key LIKE '%:adopt:101' AND deleted_at IS NULL",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(servers, 1, "one server for the machine");

    // Control: another workspace adopts its own connection's machine; nothing of the first shows.
    let (mut other, _, theirs) = team_with_an_account(&app, "reconnected-other").await;
    let (status, own) = adopt(
        &mut other,
        json!({ "connection": theirs, "native_id": "101", "method": "connect" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{own}");
    assert!(!own.to_string().contains(&id), "{own}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// An adoption keeps to the connection's wait (`not_before`, which a provider asked for) and to its
/// hourly budget, as scans do: refused without a provider call, saying when to try again (control:
/// with neither, the same adoption goes through).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_keeps_to_the_connections_wait_and_its_hourly_budget() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let (mut owner, ws, connection) = team_with_an_account(&app, "budget").await;
    let body = json!({ "connection": connection, "native_id": "101", "method": "connect" });
    let calls = shared().calls(ws).len();

    sqlx::query(
        "UPDATE p_accounts.connections SET not_before = now() + interval '10 minutes' WHERE id = $1",
    )
    .bind(&connection)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, waits) = adopt(&mut owner, body.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{waits}");
    assert_eq!(waits["reason"], "provider_unavailable", "{waits}");
    assert!(
        waits["detail"]
            .as_str()
            .is_some_and(|d| d.contains("try again after")),
        "{waits}"
    );
    assert_eq!(shared().calls(ws).len(), calls, "no provider call");

    sqlx::query("UPDATE p_accounts.connections SET not_before = NULL WHERE id = $1")
        .bind(&connection)
        .execute(app.inspect())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO p_accounts.budgets (connection_id, hour, calls)
         VALUES ($1, date_trunc('hour', now()), 1000000)
         ON CONFLICT (connection_id, hour) DO UPDATE SET calls = 1000000",
    )
    .bind(&connection)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, spent) = adopt(&mut owner, body.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{spent}");
    assert_eq!(spent["reason"], "budget_spent", "{spent}");
    assert!(
        spent["detail"]
            .as_str()
            .is_some_and(|d| d.contains("try again after")),
        "{spent}"
    );
    assert_eq!(shared().calls(ws).len(), calls, "no provider call");

    sqlx::query("DELETE FROM p_accounts.budgets WHERE connection_id = $1")
        .bind(&connection)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, adopted) = adopt(&mut owner, body).await;
    assert_eq!(status, StatusCode::CREATED, "control: {adopted}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Whether `compute` holds an SSH key for `server`, with the SSH settings it keeps.
async fn ssh_of(owner: &mut Client, server: &str) -> Value {
    act(
        owner,
        "compute.servers.ssh.get",
        json!({ "server": server }),
    )
    .await
}

/// Drives the adoption's watch to its end (after the join it forgets the key, or keeps it).
async fn watch_ends(app: &App, id: &str) {
    let program: String = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE kind = 'accounts.adopt_watch' AND subject = $1",
    )
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    for _ in 0..crate::e2e::looks(250) {
        app.drive_program(&program).await;
        let status: String = sqlx::query_scalar("SELECT status FROM one_program WHERE id = $1")
            .bind(&program)
            .fetch_one(app.inspect())
            .await
            .unwrap();
        if status == "succeeded" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the watch of {id} did not end");
}

/// The adoption's SSH input passes the expected host key (and a jump host) through to `compute`;
/// without one the answer says that the first key the machine presents is trusted. The uploaded key
/// is forgotten once the adoption joins, unless the person asked to keep it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ssh_adoption_checks_the_host_key_and_forgets_the_key_once_joined() {
    let scratch = std::env::temp_dir().join(format!("one-adopt-{}", ulid::Ulid::new()));
    let (cloud, _, _) = super::super::mock_digitalocean_counting().await;
    let Some(app) = super::super::served_app(&scratch, plugins(&cloud)).await else {
        return;
    };
    let agents = Arc::new(Mutex::new(Vec::new()));
    let key = bootstrap::uploaded("adopted");
    let public = russh::keys::PrivateKey::from_openssh(&key)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    for keep in [false, true] {
        let host = Host::new(bootstrap::answers(link::base(&app), agents.clone(), false));
        let addr = host.serve().await.unwrap();
        bootstrap::install_key(&host, &public);
        let (mut owner, _, connection) =
            team_with_an_account(&app, &format!("ssh-key-{keep}")).await;
        let mut ssh = json!({ "user": "root", "host": addr.ip().to_string(), "port": addr.port(),
                              "private_key": key, "jump": null });
        if keep {
            ssh["keep_key"] = json!(true);
        } else {
            ssh["host_key"] = json!(host.fingerprint());
        }
        let (status, adopted) = adopt(
            &mut owner,
            json!({ "connection": connection, "native_id": "101", "method": "ssh", "ssh": ssh }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{keep}: {adopted}");
        let id = adopted["adoption"]["id"].as_str().unwrap().to_owned();
        let server = adopted["server"].as_str().unwrap().to_owned();
        let held = ssh_of(&mut owner, &server).await;
        if keep {
            assert!(
                adopted["warning"]
                    .as_str()
                    .is_some_and(|w| w.contains("first host key")),
                "{adopted}"
            );
        } else {
            assert_eq!(
                held["ssh"]["host_key"],
                host.fingerprint().as_str(),
                "{held}"
            );
            assert_eq!(adopted["warning"], Value::Null, "{adopted}");
        }
        assert_eq!(held["has_key"], true, "{held}");
        let program = adopted["adoption"]["program"].as_str().unwrap().to_owned();
        let view = bootstrap::finish(&app, &mut owner, &program).await;
        assert_eq!(view["status"], "succeeded", "{keep}: {view}");
        watch_until(&app, &mut owner, &id, "joined").await;
        watch_ends(&app, &id).await;
        let after = ssh_of(&mut owner, &server).await;
        assert_eq!(after["has_key"], keep, "{keep}: {after}");
    }
    for agent in agents.lock().unwrap().iter() {
        agent.cancel();
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
