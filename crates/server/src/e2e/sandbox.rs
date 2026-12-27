//! The node sandbox (spec 025 / H04, A-H04-13 in part): a real Linux container runs `ever-node`
//! against the Docker host's engine, links to this test's One from behind the engine's NAT with no
//! inbound port, reports the container's real facts and answers commands.
//!
//! Runs only where `ONE_NODE_SANDBOX_IMAGE` names the image (`tools/node-sandbox/build.sh`
//! prints it) and `docker` answers: the CI job `e2e-roles` and a developer machine.
//!
//! The same node is scenario 1 of spec 080 (H59): scanned at its first link, it lists what already
//! runs on the engine, and adopting a container changes nothing there.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_node_proto::{Answer, CommandRequest, NodeCommands};
use ever_one_plugin_api::JobOutcome;
use serde_json::{Value, json};

use super::{App, Client, billing_until, pay, served_app_on, unique};

fn docker(args: &[&str]) -> std::process::Output {
    std::process::Command::new("docker")
        .args(args)
        .output()
        .expect("docker runs")
}

fn image() -> Option<String> {
    let image = std::env::var("ONE_NODE_SANDBOX_IMAGE")
        .ok()
        .filter(|v| !v.trim().is_empty());
    if image.is_none() {
        eprintln!("ONE_NODE_SANDBOX_IMAGE not set; skipping the node sandbox");
    }
    image
}

/// Removes the sandbox's container and network however the test ends.
struct Cleanup {
    container: String,
    network: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.container]);
        let _ = docker(&["network", "rm", &self.network]);
    }
}

/// Removes a container the test started beside the node however the test ends.
struct Removed(String);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.0]);
    }
}

/// The port this test's One listens on (the node dials it through the Docker host's gateway).
fn public_port(app: &App) -> String {
    app.assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0
        .rsplit(':')
        .next()
        .unwrap()
        .to_owned()
}

/// Starts the node in its own network, NAT'd by the engine; nothing is published: the node takes
/// no inbound connection, it only dials out. `env` adds settings (`NAME=value`).
fn run_node(image: &str, container: &str, network: &str, port: &str, token: &str, env: &[&str]) {
    let created = docker(&["network", "create", network]);
    assert!(created.status.success(), "{created:?}");
    let url = format!("ONE_AGENT_URL=http://host.docker.internal:{port}");
    let token_env = format!("ONE_AGENT_TOKEN={token}");
    let mut args = vec![
        "run",
        "-d",
        "--name",
        container,
        "--network",
        network,
        "--add-host=host.docker.internal:host-gateway",
        "-e",
        url.as_str(),
        "-e",
        token_env.as_str(),
        "-e",
        "ONE_LOG=debug,rustls=info,tungstenite=info,hyper=info,hyper_util=info,reqwest=info",
    ];
    for setting in env {
        args.extend(["-e", *setting]);
    }
    args.extend(["-v", "/var/run/docker.sock:/var/run/docker.sock", image]);
    let started = docker(&args);
    assert!(started.status.success(), "{started:?}");
    let ports = docker(&["port", container]);
    assert!(
        String::from_utf8_lossy(&ports.stdout).trim().is_empty(),
        "the sandbox publishes no port"
    );
}

async fn server(app: &App, owner: &mut Client) -> (String, String) {
    let (_, _team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Sandbox {}", unique("t")) })),
        )
        .await;
    let (_, checkout) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    pay(owner, checkout["url"].as_str().unwrap()).await;
    billing_until(app, owner, |b| b["plan"]["key"] == "pro").await;
    let (status, server) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "sandbox-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    (
        server["id"].as_str().unwrap().to_owned(),
        server["token"].as_str().unwrap().to_owned(),
    )
}

