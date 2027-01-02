//! Servers as discovery places end to end (spec 080 / H59) on the assembled app, real Postgres and
//! a real node agent over the link: the workspace's server is listed (online once its agent links),
//! its first link queues one scan by `connect`, and an adopted container is operated in place
//! through the agent's `adopted.*` commands, which act only on objects of the alias map the
//! platform handed over. What the server's owner allows decides what is offered (the plan, every
//! adoption's verbs, every act), and an object the agent will not act on is dropped from its map
//! with its reason, the rest staying in force.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload_target::{
    AgentCallError, CallContext, IdempotencyKey, TargetDirectory,
};
use ever_one_discovery_api::adopt::InPlaceOffer;
use ever_one_discovery_api::{
    ActAnswer, ActError, Alias, Feed, InPlace, InPlaceSet, Inventory, Item, LogsAnswer, NotWatched,
    ProbeReport, ProbeStatus, ScanRequest, Scanner, State, StatusAnswer, Verb, Watch,
};
use ever_one_node_proto::command::{Command, Outcome};
use ever_one_plugin_api::JobOutcome;
use ever_one_runner_agent::adopted::{Mode, Settings};
use ever_one_runner_agent::connect::{ConnectConfig, connect};
use ever_one_runner_agent::link::{Outbox, Transport};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{App, Client, billing_until, pay, served_app, unique};

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

fn base(app: &App) -> String {
    app.assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0
}