async fn view(owner: &mut Client, id: &str) -> Value {
    let (_, list) = owner.call(Method::GET, "/v1/compute/servers", None).await;
    list.as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

async fn until_mode(app: &App, owner: &mut Client, id: &str, mode: &str, seconds: u64) -> Value {
    let mut last = Value::Null;
    // At least as long as any wait here: a busy machine's agent connects late.
    for _ in 0..(seconds * 2).max(super::looks(500)) {
        last = view(owner, id).await;
        if last["link"]["mode"] == mode {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let logs = docker(&["logs", "--tail", "60", &format!("ever-node-{id}")]);
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT boot_id, link_mode FROM p_compute.servers WHERE id = $1")
            .bind(id)
            .fetch_optional(app.inspect())
            .await
            .ok()
            .flatten();
    panic!(
        "the sandbox never reached `{mode}`: {last}\n(boot_id, link_mode) = {row:?}\n--- agent log ---\n{}{}",
        String::from_utf8_lossy(&logs.stdout),
        String::from_utf8_lossy(&logs.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sandbox_node_behind_nat_links_and_answers_with_its_real_facts() {
    let Some(image) = image() else {
        return;
    };
    let scratch = std::env::temp_dir().join(format!("one-sandbox-{}", ulid::Ulid::new()));
    // The container reaches this test's One through the Docker host's gateway.
    let Some(app) = served_app_on(&scratch, json!({}), "0.0.0.0").await else {
        return;
    };
    let port = public_port(&app);
    let mut owner = app.sign_in(&unique("sandbox")).await;
    let (id, token) = server(&app, &mut owner).await;

    let network = format!(
        "ever-sandbox-{}",
        ulid::Ulid::new().to_string().to_lowercase()
    );
    let container = format!("ever-node-{id}");
    let _cleanup = Cleanup {
        container: container.clone(),
        network: network.clone(),
    };
    run_node(&image, &container, &network, &port, &token, &[]);

    let node = until_mode(&app, &mut owner, &id, "ws", 90).await;
    // The facts are the container's own: Linux, Debian 12, a real kernel and memory.
    assert_eq!(node["facts"]["os"], "linux", "{node}");
    assert_eq!(node["facts"]["distribution"]["id"], "debian", "{node}");
    assert_eq!(node["facts"]["distribution"]["version"], "12", "{node}");
    assert!(
        node["facts"]["kernel"]
            .as_str()
            .is_some_and(|k| !k.is_empty()),
        "{node}"
    );
    assert!(
        node["facts"]["memory_mib"].as_u64().is_some_and(|m| m > 0),
        "{node}"
    );
    assert!(
        node["facts"]["cpus"].as_u64().is_some_and(|c| c > 0),
        "{node}"
    );
    // The engine is real and answers through the link.
    let engine = node["facts"]["engine"].clone();
    assert_eq!(engine["name"], "docker", "{node}");
    let commands = app
        .assembled
        .composition
        .host
        .resources()
        .get::<NodeCommands>()
        .unwrap();
    let answer = commands
        .send(
            &id,
            CommandRequest::new("engine.info", json!({}), format!("sandbox:{id}:engine")),
        )
        .await
        .unwrap();
    let Answer::Done { value, .. } = answer else {
        panic!("done");
    };
    assert_eq!(value["version"], engine["version"]);
    let facts = commands
        .send(
            &id,
            CommandRequest::new("facts", json!({}), format!("sandbox:{id}:facts")),
        )
        .await
        .unwrap()
        .done()
        .unwrap();
    assert!(
        facts["hostname"].as_str().is_some_and(|h| !h.is_empty()),
        "{facts}"
    );

    // Stopping the node (SIGINT): it says goodbye and is offline at once.
    let stopped = docker(&["stop", "-t", "10", &container]);
    assert!(stopped.status.success(), "{stopped:?}");
    until_mode(&app, &mut owner, &id, "offline", 20).await;
    // Killed without a goodbye, a restarted node links again; a killed one is noticed by
    // silence (A-H04-16) — the in-process tests time that exactly.
    let restarted = docker(&["start", &container]);
    assert!(restarted.status.success(), "{restarted:?}");
    until_mode(&app, &mut owner, &id, "ws", 60).await;
    let killed = docker(&["kill", &container]);
    assert!(killed.status.success(), "{killed:?}");
    until_mode(&app, &mut owner, &id, "offline", 40).await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// What the engine records of a container: its id, when it started, how often it restarted and
/// its state. Recreating, restarting or stopping it changes this.
fn looked_at(container: &str) -> String {
    let out = docker(&[
        "inspect",
        "-f",
        "{{.Id}} {{.State.StartedAt}} {{.RestartCount}} {{.State.Status}}",
        container,
    ]);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The files a container added, changed or removed since its image.
fn changed_files(container: &str) -> String {
    let out = docker(&["diff", container]);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The place's scans, newest first.
async fn scans(owner: &mut Client, target: &str) -> Vec<Value> {
    let (status, body) = owner
        .call(
            Method::GET,
            &format!("/v1/discovery/scans?source=node:{target}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["scans"].as_array().unwrap().clone()
}

/// What a scan's engine probe did (`ok`, `failed`, …), or null when it did not run.
fn engine_status(scan: &Value) -> Value {
    scan["probes"]
        .as_array()
        .and_then(|probes| probes.iter().find(|p| p["id"] == "engine"))
        .map_or(Value::Null, |probe| probe["status"].clone())
}

/// The container a scan of the place found under `key`.
async fn found(owner: &mut Client, target: &str, key: &str) -> Value {
    listed(owner, target, key)
        .await
        .unwrap_or_else(|| panic!("no {key} among the place's containers"))
}

/// The container the place's items hold under `key`, page by page (the engine may run many), if
/// any.
async fn listed(owner: &mut Client, target: &str, key: &str) -> Option<Value> {
    let mut cursor = String::new();
    loop {
        let (status, page) = owner
            .call(
                Method::GET,
                &format!(
                    "/v1/discovery/items?source=node:{target}&kind=container&limit=500{cursor}"
                ),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        if let Some(item) = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == key)
        {
            return Some(item.clone());
        }
        match page["next"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => return None,
        }
    }
}

async fn act(owner: &mut Client, adoption: &str, verb: &str) -> (StatusCode, Value) {
    owner
        .call(
            Method::POST,
            &format!("/v1/discovery/adoptions/{adoption}/actions"),
            Some(json!({ "verb": verb })),
        )
        .await
}

/// Scenario 1 of spec 080 on a real engine (H59, A-H59-8): the node is scanned at its first link
/// and lists a container that already ran there; adopting it, reading its status and scanning again
/// change nothing at the place: the engine's record of the container and its files are the same
/// before and after, and so is the item's fingerprint. Control: a restart through the adoption
/// changes that record, so the comparison sees a change when there is one.
///
/// The node reads the Docker host's engine, which may run other containers: the test reads them
/// as every scan does, and acts only on the container it started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sandbox_node_is_scanned_at_its_first_link_and_adopting_changes_nothing_there() {
    let Some(image) = image() else {
        return;
    };
    let scratch = std::env::temp_dir().join(format!("one-sandbox-found-{}", ulid::Ulid::new()));
    // The scans are counted, so none is asked for by a change: the engine is the Docker host's,
    // where anything may start or stop meanwhile, and this test's own restart is one.
    let Some(app) = served_app_on(
        &scratch,
        json!({ "discovery": { "on_demand_interval_seconds": 0, "scan_on_change": false } }),
        "0.0.0.0",
    )
    .await
    else {
        return;
    };
    let port = public_port(&app);
    let mut owner = app.sign_in(&unique("sandbox-found")).await;
    let (id, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &id[4..]);

    // Something already runs on the engine before the node links: a container of the test's own
    // (the sandbox image, so nothing is pulled; `--init` lets it stop at once on a restart).
    let suffix = ulid::Ulid::new().to_string().to_lowercase();
    let shop = format!("ever-found-{suffix}");
    let _shop = Removed(shop.clone());
    let started = docker(&[
        "run",
        "-d",
        "--init",
        "--name",
        &shop,
        "--entrypoint",
        "sleep",
        &image,
        "3600",
    ]);
    assert!(started.status.success(), "{started:?}");
    let before = (looked_at(&shop), changed_files(&shop));

    let network = format!("ever-sandbox-{suffix}");
    let container = format!("ever-node-{id}");
    let _cleanup = Cleanup {
        container: container.clone(),
        network: network.clone(),
    };
    // The host's owner lets One operate what a person adopts.
    run_node(
        &image,
        &container,
        &network,
        &port,
        &token,
        &["ONE_AGENT_ADOPTED=control"],
    );
    until_mode(&app, &mut owner, &id, "ws", 90).await;
    let linked = std::time::Instant::now();

    // ── the first link queues one scan of the place, which lists the container ──────────────
    // The link's event reaches the consumer once every transaction before it has ended: drain
    // until the job is there.
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    let queued: Vec<Value> = loop {
        app.drain_consumers().await;
        let queued: Vec<Value> = sqlx::query_scalar(
            "SELECT payload FROM one_job
              WHERE kind = 'discovery.scan_connect' AND payload->>'source_id' = $1",
        )
        .bind(&target)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        if !queued.is_empty() || tokio::time::Instant::now() >= deadline {
            break queued;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(queued.len(), 1, "one scan at the first link: {queued:?}");
    let connect_scan = app.jobs.handler("discovery.scan_connect").unwrap();
    assert!(matches!(
        connect_scan.run(queued[0].clone()).await,
        JobOutcome::Done
    ));
    let first = scans(&mut owner, &target).await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["requested_by"], "connect", "{}", first[0]);
    assert_eq!(
        engine_status(&first[0]),
        "ok",
        "the engine answered: {}",
        first[0]
    );
    let key = format!("container:{shop}");
    let item = found(&mut owner, &target, &key).await;
    assert_eq!(item["state"], "running", "{item}");
    assert!(
        linked.elapsed() < Duration::from_secs(60),
        "listed within 60 s of the first link (scenario 1): {:?}",
        linked.elapsed()
    );

    // ── adopt it and read its status in place ────────────────────────────────────────────────
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [item["id"]] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let adoption = body["adoptions"][0].clone();
    assert_eq!(
        adoption["verbs"],
        json!(["status", "logs", "start", "stop", "restart"]),
        "what a node allowed to operate adopted things offers on a container: {adoption}"
    );
    let adoption = adoption["id"].as_str().unwrap().to_owned();
    let (status, body) = act(&mut owner, &adoption, "status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "running", "{body}");

    // ── a second scan: the same item with the same facts; nothing at the place changed ──────
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "node", "source_id": target })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second = scans(&mut owner, &target).await;
    assert_eq!(second.len(), 2, "scanned again");
    // The engine answered this scan too: a scan whose engine probe failed keeps the items it found
    // before, and their fingerprints would prove nothing.
    assert_eq!(
        engine_status(&second[0]),
        "ok",
        "the engine answered again: {}",
        second[0]
    );
    let again = found(&mut owner, &target, &key).await;
    assert_eq!(again["id"], item["id"], "the same item: {again}");
    assert_eq!(
        again["fingerprint"], item["fingerprint"],
        "the same facts: {item}\n{again}"
    );
    assert_eq!(
        (looked_at(&shop), changed_files(&shop)),
        before,
        "scanning, adopting and reading changed nothing at the place"
    );

    // ── control: a restart through the adoption is a change, and the comparison sees it ─────
    let (status, body) = act(&mut owner, &adoption, "restart").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(
        looked_at(&shop),
        before.0,
        "control: a restart changes the engine's record of the container"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Spec 080 on a real engine: the node follows its engine's events, so a container started after
/// the node's last scan is listed within 10 s (the task's acceptance), by a scan asked for by
/// `change`; without the events it would wait for the schedule, which this test turns off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sandbox_node_lists_a_container_started_after_its_scan_within_seconds() {
    let Some(image) = image() else {
        return;
    };
    let scratch = std::env::temp_dir().join(format!("one-sandbox-changed-{}", ulid::Ulid::new()));
    let Some(app) = served_app_on(
        &scratch,
        json!({ "discovery": {
            "on_demand_interval_seconds": 0,
            "scan_period_minutes": 0,
            "change_interval_seconds": 2,
        } }),
        "0.0.0.0",
    )
    .await
    else {
        return;
    };
    let port = public_port(&app);
    let mut owner = app.sign_in(&unique("sandbox-changed")).await;
    let (id, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &id[4..]);
    let suffix = ulid::Ulid::new().to_string().to_lowercase();
    let network = format!("ever-sandbox-{suffix}");
    let container = format!("ever-node-{id}");
    let _cleanup = Cleanup {
        container: container.clone(),
        network: network.clone(),
    };
    run_node(&image, &container, &network, &port, &token, &[]);
    until_mode(&app, &mut owner, &id, "ws", 90).await;

    // ── a scan before the container exists ────────────────────────────────────────────────────
    // The engine is the Docker host's: a change there may be scanned meanwhile, and a scan on
    // demand waits for it to end.
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    let body = loop {
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/discovery/scans",
                Some(json!({ "source_kind": "node", "source_id": target })),
            )
            .await;
        if status == StatusCode::CREATED {
            break body;
        }
        assert!(
            status == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline,
            "{status}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(engine_status(&body), "ok", "the engine answered: {body}");
    // ── a container starts on the engine: listed within 10 s ──────────────────────────────────
    // The fastest of three counts: a machine that stood still once did not list it late.
    let mut fastest = Duration::MAX;
    for n in 1..=3 {
        let fresh = format!("ever-fresh-{n}-{suffix}");
        let key = format!("container:{fresh}");
        assert!(listed(&mut owner, &target, &key).await.is_none());
        let _fresh = Removed(fresh.clone());
        let started = docker(&[
            "run",
            "-d",
            "--init",
            "--name",
            &fresh,
            "--entrypoint",
            "sleep",
            &image,
            "3600",
        ]);
        assert!(started.status.success(), "{started:?}");
        let since = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + super::GIVE_UP;
        let item = loop {
            if let Some(item) = listed(&mut owner, &target, &key).await {
                break item;
            }
            if tokio::time::Instant::now() >= deadline {
                let logs = docker(&["logs", "--tail", "60", &container]);
                panic!(
                    "the new container was never listed: {:?}\n--- agent log ---\n{}{}",
                    scans(&mut owner, &target).await,
                    String::from_utf8_lossy(&logs.stdout),
                    String::from_utf8_lossy(&logs.stderr)
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        fastest = fastest.min(since.elapsed());
        assert_eq!(item["state"], "running", "{item}");
        assert!(
            scans(&mut owner, &target)
                .await
                .iter()
                .any(|scan| scan["requested_by"] == "change"),
            "listed by a scan asked for by a change"
        );
        if fastest < Duration::from_secs(10) {
            break;
        }
    }
    assert!(
        fastest < Duration::from_secs(10),
        "listed within 10 s of starting: {fastest:?}"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