/// A team on the Pro plan and one server: `(server id, server token)`.
async fn server(app: &App, owner: &mut Client) -> (String, String) {
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Found {}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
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
            Some(json!({ "name": "found-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    (
        server["id"].as_str().unwrap().to_owned(),
        server["token"].as_str().unwrap().to_owned(),
    )
}

/// A host as its files describe it.
fn host(scratch: &Path) -> ever_one_runner_agent::facts::Probe {
    let root = scratch.join("host");
    let write = |file: &str, text: &str| {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("proc/sys/kernel/osrelease", "6.8.0-e2e\n");
    write("proc/sys/kernel/hostname", "found-1\n");
    write("etc/os-release", "ID=debian\nVERSION_ID=\"12\"\n");
    let mut probe = ever_one_runner_agent::facts::Probe::at(&root);
    probe.engine_socket = root.join("no-engine.sock");
    probe
}

/// What the server runs, as its scan reports it.
struct Fixed;

#[async_trait]
impl Scanner for Fixed {
    fn probes(&self) -> Vec<String> {
        vec!["e2e".into()]
    }

    async fn scan(&self, _request: &ScanRequest) -> Inventory {
        let running = |mut item: Item| {
            item.state = State::Running;
            item
        };
        Inventory::assemble(
            0,
            1,
            Vec::new(),
            vec![
                running(Item::new("container", "shop-web", "shop-web").attr("image", "shop:1")),
                running(Item::new("container", "shop-db", "shop-db").attr("image", "pg:16")),
                running(Item::new("unit", "nginx.service", "nginx")),
                // Remote access: a node never takes it into its alias map.
                running(Item::new("unit", "sshd.service", "sshd")),
            ],
        )
    }
}

/// Acts on containers and services by recording what it was asked: the stand-in for the engine
/// and the service manager.
#[derive(Default)]
struct Recorder {
    acted: Mutex<Vec<(String, Verb)>>,
}

impl Recorder {
    fn acted(&self) -> Vec<(String, Verb)> {
        self.acted.lock().unwrap().clone()
    }
}

#[async_trait]
impl InPlace for Recorder {
    fn kinds(&self) -> Vec<&'static str> {
        vec!["container", "unit"]
    }

    fn verbs(&self, _kind: &str) -> Vec<Verb> {
        vec![
            Verb::Status,
            Verb::Logs,
            Verb::Start,
            Verb::Stop,
            Verb::Restart,
        ]
    }

    async fn act(
        &self,
        alias: &Alias,
        verb: Verb,
        _args: &Value,
        _deadline: Option<std::time::Instant>,
    ) -> Result<Value, ActError> {
        self.acted
            .lock()
            .unwrap()
            .push((alias.native.clone(), verb));
        Ok(match verb {
            Verb::Status => serde_json::to_value(StatusAnswer::of(State::Running)).unwrap(),
            Verb::Logs => serde_json::to_value(LogsAnswer::tail(["hello".to_owned()], 10)).unwrap(),
            _ => serde_json::to_value(ActAnswer {
                state: State::Running,
                members: Vec::new(),
            })
            .unwrap(),
        })
    }
}

struct Agent {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    /// The link's outbox, as the agent's producers (its watch of the engine) push into it.
    outbox: Arc<Outbox>,
}

/// How long a test waits for a condition (a link, a release, a queued job) before it fails: far
/// more than any of them takes, so a loaded machine slows a test down without failing it.
const PATIENCE: Duration = Duration::from_mins(1);

impl Agent {
    /// Stops the agent and waits until its process has ended (it said goodbye).
    async fn stop(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(PATIENCE, self.task).await;
    }
}

/// Stops `node` and waits until the platform has **stored** the end of its link: the server's
/// boot id released and its link mode cleared. The listing goes offline a moment earlier (when
/// the link is dropped in memory); an agent that says `hello` in between is refused as a second
/// live process and told to come back in 30 seconds, which is the race this wait closes.
async fn stop_and_release(node: Agent, app: &App, server: &str) {
    node.stop().await;
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let released: bool = sqlx::query_scalar(
            "SELECT boot_id IS NULL AND link_mode IS NULL FROM p_compute.servers WHERE id = $1",
        )
        .bind(server)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if released {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the server's link was never released after its agent stopped"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The same server whose container engine is restarting until `up` is set: while it is down the
/// engine probe reports `failed` with the probe's own words and no container is found, as the
/// engine probe reports a socket that is there and does not answer.
#[derive(Default)]
struct Restarting {
    up: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Scanner for Restarting {
    fn probes(&self) -> Vec<String> {
        vec!["engine".into(), "e2e".into()]
    }

    async fn scan(&self, request: &ScanRequest) -> Inventory {
        let all = Fixed.scan(request).await;
        if self.up.load(std::sync::atomic::Ordering::SeqCst) {
            return all;
        }
        let engine = ProbeReport {
            id: "engine".into(),
            version: 1,
            status: ProbeStatus::Failed,
            items: 0,
            took_ms: 5_000,
            note: Some("no container engine answers on the socket".into()),
        };
        let units = all.items.into_iter().filter(|i| i.kind != "container");
        Inventory::assemble(0, 1, vec![engine], units.collect())
    }
}

/// A node agent with the scan command and the `adopted.*` commands over `recorder` as `mode`
/// allows (`ONE_AGENT_ADOPTED`), keeping its alias map and its actions log in `state`; every scan
/// says what it carries out in place, as `ever-node` does.
fn agent(
    url: &str,
    token: &str,
    scratch: &Path,
    state: &Path,
    recorder: Arc<Recorder>,
    mode: Mode,
) -> Agent {
    agent_checking(url, token, scratch, state, recorder, mode, Arc::new(Fixed))
}

/// [`agent`], whose `adopted.*` commands check each alias map against what `checks` finds (the
/// platform's scans still read [`Fixed`]).
fn agent_checking(
    url: &str,
    token: &str,
    scratch: &Path,
    state: &Path,
    recorder: Arc<Recorder>,
    mode: Mode,
    checks: Arc<dyn Scanner>,
) -> Agent {
    agents_own_dir(state);
    let settings = Settings {
        mode,
        state_dir: Some(state.to_path_buf()),
        ..Settings::default()
    };
    agent_with(url, token, scratch, recorder, settings, checks)
}

/// Makes `dir` an agent's state directory. The agent keeps its in-place log there only when no
/// other user can write to it (`ever_one_adopted::files::check_dir`, Unix): otherwise it offers
/// status and logs alone. `create_dir_all` follows the umask, and a CI runner's 0002 leaves it
/// group-writable.
fn agents_own_dir(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// [`agent_checking`] with all of the agent's `adopted.*` settings given (`settings`): a missing
/// state directory, or a short rescan interval.
fn agent_with(
    url: &str,
    token: &str,
    scratch: &Path,
    recorder: Arc<Recorder>,
    settings: Settings,
    checks: Arc<dyn Scanner>,
) -> Agent {
    agent_scanning(
        url,
        token,
        scratch,
        recorder,
        settings,
        checks,
        Arc::new(Fixed),
    )
}

/// [`agent_with`], whose `inventory.scan` reads `scans` instead of [`Fixed`].
fn agent_scanning(
    url: &str,
    token: &str,
    scratch: &Path,
    recorder: Arc<Recorder>,
    settings: Settings,
    checks: Arc<dyn Scanner>,
    scans: Arc<dyn Scanner>,
) -> Agent {
    let set = InPlaceSet::new().with(recorder);
    let handlers = ever_one_runner_agent::inventory::handlers(
        ever_one_runner_agent::adopted::advertising(scans, &set, &settings),
    )
    .merge(ever_one_runner_agent::adopted::handlers(
        set, checks, settings,
    ));
    linked(url, token, scratch, handlers)
}

/// A node agent on `scratch` that links to `url` with `token` and answers with `handlers`.
fn linked(
    url: &str,
    token: &str,
    scratch: &Path,
    handlers: ever_one_runner_agent::link::Handlers,
) -> Agent {
    let cancel = CancellationToken::new();
    let outbox = Arc::new(Outbox::new());
    let cfg = ConnectConfig {
        url: url.to_owned(),
        token: token.to_owned(),
        enroll: None,
        state_dir: None,
        in_process: true,
        link: Transport::WebSocket,
        probe: host(scratch),
        handlers,
        outbox: outbox.clone(),
        engine: None,
        geoip: None,
    };
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            let _ = connect(cfg, cancel).await;
        }
    });
    Agent {
        cancel,
        task,
        outbox,
    }
}

/// The server as `discovery.sources` lists it.
async fn listed(client: &mut Client, target: &str) -> Value {
    let (status, body) = client
        .call(Method::GET, "/v1/discovery/sources", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "node" && s["id"] == target)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Waits until the server is listed with `online` (an agent's link set-up includes its own
/// connection back-off, so the wait is generous).
async fn until_online(client: &mut Client, target: &str, online: bool) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let last = listed(client, target).await;
        if last["online"] == online {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the server never listed online = {online}: {last}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The scans of the server, newest first.
async fn scans(client: &mut Client, target: &str) -> Vec<Value> {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/discovery/scans?source=node:{target}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["scans"].as_array().unwrap().clone()
}

async fn act(client: &mut Client, adoption: &str, verb: &str) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/discovery/adoptions/{adoption}/actions"),
            Some(json!({ "verb": verb })),
        )
        .await
}

/// A reading verb on an adoption, as its page asks it (`discovery.inspect`).
async fn inspect(client: &mut Client, adoption: &str, verb: &str) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/discovery/adoptions/{adoption}/inspect"),
            Some(json!({ "verb": verb })),
        )
        .await
}

async fn adopt(client: &mut Client, item: &str) -> Value {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [item] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["adoptions"][0].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_server_is_listed_scanned_at_its_first_link_and_operated_in_place() {
    let scratch = std::env::temp_dir().join(format!("one-found-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("found")).await;
    let (server, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &server[4..]);
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();

    // ── the workspace's server is a place, offline until its agent links ───────────────────
    let place = listed(&mut owner, &target).await;
    assert_eq!(place["listed"], true, "{place}");
    assert_eq!(place["name"], "found-1");
    assert_eq!(place["online"], false);
    let recorder = Arc::new(Recorder::default());
    let state = scratch.join("agent-state");
    let node = agent(
        &base,
        &token,
        &scratch,
        &state,
        recorder.clone(),
        Mode::Control,
    );
    until_online(&mut owner, &target, true).await;

    // ── its first link queues one scan of it, by `connect` ──────────────────────────────────
    // The link's event reaches the consumer once every transaction before it has ended: drain
    // until the job is there.
    let deadline = tokio::time::Instant::now() + PATIENCE;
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
    assert_eq!(queued.len(), 1, "one job per agent process: {queued:?}");
    assert_eq!(queued[0]["source_kind"], "node");
    let connect_scan = app.jobs.handler("discovery.scan_connect").unwrap();
    assert!(matches!(
        connect_scan.run(queued[0].clone()).await,
        JobOutcome::Done
    ));
    let first = scans(&mut owner, &target).await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["requested_by"], "connect");
    assert_eq!(first[0]["status"], "ok");
    assert_eq!(first[0]["items"], 4);
    // Once: the place was scanned, so the job does nothing more (the schedule takes over).
    assert!(matches!(
        connect_scan.run(queued[0].clone()).await,
        JobOutcome::Done
    ));
    assert_eq!(scans(&mut owner, &target).await.len(), 1, "scanned once");

    // ── adopt a container and a service; operate the container in place ────────────────────
    let (_, found) = owner
        .call(
            Method::GET,
            &format!("/v1/discovery/items?source=node:{target}"),
            None,
        )
        .await;
    let id = |key: &str| {
        found["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == key)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let web = adopt(&mut owner, &id("container:shop-web")).await;
    assert_eq!(
        web["verbs"],
        json!(["status", "logs", "start", "stop", "restart"]),
        "what a server's agent can do to a container"
    );
    // The adoption made an `adopted` resource, and its id is the name the agent knows.
    let web_resource = web["resource"].as_str().unwrap().to_owned();
    assert!(web_resource.starts_with("res_"), "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let nginx = adopt(&mut owner, &id("unit:nginx.service")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, body) = act(&mut owner, &web, "restart").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "state": "running" }), "the agent's answer");
    let (status, body) = act(&mut owner, &web, "status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        recorder.acted(),
        vec![
            ("shop-web".to_owned(), Verb::Restart),
            ("shop-web".to_owned(), Verb::Status)
        ],
        "exactly the adopted object, by its own name"
    );
    // The host's own log names who asked and the plan, never a payload.
    let log = std::fs::read_to_string(state.join("actions.log")).unwrap();
    let done = log
        .lines()
        .find(|l| l.contains(" ok verb=restart "))
        .unwrap_or_else(|| panic!("{log}"));
    assert!(
        done.contains(&format!(
            "resource={web_resource} kind=container native=shop-web principal={account} plan={web}"
        )),
        "{done}"
    );

    // ── the agent refuses an object outside its map (control: the adopted one passed) ──────
    let directory = app
        .assembled
        .composition
        .host
        .resources()
        .get::<TargetDirectory>()
        .unwrap();
    let link = directory.link(&target).await.unwrap().expect("a link");
    let key = |n: &str| IdempotencyKey::derived(&format!("e2e-found-{n}-{}", ulid::Ulid::new()));
    let stranger = link
        .call_for(
            "adopted.restart",
            json!({ "resource": "adp_never_adopted" }),
            key("stranger"),
            &CallContext::new().with_plan(web.clone()),
        )
        .await;
    assert!(
        matches!(&stranger, Err(AgentCallError::Refused { code, .. }) if code == "forbidden"),
        "{stranger:?}"
    );
    assert_eq!(recorder.acted().len(), 2, "nothing ran");

    // ── release: the agent's map no longer names it ─────────────────────────────────────────
    let (status, body) = owner
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{web}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The map sent after a release is best effort (it may time out on a loaded machine); an act
    // hands it over for certain, before the verb. Control: the other adoption still answers.
    let (status, _) = act(&mut owner, &nginx, "status").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "control: the other adoption still answers"
    );
    let after = link
        .call_for(
            "adopted.status",
            json!({ "resource": web_resource }),
            key("released"),
            &CallContext::new(),
        )
        .await;
    assert!(
        matches!(&after, Err(AgentCallError::Refused { code, .. }) if code == "forbidden"),
        "{after:?}"
    );

    // ── the agent goes: a retryable 503, and the server is listed offline ──────────────────
    node.stop().await;
    until_online(&mut owner, &target, false).await;
    let (status, body) = act(&mut owner, &nginx, "restart").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["reason"], "source_offline");
    assert_eq!(body["retryable"], true);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Scans the server now, on demand.
async fn scan_now(client: &mut Client, target: &str) {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "node", "source_id": target })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// The id of the item `key` of the server.
async fn item_id(client: &mut Client, target: &str, key: &str) -> String {
    let (status, found) = client
        .call(
            Method::GET,
            &format!("/v1/discovery/items?source=node:{target}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    found["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["key"] == key)
        .unwrap_or_else(|| panic!("{key}: {found}"))["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// The plan of the items `ids`.
async fn plan(client: &mut Client, ids: &[&str]) -> Value {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": ids })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The adoption `id` as every surface lists it.
async fn adoption(client: &mut Client, target: &str, id: &str) -> Value {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/discovery/adoptions?source=node:{target}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["adoptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("{id}: {body}"))
}

/// The verbs of a plan's `missing` with `why`.
fn missing(plan: &Value, why: &str) -> Vec<String> {
    plan["missing"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["why"] == why)
        .map(|m| m["verb"].as_str().unwrap().to_owned())
        .collect()
}

/// The agent's `ONE_AGENT_ADOPTED` (off by default, then read, then control) decides what the
/// platform offers: the plan and every adoption's verbs show only what the agent says it carries
/// out now, each other verb with the setting that allows it, and a verb it does not offer is
/// refused on the platform before it is sent. An adoption made before the shared predicate that the
/// agent will not act on (a protected service) is dropped from its map with its reason and no
/// longer blocks the other adoptions at that server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one server's story, read top to bottom"
)]
async fn a_servers_owner_decides_what_is_offered_and_a_refused_entry_blocks_only_itself() {
    let scratch = std::env::temp_dir().join(format!("one-found-modes-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("found-modes")).await;
    let (server, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &server[4..]);
    let recorder = Arc::new(Recorder::default());
    let state = scratch.join("agent-state");
    let start = |mode: Mode| agent(&base, &token, &scratch, &state, recorder.clone(), mode);

    // ── off, the default: nothing is offered, and each verb says the setting that allows it ──
    let node = start(Mode::Off);
    until_online(&mut owner, &target, true).await;
    scan_now(&mut owner, &target).await;
    let web_item = item_id(&mut owner, &target, "container:shop-web").await;
    let planned = plan(&mut owner, &[&web_item]).await;
    let web_plan = &planned["plans"][0];
    assert_eq!(web_plan["verbs"], json!([]), "{web_plan}");
    assert_eq!(
        missing(web_plan, "not_offered"),
        ["status", "logs", "start", "stop", "restart"]
    );
    let details: Vec<&str> = web_plan["missing"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["detail"].as_str())
        .collect();
    assert!(
        details[0].contains("set ONE_AGENT_ADOPTED=read or control")
            && details[2].contains("set ONE_AGENT_ADOPTED=control"),
        "a read says read, a change says control: {details:?}"
    );
    let web = adopt(&mut owner, &web_item).await;
    assert_eq!(web["verbs"], json!([]), "nothing is offered: {web}");
    assert_eq!(web["not_offered"].as_array().unwrap().len(), 5, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let (status, body) = act(&mut owner, &web, "status").await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(body["reason"], "source_unsupported");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("set ONE_AGENT_ADOPTED=read or control"),
        "{detail}"
    );
    let (status, body) = act(&mut owner, &web, "restart").await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("Control of adopted things is off on this server")
            && detail.contains("set ONE_AGENT_ADOPTED=control in the agent's environment"),
        "{detail}"
    );
    assert!(recorder.acted().is_empty(), "nothing ran");
    stop_and_release(node, &app, &server).await;
    until_online(&mut owner, &target, false).await;

    // ── read: status and logs are offered and answer; a change is refused, never sent ───────
    let node = start(Mode::Read);
    until_online(&mut owner, &target, true).await;
    scan_now(&mut owner, &target).await;
    let nginx_item = item_id(&mut owner, &target, "unit:nginx.service").await;
    let planned = plan(&mut owner, &[&nginx_item]).await;
    let nginx_plan = &planned["plans"][0];
    assert_eq!(
        nginx_plan["verbs"],
        json!(["status", "logs"]),
        "{nginx_plan}"
    );
    assert_eq!(
        missing(nginx_plan, "not_offered"),
        ["start", "stop", "restart", "reload"]
    );
    let shown = adoption(&mut owner, &target, &web).await;
    assert_eq!(shown["verbs"], json!(["status", "logs"]), "{shown}");
    let (status, body) = act(&mut owner, &web, "status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = act(&mut owner, &web, "stop").await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("ONE_AGENT_ADOPTED=control"),
        "{body}"
    );
    assert_eq!(
        recorder.acted(),
        vec![("shop-web".to_owned(), Verb::Status)]
    );
    stop_and_release(node, &app, &server).await;
    until_online(&mut owner, &target, false).await;

    // ── control: the change is offered and carried out (the control case) ───────────────────
    let node = start(Mode::Control);
    until_online(&mut owner, &target, true).await;
    let (status, body) = act(&mut owner, &web, "stop").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(recorder.acted().len(), 2);
    let shown = adoption(&mut owner, &target, &web).await;
    assert_eq!(
        shown["verbs"],
        json!(["status", "logs", "start", "stop", "restart"]),
        "the adoption follows its place without being adopted again: {shown}"
    );
    assert_eq!(shown["not_offered"], json!([]));

    // ── a verb the agent cannot carry out there is refused on the platform, never sent ──────
    let nginx = adopt(&mut owner, &nginx_item).await;
    assert!(
        !nginx["verbs"]
            .as_array()
            .unwrap()
            .contains(&json!("reload")),
        "{nginx}"
    );
    let not = &nginx["not_offered"][0];
    assert_eq!(not["verb"], "reload", "{nginx}");
    assert!(
        not["why"]
            .as_str()
            .unwrap()
            .contains("cannot reload a unit"),
        "{nginx}"
    );
    let nginx = nginx["id"].as_str().unwrap().to_owned();
    let (status, body) = act(&mut owner, &nginx, "reload").await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(body["reason"], "source_unsupported");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("This server's agent cannot reload a unit there"),
        "the platform's refusal, not the agent's: {body}"
    );
    let log = std::fs::read_to_string(state.join("actions.log")).unwrap_or_default();
    assert!(
        !log.contains("verb=reload"),
        "the agent was never asked: {log}"
    );
    assert_eq!(recorder.acted().len(), 2, "nothing ran");

    // ── the plan refuses up front what the agent never acts on ──────────────────────────────
    let sshd_item = item_id(&mut owner, &target, "unit:sshd.service").await;
    let planned = plan(&mut owner, &[&sshd_item]).await;
    assert_eq!(planned["plans"], json!([]), "{planned}");
    assert_eq!(planned["refused"][0]["reason"], "protected", "{planned}");
    assert!(
        planned["refused"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("never operated"),
        "{planned}"
    );
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [sshd_item] })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "adoption_refused");

    // ── an adoption made before that holds a refused entry: dropped, and blocks only itself ──
    let sshd = format!("adp_{}", ulid::Ulid::new());
    sqlx::query(
        "INSERT INTO p_discovery.adoptions
             (id, workspace_id, item_id, source_kind, source_id, item_key, name, verbs, effect,
              includes, adopted_by)
         SELECT $1, workspace_id, id, source_kind, source_id, key, 'sshd',
                ARRAY['status', 'logs', 'start', 'stop', 'restart'], 'none', '{}', 'e2e'
           FROM p_discovery.items WHERE id = $2",
    )
    .bind(&sshd)
    .bind(&sshd_item)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, body) = act(&mut owner, &web, "restart").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the rest of the map is in force: {body}"
    );
    assert_eq!(recorder.acted().len(), 3);
    let (status, body) = act(&mut owner, &sshd, "status").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "aliases_refused");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("never operated"),
        "the agent's reason: {detail}"
    );
    assert_eq!(recorder.acted().len(), 3, "the verb was not asked for");
    // Every surface shows why, on the adoption.
    let shown = adoption(&mut owner, &target, &sshd).await;
    assert!(
        shown["place_refused"]
            .as_str()
            .is_some_and(|why| why.contains("never operated")),
        "{shown}"
    );
    assert!(shown["place_refused_at"].is_string(), "{shown}");
    assert_eq!(
        adoption(&mut owner, &target, &web).await["place_refused"],
        Value::Null,
        "control: the other adoption is taken"
    );
    // The place's answer changed which adoptions it refuses: announced, with an audit row.
    let answered: Value = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE action = 'discovery.place_answered' AND target = $1
          ORDER BY at DESC LIMIT 1",
    )
    .bind(&target)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(answered["refused"], json!([sshd]), "{answered}");
    let outcome: Value = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE action = 'discovery.act' AND target = $1
          ORDER BY at DESC LIMIT 1",
    )
    .bind(&sshd)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(outcome["outcome"], "aliases_refused");

    // ── a named act is one act: a retry is answered from the agent's record ────────────────
    let name = format!("restart-{}", ulid::Ulid::new());
    for _ in 0..2 {
        let (status, body) = owner
            .call_with(
                Method::POST,
                &format!("/v1/discovery/adoptions/{web}/actions"),
                Some(json!({ "verb": "restart" })),
                &[("idempotency-key", name.as_str())],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(recorder.acted().len(), 4, "the retry did not restart again");
    let (status, _) = act(&mut owner, &web, "restart").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        recorder.acted().len(),
        5,
        "control: an unnamed act is a new one"
    );
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// An adoption its place refused while the container engine did not answer is cleared by asking its
/// status ("Check again" on its page) once the engine answers: the act hands the place its map
/// first, the place finds the container now, and the platform drops the refusal it kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_kept_while_the_engine_did_not_answer_is_cleared_by_checking_again() {
    let scratch = std::env::temp_dir().join(format!("one-found-again-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("found-again")).await;
    let (server, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &server[4..]);
    let recorder = Arc::new(Recorder::default());
    let engine = Arc::new(Restarting::default());
    // The agent's rescan interval, short for this test (an agent runs with 30 seconds).
    let rescan = Duration::from_secs(1);
    let state = scratch.join("agent-state");
    agents_own_dir(&state);
    let node = agent_with(
        &base,
        &token,
        &scratch,
        recorder.clone(),
        Settings {
            mode: Mode::Control,
            state_dir: Some(state),
            rescan_after: Some(rescan),
        },
        engine.clone(),
    );
    until_online(&mut owner, &target, true).await;
    scan_now(&mut owner, &target).await;
    let web_item = item_id(&mut owner, &target, "container:shop-web").await;
    let web = adopt(&mut owner, &web_item).await["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // The engine restarts: the agent does not find the container, so the place refuses it and the
    // platform keeps why.
    let (status, body) = inspect(&mut owner, &web, "status").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "aliases_refused", "{body}");
    let shown = adoption(&mut owner, &target, &web).await;
    assert!(
        shown["place_refused"]
            .as_str()
            .is_some_and(|why| why.contains("did not find")),
        "{shown}"
    );
    assert!(recorder.acted().is_empty(), "nothing was asked of it");

    // The engine answers again. The agent scans again at most once per rescan interval, doubled
    // for each scan in a row past the second in which the engine did not answer, so the person
    // checks again until it has.
    engine.up.store(true, std::sync::atomic::Ordering::SeqCst);
    let (mut status, mut body) = (StatusCode::UNPROCESSABLE_ENTITY, Value::Null);
    for _ in 0..super::looks(1_000) {
        tokio::time::sleep(rescan).await;
        (status, body) = inspect(&mut owner, &web, "status").await;
        if status != StatusCode::UNPROCESSABLE_ENTITY {
            break;
        }
    }
    assert_eq!(status, StatusCode::OK, "checking again answers: {body}");
    assert_eq!(body["state"], "running", "{body}");
    let shown = adoption(&mut owner, &target, &web).await;
    assert_eq!(shown["place_refused"], Value::Null, "{shown}");
    assert_eq!(shown["place_refused_at"], Value::Null, "{shown}");
    assert_eq!(
        recorder.acted(),
        vec![("shop-web".to_owned(), Verb::Status)]
    );
    // The platform says the refusal is over: announced, with an audit row.
    let answered: Value = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE action = 'discovery.place_answered' AND target = $1
          ORDER BY at DESC LIMIT 1",
    )
    .bind(&target)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(answered["cleared"], json!([web]), "{answered}");
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A server whose owner allows control but whose agent has no usable state directory offers reading
/// only, and every surface says why: the plan's detail, the adoption's `not_offered` and the
/// refusal of a change all name `ONE_AGENT_STATE`, not only that the agent cannot do it there.
/// Nothing is sent to the agent for the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_control_agent_without_a_state_directory_says_so_on_every_surface() {
    let scratch = std::env::temp_dir().join(format!("one-found-unlogged-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("found-unlogged")).await;
    let (server, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &server[4..]);
    let recorder = Arc::new(Recorder::default());
    let node = agent_with(
        &base,
        &token,
        &scratch,
        recorder.clone(),
        Settings {
            mode: Mode::Control,
            state_dir: None,
            ..Settings::default()
        },
        Arc::new(Fixed),
    );
    until_online(&mut owner, &target, true).await;
    scan_now(&mut owner, &target).await;
    let web_item = item_id(&mut owner, &target, "container:shop-web").await;
    let planned = plan(&mut owner, &[&web_item]).await;
    let web_plan = &planned["plans"][0];
    assert_eq!(web_plan["verbs"], json!(["status", "logs"]), "{web_plan}");
    assert_eq!(
        missing(web_plan, "not_offered"),
        ["start", "stop", "restart"]
    );
    let changes = web_plan["missing"].as_array().unwrap().iter();
    for change in changes.filter(|m| m["why"] == "not_offered") {
        let detail = change["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("ONE_AGENT_STATE") && !detail.contains("ONE_AGENT_ADOPTED"),
            "the state directory, not the mode: {change}"
        );
    }
    let web = adopt(&mut owner, &web_item).await;
    assert_eq!(web["verbs"], json!(["status", "logs"]), "{web}");
    let whys: Vec<&str> = web["not_offered"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["why"].as_str())
        .collect();
    assert_eq!(whys.len(), 3, "{web}");
    assert!(
        whys.iter().all(|why| why.contains("ONE_AGENT_STATE")),
        "{whys:?}"
    );
    let web = web["id"].as_str().unwrap().to_owned();
    // Reading answers; a change is refused on the platform with the same words, never sent.
    let (status, body) = act(&mut owner, &web, "status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = act(&mut owner, &web, "stop").await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(body["reason"], "source_unsupported", "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("ONE_AGENT_STATE")),
        "{body}"
    );
    assert_eq!(
        recorder.acted(),
        vec![("shop-web".to_owned(), Verb::Status)],
        "the stop was never sent"
    );
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// What an agent that pinned no command key of this Ever One says on every scan: [`Fixed`]'s
/// items, and the runner agent's own offer for such a node.
struct Unpinned(InPlaceOffer);

#[async_trait]
impl Scanner for Unpinned {
    fn probes(&self) -> Vec<String> {
        Fixed.probes()
    }

    async fn scan(&self, request: &ScanRequest) -> Inventory {
        let mut inventory = Fixed.scan(request).await;
        inventory.in_place = Some(self.0.clone());
        inventory
    }
}

/// Spec 080 decision 23 (spec 025 decision 14): a server whose owner allows control, but whose
/// agent has pinned no command key of this Ever One (it has no certificate from it yet), takes
/// no alias map and offers nothing, and every surface says why: the plan's detail, the
/// adoption's `not_offered` and the refusal of each verb name the missing certificate, and the
/// place's offer keeps `unsigned`. Nothing is sent to the agent to act. An agent in these tests
/// always gets a certificate, so this one's scans and its answer to a map say what the runner
/// agent says for a node that pinned nothing ([`ever_one_runner_agent::adopted::offer`]); the
/// agent's own refusal is its unit tests'.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_with_no_certificate_says_so_on_every_surface() {
    let scratch = std::env::temp_dir().join(format!("one-found-unsigned-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("found-unsigned")).await;
    let (server, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &server[4..]);
    let recorder = Arc::new(Recorder::default());
    let set = InPlaceSet::new().with(recorder.clone());
    let offer = ever_one_runner_agent::adopted::offer(&set, Mode::Control, true, false);
    assert!(offer.unsigned && offer.verbs.is_empty(), "{offer:?}");
    let answer = json!({
        "aliases": 0,
        "refused": [],
        "allows": offer.allows,
        "verbs": offer.verbs,
        "unsigned": true,
    });
    let handlers = ever_one_runner_agent::inventory::handlers(Arc::new(Unpinned(offer))).with(
        "adopted.aliases",
        Arc::new(ever_one_runner_agent::link::HandlerFn(move |_: Command| {
            let value = answer.clone();
            async move { Outcome::Ok { value } }
        })),
    );
    let node = linked(&base, &token, &scratch, handlers);
    until_online(&mut owner, &target, true).await;
    scan_now(&mut owner, &target).await;
    let web_item = item_id(&mut owner, &target, "container:shop-web").await;
    let planned = plan(&mut owner, &[&web_item]).await;
    let web_plan = &planned["plans"][0];
    assert_eq!(web_plan["verbs"], json!([]), "{web_plan}");
    assert_eq!(
        missing(web_plan, "not_offered"),
        ["status", "logs", "start", "stop", "restart"]
    );
    // A container's `exec` is the source's to refuse, whatever the agent offers.
    assert_eq!(missing(web_plan, "source_cannot"), ["exec"]);
    let certificate = |detail: &str| detail.contains("no certificate from this Ever One");
    for change in web_plan["missing"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["why"] == "not_offered")
    {
        let detail = change["detail"].as_str().unwrap_or_default();
        assert!(
            certificate(detail) && !detail.contains("ONE_AGENT_ADOPTED"),
            "the certificate, not the setting: {change}"
        );
    }
    let web = adopt(&mut owner, &web_item).await;
    assert_eq!(web["verbs"], json!([]), "nothing is offered: {web}");
    let whys: Vec<&str> = web["not_offered"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["why"].as_str())
        .collect();
    assert_eq!(whys.len(), 5, "{web}");
    assert!(whys.iter().all(|why| certificate(why)), "{whys:?}");
    let web = web["id"].as_str().unwrap().to_owned();
    // A read and a change are both refused on the platform with the same words, never sent.
    for verb in ["status", "stop"] {
        let (status, body) = act(&mut owner, &web, verb).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{verb}: {body}");
        assert_eq!(body["reason"], "source_unsupported", "{verb}: {body}");
        assert!(
            body["detail"].as_str().is_some_and(certificate),
            "{verb}: {body}"
        );
    }
    assert!(recorder.acted().is_empty(), "nothing was sent");
    // What the place said is kept with why.
    let unsigned: bool = sqlx::query_scalar(
        "SELECT unsigned FROM p_discovery.place_offers
          WHERE place_kind = 'node' AND place_id = $1",
    )
    .bind(&target)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(unsigned);
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// What the server runs, [`Fixed`]'s four items, with the web container's image moved on once
/// `moved` is set. Once `lies` is set it answers "unchanged" to every scan, as a broken agent
/// would. It keeps what each scan request said the platform holds. With `forget` set, the next
/// scan that names a digest first makes the platform's stored web container no longer its last
/// scan's (in the store, as `(pool, place)`): what is stored moves after the claim, before the
/// answer is stored.
#[derive(Default)]
struct Moving {
    moved: std::sync::atomic::AtomicBool,
    lies: std::sync::atomic::AtomicBool,
    asked: Mutex<Vec<Option<String>>>,
    forget: Mutex<Option<(sqlx::PgPool, String)>>,
}

impl Moving {
    fn asked(&self) -> Vec<Option<String>> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Scanner for Moving {
    fn probes(&self) -> Vec<String> {
        vec!["e2e".into()]
    }

    async fn scan(&self, request: &ScanRequest) -> Inventory {
        self.asked.lock().unwrap().push(request.known.clone());
        let forget = request
            .known
            .as_ref()
            .and_then(|_| self.forget.lock().unwrap().take());
        if let Some((pool, place)) = forget {
            sqlx::query(
                "UPDATE p_discovery.items SET last_scan = NULL
                  WHERE source_kind = 'node' AND source_id = $1 AND key = 'container:shop-web'",
            )
            .bind(&place)
            .execute(&pool)
            .await
            .unwrap();
        }
        if self.lies.load(std::sync::atomic::Ordering::SeqCst) {
            let mut header = Inventory::assemble(0, 1, Vec::new(), Vec::new());
            header.unchanged = true;
            return header;
        }
        let all = Fixed.scan(request).await;
        if !self.moved.load(std::sync::atomic::Ordering::SeqCst) {
            return all;
        }
        let items = all.items.into_iter().map(|item| {
            if item.key == "container:shop-web" {
                item.attr("image", "shop:2")
            } else {
                item
            }
        });
        Inventory::assemble(0, 1, Vec::new(), items.collect())
    }
}

/// A scan on demand, as it answers.
async fn scanned(client: &mut Client, target: &str) -> Value {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "node", "source_id": target })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// The image the platform holds for the server's web container.
async fn web_image(client: &mut Client, target: &str) -> Value {
    let (status, found) = client
        .call(
            Method::GET,
            &format!("/v1/discovery/items?source=node:{target}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    found["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["key"] == "container:shop-web")
        .map_or(Value::Null, |web| web["attrs"]["image"].clone())
}

/// The digest stored with the scan `id`, how many of the server's items that scan saw last, and
/// how many item events it recorded.
async fn stored(app: &App, target: &str, id: &str) -> (Option<String>, i64, i64) {
    let digest: Option<String> =
        sqlx::query_scalar("SELECT digest FROM p_discovery.scans WHERE id = $1")
            .bind(id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_discovery.items
          WHERE source_kind = 'node' AND source_id = $1 AND last_scan = $2",
    )
    .bind(target)
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_discovery.item_events WHERE scan_id = $1")
            .bind(id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    (digest, seen, events)
}

/// Spec 080 decision 13 (H59): a scan sends the digest of what the platform stored, and a server
/// that found the same answers "unchanged" without its items. The platform marks every stored item
/// seen by that scan, records nothing as found, changed or gone, and announces the scan. A change
/// gets the whole inventory and is stored in full (control), and a place whose stored items are not
/// exactly what its last scan carried is asked for its items (control), also when they stop being
/// so after the claim (the recheck under the place's lock).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_found_the_same_answers_unchanged_and_a_change_comes_whole() {
    let scratch = std::env::temp_dir().join(format!("one-found-same-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("found-same")).await;
    let (server, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &server[4..]);
    let moving = Arc::new(Moving::default());
    let node = agent_scanning(
        &base,
        &token,
        &scratch,
        Arc::new(Recorder::default()),
        Settings::default(),
        Arc::new(Fixed),
        moving.clone(),
    );
    until_online(&mut owner, &target, true).await;

    // ── the first scan has nothing to compare with: the items, and their digest kept ────────
    let first = scanned(&mut owner, &target).await;
    assert_eq!(
        (&first["status"], &first["items"], &first["first_scan"]),
        (&json!("ok"), &json!(4), &json!(true)),
        "{first}"
    );
    assert_eq!(first["unchanged"], false, "{first}");
    let first_id = first["id"].as_str().unwrap().to_owned();
    let (held, seen, events) = stored(&app, &target, &first_id).await;
    let held = held.expect("the first scan keeps the digest of what it stored");
    assert_eq!((seen, events), (4, 4), "four found");

    // ── the same again: "unchanged", the items seen, nothing recorded as changed ───────────
    let second = scanned(&mut owner, &target).await;
    assert_eq!(second["unchanged"], true, "{second}");
    assert_eq!(
        (&second["status"], &second["items"], &second["first_scan"]),
        (&json!("ok"), &json!(4), &json!(false)),
        "{second}"
    );
    for counter in ["found", "changed", "gone", "back"] {
        assert_eq!(second[counter], 0, "{counter}: {second}");
    }
    let second_id = second["id"].as_str().unwrap().to_owned();
    assert_eq!(
        stored(&app, &target, &second_id).await,
        (Some(held.clone()), 4, 0),
        "every item seen by the second scan, no item event, the same digest"
    );
    let finished: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox
          WHERE event_type = 'discovery.scan.finished' AND data->>'id' = $1",
    )
    .bind(&second_id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(finished, 1, "the scan is announced as any other");
    assert_eq!(
        moving.asked(),
        vec![None, Some(held.clone())],
        "the second scan named what the platform holds"
    );
    assert_eq!(web_image(&mut owner, &target).await, "shop:1");

    // ── control: a change gets the whole inventory, stored in full ─────────────────────────
    moving
        .moved
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let third = scanned(&mut owner, &target).await;
    assert_eq!(third["unchanged"], false, "{third}");
    assert_eq!(
        (&third["items"], &third["changed"]),
        (&json!(4), &json!(1)),
        "{third}"
    );
    let third_id = third["id"].as_str().unwrap().to_owned();
    let (moved, seen, events) = stored(&app, &target, &third_id).await;
    let moved = moved.expect("a full scan keeps its digest");
    assert_ne!(moved, held, "another inventory, another digest");
    assert_eq!((seen, events), (4, 1), "one changed");
    assert_eq!(web_image(&mut owner, &target).await, "shop:2");
    assert_eq!(
        moving.asked()[2],
        Some(held),
        "asked with the digest it held"
    );

    // ── control: stored items that are not exactly the last scan's are asked for again ─────
    let fourth = scanned(&mut owner, &target).await;
    assert_eq!(fourth["unchanged"], true, "the same as the third: {fourth}");
    sqlx::query(
        "UPDATE p_discovery.items SET last_scan = NULL
          WHERE source_kind = 'node' AND source_id = $1 AND key = 'container:shop-web'",
    )
    .bind(&target)
    .execute(app.inspect())
    .await
    .unwrap();
    let fifth = scanned(&mut owner, &target).await;
    assert_eq!(fifth["unchanged"], false, "{fifth}");
    assert_eq!(
        moving.asked()[4],
        None,
        "nothing named: {:?}",
        moving.asked()
    );
    let fifth_id = fifth["id"].as_str().unwrap().to_owned();
    assert_eq!(
        stored(&app, &target, &fifth_id).await,
        (Some(moved.clone()), 4, 0),
        "read again in full: every item seen, none changed"
    );

    // ── what is stored moves after the claim: the "unchanged" answer is checked again under the
    // place's lock, and the place is asked again for its items ─────
    *moving.forget.lock().unwrap() = Some((app.inspect().clone(), target.clone()));
    let sixth = scanned(&mut owner, &target).await;
    assert_eq!(sixth["unchanged"], false, "{sixth}");
    assert_eq!(
        moving.asked()[5..],
        [Some(moved.clone()), None],
        "asked with the digest, then again for the items"
    );
    let sixth_id = sixth["id"].as_str().unwrap().to_owned();
    assert_eq!(
        stored(&app, &target, &sixth_id).await,
        (Some(moved), 4, 0),
        "stored in full from the second answer: every item seen, none changed"
    );

    // ── "unchanged" to a scan that named nothing is refused, and nothing is stored ─────────
    moving.lies.store(true, std::sync::atomic::Ordering::SeqCst);
    let forget = sqlx::query(
        "UPDATE p_discovery.items SET last_scan = NULL
          WHERE source_kind = 'node' AND source_id = $1 AND key = 'container:shop-web'",
    )
    .bind(&target);
    forget.execute(app.inspect()).await.unwrap();
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "node", "source_id": target })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "inventory_invalid", "{body}");
    assert_eq!(moving.asked()[7], None, "nothing was named");
    let refused = &scans(&mut owner, &target).await[0];
    assert_eq!(
        (&refused["status"], &refused["error"]["reason"]),
        (&json!("failed"), &json!("inventory_invalid")),
        "{refused}"
    );
    let untouched: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_discovery.items
          WHERE source_kind = 'node' AND source_id = $1 AND last_scan IS NULL",
    )
    .bind(&target)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(untouched, 1, "nothing of the refused answer was stored");
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

// ── A change on a server is scanned ───────────────────────────────────────────────────────────

/// The host's feed of changes, told by the test: each `()` sent is one change of its engine. It
/// opens once; the feed ends when the sender is dropped.
struct Told(Mutex<Option<tokio::sync::mpsc::Receiver<()>>>);

impl Told {
    fn new() -> (Arc<Self>, tokio::sync::mpsc::Sender<()>) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        (Arc::new(Self(Mutex::new(Some(rx)))), tx)
    }
}

#[async_trait]
impl Watch for Told {
    async fn open(&self) -> Result<Box<dyn Feed>, NotWatched> {
        let rx = self.0.lock().unwrap().take().ok_or(NotWatched::Silent)?;
        Ok(Box::new(ToldFeed(rx)))
    }
}

struct ToldFeed(tokio::sync::mpsc::Receiver<()>);

#[async_trait]
impl Feed for ToldFeed {
    async fn next(&mut self) -> bool {
        self.0.recv().await.is_some()
    }
}

/// The server's scans asked for by a change, oldest first.
async fn change_scans(client: &mut Client, target: &str) -> Vec<Value> {
    let mut found: Vec<Value> = scans(client, target)
        .await
        .into_iter()
        .filter(|scan| scan["requested_by"] == "change")
        .collect();
    found.reverse();
    found
}

/// Waits until the server has `n` finished scans asked for by a change.
async fn until_change_scans(client: &mut Client, target: &str, n: usize) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let found = change_scans(client, target).await;
        if found.len() >= n && found.iter().all(|scan| scan["status"] != "running") {
            return found;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never {n} change scans: {found:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// When the scan `id` started, in seconds since the epoch, as the platform stored it.
async fn started_at(app: &App, id: &str) -> f64 {
    sqlx::query_scalar(
        "SELECT extract(epoch FROM started_at)::float8 FROM p_discovery.scans WHERE id = $1",
    )
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// Spec 080: a change on a server is scanned within seconds. The agent watches its host's engine; a
/// change there is one `inventory.changed` on its link, and One scans the server, whole
/// (`requested_by: "change"`). The first open of the engine's stream says one change too. The bound
/// on the event stream: a storm of changes said one by one (an agent that said every change) is at
/// most one scan per window, the first at once and the last at the end of its window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_on_a_server_is_scanned_within_seconds_and_a_storm_once_per_window() {
    let (short, long) = (Duration::from_secs(4), Duration::from_secs(40));
    super::with_a_longer_time(short, long, changes_with_a_window_of).await;
}

/// The test above, with `window` between two scans of a place that changes.
async fn changes_with_a_window_of(window: Duration) {
    let scratch = std::env::temp_dir().join(format!("one-changed-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "discovery": {
            "on_demand_interval_seconds": 0,
            "scan_period_minutes": 0,
            "change_interval_seconds": window.as_secs(),
        } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("changed")).await;
    let (server, token) = server(&app, &mut owner).await;
    let target = format!("tgt_{}", &server[4..]);
    let node = agent_scanning(
        &base,
        &token,
        &scratch,
        Arc::new(Recorder::default()),
        Settings::default(),
        Arc::new(Fixed),
        Arc::new(Fixed),
    );
    until_online(&mut owner, &target, true).await;
    // The scan at first link is a job, which this test does not run: every scan is a change's.
    assert_eq!(
        scans(&mut owner, &target).await,
        [] as [serde_json::Value; 0]
    );
    let (watch, told) = Told::new();
    let watching = tokio::spawn(ever_one_runner_agent::changes::run(
        watch,
        node.outbox.clone(),
        node.cancel.clone(),
    ));

    // ── the first open: one change, for what changed while the agent was not running ─────────
    // The test waits for its scan before it says its own change, so the two are never counted or
    // timed as one.
    let opened = until_change_scans(&mut owner, &target, 1).await;
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0]["status"], "ok", "{}", opened[0]);

    // ── one change: a whole scan, at once (within 5 s, with a window of 4) ───────────────────
    // More than two windows after the first open's scan began, so the place is forgotten: the
    // change is scanned at once, with the window back at its start. A change within two windows
    // would double the window, and the storm below would fall inside it.
    tokio::time::sleep(window * 2 + Duration::from_secs(1)).await;
    let said = tokio::time::Instant::now();
    told.send(()).await.unwrap();
    let first = until_change_scans(&mut owner, &target, 2).await;
    let took = said.elapsed();
    assert_eq!(first.len(), 2, "{first:?}");
    assert_eq!(first[1]["status"], "ok", "{}", first[1]);
    assert_eq!(first[1]["items"], 4, "every probe read: {}", first[1]);
    assert!(
        took < window + Duration::from_secs(1),
        "scanned at once, not a window after the change: {took:?}"
    );

    // ── a storm: forty changes said one by one in two seconds, past the window ───────────────
    tokio::time::sleep(window).await;
    for _ in 0..40 {
        assert!(node.outbox.event(ever_one_node_proto::frame::Event {
            kind: ever_one_discovery_api::CHANGED_EVENT.to_owned(),
            at_ms: 0,
            task: None,
            data: Value::Null,
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let storm = until_change_scans(&mut owner, &target, 4).await;
    // Nothing more comes once the window after the last one has passed.
    tokio::time::sleep(window * 2).await;
    let all = change_scans(&mut owner, &target).await;
    assert_eq!(
        all.len(),
        4,
        "the first open's, the change's, then one at once and one at the end of its window: \
         {all:?}"
    );
    assert_eq!(all, storm);
    let mut started = Vec::new();
    for scan in &all {
        started.push(started_at(&app, scan["id"].as_str().unwrap()).await);
    }
    // Each scan's row is stored a moment after its window began, so the stored starts keep the
    // window apart up to that moment.
    assert!(
        started[3] - started[2] >= window.as_secs_f64() - 0.5,
        "the window kept them apart: {started:?}"
    );

    drop(told);
    node.stop().await;
    let _ = watching.await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A workflow that names a place by the id `discovery.sources` lists saves, on each of discovery's
/// triggers. The platform makes that id (`tgt_` and a ULID in lower case), which the flow validator
/// must not take for a secret value (422 `secret.value` at `/triggers/0/filter/place`). Control: a
/// credential in the same filter is still refused there, so the field is checked, not exempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_names_a_place_by_the_id_the_sources_list() {
    let scratch = std::env::temp_dir().join(format!("one-found-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("found-flow")).await;
    let (server, _) = server(&app, &mut owner).await;
    let place = listed(&mut owner, &format!("tgt_{}", &server[4..])).await;
    let id = place["id"].as_str().unwrap().to_owned();
    let workflow = |place: &str| {
        let filter = json!({ "place": place });
        json!({ "document": {
            "schema": "ever-flow/v1",
            "name": format!("On a place {}", tag()),
            "triggers": [
                { "kind": "discovery.item.found", "filter": filter },
                { "kind": "discovery.item.gone", "filter": filter },
                { "kind": "certificate.expiring", "filter": filter }
            ],
            "steps": { "tell": { "kind": "notify", "with": { "to": "saver", "title": "A place changed" } } }
        } })
    };
    let (status, saved) = owner
        .call(Method::POST, "/v1/flows", Some(workflow(&id)))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{id}: {saved}");
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/flows",
            Some(workflow("ghp_aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z")),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let at: Vec<&str> = refused["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["code"] == "secret.value")
        .map(|p| p["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        at,
        [
            "/triggers/0/filter/place",
            "/triggers/1/filter/place",
            "/triggers/2/filter/place"
        ],
        "{refused}"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
